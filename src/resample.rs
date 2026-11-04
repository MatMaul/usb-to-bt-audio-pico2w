//! Resampling from the USB stream to the rate a sink negotiated.
//!
//! USB audio is fixed at 48 kHz, while SBC allows a sink to insist on 44.1 kHz.
//! Playing 48 kHz PCM at 44.1 kHz would run at the wrong pitch, so the pipeline
//! resamples on the way into the PCM ring.
//!
//! The resampler is a streaming Catmull-Rom cubic interpolator over interleaved
//! stereo: it keeps the last few input frames and a Q32 position, so the output
//! does not depend on how the input happens to be chunked. It touches no
//! hardware and is tested on the host; see `host-tests`.

/// Interleaved channels, matching the USB stream.
pub const CHANNELS: usize = 2;

/// Input frames the resampler may hold before it compacts.
///
/// A USB packet is at most a few dozen frames, so this leaves plenty of room
/// while keeping the struct small.
const CAPACITY: usize = 96;

/// A streaming fractional-delay resampler for interleaved stereo.
pub struct Resampler {
    /// Input frames per output frame, Q32.
    step: u64,
    /// Position of the next output sample, in Q32 input frames from `buffer[0]`.
    ///
    /// Starts at one frame: the cubic kernel needs a sample before the one it
    /// interpolates, so the first input frame is context rather than output.
    pos: u64,
    /// Valid frames in `buffer`.
    len: usize,
    buffer: [[i16; CHANNELS]; CAPACITY],
}

impl Resampler {
    /// Creates a resampler from `in_rate` to `out_rate`.
    pub const fn new(in_rate: u32, out_rate: u32) -> Self {
        let step = if out_rate == 0 {
            1 << 32
        } else {
            ((in_rate as u64) << 32) / out_rate as u64
        };
        Self {
            step,
            pos: 1 << 32,
            len: 0,
            buffer: [[0; CHANNELS]; CAPACITY],
        }
    }

    /// Forgets the buffered input, for the start of a new stream.
    pub fn reset(&mut self) {
        self.pos = 1 << 32;
        self.len = 0;
    }

    /// Resamples `input` (interleaved stereo) into `out`.
    ///
    /// Returns the number of interleaved samples written. Any input that does
    /// not yet have enough look-ahead stays buffered for the next call; `out`
    /// must be large enough for the output of `input`, which for a slower
    /// output rate is at most the input length plus one frame.
    pub fn process(&mut self, input: &[i16], out: &mut [i16]) -> usize {
        let mut written = 0;
        for frame in 0..input.len() / CHANNELS {
            self.make_room();
            self.buffer[self.len][0] = input[frame * CHANNELS];
            self.buffer[self.len][1] = input[frame * CHANNELS + 1];
            self.len += 1;
            written += self.emit(&mut out[written..]);
        }
        written
    }

    /// Writes every output whose interpolation window is fully buffered.
    fn emit(&mut self, out: &mut [i16]) -> usize {
        let mut produced = 0;
        while produced + CHANNELS <= out.len() {
            let index = (self.pos >> 32) as usize;
            if index == 0 || index + 2 >= self.len {
                break;
            }
            let frac = self.pos & 0xFFFF_FFFF;

            for channel in 0..CHANNELS {
                out[produced + channel] = interpolate(
                    self.buffer[index - 1][channel],
                    self.buffer[index][channel],
                    self.buffer[index + 1][channel],
                    self.buffer[index + 2][channel],
                    frac,
                );
            }

            produced += CHANNELS;
            self.pos += self.step;
        }
        produced
    }

    /// Makes room for one more frame.
    fn make_room(&mut self) {
        if self.len < CAPACITY {
            return;
        }
        self.compact();
        if self.len == CAPACITY {
            // Nothing could be emitted (an output rate the caller should not
            // use): drop the oldest frame rather than overflow.
            self.buffer.copy_within(1..self.len, 0);
            self.len -= 1;
            self.pos = self.pos.saturating_sub(1 << 32).max(1 << 32);
        }
    }

    /// Drops input frames no interpolation window can reach any more.
    fn compact(&mut self) {
        let index = (self.pos >> 32) as usize;
        // Keep the frame before the next output as the kernel's first tap.
        let drop = index.saturating_sub(1).min(self.len);
        if drop == 0 {
            return;
        }
        self.buffer.copy_within(drop..self.len, 0);
        self.len -= drop;
        self.pos -= (drop as u64) << 32;
    }
}

/// Catmull-Rom interpolation between `b` and `c`, `frac` of the way across.
///
/// `a` and `d` are the neighbours on either side. All arithmetic is fixed point
/// with `frac` in Q32; the result is clamped to the sample range.
fn interpolate(a: i16, b: i16, c: i16, d: i16, frac: u64) -> i16 {
    let (a, b, c, d) = (i64::from(a), i64::from(b), i64::from(c), i64::from(d));
    let f2 = (frac * frac) >> 32;
    let f3 = (f2 * frac) >> 32;

    let value = (2 * b
        + (((c - a) * frac as i64) >> 32)
        + (((2 * a - 5 * b + 4 * c - d) * f2 as i64) >> 32)
        + (((3 * (b - c) + d - a) * f3 as i64) >> 32))
        >> 1;

    value.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    /// Runs `input` through a resampler in chunks of `chunk` frames.
    fn resample(input: &[i16], in_rate: u32, out_rate: u32, chunk: usize) -> Vec<i16> {
        let mut resampler = Resampler::new(in_rate, out_rate);
        let mut out = Vec::new();
        let mut scratch = std::vec![0i16; input.len() + 8 * CHANNELS];
        for chunk in input.chunks(chunk * CHANNELS) {
            let written = resampler.process(chunk, &mut scratch);
            out.extend_from_slice(&scratch[..written]);
        }
        out
    }

    fn constant(frames: usize, value: i16) -> Vec<i16> {
        std::vec![value; frames * CHANNELS]
    }

    #[test]
    fn a_constant_survives_a_rate_change() {
        let out = resample(&constant(4800, 1234), 48_000, 44_100, 49);
        assert!(!out.is_empty());
        assert!(out.iter().all(|&sample| sample == 1234));
    }

    #[test]
    fn identical_rates_reproduce_the_input() {
        let mut input = Vec::new();
        for frame in 0..500i16 {
            input.push(frame);
            input.push(-frame);
        }
        let out = resample(&input, 48_000, 48_000, 32);
        // The first frame is context for the kernel and the last two need
        // look-ahead that never arrives.
        let expected = &input[CHANNELS..input.len() - 2 * CHANNELS];
        assert_eq!(out, expected);
    }

    #[test]
    fn the_output_rate_is_the_requested_ratio() {
        let input = constant(4800, 0); // 0.1 s at 48 kHz
        let out = resample(&input, 48_000, 44_100, 49);
        let frames = out.len() / CHANNELS;
        // 0.1 s at 44.1 kHz is 4410 frames, less the kernel's look-ahead.
        assert!(frames.abs_diff(4410) <= 3, "got {frames} frames");
    }

    #[test]
    fn chunking_does_not_change_the_output() {
        let mut input = Vec::new();
        for frame in 0..4800i32 {
            let sample = (frame * 7 % 200 - 100) as i16;
            input.push(sample);
            input.push(-sample);
        }
        let whole = resample(&input, 48_000, 44_100, 4800);
        for chunk in [1, 3, 7, 49, 100] {
            assert_eq!(
                resample(&input, 48_000, 44_100, chunk),
                whole,
                "chunk {chunk}"
            );
        }
    }

    #[test]
    fn a_sine_keeps_its_frequency_and_amplitude() {
        let frames = 4800;
        let mut input = Vec::new();
        for frame in 0..frames {
            let t = frame as f64 / 48_000.0;
            let sample = (2.0 * std::f64::consts::PI * 1000.0 * t).sin() * 20_000.0;
            let sample = sample as i16;
            input.push(sample);
            input.push(sample);
        }

        let out = resample(&input, 48_000, 44_100, 49);
        let mono: Vec<i16> = out.chunks(2).map(|frame| frame[0]).collect();

        // 1 kHz over 0.1 s is 100 periods, so about 200 zero crossings.
        let crossings = mono
            .windows(2)
            .filter(|pair| (pair[0] < 0) != (pair[1] < 0))
            .count();
        assert!(crossings.abs_diff(200) <= 4, "got {crossings} crossings");

        let peak = mono
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap();
        assert!(peak.abs_diff(20_000) < 400, "peak {peak}");
    }

    #[test]
    fn the_channels_stay_independent() {
        let mut input = Vec::new();
        for _ in 0..4800 {
            input.push(1000);
            input.push(-1000);
        }
        let out = resample(&input, 48_000, 44_100, 49);
        for frame in out.chunks(2) {
            assert_eq!(frame, [1000, -1000]);
        }
    }
}
