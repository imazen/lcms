#![cfg(feature = "little-cms-api")]

use lcms::context::Context;
use lcms::err::{GLOBAL_LOG_HOOK, signal_error};
use std::sync::PoisonError;

#[test]
fn global_log_callback_can_replace_itself_and_unwind() {
    fn handler(_: &Context, _: i32, _: &str) {
        let mut hook = GLOBAL_LOG_HOOK
            .try_lock()
            .expect("the callback can acquire the hook lock");
        *hook = None;
        drop(hook);
        std::panic::panic_any("log callback unwound");
    }

    *GLOBAL_LOG_HOOK
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(handler);
    let panic = std::panic::catch_unwind(|| signal_error(None, 1, "test error"))
        .expect_err("the callback ran and panicked");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"log callback unwound"));
    assert!(!GLOBAL_LOG_HOOK.is_poisoned());
    assert!(
        GLOBAL_LOG_HOOK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
}
