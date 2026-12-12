mod win32_wndproc;

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use dear_imgui_rs::{ConfigFlags, Io, Key, MouseButton, MouseCursor};
use windows_sys::Win32::Foundation::HWND;

use crate::{Error, KeyEvent};

const MAX_KEY_EVENTS: usize = 256;
const MAX_IMGUI_EVENTS: usize = 512;

pub(crate) const CURSOR_NONE: u8 = 0;
pub(crate) const CURSOR_ARROW: u8 = 1;
pub(crate) const CURSOR_TEXT_INPUT: u8 = 2;
pub(crate) const CURSOR_RESIZE_ALL: u8 = 3;
pub(crate) const CURSOR_RESIZE_NS: u8 = 4;
pub(crate) const CURSOR_RESIZE_EW: u8 = 5;
pub(crate) const CURSOR_RESIZE_NESW: u8 = 6;
pub(crate) const CURSOR_RESIZE_NWSE: u8 = 7;
pub(crate) const CURSOR_HAND: u8 = 8;
pub(crate) const CURSOR_NOT_ALLOWED: u8 = 9;
pub(crate) const CURSOR_NO_CHANGE: u8 = 255;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ImGuiInputEvent {
    MousePos([f32; 2]),
    MouseButton { button: MouseButton, down: bool },
    MouseWheel([f32; 2]),
    Key { key: Key, down: bool },
    CharUtf16(u16),
    Focus(bool),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameOutcome {
    pub(crate) menu_opened: bool,
    pub(crate) want_capture_keyboard: bool,
    pub(crate) cursor: u8,
}

impl Default for FrameOutcome {
    fn default() -> Self {
        Self {
            menu_opened: false,
            want_capture_keyboard: false,
            cursor: CURSOR_ARROW,
        }
    }
}

#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct PendingInput {
    pub(crate) key_events: Vec<KeyEvent>,
    pub(crate) imgui_events: Vec<ImGuiInputEvent>,
}

struct InputQueues {
    key_events: VecDeque<KeyEvent>,
    imgui_events: VecDeque<ImGuiInputEvent>,
}

impl InputQueues {
    const fn new() -> Self {
        Self {
            key_events: VecDeque::new(),
            imgui_events: VecDeque::new(),
        }
    }
}

static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static WANT_CAPTURE_KEYBOARD: AtomicBool = AtomicBool::new(false);
static ACTIVE_CURSOR: AtomicU8 = AtomicU8::new(CURSOR_ARROW);
static QUEUES: Mutex<InputQueues> = Mutex::new(InputQueues::new());

fn lock_queues() -> std::sync::MutexGuard<'static, InputQueues> {
    QUEUES.lock().unwrap_or_else(|e| {
        QUEUES.clear_poison();
        e.into_inner()
    })
}

pub(crate) fn is_menu_open() -> bool {
    MENU_OPEN.load(Ordering::Acquire)
}

pub(crate) fn want_capture_keyboard() -> bool {
    WANT_CAPTURE_KEYBOARD.load(Ordering::Acquire)
}

pub(crate) fn active_cursor() -> u8 {
    ACTIVE_CURSOR.load(Ordering::Acquire)
}

pub(crate) fn push_key_event(event: KeyEvent) {
    let mut q = lock_queues();
    if q.key_events.len() >= MAX_KEY_EVENTS {
        q.key_events.pop_front();
    }
    q.key_events.push_back(event);
}

pub(crate) fn push_imgui_event(event: ImGuiInputEvent) {
    let mut q = lock_queues();
    if q.imgui_events.len() >= MAX_IMGUI_EVENTS {
        q.imgui_events.pop_front();
    }
    q.imgui_events.push_back(event);
}

#[allow(dead_code)]
pub(crate) fn take_pending(out: &mut PendingInput) {
    out.key_events.clear();
    out.imgui_events.clear();
    let mut q = lock_queues();
    out.key_events.extend(q.key_events.drain(..));
    out.imgui_events.extend(q.imgui_events.drain(..));
}

#[allow(dead_code)]
pub(crate) fn update_frame_state(outcome: FrameOutcome) {
    MENU_OPEN.store(outcome.menu_opened, Ordering::Release);
    WANT_CAPTURE_KEYBOARD.store(
        outcome.menu_opened && outcome.want_capture_keyboard,
        Ordering::Release,
    );
    ACTIVE_CURSOR.store(outcome.cursor, Ordering::Release);
    if !outcome.menu_opened {
        win32_wndproc::reset_mouse_buttons();
        // Discard stale ImGui input queued before close, but keep client key_events intact.
        lock_queues().imgui_events.clear();
    }
}

pub(crate) fn reset_state() {
    MENU_OPEN.store(false, Ordering::Release);
    WANT_CAPTURE_KEYBOARD.store(false, Ordering::Release);
    ACTIVE_CURSOR.store(CURSOR_ARROW, Ordering::Release);
    win32_wndproc::reset_mouse_buttons();
    let mut q = lock_queues();
    q.key_events.clear();
    q.imgui_events.clear();
}

#[allow(dead_code)]
pub(crate) fn attach_window(hwnd: HWND) {
    win32_wndproc::attach_window(hwnd);
}

pub(crate) fn uninstall() -> Result<(), Error> {
    reset_state();
    win32_wndproc::uninstall()
}

pub(crate) fn read_ui_cursor(ui: &dear_imgui_rs::Ui) -> u8 {
    let io = ui.io();
    if io
        .config_flags()
        .contains(ConfigFlags::NO_MOUSE_CURSOR_CHANGE)
    {
        return CURSOR_NO_CHANGE;
    }
    if io.mouse_draw_cursor() {
        return CURSOR_NONE;
    }
    match ui.mouse_cursor() {
        Some(MouseCursor::None) | None => CURSOR_NONE,
        Some(MouseCursor::Arrow) => CURSOR_ARROW,
        Some(MouseCursor::TextInput) => CURSOR_TEXT_INPUT,
        Some(MouseCursor::ResizeAll) => CURSOR_RESIZE_ALL,
        Some(MouseCursor::ResizeNS) => CURSOR_RESIZE_NS,
        Some(MouseCursor::ResizeEW) => CURSOR_RESIZE_EW,
        Some(MouseCursor::ResizeNESW) => CURSOR_RESIZE_NESW,
        Some(MouseCursor::ResizeNWSE) => CURSOR_RESIZE_NWSE,
        Some(MouseCursor::Hand) => CURSOR_HAND,
        Some(MouseCursor::NotAllowed) => CURSOR_NOT_ALLOWED,
    }
}

pub(crate) fn apply_imgui_events(io: &mut Io, events: &[ImGuiInputEvent]) {
    for &event in events {
        match event {
            ImGuiInputEvent::MousePos(pos) => {
                if pos[0].is_finite() && pos[1].is_finite() {
                    io.add_mouse_pos_event(pos);
                }
            }
            ImGuiInputEvent::MouseButton { button, down } => {
                io.add_mouse_button_event(button, down);
            }
            ImGuiInputEvent::MouseWheel(wheel) => {
                if wheel[0].is_finite() && wheel[1].is_finite() {
                    io.add_mouse_wheel_event(wheel);
                }
            }
            ImGuiInputEvent::Key { key, down } => {
                io.add_key_event(key, down);
            }
            ImGuiInputEvent::CharUtf16(code_unit) => {
                io.add_input_character_utf16(code_unit);
            }
            ImGuiInputEvent::Focus(focused) => {
                io.add_focus_event(focused);
            }
        }
    }
}

pub(crate) fn vk_to_imgui_key(vk: u16, extended: bool) -> Option<Key> {
    let key = match vk {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0D => {
            if extended {
                Key::KeypadEnter
            } else {
                Key::Enter
            }
        }
        0x10 => Key::LeftShift,
        0x11 => Key::LeftCtrl,
        0x12 => Key::LeftAlt,
        0x13 => Key::Pause,
        0x14 => Key::CapsLock,
        0x1B => Key::Escape,
        0x20 => Key::Space,
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::LeftArrow,
        0x26 => Key::UpArrow,
        0x27 => Key::RightArrow,
        0x28 => Key::DownArrow,
        0x2C => Key::PrintScreen,
        0x2D => Key::Insert,
        0x2E => Key::Delete,
        0x30 => Key::Key0,
        0x31 => Key::Key1,
        0x32 => Key::Key2,
        0x33 => Key::Key3,
        0x34 => Key::Key4,
        0x35 => Key::Key5,
        0x36 => Key::Key6,
        0x37 => Key::Key7,
        0x38 => Key::Key8,
        0x39 => Key::Key9,
        0x41 => Key::A,
        0x42 => Key::B,
        0x43 => Key::C,
        0x44 => Key::D,
        0x45 => Key::E,
        0x46 => Key::F,
        0x47 => Key::G,
        0x48 => Key::H,
        0x49 => Key::I,
        0x4A => Key::J,
        0x4B => Key::K,
        0x4C => Key::L,
        0x4D => Key::M,
        0x4E => Key::N,
        0x4F => Key::O,
        0x50 => Key::P,
        0x51 => Key::Q,
        0x52 => Key::R,
        0x53 => Key::S,
        0x54 => Key::T,
        0x55 => Key::U,
        0x56 => Key::V,
        0x57 => Key::W,
        0x58 => Key::X,
        0x59 => Key::Y,
        0x5A => Key::Z,
        0x5B => Key::LeftSuper,
        0x5C => Key::RightSuper,
        0x5D => Key::Menu,
        0x60 => Key::Keypad0,
        0x61 => Key::Keypad1,
        0x62 => Key::Keypad2,
        0x63 => Key::Keypad3,
        0x64 => Key::Keypad4,
        0x65 => Key::Keypad5,
        0x66 => Key::Keypad6,
        0x67 => Key::Keypad7,
        0x68 => Key::Keypad8,
        0x69 => Key::Keypad9,
        0x6A => Key::KeypadMultiply,
        0x6B => Key::KeypadAdd,
        0x6D => Key::KeypadSubtract,
        0x6E => Key::KeypadDecimal,
        0x6F => Key::KeypadDivide,
        0x70 => Key::F1,
        0x71 => Key::F2,
        0x72 => Key::F3,
        0x73 => Key::F4,
        0x74 => Key::F5,
        0x75 => Key::F6,
        0x76 => Key::F7,
        0x77 => Key::F8,
        0x78 => Key::F9,
        0x79 => Key::F10,
        0x7A => Key::F11,
        0x7B => Key::F12,
        0x7C => Key::F13,
        0x7D => Key::F14,
        0x7E => Key::F15,
        0x7F => Key::F16,
        0x80 => Key::F17,
        0x81 => Key::F18,
        0x82 => Key::F19,
        0x83 => Key::F20,
        0x84 => Key::F21,
        0x85 => Key::F22,
        0x86 => Key::F23,
        0x87 => Key::F24,
        0x90 => Key::NumLock,
        0x91 => Key::ScrollLock,
        0xA0 => Key::LeftShift,
        0xA1 => Key::RightShift,
        0xA2 => Key::LeftCtrl,
        0xA3 => Key::RightCtrl,
        0xA4 => Key::LeftAlt,
        0xA5 => Key::RightAlt,
        0xA6 => Key::AppBack,
        0xA7 => Key::AppForward,
        0xBA => Key::Semicolon,
        0xBB => Key::Equal,
        0xBC => Key::Comma,
        0xBD => Key::Minus,
        0xBE => Key::Period,
        0xBF => Key::Slash,
        0xC0 => Key::GraveAccent,
        0xDB => Key::LeftBracket,
        0xDC => Key::Backslash,
        0xDD => Key::RightBracket,
        0xDE => Key::Apostrophe,
        0xE2 => Key::Oem102,
        _ => return None,
    };
    Some(key)
}

#[cfg(all(test, feature = "opengl"))]
pub(crate) use win32_wndproc::{
    detour_addr_for_test, set_force_panic_for_test, tracked_hwnd_for_test,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KeyCode;

    #[test]
    fn queues_are_bounded_and_closing_menu_preserves_key_events() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_state();

        for i in 0..(MAX_KEY_EVENTS + 10) {
            push_key_event(KeyEvent {
                key: KeyCode(i as u16),
                pressed: true,
                repeat: false,
            });
        }
        for i in 0..(MAX_IMGUI_EVENTS + 10) {
            push_imgui_event(ImGuiInputEvent::CharUtf16(i as u16));
        }

        // Closing the menu clears stale ImGui input without dropping client key_events.
        update_frame_state(FrameOutcome {
            menu_opened: false,
            want_capture_keyboard: true,
            cursor: CURSOR_TEXT_INPUT,
        });
        assert!(!is_menu_open());
        assert!(!want_capture_keyboard());

        let mut pending = PendingInput::default();
        take_pending(&mut pending);
        assert_eq!(pending.key_events.len(), MAX_KEY_EVENTS);
        assert_eq!(pending.key_events[0].key, KeyCode(10));
        assert!(pending.imgui_events.is_empty());

        assert_eq!(vk_to_imgui_key(0x0D, false), Some(Key::Enter));
        assert_eq!(vk_to_imgui_key(0x0D, true), Some(Key::KeypadEnter));
        assert_eq!(vk_to_imgui_key(0xA1, false), Some(Key::RightShift));

        reset_state();
    }
}
