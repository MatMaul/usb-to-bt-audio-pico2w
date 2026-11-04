//! On-board LED indication.
//!
//! The headless board has no console, so the CYW43's LED reports the state: a
//! slow blink while it looks for a speaker, a faster blink while it pages one,
//! solid once the link is up, and a rapid blink if the controller failed to
//! initialize.

use core::sync::atomic::{AtomicU8, Ordering};

use cyw43::{A4, Aligned, Control};
use embassy_time::{Duration as Delay, Timer};

/// No speaker reachable yet.
pub const IDLE: u8 = 0;
/// Paging or discovering a speaker.
pub const CONNECTING: u8 = 1;
/// A speaker is connected.
pub const CONNECTED: u8 = 2;
/// The controller failed to initialize; the board is not usable.
pub const FAILED: u8 = 3;

static STATUS: AtomicU8 = AtomicU8::new(IDLE);

/// Publishes the state the LED should show.
pub fn set(status: u8) {
    if STATUS.load(Ordering::Relaxed) != status {
        STATUS.store(status, Ordering::Relaxed);
    }
}

/// Blinks the on-board LED so a headless board still reports its state.
#[embassy_executor::task]
pub async fn task(mut control: Control<'static>, clm: &'static Aligned<A4, [u8]>) {
    control.init(clm).await;

    let mut lit = false;
    let mut ticks = 0u32;
    loop {
        // Zero means solid on; otherwise the LED toggles every that many ticks.
        // The Pico 2 W LED is driven by CYW43 GPIO 0.
        let half_period = match STATUS.load(Ordering::Relaxed) {
            CONNECTED => 0,
            CONNECTING => 5,
            // A rapid blink: distinct from the idle blink and far from the
            // normal states, so a dead controller is obvious.
            FAILED => 1,
            _ => 15,
        };
        if half_period == 0 {
            if !lit {
                control.gpio_set(0, true).await;
                lit = true;
            }
        } else {
            ticks += 1;
            if ticks >= half_period {
                ticks = 0;
                lit = !lit;
                control.gpio_set(0, lit).await;
            }
        }
        Timer::after(Delay::from_millis(50)).await;
    }
}
