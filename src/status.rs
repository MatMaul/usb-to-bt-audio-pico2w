//! On-board LED indication.
//!
//! The headless board has no console, so the CYW43's LED reports the state: a
//! slow blink while it looks for a speaker, a faster blink while it pages one,
//! solid once the link is up, a double blink while call audio is up, and a
//! rapid blink if the controller failed to initialize.
//!
//! The patterns themselves are in [`crate::status_pattern`], where they are
//! pure and host-testable; this module only publishes the state and drives the
//! LED.

use core::sync::atomic::{AtomicU8, Ordering};

use cyw43::{A4, Aligned, Control};
use embassy_time::{Duration as Delay, Timer};

pub use crate::status_pattern::{CALL, CONNECTED, CONNECTING, FAILED, IDLE};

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

    let mut tick = 0u32;
    let mut lit = false;
    loop {
        // The Pico 2 W LED is driven by CYW43 GPIO 0.
        let next = crate::status_pattern::lit(STATUS.load(Ordering::Relaxed), tick);
        if next != lit {
            control.gpio_set(0, next).await;
            lit = next;
        }
        tick = tick.wrapping_add(1);
        Timer::after(Delay::from_millis(50)).await;
    }
}
