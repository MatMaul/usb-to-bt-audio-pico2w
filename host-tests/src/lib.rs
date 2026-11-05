//! Host tests for the pure modules of `usb-to-bt-audio-pico2w`.
//!
//! The firmware is a `no_std` binary for a Cortex-M target, so its modules
//! cannot be tested in place. The ones below depend only on the sans-IO
//! `bt-classic-*` crates and are compiled here by path for the host; their
//! `#[cfg(test)]` module tests then run with `cargo test`.
//!
//! Run from this directory:
//!
//! ```sh
//! cargo test
//! ```

#[path = "../../src/bond_record.rs"]
pub mod bond_record;

#[path = "../../src/classify.rs"]
pub mod classify;

#[path = "../../src/feedback.rs"]
pub mod feedback;

#[path = "../../src/resample.rs"]
pub mod resample;

#[path = "../../src/status_pattern.rs"]
pub mod status_pattern;

#[path = "../../src/target_policy.rs"]
pub mod target_policy;

#[path = "../../src/voice.rs"]
pub mod voice;

#[path = "../../src/voice_profile.rs"]
pub mod voice_profile;
