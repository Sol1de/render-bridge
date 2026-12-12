use render_bridge::{Error, install, is_installed, stop};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;

#[test]
fn install_returns_unsupported_backend_without_graphics_dlls() {
    let opengl32 = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr().cast()) };
    assert!(
        opengl32.is_null(),
        "render-bridge must not statically link opengl32.dll"
    );
    let vulkan1 = unsafe { GetModuleHandleA(c"vulkan-1.dll".as_ptr().cast()) };
    assert!(
        vulkan1.is_null(),
        "render-bridge must not statically link vulkan-1.dll"
    );

    let err = install(|_ctx| {}).expect_err("install must fail when no graphics DLL is loaded");
    assert!(
        matches!(err, Error::UnsupportedBackend),
        "unexpected error: {err:?}"
    );
    assert!(!is_installed());
    stop().expect("stop after failed install should be a no-op");
}
