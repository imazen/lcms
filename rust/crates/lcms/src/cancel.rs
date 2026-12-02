//! Cooperative cancellation for plan building.
//!
//! Plan building spends its time sampling CLUTs (`stage_sample_clut16bit`
//! and friends, reached through the optimizer, the black-preserving intents
//! and the gamut check). Those loops sit below the C-shaped intent and
//! optimization tables, which carry no context and no stop parameter. So
//! the `api` facade installs the caller's pulse for the duration of a build
//! in a thread-local scope, and the sampling loops check it every
//! [`SAMPLES_PER_CHECK`] grid points.
//!
//! Only an owned pulse can live in a thread-local, so the scope holds the
//! [`SharedPulse`] from [`Pulse::share`]. A pulse that cannot be shared is
//! checked by the facade before and after the build only.
//!
//! Once a check stops, the scope remembers the reason and every later check
//! in the scope fails at once, so the remaining sampling ends quickly; the
//! facade then reports [`crate::api::ErrorKind::Cancelled`].

use how_far::{Pulse, SharedPulse, StopReason};
use std::cell::{Cell, RefCell};

/// Grid points sampled between two checks. The slowest pipelines measured
/// (black-preserving CMYK and proofing chains) take a few microseconds per
/// point in a release build, so a check lands well inside 1 ms.
pub(crate) const SAMPLES_PER_CHECK: u32 = 64;

thread_local! {
    static HAS_SCOPE: Cell<bool> = const { Cell::new(false) };
    static ACTIVE: RefCell<Option<SharedPulse>> = const { RefCell::new(None) };
    static STOPPED: Cell<Option<StopReason>> = const { Cell::new(None) };
}

/// The installed scope; restores the previous one when dropped, so nested
/// builds (a black-point detection inside a link, or a re-entrant `Plan`
/// build from a callback) keep or isolate the outer pulse cleanly.
pub(crate) struct Scope {
    previous: Option<SharedPulse>,
    previous_stop: Option<StopReason>,
    previous_active: bool,
}

impl Scope {
    /// Install `pulse` (`None` to isolate from an outer scope) for this thread
    /// until the returned scope drops.
    pub(crate) fn enter(pulse: Option<SharedPulse>) -> Scope {
        let previous_active = HAS_SCOPE.with(|h| h.replace(pulse.is_some()));
        let previous = ACTIVE.with(|a| a.replace(pulse));
        let previous_stop = STOPPED.with(|s| s.replace(None));
        Scope {
            previous,
            previous_stop,
            previous_active,
        }
    }

    /// The reason the scope stopped, if a check stopped it.
    pub(crate) fn stopped(&self) -> Option<StopReason> {
        STOPPED.with(Cell::get)
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.with(|a| *a.borrow_mut() = self.previous.take());
        STOPPED.with(|s| s.set(self.previous_stop));
        HAS_SCOPE.with(|h| h.set(self.previous_active));
    }
}

/// `true` to continue. Outside a scope this is a single `Cell<bool>` read;
/// inside one it checks the pulse (releasing the TLS borrow before invoking
/// user code), and after the first stop it keeps returning `false` without
/// asking the pulse again.
#[inline]
pub(crate) fn proceed() -> bool {
    if !HAS_SCOPE.with(Cell::get) {
        return true;
    }
    proceed_active()
}

fn proceed_active() -> bool {
    if STOPPED.with(Cell::get).is_some() {
        return false;
    }
    // Clone the SharedPulse (Arc) and drop the RefCell borrow before calling
    // into arbitrary user code, so re-entrant Plan builds inside check()
    // cannot hit BorrowMutError.
    let pulse = ACTIVE.with(|a| a.borrow().clone());
    let Some(pulse) = pulse else {
        return true;
    };
    match pulse.as_pulse().check() {
        Ok(()) => true,
        Err(reason) => {
            STOPPED.with(|s| s.set(Some(reason)));
            false
        }
    }
}

/// Install a scope for `pulse` if it can stop at all. A pulse that cannot be
/// shared records the issue on itself (diagnostics see it) and runs without
/// in-loop checks; the caller still checks it before and after.
///
/// If an outer scope is already active on this thread and `pulse` cannot stop
/// or cannot be shared, an isolating empty scope is installed so the inner
/// build cannot observe or mutate the outer pulse.
pub(crate) fn scope_for(pulse: &dyn Pulse) -> Option<Scope> {
    if !pulse.may_stop() {
        return HAS_SCOPE.with(Cell::get).then(|| Scope::enter(None));
    }
    match pulse.share() {
        Ok(shared) => Some(Scope::enter(Some(shared))),
        Err(issue) => {
            pulse.record_issue(issue);
            HAS_SCOPE.with(Cell::get).then(|| Scope::enter(None))
        }
    }
}
