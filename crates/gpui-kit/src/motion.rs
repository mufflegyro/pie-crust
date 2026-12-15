//! Reduce motion: the one gate every animation in the kit consults.
//!
//! macOS's setting is read once at startup ([`note_system_reduce`]); the
//! app's override ([`set_override`]) wins while it is set. Both are atomics,
//! so the read is free and the settings screen can flip it without plumbing
//! the value through every component.

use std::sync::atomic::{AtomicBool, AtomicI8, Ordering};

static SYSTEM_REDUCE: AtomicBool = AtomicBool::new(false);
/// 0 = follow the system, 1 = reduce, 2 = allow.
static OVERRIDE: AtomicI8 = AtomicI8::new(0);

/// Records macOS's Reduce Motion setting; called once at startup, before the
/// first frame.
pub fn note_system_reduce(reduce: bool) {
    SYSTEM_REDUCE.store(reduce, Ordering::Relaxed);
}

/// The system setting as last read — what an unset override follows, and
/// what the settings switch shows as its starting position.
pub fn system_reduce() -> bool {
    SYSTEM_REDUCE.load(Ordering::Relaxed)
}

/// Applies the app's override; `None` goes back to following the system.
pub fn set_override(reduce: Option<bool>) {
    OVERRIDE.store(
        match reduce {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        Ordering::Relaxed,
    );
}

/// Whether an animation may run right now.
pub fn allowed() -> bool {
    match OVERRIDE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => !SYSTEM_REDUCE.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test so the shared atomics are never read from two tests at once.
    #[test]
    fn the_override_wins_over_the_system_setting() {
        note_system_reduce(false);
        set_override(None);
        assert!(allowed());

        set_override(Some(true));
        assert!(!allowed());

        set_override(Some(false));
        assert!(allowed());

        note_system_reduce(true);
        set_override(None);
        assert!(!allowed());

        set_override(Some(false));
        assert!(allowed());

        set_override(None);
        assert!(!allowed());
        note_system_reduce(false);
        assert!(allowed());
    }
}
