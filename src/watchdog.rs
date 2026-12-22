//! Check-in watchdog stale test (pure, host-testable).

/// True when `last_ms` is more than `deadline_ms` behind `now_ms`.
/// Millisecond stamps are the low 32 bits of the uptime, so the subtraction
/// wraps and stays correct across the ~49 day rollover.
pub fn is_stale(now_ms: u32, last_ms: u32, deadline_ms: u32) -> bool {
    now_ms.wrapping_sub(last_ms) > deadline_ms
}

#[cfg(test)]
mod tests {
    use super::is_stale;

    #[test]
    fn fresh_and_boundary_are_not_stale() {
        assert!(!is_stale(10_000, 10_000, 5_000));
        assert!(!is_stale(15_000, 10_000, 5_000));
    }

    #[test]
    fn past_deadline_is_stale() {
        assert!(is_stale(15_001, 10_000, 5_000));
    }

    #[test]
    fn rollover_is_handled() {
        let last = u32::MAX - 1_000;
        assert!(!is_stale(2_000, last, 5_000));
        assert!(is_stale(5_000, last, 5_000));
    }
}
