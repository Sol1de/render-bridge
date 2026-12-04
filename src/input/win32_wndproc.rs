use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use dear_imgui_rs::{Key, MouseButton};
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, SetLastError, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MAPVK_VSC_TO_VK_EX, MapVirtualKeyW, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, GetWindowLongPtrW, HTCLIENT, IDC_ARROW,
    IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
    IsWindow, LoadCursorW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetCursor, SetWindowLongPtrW,
    WHEEL_DELTA, WM_CHAR, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_NULL, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDBLCLK,
    WM_XBUTTONDOWN, WM_XBUTTONUP, WNDPROC, XBUTTON1,
};

use super::{
    CURSOR_ARROW, CURSOR_HAND, CURSOR_NO_CHANGE, CURSOR_NONE, CURSOR_NOT_ALLOWED,
    CURSOR_RESIZE_ALL, CURSOR_RESIZE_EW, CURSOR_RESIZE_NESW, CURSOR_RESIZE_NS, CURSOR_RESIZE_NWSE,
    CURSOR_TEXT_INPUT, ImGuiInputEvent, active_cursor, is_menu_open, push_imgui_event,
    push_key_event, vk_to_imgui_key, want_capture_keyboard,
};
use crate::{Error, KeyCode, KeyEvent, state};

const WM_MOUSELEAVE: u32 = 0x02A3;
const MOUSE_BUTTON_MASKS: [(u8, usize, MouseButton); 5] = [
    (1 << 0, 0x0001, MouseButton::Left),   // MK_LBUTTON
    (1 << 1, 0x0002, MouseButton::Right),  // MK_RBUTTON
    (1 << 2, 0x0010, MouseButton::Middle), // MK_MBUTTON
    (1 << 3, 0x0020, MouseButton::Extra1), // MK_XBUTTON1
    (1 << 4, 0x0040, MouseButton::Extra2), // MK_XBUTTON2
];

static WNDPROC_LOCK: Mutex<()> = Mutex::new(());
static TRACKED_HWND: AtomicUsize = AtomicUsize::new(0);
static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static WNDPROC_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static MOUSE_BUTTONS_DOWN: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
static FORCE_WNDPROC_PANIC: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

thread_local! {
    // Track nesting on the current thread so stop() called from inside a host WndProc
    // (e.g. WM_CLOSE) drains other threads without deadlocking on itself.
    static LOCAL_WNDPROC_DEPTH: Cell<usize> = const { Cell::new(0) };
}

struct InFlightGuard;

impl InFlightGuard {
    fn enter() -> Self {
        WNDPROC_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        let _ = LOCAL_WNDPROC_DEPTH.try_with(|d| d.set(d.get() + 1));
        Self
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let _ = LOCAL_WNDPROC_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
        WNDPROC_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

fn lock_wndproc() -> std::sync::MutexGuard<'static, ()> {
    WNDPROC_LOCK.lock().unwrap_or_else(|e| {
        WNDPROC_LOCK.clear_poison();
        e.into_inner()
    })
}

pub(crate) fn reset_mouse_buttons() {
    MOUSE_BUTTONS_DOWN.store(0, Ordering::Release);
}

fn sync_wndproc_barrier(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    if LOCAL_WNDPROC_DEPTH.try_with(Cell::get).unwrap_or(0) == 0 {
        let mut result = 0usize;
        // Wait for the UI thread to finish any message dispatched just before GWLP_WNDPROC was restored.
        unsafe {
            SendMessageTimeoutW(hwnd, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 50, &mut result);
        }
    }
}

fn drain_wndproc_in_flight() {
    let local_depth = LOCAL_WNDPROC_DEPTH.try_with(Cell::get).unwrap_or(0);
    let mut spins = 0u32;
    while WNDPROC_IN_FLIGHT.load(Ordering::SeqCst) > local_depth {
        if spins < 64 {
            spins += 1;
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn detour_addr() -> isize {
    wnd_proc_detour as *const () as usize as isize
}

fn restore_hwnd(hwnd: HWND, orig: isize) -> Result<(), Error> {
    if hwnd.is_null() || orig == 0 || unsafe { IsWindow(hwnd) } == 0 {
        return Ok(());
    }
    let current = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
    if current == orig {
        return Ok(());
    }
    if current != detour_addr() {
        return Err(Error::HookRemoveFailed(
            "host WndProc was replaced by another hook".into(),
        ));
    }

    unsafe { SetLastError(0) };
    let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig) };
    if prev == 0 {
        let err = unsafe { GetLastError() };
        if err != 0 && unsafe { IsWindow(hwnd) } != 0 {
            return Err(Error::HookRemoveFailed(format!(
                "SetWindowLongPtrW failed with error {err}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn attach_window(hwnd: HWND) {
    let hwnd_usize = hwnd as usize;
    if hwnd_usize == 0 || TRACKED_HWND.load(Ordering::Acquire) == hwnd_usize {
        return;
    }

    // Step 1: restore any previous HWND before switching ORIG_WNDPROC.
    let prev_hwnd = {
        let _guard = lock_wndproc();
        if !state::is_installed() {
            return;
        }
        let prev_hwnd = TRACKED_HWND.load(Ordering::Acquire);
        if prev_hwnd == hwnd_usize {
            return;
        }
        if prev_hwnd != 0 {
            let prev_orig = ORIG_WNDPROC.load(Ordering::Acquire);
            if let Err(err) = restore_hwnd(prev_hwnd as HWND, prev_orig) {
                log::error!("failed to restore previous WndProc before switching HWND: {err}");
                return;
            }
            TRACKED_HWND.store(0, Ordering::Release);
        }
        prev_hwnd
    };

    sync_wndproc_barrier(prev_hwnd as HWND);
    drain_wndproc_in_flight();

    // Step 2: subclass the new HWND once.
    let _guard = lock_wndproc();
    if !state::is_installed() || TRACKED_HWND.load(Ordering::Acquire) != 0 {
        return;
    }
    if unsafe { IsWindow(hwnd) } == 0 {
        return;
    }

    let current = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
    if current == 0 || current == detour_addr() {
        return;
    }

    // Store ORIG_WNDPROC before SetWindowLongPtrW so an immediate message on the UI thread
    // always observes a valid original procedure.
    ORIG_WNDPROC.store(current, Ordering::SeqCst);
    unsafe { SetLastError(0) };
    let actual_prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, detour_addr()) };
    if actual_prev == 0 {
        let err = unsafe { GetLastError() };
        if err != 0 {
            ORIG_WNDPROC.store(0, Ordering::SeqCst);
            log::error!("failed to subclass host HWND via SetWindowLongPtrW: error {err}");
            return;
        }
    }
    if actual_prev != 0 && actual_prev != current {
        ORIG_WNDPROC.store(actual_prev, Ordering::SeqCst);
    }
    TRACKED_HWND.store(hwnd_usize, Ordering::Release);
}

pub(crate) fn uninstall() -> Result<(), Error> {
    let restored_hwnd = {
        let _guard = lock_wndproc();
        let hwnd_usize = TRACKED_HWND.load(Ordering::Acquire);
        let orig = ORIG_WNDPROC.load(Ordering::Acquire);
        if hwnd_usize != 0 {
            match restore_hwnd(hwnd_usize as HWND, orig) {
                Ok(()) => {
                    TRACKED_HWND.store(0, Ordering::Release);
                    Ok(hwnd_usize as HWND)
                }
                Err(err) => Err(err),
            }
        } else {
            Ok(std::ptr::null_mut())
        }
    }?;

    sync_wndproc_barrier(restored_hwnd);
    drain_wndproc_in_flight();

    let _guard = lock_wndproc();
    let local_depth = LOCAL_WNDPROC_DEPTH.try_with(Cell::get).unwrap_or(0);
    if local_depth == 0 && TRACKED_HWND.load(Ordering::Acquire) == 0 {
        ORIG_WNDPROC.store(0, Ordering::SeqCst);
    }
    Ok(())
}

fn call_original_wndproc(
    orig: isize,
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if orig != 0 {
        let proc: WNDPROC = unsafe { std::mem::transmute(orig as usize) };
        unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) }
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

fn mouse_pos_from_lparam(lparam: LPARAM) -> [f32; 2] {
    let x = (lparam as u32 & 0xFFFF) as i16 as f32;
    let y = ((lparam as u32 >> 16) & 0xFFFF) as i16 as f32;
    [x, y]
}

fn resolve_vk(wparam: WPARAM, lparam: LPARAM) -> (u16, bool) {
    let raw_vk = (wparam & 0xFFFF) as u16;
    let scancode = ((lparam >> 16) & 0xFF) as u32;
    let extended = (lparam & (1 << 24)) != 0;

    let vk = match raw_vk {
        vk if vk == VK_SHIFT => {
            if scancode != 0 {
                let mapped = unsafe { MapVirtualKeyW(scancode, MAPVK_VSC_TO_VK_EX) } as u16;
                if mapped != 0 { mapped } else { VK_LSHIFT }
            } else {
                raw_vk
            }
        }
        vk if vk == VK_CONTROL => {
            if extended {
                VK_RCONTROL
            } else {
                VK_LCONTROL
            }
        }
        vk if vk == VK_MENU => {
            if extended {
                VK_RMENU
            } else {
                VK_LMENU
            }
        }
        _ => raw_vk,
    };
    (vk, extended)
}

fn is_vk_down(vk: u16) -> bool {
    (unsafe { GetKeyState(i32::from(vk)) } as u16 & 0x8000) != 0
}

fn push_imgui_key_with_mods(vk: u16, extended: bool, down: bool) {
    let Some(key) = vk_to_imgui_key(vk, extended) else {
        return;
    };
    push_imgui_event(ImGuiInputEvent::Key { key, down });

    let mod_pair = match key {
        Key::LeftShift => Some((Key::ModShift, VK_RSHIFT)),
        Key::RightShift => Some((Key::ModShift, VK_LSHIFT)),
        Key::LeftCtrl => Some((Key::ModCtrl, VK_RCONTROL)),
        Key::RightCtrl => Some((Key::ModCtrl, VK_LCONTROL)),
        Key::LeftAlt => Some((Key::ModAlt, VK_RMENU)),
        Key::RightAlt => Some((Key::ModAlt, VK_LMENU)),
        Key::LeftSuper => Some((Key::ModSuper, VK_RWIN)),
        Key::RightSuper => Some((Key::ModSuper, VK_LWIN)),
        _ => None,
    };
    if let Some((mod_key, other_vk)) = mod_pair {
        push_imgui_event(ImGuiInputEvent::Key {
            key: mod_key,
            down: down || is_vk_down(other_vk),
        });
    }
}

fn apply_win32_cursor(cursor: u8) -> bool {
    let idc = match cursor {
        CURSOR_NO_CHANGE => return false,
        CURSOR_NONE => {
            unsafe { SetCursor(std::ptr::null_mut()) };
            return true;
        }
        CURSOR_ARROW => IDC_ARROW,
        CURSOR_TEXT_INPUT => IDC_IBEAM,
        CURSOR_RESIZE_ALL => IDC_SIZEALL,
        CURSOR_RESIZE_NS => IDC_SIZENS,
        CURSOR_RESIZE_EW => IDC_SIZEWE,
        CURSOR_RESIZE_NESW => IDC_SIZENESW,
        CURSOR_RESIZE_NWSE => IDC_SIZENWSE,
        CURSOR_HAND => IDC_HAND,
        CURSOR_NOT_ALLOWED => IDC_NO,
        _ => IDC_ARROW,
    };
    let hcursor = unsafe { LoadCursorW(std::ptr::null_mut(), idc) };
    unsafe { SetCursor(hcursor) };
    true
}

fn handle_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    #[cfg(test)]
    if FORCE_WNDPROC_PANIC.load(Ordering::Acquire) {
        panic!("simulated WndProc panic");
    }

    let menu_open = is_menu_open();

    match msg {
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let repeat = pressed && (lparam & (1 << 30)) != 0;
            let (vk, extended) = resolve_vk(wparam, lparam);

            // Always record keyboard transitions so the client can toggle the menu anytime.
            push_key_event(KeyEvent {
                key: KeyCode(vk),
                pressed,
                repeat,
            });

            if menu_open {
                push_imgui_key_with_mods(vk, extended, pressed);
                if want_capture_keyboard() {
                    return Some(0);
                }
            }
            None
        }
        WM_CHAR if menu_open => {
            if wparam > 0 && wparam <= u16::MAX as usize {
                push_imgui_event(ImGuiInputEvent::CharUtf16(wparam as u16));
            }
            if want_capture_keyboard() {
                return Some(0);
            }
            None
        }
        WM_INPUT if menu_open => {
            // Let DefWindowProcW clean up the Raw Input handle without forwarding to the host.
            Some(unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
        }
        WM_MOUSEMOVE if menu_open => {
            // Reconcile buttons released outside the window (no SetCapture, so UP was missed).
            let down_mask = MOUSE_BUTTONS_DOWN.load(Ordering::Acquire);
            if down_mask != 0 {
                let mut released = 0u8;
                for &(bit, mk_flag, button) in &MOUSE_BUTTON_MASKS {
                    if (down_mask & bit) != 0 && (wparam & mk_flag) == 0 {
                        push_imgui_event(ImGuiInputEvent::MouseButton {
                            button,
                            down: false,
                        });
                        released |= bit;
                    }
                }
                if released != 0 {
                    MOUSE_BUTTONS_DOWN.fetch_and(!released, Ordering::AcqRel);
                }
            }
            push_imgui_event(ImGuiInputEvent::MousePos(mouse_pos_from_lparam(lparam)));
            Some(0)
        }
        WM_MOUSELEAVE if menu_open => {
            push_imgui_event(ImGuiInputEvent::MousePos([-f32::MAX, -f32::MAX]));
            Some(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK
        | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONDBLCLK | WM_MBUTTONUP | WM_XBUTTONDOWN
        | WM_XBUTTONDBLCLK | WM_XBUTTONUP
            if menu_open =>
        {
            push_imgui_event(ImGuiInputEvent::MousePos(mouse_pos_from_lparam(lparam)));
            let (button, bit, down, ret) = match msg {
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => (MouseButton::Left, 1 << 0, true, 0),
                WM_LBUTTONUP => (MouseButton::Left, 1 << 0, false, 0),
                WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => (MouseButton::Right, 1 << 1, true, 0),
                WM_RBUTTONUP => (MouseButton::Right, 1 << 1, false, 0),
                WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => (MouseButton::Middle, 1 << 2, true, 0),
                WM_MBUTTONUP => (MouseButton::Middle, 1 << 2, false, 0),
                WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => {
                    let xbutton = ((wparam >> 16) & 0xFFFF) as u16;
                    if xbutton == XBUTTON1 {
                        (MouseButton::Extra1, 1 << 3, true, 1)
                    } else {
                        (MouseButton::Extra2, 1 << 4, true, 1)
                    }
                }
                WM_XBUTTONUP => {
                    let xbutton = ((wparam >> 16) & 0xFFFF) as u16;
                    if xbutton == XBUTTON1 {
                        (MouseButton::Extra1, 1 << 3, false, 1)
                    } else {
                        (MouseButton::Extra2, 1 << 4, false, 1)
                    }
                }
                _ => unreachable!(),
            };
            if down {
                MOUSE_BUTTONS_DOWN.fetch_or(bit, Ordering::AcqRel);
            } else {
                MOUSE_BUTTONS_DOWN.fetch_and(!bit, Ordering::AcqRel);
            }
            push_imgui_event(ImGuiInputEvent::MouseButton { button, down });
            Some(ret)
        }
        WM_MOUSEWHEEL if menu_open => {
            let delta = ((wparam >> 16) as i16) as f32 / WHEEL_DELTA as f32;
            push_imgui_event(ImGuiInputEvent::MouseWheel([0.0, delta]));
            Some(0)
        }
        WM_MOUSEHWHEEL if menu_open => {
            let delta = ((wparam >> 16) as i16) as f32 / WHEEL_DELTA as f32;
            push_imgui_event(ImGuiInputEvent::MouseWheel([-delta, 0.0]));
            Some(0)
        }
        WM_SETCURSOR if menu_open => {
            let hit_test = (lparam & 0xFFFF) as u16 as u32;
            if hit_test == HTCLIENT && apply_win32_cursor(active_cursor()) {
                return Some(1);
            }
            None
        }
        WM_SETFOCUS | WM_KILLFOCUS if menu_open => {
            push_imgui_event(ImGuiInputEvent::Focus(msg == WM_SETFOCUS));
            None
        }
        _ => None,
    }
}

unsafe extern "system" fn wnd_proc_detour(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let _in_flight = InFlightGuard::enter();
    let orig = ORIG_WNDPROC.load(Ordering::SeqCst);
    let active_for_hwnd =
        TRACKED_HWND.load(Ordering::Acquire) == hwnd as usize && state::is_installed();

    let mut blocked_result: Option<LRESULT> = None;
    if active_for_hwnd {
        state::catch_ffi_panic("WndProc hook", || {
            blocked_result = handle_message(hwnd, msg, wparam, lparam);
        });
    }

    if msg == WM_NCDESTROY
        && TRACKED_HWND
            .compare_exchange(hwnd as usize, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        && orig != 0
        && unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) } == detour_addr()
    {
        unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig) };
    }

    if let Some(res) = blocked_result {
        return res;
    }

    call_original_wndproc(orig, hwnd, msg, wparam, lparam)
}

#[cfg(all(test, feature = "opengl"))]
pub(crate) fn tracked_hwnd_for_test() -> usize {
    TRACKED_HWND.load(Ordering::Acquire)
}

#[cfg(all(test, feature = "opengl"))]
pub(crate) fn set_force_panic_for_test(force: bool) {
    FORCE_WNDPROC_PANIC.store(force, Ordering::Release);
}

#[cfg(all(test, feature = "opengl"))]
pub(crate) fn detour_addr_for_test() -> isize {
    detour_addr()
}
