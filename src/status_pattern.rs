//! The LED patterns as a pure function of the published state and a tick.
//!
//! The CYW43 LED is driven from a 50 ms timer in [`crate::status`]. Keeping the
//! lit/dark decision here makes the patterns testable on the host, where the
//! task and the driver cannot run.

/// No peer reachable yet: a slow blink.
pub const IDLE: u8 = 0;
/// Paging or discovering a peer: a faster blink.
pub const CONNECTING: u8 = 1;
/// A peer is connected: solid.
pub const CONNECTED: u8 = 2;
/// The controller failed to initialize: a rapid blink.
pub const FAILED: u8 = 3;
/// Call audio is up: two short pulses followed by a pause.
pub const CALL: u8 = 4;

/// Returns whether the LED is lit at `tick`, where one tick is 50 ms.
///
/// The call pattern is a double blink every 800 ms, which is distinct from the
/// idle blink, the connecting blink, and the failure blink without needing a
/// second colour.
#[must_use]
pub const fn lit(state: u8, tick: u32) -> bool {
    match state {
        CONNECTED => true,
        FAILED => tick.is_multiple_of(2),
        CALL => matches!(tick % 16, 0..=1 | 4..=5),
        CONNECTING => (tick / 5).is_multiple_of(2),
        _ => (tick / 15).is_multiple_of(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(state: u8) -> [bool; 32] {
        core::array::from_fn(|tick| lit(state, tick as u32))
    }

    #[test]
    fn connected_is_solid() {
        assert!(pattern(CONNECTED).into_iter().all(|lit| lit));
    }

    #[test]
    fn the_failure_blink_is_the_fastest() {
        assert_eq!(
            pattern(FAILED)[..4],
            [true, false, true, false],
            "one toggle per tick"
        );
    }

    #[test]
    fn the_call_pattern_is_a_double_blink() {
        let expected = [
            true, true, false, false, true, true, false, false, false, false, false, false, false,
            false, false, false,
        ];
        for (tick, want) in expected.iter().enumerate() {
            assert_eq!(lit(CALL, tick as u32), *want, "tick {tick}");
        }
        // The pattern repeats, and the pause is longer than either pulse.
        for tick in 16..32u32 {
            assert_eq!(lit(CALL, tick), lit(CALL, tick - 16));
        }
        assert!(pattern(CALL)[6..16].iter().all(|lit| !lit));
    }

    #[test]
    fn every_state_is_visually_distinct() {
        let states = [IDLE, CONNECTING, CONNECTED, FAILED, CALL];
        for (index, a) in states.iter().enumerate() {
            for b in &states[index + 1..] {
                assert_ne!(pattern(*a), pattern(*b), "{a} and {b} look alike");
            }
        }
    }
}
