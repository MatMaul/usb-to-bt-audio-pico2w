//! The HFP/HSP Audio Gateway service.
//!
//! This is the Bluetooth side of handset mode: one combined
//! [`bt_classic_hfp::AudioGateway`] serves an HFP Audio Gateway and an HSP
//! Audio Gateway over one RFCOMM multiplexer, prefers HFP, and falls back to
//! HSP when the peer has no Hands-Free record. It owns the SCO setup and the
//! speech PCM rings.
//!
//! M1 is a voice spike: there is no USB microphone yet and no mode gate. The
//! service prewarms the SLC when the link becomes secure, and the
//! [`FORCE_CALL`] switch makes it answer immediately and feed a 1 kHz test tone
//! so a real headset can prove the SDP records, the SLC, and SCO before the USB
//! work starts. HFP offers mSBC and CVSD; the tone follows the codec's rate. A
//! headset that does not advertise mSBC still gets CVSD. With the switch off,
//! the service only keeps the SLC warm; M2 replaces the switch with the
//! microphone-driven mode gate.
//!
//! The sans-IO split is preserved: core events are recorded in [`Call::on_event`]
//! and [`Call::service`] applies the facade's actions to the stack.

use bt_classic_core::{BdAddr, ConnHandle, DefaultStack, Duration, Event, Instant, PendingActions};
use bt_classic_hfp::{
    AudioCodec, AudioGateway, AudioGatewayEvent, CallState, HfpEvent, HspEvent, PcmBuffers,
};
use defmt::{debug, info, warn};
use static_cell::StaticCell;

use crate::voice;
use crate::voice_profile::{VoiceDiscovery, VoiceProfile};

/// The speech ring capacity, in samples.
///
/// 1024 samples is 128 ms at 8 kHz, well above the 30 ms target, so the ring
/// has room to absorb a late service pass without dropping audio.
const PCM_RING_SAMPLES: usize = 1024;

/// How long to wait after the link is secure before opening the SLC.
///
/// Opening the voice session early means the first call does not pay for SDP
/// and RFCOMM, and most headsets keep A2DP and HFP open together. The delay
/// leaves the A2DP stream alone while it is being set up.
const PREWARM_SLC: Duration = Duration::from_secs(2);

/// How often the call statistics line is logged.
const STATS_INTERVAL: Duration = Duration::from_secs(60);

/// The CVSD speech rate: HFP narrowband and HSP are both 8 kHz.
const NARROWBAND_RATE_HZ: usize = 8_000;

/// The mSBC speech rate.
const WIDEBAND_RATE_HZ: usize = 16_000;

/// How much speech to keep in the transmit ring, in milliseconds.
const TX_HOLD_MS: usize = 30;

/// The largest transmit target, for the wideband codec.
const MAX_TX_SAMPLES: usize = WIDEBAND_RATE_HZ * TX_HOLD_MS / 1000;

/// One period of the 1 kHz test tone, at 16 points per period.
///
/// At 16 kHz every entry is used; at 8 kHz every second entry is, which keeps
/// the pitch at 1 kHz for both codecs. The HFP facade drops the low byte for
/// CVSD, so this is also a full-scale 8-bit tone.
const TONE: [i16; 16] = [
    0, 3827, 7071, 9239, 10_000, 9239, 7071, 3827, 0, -3827, -7071, -9239, -10_000, -9239, -7071,
    -3827,
];

/// M1 spike switch: answer a call as soon as a voice SLC is up.
///
/// Set to `true` to run the hardware validation: the headset hears a 1 kHz
/// tone and A2DP is suspended while the SCO link is up. Leave it `false` for
/// normal operation until M2 adds the USB microphone trigger.
const FORCE_CALL: bool = false;

static HFP_TX: StaticCell<[i16; PCM_RING_SAMPLES]> = StaticCell::new();
static HFP_RX: StaticCell<[i16; PCM_RING_SAMPLES]> = StaticCell::new();
static HSP_TX: StaticCell<[u8; PCM_RING_SAMPLES]> = StaticCell::new();
static HSP_RX: StaticCell<[u8; PCM_RING_SAMPLES]> = StaticCell::new();

/// The voice-profile service: HFP preferred, HSP fallback, SCO audio.
pub struct Call {
    gateway: AudioGateway<'static>,
    pending: PendingActions,
    /// Whether the RFCOMM PSM is registered, so it is registered only once.
    psms_registered: bool,
    /// Whether both profiles were enabled for inbound SLCs.
    listening: bool,
    /// The secure peer the voice profiles belong to.
    peer: Option<(ConnHandle, BdAddr)>,
    /// When to open the SLC, set when the link is attached.
    prewarm_at: Option<Instant>,
    discovery: VoiceDiscovery,
    /// The profile whose SLC is currently open.
    profile: Option<VoiceProfile>,
    /// The negotiated HFP codec; HSP is always CVSD.
    codec: Option<AudioCodec>,
    /// Whether SCO audio is up.
    audio_active: bool,
    /// Whether call mode is active, including setup before audio is up.
    in_call: bool,
    /// Whether the call ended by the headset or by a failure, so the spike does
    /// not immediately answer again.
    call_ended: bool,
    /// Position in [`TONE`].
    tone_phase: usize,
    stats_due: Option<Instant>,
    rx_samples: u32,
    rx_peak: u32,
    underruns: u32,
    overruns: u32,
}

impl Call {
    /// Creates the combined Audio Gateway and its speech rings.
    ///
    /// The PCM rings are static because the facade borrows them for its whole
    /// life; `StaticCell` is the allocation-free equivalent of
    /// `PcmBuffers::leaked`.
    #[must_use]
    pub fn new() -> Self {
        let gateway = AudioGateway::new(
            voice::hfp_config(),
            voice::hsp_config(),
            PcmBuffers::new(
                HFP_TX.init([0; PCM_RING_SAMPLES]),
                HFP_RX.init([0; PCM_RING_SAMPLES]),
            ),
            PcmBuffers::new(
                HSP_TX.init([0; PCM_RING_SAMPLES]),
                HSP_RX.init([0; PCM_RING_SAMPLES]),
            ),
        )
        .expect("the voice profile configuration is valid");
        Self {
            gateway,
            pending: PendingActions::new(),
            psms_registered: false,
            listening: false,
            peer: None,
            prewarm_at: None,
            discovery: VoiceDiscovery::new(),
            profile: None,
            codec: None,
            audio_active: false,
            in_call: false,
            call_ended: false,
            tone_phase: 0,
            stats_due: None,
            rx_samples: 0,
            rx_peak: 0,
            underruns: 0,
            overruns: 0,
        }
    }

    /// Registers the RFCOMM PSM and enables both profiles, once.
    ///
    /// Called from the service pass while the controller is ready. The flag
    /// mirrors [`crate::pipeline::Pipeline::register`]: a transient failure is
    /// retried on the next pass, a success is not repeated.
    pub fn register(&mut self, now: Instant, stack: &mut DefaultStack) {
        if !self.psms_registered {
            match self.gateway.register_psms(stack) {
                Ok(()) => {
                    self.psms_registered = true;
                    info!("call: RFCOMM PSM registered");
                }
                Err(error) => {
                    warn!("call: RFCOMM PSM registration failed: {}", error);
                    return;
                }
            }
        }

        if !self.listening {
            match self.gateway.listen(now) {
                Ok(()) => {
                    self.listening = true;
                    info!("call: HFP and HSP Audio Gateways enabled");
                }
                Err(error) => warn!("call: enabling the voice profiles failed: {}", error),
            }
        }
    }

    /// Points the service at an established, authenticated ACL link.
    ///
    /// Cheap to call every pass: only a new peer resets the voice state and
    /// starts the SLC prewarm.
    pub fn attach(&mut self, now: Instant, handle: ConnHandle, addr: BdAddr) {
        if self.peer == Some((handle, addr)) {
            return;
        }
        info!("call: voice link attached to {}", addr);
        self.peer = Some((handle, addr));
        self.discovery.reset();
        self.profile = None;
        self.codec = None;
        self.audio_active = false;
        self.in_call = false;
        self.call_ended = false;
        self.tone_phase = 0;
        self.prewarm_at = Some(now.wrapping_add(PREWARM_SLC));
        self.pending = PendingActions::new();
    }

    /// Applies a core event.
    pub fn on_event(&mut self, now: Instant, event: &Event<'_>) {
        let result = self.gateway.handle_core_event(now, event);
        if matches!(event, Event::Disconnected { .. }) {
            info!("call: link lost; clearing the voice session");
            self.reset();
        }
        if let Err(error) = result {
            let profile = self.discovery.pending();
            self.on_error(profile, error);
        }
    }

    /// Applies the facade's actions, feeds SCO audio, and logs statistics.
    pub fn service(&mut self, now: Instant, stack: &mut DefaultStack) {
        // The facade's pacing compares against the instant it was given, and
        // `service` can run before the runner services the deadline.
        self.gateway.handle_timeout(now);

        // Record the events first, so the policy sees an SLC or an audio link
        // that just came up in this same pass.
        while let Some(event) = self.gateway.poll_event() {
            self.on_gateway_event(now, event);
        }

        self.advance(now);
        self.feed_audio();

        while let Some(action) = self.gateway.poll_action() {
            if let Err(error) = action.apply(stack, now, &mut self.pending) {
                warn!("call: voice action failed: {}", error);
            }
        }

        if let Err(error) = self.pending.retry(stack, now) {
            warn!("call: deferred voice operation failed: {}", error);
        }

        self.log_stats(now);
    }

    /// Returns the next discovery, prewarm, or statistics deadline.
    pub fn next_deadline(&self) -> Option<Instant> {
        bt_classic_core::earliest([
            self.gateway.next_deadline(),
            self.prewarm_at,
            self.stats_due,
        ])
    }

    /// Expires the facade's timers.
    pub fn handle_timeout(&mut self, now: Instant) {
        self.gateway.handle_timeout(now);
    }

    /// Returns whether call mode is active, so A2DP should stay suspended.
    pub fn in_call(&self) -> bool {
        self.in_call
    }

    /// Returns whether SCO audio is up.
    pub fn audio_active(&self) -> bool {
        self.audio_active
    }

    /// Starts the discovery and, in the spike, the call.
    fn advance(&mut self, now: Instant) {
        if self.peer.is_none() {
            return;
        }

        if let Some(at) = self.prewarm_at
            && Instant::reached(now, at)
        {
            self.prewarm_at = None;
            self.discovery.start();
        }

        if let Some(profile) = self.discovery.next_step() {
            self.start_discovery(now, profile);
            return;
        }

        if !FORCE_CALL || self.profile.is_none() || self.in_call || self.call_ended {
            return;
        }

        let Some(profile) = self.profile else {
            return;
        };
        let result = match profile {
            VoiceProfile::Hfp => self.gateway.hfp().answer(now),
            VoiceProfile::Hsp => self.gateway.hsp().answer(now),
        };
        match result {
            Ok(()) => {
                self.in_call = true;
                info!("call: entering the call (forced) over {}", profile.name());
            }
            Err(error) => {
                // A failed start is not retried: a peer that refuses SCO would
                // otherwise be asked on every service pass.
                warn!("call: cannot start the {} call: {}", profile.name(), error);
                self.call_ended = true;
            }
        }
    }

    /// Asks the selected profile to discover the peer's record.
    fn start_discovery(&mut self, now: Instant, profile: VoiceProfile) {
        let Some((_, addr)) = self.peer else {
            return;
        };
        let result = match profile {
            VoiceProfile::Hfp => self.gateway.connect_hfp(now, addr),
            VoiceProfile::Hsp => self.gateway.connect_hsp(now, addr),
        };
        match result {
            Ok(()) => info!(
                "call: searching for the {} record on {}",
                profile.name(),
                addr
            ),
            Err(error) => {
                warn!(
                    "call: cannot discover the {} profile: {}",
                    profile.name(),
                    error
                );
                self.discovery.step_failed(profile);
            }
        }
    }

    fn on_gateway_event(&mut self, now: Instant, event: AudioGatewayEvent) {
        match event {
            AudioGatewayEvent::Hfp(event) => self.on_hfp_event(event),
            AudioGatewayEvent::Hsp(event) => self.on_hsp_event(now, event),
            AudioGatewayEvent::Error(error) => {
                warn!("call: RFCOMM session error: {}", error);
                let profile = self.discovery.pending();
                self.on_error(profile, error);
            }
        }
    }

    fn on_hfp_event(&mut self, event: HfpEvent) {
        match event {
            HfpEvent::ServiceLevelConnection { .. } => {
                self.voice_connected(VoiceProfile::Hfp);
            }
            HfpEvent::AudioConnected { codec, .. } => {
                self.audio_active = true;
                self.codec = Some(codec);
                self.tone_phase = 0;
                let link = if codec == AudioCodec::Msbc {
                    "eSCO"
                } else {
                    "SCO"
                };
                info!(
                    "call: HFP audio up, {} over {}",
                    codec_name(Some(codec)),
                    link
                );
            }
            HfpEvent::AudioDisconnected { .. } => {
                self.audio_active = false;
                info!("call: HFP audio down");
                if self.in_call {
                    self.end_call("audio disconnected");
                }
            }
            HfpEvent::CallState {
                state: CallState::Idle,
                ..
            } if self.in_call || self.audio_active => {
                self.end_call("headset hung up");
            }
            HfpEvent::CallState { state, .. } => {
                debug!("call: HFP call state {:?}", defmt::Debug2Format(&state));
            }
            HfpEvent::PcmUnderrun { frames, .. } => {
                self.underruns = self.underruns.saturating_add(1);
                debug!("call: HFP transmit underrun ({} sample(s))", frames);
            }
            HfpEvent::PcmOverrun { frames, .. } => {
                self.overruns = self.overruns.saturating_add(1);
                debug!("call: HFP receive overrun ({} sample(s))", frames);
            }
            HfpEvent::Disconnected { reason, .. } => {
                info!("call: HFP session closed: {}", reason);
                self.profile_lost();
            }
            HfpEvent::SecurityRequired { requirements, .. } => {
                debug!(
                    "call: HFP link security required: {:?}",
                    defmt::Debug2Format(&requirements)
                );
            }
            HfpEvent::Volume {
                speaker,
                microphone,
                ..
            } => debug!(
                "call: HFP volume {} speaker, {} microphone",
                speaker, microphone
            ),
            HfpEvent::Error(error) => self.on_error(Some(VoiceProfile::Hfp), error),
            _ => {}
        }
    }

    fn on_hsp_event(&mut self, now: Instant, event: HspEvent) {
        match event {
            HspEvent::ServiceLevelConnection { .. } => {
                self.voice_connected(VoiceProfile::Hsp);
            }
            HspEvent::AudioConnected { .. } => {
                self.audio_active = true;
                self.codec = Some(AudioCodec::Cvsd);
                self.tone_phase = 0;
                info!("call: HSP audio up, CVSD over SCO");
            }
            HspEvent::AudioDisconnected { .. } => {
                self.audio_active = false;
                info!("call: HSP audio down");
                if self.in_call {
                    self.end_call("audio disconnected");
                }
            }
            HspEvent::ButtonPressed { duration, .. } => {
                debug!("call: HSP button pressed ({} ms)", duration);
                if self.in_call {
                    if let Err(error) = self.gateway.hsp().hang_up(now) {
                        warn!("call: cannot hang up from the headset button: {}", error);
                    }
                    self.end_call("headset button");
                }
            }
            HspEvent::PcmUnderrun { frames, .. } => {
                self.underruns = self.underruns.saturating_add(1);
                debug!("call: HSP transmit underrun ({} sample(s))", frames);
            }
            HspEvent::PcmOverrun { frames, .. } => {
                self.overruns = self.overruns.saturating_add(1);
                debug!("call: HSP receive overrun ({} sample(s))", frames);
            }
            HspEvent::Disconnected { reason, .. } => {
                info!("call: HSP session closed: {}", reason);
                self.profile_lost();
            }
            HspEvent::SecurityRequired { requirements, .. } => {
                debug!(
                    "call: HSP link security required: {:?}",
                    defmt::Debug2Format(&requirements)
                );
            }
            HspEvent::Volume {
                speaker,
                microphone,
                ..
            } => debug!(
                "call: HSP volume {} speaker, {} microphone",
                speaker, microphone
            ),
            HspEvent::Error(error) => self.on_error(Some(VoiceProfile::Hsp), error),
            _ => {}
        }
    }

    /// Records an SLC that either side opened.
    fn voice_connected(&mut self, profile: VoiceProfile) {
        self.discovery.connected(profile);
        if self.profile == Some(profile) {
            return;
        }
        self.profile = Some(profile);
        self.prewarm_at = None;
        match self.peer {
            Some((_, addr)) => info!("call: {} SLC open with {}", profile.name(), addr),
            None => info!("call: {} SLC open", profile.name()),
        }
    }

    fn profile_lost(&mut self) {
        self.profile = None;
        self.audio_active = false;
        if self.in_call {
            self.end_call("session closed");
        }
    }

    fn end_call(&mut self, reason: &str) {
        if self.in_call {
            info!("call: leaving the call ({})", reason);
        }
        self.in_call = false;
        self.audio_active = false;
        self.call_ended = true;
    }

    fn on_error(&mut self, profile: Option<VoiceProfile>, error: bt_classic_hfp::Error) {
        if error != bt_classic_hfp::Error::NotFound {
            warn!("call: voice profile error: {}", error);
        } else if let Some(profile) = profile {
            if self.discovery.pending() == Some(profile) {
                self.discovery.not_found(profile);
                match profile {
                    VoiceProfile::Hfp => {
                        info!("call: no HFP record on the peer; falling back to HSP");
                    }
                    VoiceProfile::Hsp => {
                        info!("call: no HSP record on the peer; staying in music mode");
                    }
                }
            } else {
                // A late error for a discovery that already moved on.
                debug!("call: ignoring a stale {} NotFound", profile.name());
            }
        } else {
            debug!("call: a voice discovery reported NotFound outside a search");
        }

        // An error before SCO came up means the call cannot start; leave it
        // rather than staying in call mode with A2DP suspended forever.
        if self.in_call && !self.audio_active {
            self.end_call("voice profile error");
        }
    }

    fn reset(&mut self) {
        self.pending = PendingActions::new();
        self.peer = None;
        self.prewarm_at = None;
        self.discovery.reset();
        self.profile = None;
        self.codec = None;
        self.audio_active = false;
        self.in_call = false;
        self.call_ended = false;
        self.tone_phase = 0;
    }

    /// Keeps the transmit ring at [`TARGET_TX_SAMPLES`] and drains the receive
    /// ring. The USB microphone replaces the tone in M2.
    fn feed_audio(&mut self) {
        if !self.audio_active {
            return;
        }
        match self.profile {
            Some(VoiceProfile::Hfp) => self.feed_hfp(),
            Some(VoiceProfile::Hsp) => self.feed_hsp(),
            None => {}
        }
    }

    fn feed_hfp(&mut self) {
        // The codec decides the rate: CVSD is narrowband, mSBC is wideband.
        let rate = match self.codec {
            Some(AudioCodec::Msbc) => WIDEBAND_RATE_HZ,
            _ => NARROWBAND_RATE_HZ,
        };
        let target = rate * TX_HOLD_MS / 1000;
        let step = TONE.len() / (rate / 1000);
        let buffered = self.gateway.hfp().buffered_samples();
        let needed = target.saturating_sub(buffered);
        if needed > 0 {
            let mut samples = [0i16; MAX_TX_SAMPLES];
            for sample in &mut samples[..needed] {
                *sample = TONE[self.tone_phase];
                self.tone_phase = (self.tone_phase + step) % TONE.len();
            }
            if let Err(error) = self.gateway.hfp().write_pcm_i16(&samples[..needed]) {
                debug!("call: cannot fill the HFP transmit ring: {}", error);
            }
        }

        let mut received = [0i16; MAX_TX_SAMPLES];
        let count = self.gateway.hfp().read_pcm_i16(&mut received);
        for &sample in &received[..count] {
            let level = u32::from(sample.unsigned_abs());
            if level > self.rx_peak {
                self.rx_peak = level;
            }
        }
        self.rx_samples = self
            .rx_samples
            .saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
    }

    fn feed_hsp(&mut self) {
        let target = NARROWBAND_RATE_HZ * TX_HOLD_MS / 1000;
        let step = TONE.len() / (NARROWBAND_RATE_HZ / 1000);
        let buffered = self.gateway.hsp().buffered_samples();
        let needed = target.saturating_sub(buffered);
        if needed > 0 {
            let mut samples = [0i8; MAX_TX_SAMPLES];
            for sample in &mut samples[..needed] {
                *sample = (TONE[self.tone_phase] >> 8) as i8;
                self.tone_phase = (self.tone_phase + step) % TONE.len();
            }
            if let Err(error) = self.gateway.hsp().write_pcm(&samples[..needed]) {
                debug!("call: cannot fill the HSP transmit ring: {}", error);
            }
        }

        let mut received = [0i8; MAX_TX_SAMPLES];
        let count = self.gateway.hsp().read_pcm(&mut received);
        for &sample in &received[..count] {
            let level = u32::from(sample.unsigned_abs());
            if level > self.rx_peak {
                self.rx_peak = level;
            }
        }
        self.rx_samples = self
            .rx_samples
            .saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
    }

    fn log_stats(&mut self, now: Instant) {
        let Some(due) = self.stats_due else {
            self.stats_due = Some(now.wrapping_add(STATS_INTERVAL));
            return;
        };
        if !Instant::reached(now, due) {
            return;
        }

        let profile = self.profile.map_or("none", VoiceProfile::name);
        let codec = codec_name(self.codec);
        let buffered = match self.profile {
            Some(VoiceProfile::Hfp) => self.gateway.hfp().buffered_samples(),
            Some(VoiceProfile::Hsp) => self.gateway.hsp().buffered_samples(),
            None => 0,
        };
        info!(
            "stats: call profile {}, codec {}, audio {}, speech ring {} sample(s), rx {} sample(s) peak {}, underruns {} overruns {}",
            profile,
            codec,
            self.audio_active,
            buffered,
            self.rx_samples,
            self.rx_peak,
            self.underruns,
            self.overruns
        );
        self.rx_samples = 0;
        self.rx_peak = 0;
        self.underruns = 0;
        self.overruns = 0;
        self.stats_due = Some(now.wrapping_add(STATS_INTERVAL));
    }
}

impl Default for Call {
    fn default() -> Self {
        Self::new()
    }
}

fn codec_name(codec: Option<AudioCodec>) -> &'static str {
    match codec {
        Some(AudioCodec::Cvsd) => "CVSD",
        Some(AudioCodec::Msbc) => "mSBC",
        None => "none",
    }
}
