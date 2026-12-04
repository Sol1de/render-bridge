use render_bridge::{Error, install, is_installed, stop};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;

#[test]
fn install_returns_unsupported_backend_without_opengl32() {
    let opengl32 = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr().cast()) };
    assert!(
        opengl32.is_null(),
        "render-bridge must not statically link opengl32.dll"
    );

    let err = install(|_ctx| {}).expect_err("install must fail when opengl32.dll is absent");
    assert!(matches!(err, Error::UnsupportedBackend), "unexpected error: {err:?}");
    assert!(!is_installed());
    stop().expect("stop after failed install should be a no-op");
}
