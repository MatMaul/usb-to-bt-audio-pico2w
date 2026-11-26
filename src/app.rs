//! The USB-audio-to-A2DP application.
//!
//! [`SourceApp`] is the [`Application`] the Bluetooth runner drives. It owns the
//! [`Link`] (discovery, connection, security, bond) and the [`Pipeline`] (PCM
//! from USB, SBC encoding, RTP output), and routes core events and service
//! passes to each of them.
//!
//! The board is not pairable from the outside: nothing can be a sink for a
//! phone here. Instead the link pairs *with a speaker*, which it finds through
//! an inquiry the first time and by address afterwards, and the persisted bond
//! lets later boots reconnect without pairing again.

use bt_classic_core::{DefaultStack, Duration, Event, Instant, SecurityManager};
use bt_classic_embassy::Application;
use defmt::{error, info};

use crate::bond::BondStore;
use crate::call::Call;
use crate::link::Link;
use crate::pipeline::{Failure, Pipeline};
use crate::status;

/// How many initialization attempts may fail before the application stops.
///
/// Every attempt can take the stack's five-second command timeout, so the budget
/// stays small: a controller that fails this often is not coming back without a
/// power cycle, and retrying forever would keep the board from settling into a
/// state the LED can report.
const INIT_ATTEMPTS: u8 = 3;

/// How long to leave a failure visible before restarting the sequence.
///
/// The controller may be resetting itself, so this also gives it time to come
/// back up before the first command arrives.
const INIT_RETRY_DELAY: Duration = Duration::from_millis(200);

/// The USB audio to A2DP source: the link and the audio pipeline.
pub struct SourceApp {
    link: Link,
    pipeline: Pipeline,
    /// The HFP/HSP Audio Gateway: the voice side of the bridge.
    call: Call,
    /// Whether the controller finished initializing, so the profile can
    /// register its PSM and the link may page a speaker.
    ready: bool,
    /// Whether the controller's voice features were logged for this run.
    features_logged: bool,
    /// Whether the controller failed to initialize and has not recovered. The
    /// LED reports that instead of the link state until it does.
    failed: bool,
    /// How many initialization attempts have failed.
    attempts: u8,
    /// When to restart the initialization, after a failed attempt.
    retry_at: Option<Instant>,
    /// Whether the controller never came up, so the runner should stop.
    gave_up: bool,
}

impl SourceApp {
    /// Creates the application and restores the stored bond.
    pub fn new(security: SecurityManager, bonds: BondStore) -> Self {
        Self {
            link: Link::new(security, bonds),
            pipeline: Pipeline::new(),
            call: Call::new(),
            ready: false,
            features_logged: false,
            failed: false,
            attempts: 0,
            retry_at: None,
            gave_up: false,
        }
    }
}

impl Application for SourceApp {
    type Stack = DefaultStack;

    fn handle_event(&mut self, now: Instant, event: Event<'_>) {
        match &event {
            Event::Ready { bd_addr, .. } => {
                info!("ready, local address {}", bd_addr);
                self.ready = true;
                self.failed = false;
                self.retry_at = None;
                self.pipeline.on_ready(now);
            }
            Event::InitFailed {
                stage,
                status: cause,
            } => {
                // A dead controller is otherwise silent, so make the failure
                // unmistakable in the log and on the LED. The sequence starts
                // with a controller reset and can be repeated, so a failed
                // attempt is restarted here rather than ending the run: one
                // lost reply used to kill the application until a power cycle.
                status::set(status::FAILED);
                self.failed = true;
                self.attempts = self.attempts.saturating_add(1);
                if self.attempts < INIT_ATTEMPTS {
                    error!(
                        "init failed at {}: {}, restarting ({}/{})",
                        stage, cause, self.attempts, INIT_ATTEMPTS
                    );
                    self.retry_at = Some(now.wrapping_add(INIT_RETRY_DELAY));
                } else {
                    error!(
                        "init failed at {}: {}, giving up after {} attempt(s)",
                        stage, cause, self.attempts
                    );
                    self.retry_at = None;
                    self.gave_up = true;
                }
            }
            _ => {}
        }

        // The link queues the pairing replies; the pipeline only looks at the
        // profile traffic; the call service handles RFCOMM, SDP, and SCO.
        self.link.on_event(now, &event);
        self.pipeline.on_event(now, &event);
        self.call.on_event(now, &event);
    }

    fn next_deadline(&self) -> Option<Instant> {
        // A failed initialization leaves the stack without a deadline of its
        // own, so the retry is what wakes the runner.
        bt_classic_core::earliest([
            self.retry_at,
            self.link.next_deadline(),
            self.pipeline.next_deadline(),
            self.call.next_deadline(),
        ])
    }

    fn handle_timeout(&mut self, now: Instant) {
        self.pipeline.handle_timeout(now);
        self.call.handle_timeout(now);
    }

    fn service(
        &mut self,
        now: Instant,
        stack: &mut DefaultStack,
    ) -> Result<(), bt_classic_core::Error> {
        // Restart a failed initialization once its delay has elapsed. The stack
        // drops the unanswered command and queues the reset again, so the
        // controller is asked from a known state instead of staying dead.
        if let Some(at) = self.retry_at
            && Instant::reached(now, at)
        {
            self.retry_at = None;
            if !stack.retry_init(now) {
                // The stack left the failed state on its own, so there is
                // nothing to restart and waiting again would spin.
                error!("controller initialization could not be restarted");
                self.gave_up = true;
            }
        }

        if self.ready && !self.features_logged {
            self.features_logged = true;
            let features = stack.local_features();
            // Page 0 of the LMP feature mask, little-endian: SCO link is byte 1
            // bit 3, CVSD and transparent SCO are byte 2 bits 0 and 3, and
            // extended SCO (eSCO) is byte 3 bit 7. These decide whether a call
            // can carry audio at all, and which of SCO and eSCO the controller
            // is willing to set up.
            info!(
                "hci: controller voice features sco={} cvsd={} transparent={} esco={}",
                features[1] & 0x08 != 0,
                features[2] & 0x01 != 0,
                features[2] & 0x08 != 0,
                features[3] & 0x80 != 0
            );
            if let Some(version) = stack.local_version() {
                // The Broadcom/Cypress/Infineon SCO routing command is only
                // sent for these manufacturers; logging the ID makes a
                // controller that needs it (or one that does not) obvious.
                info!(
                    "hci: controller manufacturer={} lmp_version={}",
                    version.manufacturer, version.lmp_version
                );
            }
        }

        if self.ready {
            self.pipeline.register(stack);
            self.call.register(now, stack);
        }

        self.link.service(now, stack);

        // The profiles only attach once the link is authenticated, so the
        // AVDTP channel and the voice SLC open over a link that already
        // satisfies their policy.
        if let Some((handle, addr)) = self.link.link_for_profile() {
            self.pipeline.attach(now, handle, addr);
            self.call.attach(now, handle, addr);
        }

        // The voice service decides whether the forced M1 spike enters a call,
        // so A2DP is suspended before the next media packet goes out.
        self.call.service(now, stack);
        if self.call.in_call() {
            self.pipeline.suspend(now);
        } else {
            self.pipeline.resume(now);
        }

        self.pipeline.service(now, stack);

        // A speaker that will not accept a stream is dropped and skipped, so the
        // link can find a different device instead of retrying it forever; a
        // transient setup failure just retries on the same link.
        if self.pipeline.take_failure() == Some(Failure::Permanent) {
            self.link.on_profile_failure(now);
        }

        // The link is quiet here if no stream is playing, so a pending bond can
        // be written without stalling audio. A call counts as busy too: a flash
        // erase would be tens of milliseconds of silence in the middle of SCO.
        self.link
            .flush_bond(self.pipeline.streaming() || self.call.audio_active());

        // The LED keeps reporting the failure until the controller comes back,
        // so the link state cannot hide it. Call audio wins over the link state.
        if !self.failed {
            status::set(if self.call.audio_active() {
                status::CALL
            } else {
                self.link.led()
            });
        }
        Ok(())
    }

    fn finished(&self) -> bool {
        // Nothing else can bring a controller back, so retrying past the budget
        // would only keep the runner spinning on a dead transport.
        self.gave_up
    }
}
