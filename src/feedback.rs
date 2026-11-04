//! The UAC1 rate-feedback loop's arithmetic.
//!
//! The host paces its isochronous packets from a 10.14 feedback value
//! [UAC 1.0 3.7.2.2], so the distance between the PCM ring's level and its
//! target becomes a small rate adjustment around the nominal rate. The value is
//! a pure function of the level, so the loop's behaviour is tested on the host;
//! see `host-tests`.

/// SBC frames the loop steers towards.
///
/// One SBC frame is 128 PCM frames: 2.67 ms at 48 kHz. Ten frames leave a few
/// frames of margin under the packet-sized swing of the drain-and-encode cycle
/// while keeping the ring's share of the latency around 27 ms. Lowering this
/// trades margin for latency; the ring holds 32 frames.
pub const TARGET_FRAMES: i32 = 10;

/// The target in the loop's 1/256-frame units.
pub const TARGET_Q8: i32 = TARGET_FRAMES << 8;

/// Rate adjustment the loop asks for per SBC frame of buffered-level error, in
/// parts per million.
///
/// The loop settles in tens of seconds, which is far quicker than the drift
/// between two crystals accumulates a frame, so a gentle gain keeps a quantised
/// level from making the requested rate wobble.
pub const GAIN_PPM_PER_FRAME: i32 = 50;

/// Largest rate adjustment the loop may ask for, in parts per million.
///
/// This covers any realistic crystal mismatch with margin; a larger value would
/// only let the loop overshoot after a glitch.
pub const MAX_ADJUST_PPM: i32 = 1500;

/// Returns the nominal feedback value for `rate_hz`, in 10.14 fixed point.
///
/// The value is a little-endian 24-bit number [UAC 1.0 3.7.2.2], and its integer
/// part is the sampling frequency divided by 1000.
pub const fn nominal(rate_hz: u32) -> u32 {
    (rate_hz / 1000) << 14
}

/// Scales `nominal_ff` by the buffered-level error.
///
/// `level_q8` is the smoothed ring level in 1/256 SBC frames: above the target
/// the host is ahead and the value shrinks, below it the value grows. The error
/// is kept in 1/256-frame units until after the gain so a fraction of a frame
/// still moves the requested rate.
pub fn feedback_value(level_q8: i32, nominal_ff: u32) -> u32 {
    let ppm =
        ((level_q8 - TARGET_Q8) * GAIN_PPM_PER_FRAME / 256).clamp(-MAX_ADJUST_PPM, MAX_ADJUST_PPM);
    let adjust = i64::from(nominal_ff) * i64::from(ppm) / 1_000_000;
    (i64::from(nominal_ff) - adjust).clamp(1, 0x00ff_ffff) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOMINAL_48K: u32 = 48 << 14;

    #[test]
    fn the_nominal_value_is_the_rate_in_10_14() {
        assert_eq!(nominal(48_000), NOMINAL_48K);
        // 48.000 samples per frame, little-endian 24-bit: 0x0C0000.
        assert_eq!(nominal(48_000).to_le_bytes()[..3], [0x00, 0x00, 0x0c]);
    }

    #[test]
    fn a_ring_at_the_target_asks_for_the_nominal_rate() {
        assert_eq!(feedback_value(TARGET_Q8, NOMINAL_48K), NOMINAL_48K);
    }

    #[test]
    fn too_much_audio_slows_the_host_and_too_little_speeds_it_up() {
        let above = feedback_value(TARGET_Q8 + 256, NOMINAL_48K);
        let below = feedback_value(TARGET_Q8 - 256, NOMINAL_48K);
        assert!(above < NOMINAL_48K);
        assert!(below > NOMINAL_48K);
        assert_eq!(NOMINAL_48K - above, 39); // 50 ppm of 48<<14
        assert_eq!(below - NOMINAL_48K, 39);
    }

    #[test]
    fn a_fraction_of_a_frame_still_moves_the_rate() {
        // Half a frame of error is 25 ppm, not the 0 a frame-quantised loop
        // would produce.
        let above = feedback_value(TARGET_Q8 + 128, NOMINAL_48K);
        assert_eq!(NOMINAL_48K - above, 19); // 25 ppm, rounded down
    }

    #[test]
    fn the_adjustment_is_clamped() {
        let far_above = feedback_value(TARGET_Q8 + 100 * 256, NOMINAL_48K);
        let far_below = feedback_value(TARGET_Q8 - 100 * 256, NOMINAL_48K);
        // 1500 ppm of 48<<14 is 1179.
        assert_eq!(NOMINAL_48K - far_above, 1179);
        assert_eq!(far_below - NOMINAL_48K, 1179);
    }

    #[test]
    fn the_value_stays_a_24_bit_word() {
        assert!(feedback_value(TARGET_Q8 + 100 * 256, u32::MAX) <= 0x00ff_ffff);
        assert!(feedback_value(TARGET_Q8 - 100 * 256, 1) >= 1);
    }
}
