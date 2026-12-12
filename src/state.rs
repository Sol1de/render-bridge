use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::{Error, FrameContext};

const STATE_IDLE: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_STOPPING: u8 = 2;

pub(crate) type FrameCallback = Box<dyn FnMut(&mut FrameContext<'_>) + Send + 'static>;

static STATE: AtomicU8 = AtomicU8::new(STATE_IDLE);
static SESSION_GENERATION: AtomicU64 = AtomicU64::new(0);
static CONTROL_LOCK: Mutex<()> = Mutex::new(());
static CALLBACK: Mutex<Option<FrameCallback>> = Mutex::new(None);

thread_local! {
    static IN_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

#[cfg(any(feature = "opengl", feature = "vulkan"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleState {
    Idle,
    Active,
    Stopping,
}

#[cfg(any(feature = "opengl", feature = "vulkan"))]
struct CallbackGuard(bool);

#[cfg(any(feature = "opengl", feature = "vulkan"))]
impl CallbackGuard {
    fn enter() -> Self {
        let prev = IN_CALLBACK
            .try_with(|flag| flag.replace(true))
            .unwrap_or(false);
        Self(prev)
    }
}

#[cfg(any(feature = "opengl", feature = "vulkan"))]
impl Drop for CallbackGuard {
    fn drop(&mut self) {
        let _ = IN_CALLBACK.try_with(|flag| flag.set(self.0));
    }
}

pub(crate) fn is_installed() -> bool {
    STATE.load(Ordering::Acquire) == STATE_ACTIVE
}

fn log_panic(context: &str, payload: Box<dyn std::any::Any + Send>) {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        log::error!("panic caught in {context}: {msg}");
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        log::error!("panic caught in {context}: {msg}");
    } else {
        log::error!("panic caught in {context}");
    }
}

pub(crate) fn catch_ffi_panic(context: &str, f: impl FnOnce()) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        && let Err(nested) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            log_panic(context, payload);
        }))
    {
        // Never allow a double-panic or panicking payload Drop to unwind across extern "system".
        std::mem::forget(nested);
    }
}

#[cfg(any(feature = "opengl", feature = "vulkan"))]
pub(crate) fn lifecycle_state() -> LifecycleState {
    match STATE.load(Ordering::Acquire) {
        STATE_ACTIVE => LifecycleState::Active,
        STATE_STOPPING => LifecycleState::Stopping,
        _ => LifecycleState::Idle,
    }
}

#[cfg(all(test, feature = "opengl"))]
pub(crate) fn set_stopping_for_test() {
    STATE.store(STATE_STOPPING, Ordering::Release);
}

#[cfg(any(feature = "opengl", feature = "vulkan"))]
pub(crate) fn session_generation() -> u64 {
    SESSION_GENERATION.load(Ordering::Acquire)
}

#[cfg(any(feature = "opengl", feature = "vulkan"))]
pub(crate) fn with_callback<R>(f: impl FnOnce(&mut FrameCallback) -> R) -> Option<R> {
    let mut slot = CALLBACK.lock().unwrap_or_else(|e| {
        CALLBACK.clear_poison();
        e.into_inner()
    });
    let _in_callback = CallbackGuard::enter();
    slot.as_mut().map(f)
}

pub(crate) fn install<F>(callback: F) -> Result<(), Error>
where
    F: FnMut(&mut FrameContext<'_>) + Send + 'static,
{
    if IN_CALLBACK.try_with(Cell::get).unwrap_or(false) {
        return Err(Error::AlreadyInstalled);
    }

    let _guard = CONTROL_LOCK
        .lock()
        .map_err(|_| Error::Internal("control mutex poisoned".into()))?;

    if STATE.load(Ordering::Acquire) != STATE_IDLE {
        return Err(Error::AlreadyInstalled);
    }

    crate::input::reset_state();
    crate::backend::install()?;

    {
        let mut slot = CALLBACK.lock().unwrap_or_else(|e| {
            CALLBACK.clear_poison();
            e.into_inner()
        });
        *slot = Some(Box::new(callback));
    }

    SESSION_GENERATION.fetch_add(1, Ordering::AcqRel);
    STATE.store(STATE_ACTIVE, Ordering::Release);
    Ok(())
}

/// Combines two stop results; `HookRemoveFailed` wins because the DLL must then stay loaded.
pub(crate) fn merge_stop_results(a: Result<(), Error>, b: Result<(), Error>) -> Result<(), Error> {
    match (a, b) {
        (Err(err @ Error::HookRemoveFailed(_)), _) | (_, Err(err @ Error::HookRemoveFailed(_))) => {
            Err(err)
        }
        (Err(err), _) | (_, Err(err)) => Err(err),
        (Ok(()), Ok(())) => Ok(()),
    }
}

pub(crate) fn stop() -> Result<(), Error> {
    if IN_CALLBACK.try_with(Cell::get).unwrap_or(false) {
        return Err(Error::Internal(
            "stop() cannot be called from inside the render callback".into(),
        ));
    }

    let guard = CONTROL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    CONTROL_LOCK.clear_poison();

    if STATE.load(Ordering::Acquire) == STATE_IDLE {
        return if crate::backend::cleanup_idle_session() {
            Err(Error::ShutdownTimeout)
        } else {
            Ok(())
        };
    }

    STATE.store(STATE_STOPPING, Ordering::Release);
    let input_res = crate::input::uninstall();
    let backend_res = crate::backend::stop();
    let stop_res = merge_stop_results(input_res, backend_res);

    let old_callback = {
        let mut slot = CALLBACK.lock().unwrap_or_else(|e| e.into_inner());
        CALLBACK.clear_poison();
        slot.take()
    };
    let drop_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(old_callback)));
    if !matches!(stop_res, Err(Error::HookRemoveFailed(_))) {
        STATE.store(STATE_IDLE, Ordering::Release);
    }
    drop(guard);
    if let Err(payload) = drop_result {
        std::panic::resume_unwind(payload);
    }
    stop_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn stop_and_install_from_tls_destructor_do_not_panic() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ran = Arc::new(AtomicBool::new(false));
        let ran_bg = Arc::clone(&ran);

        struct StopOnExit(Arc<AtomicBool>);
        impl Drop for StopOnExit {
            fn drop(&mut self) {
                let _ = install(|_ctx| {});
                assert!(stop().is_ok());
                self.0.store(true, Ordering::Release);
            }
        }

        thread_local! {
            static EXIT_GUARD: RefCell<Option<StopOnExit>> = const { RefCell::new(None) };
        }

        std::thread::spawn(move || {
            // Register EXIT_GUARD before touching IN_CALLBACK so LIFO teardown destroys
            // IN_CALLBACK first and Drop runs while IN_CALLBACK is already gone.
            EXIT_GUARD.with(|slot| *slot.borrow_mut() = Some(StopOnExit(ran_bg)));
            assert!(stop().is_ok());
        })
        .join()
        .expect("thread calling stop() in TLS Drop must not panic");

        assert!(ran.load(Ordering::Acquire));
    }
}
