//! The A2DP source pipeline: PCM from USB, SBC encoding, and RTP output.
//!
//! [`Pipeline`] owns the A2DP source facade and the PCM ring it encodes from.
//! It registers the AVDTP PSM, attaches the facade to the ACL link once the
//! link is secure, moves the USB capture queue into the ring, sends the RTP
//! packets the facade produces, and reports the ring level the USB feedback
//! loop steers on.

use bt_classic_a2dp::codec::{Capabilities, Preferences, SamplingFrequency};
use bt_classic_a2dp::{A2dpEvent, A2dpSource, DEFAULT_PCM_SAMPLES, SourceConfig, SourceState};
use bt_classic_core::pcm::PcmRing;
use bt_classic_core::{DefaultStack, Duration, Error as CoreError, Event, Instant, PendingActions};
use defmt::{debug, info, warn};
use static_cell::StaticCell;

use crate::classify::is_permanent;
use crate::resample::{self, Resampler};
use crate::usb_audio::{self, Chunk};

/// The resampler works on interleaved stereo, like the USB stream.
const _: () = assert!(usb_audio::CHANNELS == resample::CHANNELS);

/// Encoded PCM. `StaticCell` hands out the `&'static mut` that `PcmRing` needs.
static PCM: StaticCell<[i16; DEFAULT_PCM_SAMPLES]> = StaticCell::new();

/// How often the reception counters are logged.
const STATS_INTERVAL: Duration = Duration::from_secs(60);

/// How often captured PCM is moved from the USB queue into the ring.
///
/// The deadline only schedules the move; it also bounds the queue depth, since
/// the runner would otherwise visit the pipeline only when the next RTP packet
/// is due.
const DRAIN_INTERVAL: Duration = Duration::from_millis(4);

/// USB packets the ring is primed with when a stream begins.
///
/// The encoder sends at most `frames_per_packet` SBC frames per packet, and the
/// link is limited by packets per second, not by bytes, so a stream that starts
/// with an empty ring sends one-frame packets and needs three times the packet
/// rate. The Bluetooth link cannot carry that: the profile then reports
/// `WouldBlock`, the ring stays empty, and playback is intermittent.
///
/// Priming fills the ring from the capture queue before the first packet goes
/// out, so every packet carries a full three frames. The capture queue is 32
/// packets (1 ms each), so this is 24 ms of audio: near the feedback loop's
/// 27 ms target and comfortably inside the ring's 85 ms.
const PRIME_CHUNKS: usize = 24;

/// How long to wait before reconnecting the profile after a failure.
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// What a failed setup means for the peer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The peer cannot carry a stream at all; the link should find another.
    Permanent,
    /// The attempt failed but the peer may work later; retry it on this link.
    Transient,
}

/// The A2DP source facade, the PCM ring, and the media path.
pub struct Pipeline {
    source: A2dpSource<'static>,
    pending: PendingActions,
    pcm: usb_audio::Receiver,
    /// Channels in the negotiated codec, used to reshape the USB stream.
    channels: usize,
    sample_rate: u32,
    /// Downmix scratch for a mono negotiation.
    scratch: [i16; usb_audio::CHUNK_SAMPLES],
    /// Resamples the 48 kHz USB stream for a sink that negotiated another rate.
    resampler: Resampler,
    /// The resampler's output for one USB packet.
    resampled: [i16; usb_audio::CHUNK_SAMPLES * 2],
    /// Whether the last service pass was feeding the ring, so entering a stream
    /// can be told from continuing one.
    was_feeding: bool,
    /// Whether the ring holds its start-up prefill, so PCM may reach the encoder.
    primed: bool,
    psms_registered: bool,
    /// When the next capture drain is due, while a stream is being fed.
    drain_due: Instant,
    /// Set after a profile failure, so a reconnect cannot hammer the peer.
    retry_at: Option<Instant>,
    /// Whether this pipeline asked for the current suspend, so `resume` only
    /// undoes our own suspend and not one the sink started.
    suspend_requested: bool,
    /// Set when the current peer could not get a stream running at all.
    failure: Option<Failure>,
    /// When the next stats line is due.
    stats_due: Option<Instant>,
    /// Diagnostics: media packets handed to the stack since the last line.
    media_sent: u32,
    /// Diagnostics: media packets the stack refused because the link was busy.
    media_busy: u32,
    /// Diagnostics: PCM underruns reported by the facade since the last line.
    underruns: u32,
    /// Diagnostics: PCM overruns reported by the facade since the last line.
    overruns: u32,
    /// Diagnostics: the cumulative USB drop count the last line reported.
    usb_dropped_seen: u32,
}

impl Pipeline {
    /// Creates the source, encoding from the static PCM ring.
    pub fn new() -> Self {
        let preferences = Preferences {
            // SBC supports 48 kHz on every A2DP sink, and the USB stream is
            // fixed at 48 kHz, so asking for it first keeps both sides at the
            // same rate.
            frequency: SamplingFrequency::Hz48000,
            ..Preferences::default()
        };

        let config = SourceConfig {
            local_capabilities: Capabilities::a2dp_mandatory(),
            preferences,
            // Three SBC frames per packet is about 8 ms at 48 kHz. The MTU
            // would allow five, but smaller packets cut the packetisation part
            // of the latency in half at the cost of more, smaller packets.
            frames_per_packet: 3,
            ..SourceConfig::default()
        };
        let source = A2dpSource::new(config, PcmRing::new(PCM.init([0; DEFAULT_PCM_SAMPLES])))
            .expect("A2DP source configuration");

        Self {
            source,
            pending: PendingActions::new(),
            pcm: usb_audio::receiver(),
            channels: 2,
            sample_rate: usb_audio::SAMPLE_RATE_HZ,
            scratch: [0; usb_audio::CHUNK_SAMPLES],
            resampler: Resampler::new(usb_audio::SAMPLE_RATE_HZ, usb_audio::SAMPLE_RATE_HZ),
            resampled: [0; usb_audio::CHUNK_SAMPLES * 2],
            was_feeding: false,
            primed: false,
            psms_registered: false,
            drain_due: Instant::ZERO,
            retry_at: None,
            suspend_requested: false,
            failure: None,
            stats_due: None,
            media_sent: 0,
            media_busy: 0,
            underruns: 0,
            overruns: 0,
            usb_dropped_seen: 0,
        }
    }

    /// Starts the periodic stats line once the controller is ready.
    pub fn on_ready(&mut self, now: Instant) {
        self.stats_due = Some(now.wrapping_add(STATS_INTERVAL));
        self.drain_due = now;
    }

    /// Applies a core event.
    pub fn on_event(&mut self, now: Instant, event: &Event<'_>) {
        if let Err(error) = self.source.handle_core_event(now, event) {
            warn!("a2dp input rejected: {}", error);
        }
    }

    /// Registers the AVDTP PSM.
    ///
    /// A source normally opens the signaling channel itself, but registering
    /// the PSM also lets a sink that initiates the connection reach us.
    pub fn register(&mut self, stack: &mut DefaultStack) {
        if !self.psms_registered {
            self.psms_registered = self.source.register_psms(stack).is_ok();
        }
    }

    /// Points the facade at an established, secure ACL link.
    ///
    /// Cheap to call every pass: it only acts while the facade is idle, and a
    /// recent failure holds it back until [`RETRY_DELAY`] has elapsed.
    pub fn attach(
        &mut self,
        now: Instant,
        handle: bt_classic_core::ConnHandle,
        addr: bt_classic_core::BdAddr,
    ) {
        if !matches!(self.source.state(), SourceState::Idle) {
            return;
        }
        if let Some(at) = self.retry_at
            && !Instant::reached(now, at)
        {
            return;
        }
        self.retry_at = None;
        // A source that went idle has no pending suspend to undo.
        self.suspend_requested = false;

        info!("a2dp: opening a stream to {}", addr);
        // The peer is already connected and its class of device said it renders
        // audio, so skip the SDP search and go straight to AVDTP.
        if let Err(error) = self.source.connect_direct(now, handle, addr) {
            warn!("a2dp: connecting to {} failed: {}", addr, error);
            self.retry_at = Some(now.wrapping_add(RETRY_DELAY));
        }
    }

    /// Suspends the AVDTP stream while a call owns the link.
    ///
    /// A2DP is suspended rather than disconnected, so resuming after the call
    /// does not renegotiate the stream. Called every service pass while call
    /// mode is active; it only acts on a stream that is actually streaming, so
    /// a call that starts during setup is suspended as soon as the stream
    /// comes up.
    pub fn suspend(&mut self, now: Instant) {
        if self.suspend_requested {
            return;
        }
        if self.source.state() != SourceState::Streaming {
            return;
        }
        info!("a2dp: suspending for a call");
        match self.source.suspend(now) {
            Ok(()) => self.suspend_requested = true,
            Err(error) => warn!("a2dp: suspending the stream failed: {}", error),
        }
    }

    /// Resumes a stream suspended for a call.
    pub fn resume(&mut self, now: Instant) {
        // Only undo a suspend this pipeline asked for. A sink that suspended
        // the stream on its own must stay suspended.
        if !self.suspend_requested {
            return;
        }
        match self.source.state() {
            SourceState::Suspended => {
                self.suspend_requested = false;
                info!("a2dp: resuming after the call");
                if let Err(error) = self.source.resume(now) {
                    warn!("a2dp: resuming the stream failed: {}", error);
                    // Fall back to the existing reconnect path: a source that
                    // cannot resume is disconnected, and `attach` retries once
                    // it is idle.
                    let _ = self.source.disconnect(now);
                    self.retry_at = Some(now.wrapping_add(RETRY_DELAY));
                }
            }
            SourceState::Streaming => {
                // The suspend never took effect, so there is nothing to undo.
                self.suspend_requested = false;
            }
            _ => {
                // The stream went away or is still coming up; a later stream
                // must not inherit the request.
                self.suspend_requested = false;
            }
        }
    }

    /// Applies facade actions, drains captured PCM, and sends the media.
    pub fn service(&mut self, now: Instant, stack: &mut DefaultStack) {
        if let Err(error) = bt_classic_core::drive(&mut self.source, stack, now, &mut self.pending)
        {
            warn!("a2dp action failed: {}", error);
        }

        while let Some(event) = self.source.poll_event() {
            match event {
                A2dpEvent::Configured { codec, .. } => {
                    self.channels = codec.channels().max(1);
                    self.sample_rate = codec.sample_rate();
                    info!(
                        "a2dp: {} Hz, {} channel(s)",
                        self.sample_rate, self.channels
                    );
                    if self.sample_rate == usb_audio::SAMPLE_RATE_HZ {
                        info!("a2dp: same rate as USB, no resampling");
                    } else {
                        info!(
                            "a2dp: resampling {} Hz USB audio to {} Hz",
                            usb_audio::SAMPLE_RATE_HZ,
                            self.sample_rate
                        );
                        self.resampler =
                            Resampler::new(usb_audio::SAMPLE_RATE_HZ, self.sample_rate);
                    }
                }
                A2dpEvent::Streaming { handle } => {
                    info!("a2dp: streaming on {}", handle);
                }
                A2dpEvent::Suspended { .. } => info!("a2dp: stream suspended"),
                A2dpEvent::Disconnected { reason, .. } => {
                    self.suspend_requested = false;
                    info!("a2dp: disconnected: {}", reason);
                }
                A2dpEvent::SecurityRequired { .. } => debug!("a2dp: link security required"),
                A2dpEvent::DelayReported { delay, .. } => {
                    debug!("a2dp: sink reports {} tenth(s) of a ms of delay", delay)
                }
                A2dpEvent::PcmUnderrun { frames, .. } => {
                    self.underruns = self.underruns.saturating_add(1);
                    debug!("a2dp: {} frame(s) of PCM underrun", frames)
                }
                A2dpEvent::PcmOverrun { frames, .. } => {
                    self.overruns = self.overruns.saturating_add(1);
                    debug!("a2dp: {} frame(s) of PCM overrun", frames)
                }
                A2dpEvent::Error(error) => {
                    // Abandon the attempt and let `attach` start over once the
                    // link is quiet; some peers reject a stream they just
                    // accepted, and a stale negotiation would wedge the facade.
                    let was_streaming = self.streaming();
                    warn!("a2dp: {}", error);
                    let _ = self.source.disconnect(now);
                    self.retry_at = Some(now.wrapping_add(RETRY_DELAY));
                    // A failure before the stream ever started means the setup
                    // could not complete; whether that is the peer's fault
                    // decides if the link keeps it or looks for another.
                    if !was_streaming {
                        self.failure = Some(if is_permanent(error) {
                            Failure::Permanent
                        } else {
                            Failure::Transient
                        });
                    }
                }
                _ => {}
            }
        }

        // Entering a stream: drop anything captured before it could be fed and
        // start the resampler from a clean history, so a new stream never plays
        // audio captured for the previous one. The ring also starts unprimed, so
        // the encoder is not handed an almost-empty ring and forced into
        // one-frame packets.
        let feeding = self.feeding();
        if feeding && !self.was_feeding {
            while self.pcm.try_receive().is_ok() {}
            self.resampler.reset();
            self.primed = false;
            self.drain_due = now;
        }
        self.was_feeding = feeding;
        // The rate loop only has a plant while PCM reaches the ring.
        usb_audio::set_feedback_active(feeding);

        if Instant::reached(now, self.drain_due) {
            self.drain_usb();
            self.drain_due = now.wrapping_add(DRAIN_INTERVAL);
        }

        // `poll_media` only produces when the pacing deadline is due.
        while let Some(media) = self.source.poll_media() {
            match media.apply(stack) {
                Ok(()) => self.media_sent = self.media_sent.saturating_add(1),
                Err(error) => {
                    // A busy channel means the packet is lost; the sink conceals it
                    // as a gap and the next packet carries the marker.
                    if error == CoreError::WouldBlock {
                        self.media_busy = self.media_busy.saturating_add(1);
                    } else {
                        debug!("a2dp: media send failed: {}", error);
                    }
                }
            }
        }

        // The USB feedback loop steers on this level.
        usb_audio::set_buffered_frames(self.source.buffered_frames());

        self.log_stats(now, stack);
    }

    /// Returns the next facade, drain, or retry deadline.
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut deadline = self.source.next_deadline();
        if self.feeding() {
            deadline = Some(earlier(deadline, self.drain_due));
        }
        if let Some(at) = self.stats_due {
            deadline = Some(earlier(deadline, at));
        }
        if let Some(at) = self.retry_at {
            deadline = Some(earlier(deadline, at));
        }
        deadline
    }

    /// Expires the facade's timers.
    pub fn handle_timeout(&mut self, now: Instant) {
        self.source.handle_timeout(now);
    }

    /// Returns whether audio is currently streaming.
    pub fn streaming(&self) -> bool {
        matches!(self.source.state(), SourceState::Streaming)
    }

    /// Returns whether the peer failed before a stream was established, once.
    pub fn take_failure(&mut self) -> Option<Failure> {
        self.failure.take()
    }

    /// Returns whether the stream is being fed from USB.
    ///
    /// PCM is buffered as soon as a codec is negotiated, so the ring already
    /// holds a few milliseconds when the stream starts rather than underrunning
    /// on the first packet.
    fn feeding(&self) -> bool {
        matches!(
            self.source.state(),
            SourceState::Opening | SourceState::Streaming
        )
    }

    /// Moves queued USB packets into the source's PCM ring.
    ///
    /// Packets are discarded while no stream can consume them, so the ring
    /// starts a new stream empty instead of replaying stale audio.
    ///
    /// A new stream is primed first: the queue is left to fill to
    /// [`PRIME_CHUNKS`] and then written in one go, so the encoder starts with
    /// enough audio to put a full [`SourceConfig::frames_per_packet`] in every
    /// packet. Feeding the ring a packet at a time instead leaves it empty, and
    /// the resulting one-frame packets need three times the packet rate the
    /// link can carry.
    fn drain_usb(&mut self) {
        if !self.feeding() {
            while self.pcm.try_receive().is_ok() {}
            self.primed = false;
            return;
        }

        if !self.primed {
            if usb_audio::queued() < PRIME_CHUNKS {
                // Still filling the prefill; the facade reports the gap as an
                // underrun and the sink stays silent for these few tens of ms.
                return;
            }
            self.primed = true;
        }

        while let Ok(chunk) = self.pcm.try_receive() {
            self.write_chunk(&chunk);
        }
    }

    /// Hands one captured packet to the facade in the negotiated layout.
    fn write_chunk(&mut self, chunk: &Chunk) {
        if chunk.samples == 0 {
            return;
        }

        if self.sample_rate == usb_audio::SAMPLE_RATE_HZ {
            write_samples(
                &mut self.source,
                self.channels,
                &mut self.scratch,
                &chunk.data[..chunk.samples],
            );
            return;
        }

        // The sink insists on another rate (44.1 kHz in practice): resample so
        // the pitch stays right instead of playing 48 kHz PCM too slowly.
        let written = self
            .resampler
            .process(&chunk.data[..chunk.samples], &mut self.resampled);
        if written == 0 {
            return;
        }
        write_samples(
            &mut self.source,
            self.channels,
            &mut self.scratch,
            &self.resampled[..written],
        );
    }

    /// Logs the stream state and the counters since the last line.
    fn log_stats(&mut self, now: Instant, stack: &DefaultStack) {
        let Some(due) = self.stats_due else {
            return;
        };
        if !Instant::reached(now, due) {
            return;
        }
        let usb_dropped = usb_audio::dropped();
        info!(
            "stats: state {}, buffered {} SBC frame(s), media sent {} busy {}, underruns {} overruns {}, usb dropped {}, feedback {}, acl outstanding {}/{} flow {}",
            defmt::Debug2Format(&self.source.state()),
            self.source.buffered_frames(),
            self.media_sent,
            self.media_busy,
            self.underruns,
            self.overruns,
            usb_dropped.wrapping_sub(self.usb_dropped_seen),
            usb_audio::last_feedback(),
            stack.outstanding_acl_packets(),
            stack.controller_acl_packets(),
            stack.acl_flow_control()
        );
        self.usb_dropped_seen = usb_dropped;
        self.media_sent = 0;
        self.media_busy = 0;
        self.underruns = 0;
        self.overruns = 0;
        self.stats_due = Some(now.wrapping_add(STATS_INTERVAL));
    }
}

impl Default for Pipeline {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the earlier of an optional deadline and a mandatory one.
fn earlier(deadline: Option<Instant>, other: Instant) -> Instant {
    match deadline {
        Some(deadline) if Instant::reached(deadline, other) => other,
        Some(deadline) => deadline,
        None => other,
    }
}

/// Writes interleaved USB-layout samples to the source in the negotiated layout.
///
/// A stereo negotiation takes the samples as they are; a mono one is folded
/// through `scratch`, which holds one sample per frame.
fn write_samples(
    source: &mut A2dpSource<'static>,
    channels: usize,
    scratch: &mut [i16; usb_audio::CHUNK_SAMPLES],
    data: &[i16],
) {
    if channels >= usb_audio::CHANNELS {
        let _ = source.write_pcm(data);
        return;
    }

    let frames = data.len() / usb_audio::CHANNELS;
    for frame in 0..frames {
        let left = i32::from(data[frame * usb_audio::CHANNELS]);
        let right = i32::from(data[frame * usb_audio::CHANNELS + 1]);
        scratch[frame] = ((left + right) / 2) as i16;
    }
    let _ = source.write_pcm(&scratch[..frames]);
}
