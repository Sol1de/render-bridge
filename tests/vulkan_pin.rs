#![cfg(feature = "vulkan")]

use render_bridge::{install, is_installed, stop};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, LoadLibraryA};

#[test]
fn vulkan_dll_stays_pinned_if_host_frees_it_before_stop() {
    let before = unsafe { GetModuleHandleA(c"vulkan-1.dll".as_ptr().cast()) };
    assert!(
        before.is_null(),
        "render-bridge must not statically link vulkan-1.dll"
    );

    let dll = unsafe { LoadLibraryA(c"vulkan-1.dll".as_ptr().cast()) };
    assert!(!dll.is_null(), "LoadLibraryA(vulkan-1.dll) failed");

    install(|_ctx| {}).expect("install with vulkan-1.dll loaded");
    assert!(is_installed());

    // Simulate an OpenGL host that probed vulkan-1.dll and then unloaded its own reference.
    assert_ne!(unsafe { FreeLibrary(dll) }, 0, "FreeLibrary failed");
    let while_installed = unsafe { GetModuleHandleA(c"vulkan-1.dll".as_ptr().cast()) };
    assert!(
        !while_installed.is_null(),
        "render-bridge must pin vulkan-1.dll while hooks and helper instance are active"
    );

    stop().expect("stop must cleanly unhook and destroy helper instance after host FreeLibrary");
    assert!(!is_installed());

    let after_stop = unsafe { GetModuleHandleA(c"vulkan-1.dll".as_ptr().cast()) };
    assert!(
        after_stop.is_null(),
        "render-bridge must release its vulkan-1.dll pin on stop()"
    );
}
