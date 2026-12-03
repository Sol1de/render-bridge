use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::{Error, FrameContext};

const STATE_IDLE: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_STOPPING: u8 = 2;

type FrameCallback = Box<dyn FnMut(&mut FrameContext<'_>) + Send + 'static>;

static STATE: AtomicU8 = AtomicU8::new(STATE_IDLE);
static CONTROL_LOCK: Mutex<()> = Mutex::new(());
static CALLBACK: Mutex<Option<FrameCallback>> = Mutex::new(None);

pub(crate) fn is_installed() -> bool {
    STATE.load(Ordering::Acquire) == STATE_ACTIVE
}

pub(crate) fn install<F>(callback: F) -> Result<(), Error>
where
    F: FnMut(&mut FrameContext<'_>) + Send + 'static,
{
    let _guard = CONTROL_LOCK
        .lock()
        .map_err(|_| Error::Internal("control mutex poisoned".into()))?;

    if STATE.load(Ordering::Acquire) != STATE_IDLE {
        return Err(Error::AlreadyInstalled);
    }

    crate::backend::select()?;

    let mut slot = CALLBACK
        .lock()
        .map_err(|_| Error::Internal("callback mutex poisoned".into()))?;
    *slot = Some(Box::new(callback));
    STATE.store(STATE_ACTIVE, Ordering::Release);
    Ok(())
}

pub(crate) fn stop() -> Result<(), Error> {
    let guard = CONTROL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    CONTROL_LOCK.clear_poison();

    if STATE.load(Ordering::Acquire) == STATE_IDLE {
        return Ok(());
    }

    STATE.store(STATE_STOPPING, Ordering::Release);
    // shortcut: no active hooks or render-thread drain yet, wired in REN-4 and REN-5
    let old_callback = {
        let mut slot = CALLBACK.lock().unwrap_or_else(|e| e.into_inner());
        CALLBACK.clear_poison();
        slot.take()
    };
    let drop_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(old_callback)));
    STATE.store(STATE_IDLE, Ordering::Release);
    drop(guard);
    if let Err(payload) = drop_result {
        std::panic::resume_unwind(payload);
    }
    Ok(())
}
