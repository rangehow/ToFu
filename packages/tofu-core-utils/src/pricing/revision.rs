//! Monotonic pricing revision counter.
//!
//! Tracks every runtime mutation to pricing inputs so settled-round cost memos
//! can validate cache freshness without repricing.

use std::sync::atomic::{AtomicU64, Ordering};

static PRICING_REVISION: AtomicU64 = AtomicU64::new(0);

/// Return the current monotonic pricing revision.
pub fn revision_get() -> u64 {
    PRICING_REVISION.load(Ordering::Acquire)
}

/// Increment and return the new monotonic pricing revision.
///
/// When `floor` is provided (e.g. a Python-side cached revision from before a
/// daemon restart), guarantees the returned revision is strictly greater than
/// both the current counter and `floor`.
pub fn revision_bump(floor: Option<u64>) -> u64 {
    let min_next = floor.map_or(0, |f| f.saturating_add(1));
    let mut prev = PRICING_REVISION.load(Ordering::Relaxed);
    loop {
        let next = prev.saturating_add(1).max(min_next);
        match PRICING_REVISION.compare_exchange_weak(
            prev,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(observed) => prev = observed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_is_strictly_monotonic_and_respects_floor() {
        let start = revision_get();
        let next = revision_bump(None);
        assert!(next > start);
        assert_eq!(revision_get(), next);

        let jumped = revision_bump(Some(next + 50));
        assert_eq!(jumped, next + 51);
        assert_eq!(revision_get(), jumped);
    }
}
