//! The USB Audio Class 1.0 device that feeds PCM into the A2DP source.
//!
//! The board enumerates as a plain USB speaker, so the host sees a normal
//! sound card and sends 48 kHz stereo 16-bit PCM over an isochronous OUT
//! endpoint. [`capture`] converts each 1 ms packet into [`Chunk`]s and queues
//! them for the A2DP pipeline, and [`host_feedback`] closes the rate loop with
//! the host: the PCM ring in [`crate::pipeline`] is the plant, and the sample
//! rate feedback value is the control signal, so the host produces exactly what
//! the Bluetooth link consumes even when the two clocks differ.
//!
//! Only 48 kHz stereo 16-bit is advertised, which is what SBC supports on every
//! compliant sink, so the pipeline normally feeds the encoder without touching
//! the samples. A sink that negotiates 44.1 kHz is the exception, handled by
//! [`crate::resample`].

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use defmt::{debug, info, warn};
use embassy_futures::join::{join, join3};
use embassy_rp::peripherals::USB;
use embassy_rp::usb::Driver;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer};
use embassy_usb::class::uac::device::speaker::{
    Config, ControlMonitor, Feedback, Speaker, State, Stream,
};
use embassy_usb::class::uac::device::{Channel as AudioChannel, FeedbackRefresh, SampleWidth};
use embassy_usb::driver::EndpointError;
use embassy_usb::{Builder, UsbDevice};

use crate::feedback;

/// The rate advertised to the host, and the rate the pipeline expects.
pub const SAMPLE_RATE_HZ: u32 = 48_000;

/// Interleaved channels in the USB stream.
pub const CHANNELS: usize = 2;

/// Bytes the host sends in a nominal 1 ms full-speed frame.
///
/// A USB full-speed frame is 1 ms, so this is one millisecond of audio: no
/// packet is ever longer than this except for the small rate variation the
/// feedback loop requests.
pub const NOMINAL_PACKET_BYTES: usize = SAMPLE_RATE_HZ as usize / 1000 * CHANNELS * 2;

/// Largest packet the endpoint accepts.
///
/// The host may send a little more or less than the nominal size as it follows
/// the feedback value, so leave a frame of headroom above the nominal packet.
pub const MAX_PACKET_BYTES: usize = NOMINAL_PACKET_BYTES + CHANNELS * 2;

/// Interleaved samples in one queued chunk.
pub const CHUNK_SAMPLES: usize = MAX_PACKET_BYTES / 2;

/// Chunks the capture task may queue ahead of the A2DP pipeline.
///
/// The pipeline also uses the queue as the staging area that primes the encoder
/// ring when a stream starts, so it holds a prefill's worth of 1 ms packets
/// rather than only a few packets of jitter slack. See
/// `pipeline::PRIME_CHUNKS`.
const QUEUE: usize = 32;

/// The advertised rate list. A `static` gives the descriptor a `'static` slice.
static SAMPLE_RATES: [u32; 1] = [SAMPLE_RATE_HZ];

/// The advertised channel order: left, then right.
static CHANNELS_USB: [AudioChannel; 2] = [AudioChannel::LeftFront, AudioChannel::RightFront];

static PCM: Channel<CriticalSectionRawMutex, Chunk, QUEUE> = Channel::new();

/// Frames the pipeline reports as buffered, in units of SBC frames.
///
/// The pipeline publishes `A2dpSource::buffered_frames`, which counts whole
/// SBC frames (128 PCM frames each, 2.67 ms at 48 kHz) rather than PCM frames.
static BUFFERED_FRAMES: AtomicU32 = AtomicU32::new(0);

/// PCM packets the capture task dropped because the queue was full.
static DROPPED: AtomicU32 = AtomicU32::new(0);

/// The most recent feedback value written to the host, for diagnostics.
static LAST_FEEDBACK: AtomicU32 = AtomicU32::new(0);

/// Whether the pipeline is moving PCM into the ring.
///
/// The feedback loop only closes while something consumes the host's samples;
/// with no stream it reports the nominal rate instead of steering a loop with no
/// plant.
static FEEDING: AtomicBool = AtomicBool::new(false);

/// One USB packet of interleaved PCM.
///
/// Carrying `i16` samples lets the pipeline hand them to `A2dpSource::write_pcm`
/// without staging or reinterpreting the bytes a second time.
#[derive(Clone, Copy)]
pub struct Chunk {
    /// Samples in `data`.
    pub samples: usize,
    /// Interleaved samples, `samples / CHANNELS` frames.
    pub data: [i16; CHUNK_SAMPLES],
}

/// The consumer half of the PCM queue.
pub type Receiver = embassy_sync::channel::Receiver<'static, CriticalSectionRawMutex, Chunk, QUEUE>;

/// Returns the queue handle the pipeline drains.
pub fn receiver() -> Receiver {
    PCM.receiver()
}

/// Publishes the rings' fill level for the feedback loop.
pub fn set_buffered_frames(frames: usize) {
    BUFFERED_FRAMES.store(frames as u32, Ordering::Relaxed);
}

/// Publishes whether the pipeline is feeding the ring.
pub fn set_feedback_active(active: bool) {
    FEEDING.store(active, Ordering::Relaxed);
}

/// Returns whether the pipeline is feeding the ring.
fn feedback_active() -> bool {
    FEEDING.load(Ordering::Relaxed)
}

/// Returns how many packets are waiting in the queue.
///
/// The pipeline uses it to tell when a prefill has accumulated; see
/// `pipeline::PRIME_CHUNKS`.
pub fn queued() -> usize {
    PCM.len()
}

/// Returns how many packets were dropped because the queue was full.
pub fn dropped() -> u32 {
    DROPPED.load(Ordering::Relaxed)
}

/// Returns the last feedback value sent to the host, for diagnostics.
pub fn last_feedback() -> u32 {
    LAST_FEEDBACK.load(Ordering::Relaxed)
}

/// The USB device halves the audio task drives.
pub struct Parts {
    /// The isochronous OUT stream carrying host PCM.
    pub stream: Stream<'static, Driver<'static, USB>>,
    /// The isochronous IN endpoint carrying the rate feedback.
    pub feedback: Feedback<'static, Driver<'static, USB>>,
    /// Host changes to mute, volume, and sample rate.
    pub monitor: ControlMonitor<'static>,
}

/// Adds the UAC1 speaker function to `builder`.
///
/// Must be called before `builder.build()`: it registers the AudioControl
/// control handler and allocates the isochronous endpoints.
pub fn build(builder: &mut Builder<'static, Driver<'static, USB>>) -> Parts {
    static STATE: static_cell::StaticCell<State<'static>> = static_cell::StaticCell::new();
    let state = STATE.init(State::new());

    // No Feature Unit: the host then applies volume and mute in software, which
    // is what a sound card without a hardware mixer is expected to do, and the
    // pipeline receives already-scaled samples.
    let config = Config::new(
        &SAMPLE_RATES,
        SampleWidth::Width2Byte,
        &CHANNELS_USB,
        MAX_PACKET_BYTES as u16,
        FeedbackRefresh::Period16Frames,
    );

    let speaker = Speaker::new(builder, state, config);
    Parts {
        stream: speaker.stream,
        feedback: speaker.feedback,
        monitor: speaker.control_monitor,
    }
}

/// Runs the USB device, the capture pipeline, and the feedback loop forever.
///
/// Keeping them in a single future lets the caller put the whole USB stack on
/// its own executor. That matters because the isochronous OUT endpoint holds a
/// single packet: if the task that reads it is not scheduled within a USB frame
/// the packet is gone, and in this application the work that competes with it is
/// SBC encoding, which blocks for longer than a frame.
pub async fn run(mut device: UsbDevice<'static, Driver<'static, USB>>, parts: Parts) -> ! {
    let Parts {
        mut stream,
        mut feedback,
        monitor,
    } = parts;
    join(async move { device.run().await }, async move {
        join3(
            capture(&mut stream),
            host_feedback(&mut feedback),
            watch_controls(monitor),
        )
        .await
    })
    .await;
    unreachable!()
}

/// Drains the isochronous OUT endpoint into the PCM queue.
async fn capture(stream: &mut Stream<'static, Driver<'static, USB>>) -> ! {
    let mut buffer = [0u8; MAX_PACKET_BYTES];
    loop {
        stream.wait_connection().await;
        info!("usb: streaming at {} Hz", SAMPLE_RATE_HZ);

        loop {
            match stream.read_packet(&mut buffer).await {
                Ok(0) => {}
                Ok(len) => publish(&buffer[..len]),
                // The host switched the alternate setting away: wait for it to
                // come back rather than spinning on the disabled endpoint.
                Err(EndpointError::Disabled) => break,
                Err(EndpointError::BufferOverflow) => {
                    warn!("usb: packet longer than {}", MAX_PACKET_BYTES)
                }
            }
        }

        debug!("usb: streaming stopped");
    }
}

/// Queues one packet of little-endian interleaved PCM.
fn publish(bytes: &[u8]) {
    let samples = bytes.len() / 2;
    if samples == 0 {
        return;
    }
    if samples > CHUNK_SAMPLES {
        warn!("usb: {} samples exceeds the chunk size", samples);
        return;
    }

    let mut chunk = Chunk {
        samples,
        data: [0; CHUNK_SAMPLES],
    };
    for (index, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        chunk.data[index] = i16::from_le_bytes(*pair);
    }

    if PCM.try_send(chunk).is_err() {
        // The pipeline could not keep up: dropping the newest packet keeps the
        // queue's latency flat instead of growing it.
        let dropped = DROPPED.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        if dropped.is_power_of_two() {
            warn!("usb: {} packet(s) dropped", dropped);
        }
    }
}

/// The nominal feedback value: samples per 1 ms frame in 10.14 fixed point.
const NOMINAL_FF: u32 = feedback::nominal(SAMPLE_RATE_HZ);

/// Weight of a new measurement in the smoothed level, as a divisor.
///
/// The pipeline drains and encodes a whole packet at a time, so the
/// instantaneous level swings by the packet size. The level is kept in
/// 1/256-frame units, so a fraction of a frame still moves the loop.
const SMOOTHING: i32 = 8;

/// Writes a rate feedback packet every 16 ms while the host streams.
///
/// The host paces its isochronous transfers from this value [UAC 1.0 3.7.2.2],
/// so adjusting it steers the host's sample rate. The error comes from the
/// pipeline's buffered level: if too much audio is queued the host is ahead and
/// the value shrinks, and if the ring is running dry it grows. Because the ring
/// integrates the difference between the host and the Bluetooth link, a
/// proportional loop drives that difference to zero.
///
/// While nothing consumes the host's PCM there is no loop to close, so the
/// nominal rate is reported and the level is held at the target: steering on a
/// ring nobody drains would drive the host to an extreme.
async fn host_feedback(feedback: &mut Feedback<'static, Driver<'static, USB>>) -> ! {
    let period = Duration::from_millis(FeedbackRefresh::Period16Frames.frame_count() as u64);

    loop {
        feedback.wait_connection().await;
        info!("usb: feedback active");

        let mut level_q8 = feedback::TARGET_Q8;
        // Absolute deadlines keep the 16 ms cadence from drifting, which would
        // otherwise accumulate the write latency of every packet.
        let mut deadline = Instant::now() + period;

        loop {
            Timer::at(deadline).await;
            // A stall must not make the loop burst a backlog of stale values.
            let now = Instant::now();
            if now.saturating_duration_since(deadline) > period {
                deadline = now + period;
            } else {
                deadline += period;
            }

            let active = feedback_active();
            let value = if active {
                let measured = BUFFERED_FRAMES.load(Ordering::Relaxed) as i32;
                level_q8 += ((measured << 8) - level_q8) / SMOOTHING;
                feedback::feedback_value(level_q8, NOMINAL_FF)
            } else {
                level_q8 = feedback::TARGET_Q8;
                NOMINAL_FF
            };

            if send_feedback(feedback, value).await.is_err() {
                break;
            }
            if active && (level_q8 - feedback::TARGET_Q8).abs() > feedback::TARGET_Q8 {
                debug!(
                    "usb: buffered {}/256 frame(s), feedback {}",
                    level_q8, value
                );
            }
        }

        debug!("usb: feedback stopped");
    }
}

/// Sends one 10.14 feedback value to the host.
async fn send_feedback(
    feedback: &mut Feedback<'static, Driver<'static, USB>>,
    value: u32,
) -> Result<(), EndpointError> {
    let bytes = [
        (value & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        ((value >> 16) & 0xff) as u8,
    ];
    LAST_FEEDBACK.store(value, Ordering::Relaxed);
    feedback.write_packet(&bytes).await
}

/// Logs host control changes.
///
/// The device has no Feature Unit, so only a sample-rate mutation can show up
/// here; it is logged for diagnostics rather than acted on, since a stream that
/// changed rate would need a new codec negotiation.
async fn watch_controls(monitor: ControlMonitor<'static>) -> ! {
    let mut last_rate = monitor.sample_rate_hz();
    loop {
        monitor.changed().await;
        let rate = monitor.sample_rate_hz();
        if rate != last_rate {
            warn!(
                "usb: host selected {} Hz, but the stream expects {}",
                rate, SAMPLE_RATE_HZ
            );
            last_rate = rate;
        }
        debug!(
            "usb: control change ({} Hz, muted {})",
            rate,
            monitor.muted()
        );
    }
}
