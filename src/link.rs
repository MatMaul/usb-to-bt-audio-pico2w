//! The ACL link: finding a speaker, pairing, and the persisted bond.
//!
//! A source has to find its own sink: a speaker never pages a source it has not
//! been paired with. [`Link`] therefore keeps a target address and, when it has
//! none, runs an inquiry and picks the first device that advertises itself as
//! an audio renderer. The address and the link key are persisted, so later
//! boots page the known speaker directly instead of scanning.
//!
//! A stored speaker that stops answering does not pin the board forever: after a
//! few failed pages the link searches again, keeping the bond so the speaker is
//! preferred when it comes back, and it resumes paging the bond when a search
//! finds nothing, because a headset only answers inquiries in pairing mode.
//! Inbound links are accepted only from the bonded speaker or the current
//! target; anything else is refused, so a stray device cannot pose as the peer
//! and strand the link.
//!
//! Events only record state, because the runner hands them a borrowed stack.
//! Paging, inquiring, answering a link request, and dropping a link all happen
//! from [`Link::service`], which owns the mutable stack.

use bt_classic_core::{
    BdAddr, ClassOfDevice, ConnHandle, DefaultStack, Duration, Error as CoreError, Event,
    InquiryAccessCode, InquiryParams, Instant, LinkKey, RejectReason, Role, SecurityManager,
    Status,
};
use defmt::{debug, info, warn};

use crate::bond::BondStore;
use crate::status;
use crate::target_policy::{TargetAfterFailure, TargetPolicy, is_audio_sink};

/// How long to wait before another connection attempt.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// How long one inquiry round runs before reporting that nothing was found.
const INQUIRY_DURATION: Duration = Duration::from_millis(5_120);

/// The local role requested on an accepted inbound link.
const ACCEPT_ROLE: Role = Role::Peripheral;

/// The status reported when refusing a device that is not our peer.
const REJECT_REASON: RejectReason = Status::CONNECTION_REJECTED_SECURITY_REASONS;

/// Where the link is in the connect cycle.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Waiting for the retry deadline, with nothing in flight.
    Idle,
    /// Running an inquiry to find a speaker.
    Discovering,
    /// Paging the current target.
    Connecting,
    /// An ACL link is up.
    Connected,
}

/// Connection, security, and discovery state for the single ACL link.
pub struct Link {
    security: SecurityManager,
    bonds: BondStore,
    /// The address to page, the bond behind it, and the reject list.
    policy: TargetPolicy,
    ready: bool,
    stage: Stage,
    /// A candidate reported by the running inquiry.
    discovered: Option<BdAddr>,
    connected: Option<(ConnHandle, BdAddr)>,
    /// When the next connection attempt may start.
    retry_at: Option<Instant>,
    /// A link to tear down from the next service pass.
    drop_link: Option<ConnHandle>,
    /// A pending inbound request: the address and whether to accept it.
    incoming: Option<(BdAddr, bool)>,
    /// A link key waiting to be persisted once the link is quiet.
    pending_bond: Option<(BdAddr, LinkKey)>,
    /// Whether the stored bond was rejected by the peer and has to be erased
    /// from flash once the link is quiet.
    forget_bond: bool,
}

/// The peer this build always targets, for bring-up.
///
/// `None` discovers and bonds normally. When set, the link pages this address
/// first, whether or not a bond is stored, so a nearby speaker cannot win the
/// inquiry while the headset under test is being brought up. The address is in
/// HCI order; the conventional form is `04:52:C7:09:E1:6B` (the Bose QC35 II).
const FORCED_TARGET: Option<BdAddr> = Some(BdAddr::new([0x6b, 0xe1, 0x09, 0xc7, 0x52, 0x04]));

impl Link {
    /// Creates the link state from the stored bond, seeding the security manager
    /// so the controller can answer the peer's link key request.
    pub fn new(security: SecurityManager, mut bonds: BondStore) -> Self {
        let saved = bonds.load();
        let mut security = security;
        if let Some(bond) = saved {
            // The core logs addresses in HCI order; print the conventional form
            // too, so the stored speaker can be compared with a scan result.
            info!(
                "bond: restored for {} ({})",
                bond.addr,
                defmt::Display2Format(&bond.addr)
            );
            security.set_link_key(bond.addr, bond.key);
        }

        Self {
            security,
            bonds,
            policy: TargetPolicy::new(saved.map(|bond| bond.addr).or(FORCED_TARGET)),
            ready: false,
            stage: Stage::Idle,
            discovered: None,
            connected: None,
            retry_at: None,
            drop_link: None,
            incoming: None,
            pending_bond: None,
            forget_bond: false,
        }
    }

    /// Returns the linked peer, once the link is secure enough for A2DP.
    pub fn link_for_profile(&self) -> Option<(ConnHandle, BdAddr)> {
        self.security.is_ready().then_some(self.connected).flatten()
    }

    /// Returns the LED state this link implies.
    pub fn led(&self) -> u8 {
        match self.stage {
            Stage::Connected => status::CONNECTED,
            Stage::Idle => status::IDLE,
            Stage::Discovering | Stage::Connecting => status::CONNECTING,
        }
    }

    /// Applies a core event.
    pub fn on_event(&mut self, now: Instant, event: &Event<'_>) {
        match event {
            Event::Ready { .. } => {
                self.ready = true;
                self.retry_at = Some(now);
            }
            Event::ConnectionRequest { addr, cod } => {
                self.on_incoming(*addr, *cod);
            }
            Event::DeviceDiscovered(info) => self.on_discovered(*info),
            Event::InquiryComplete { status } => {
                if self.stage == Stage::Discovering && self.discovered.is_none() {
                    if status.is_success() {
                        info!("inquiry: no audio sink found, retrying");
                    } else {
                        warn!("inquiry: finished with {}", status);
                    }
                    // A headset only answers inquiries in pairing mode, so a
                    // bonded speaker the inquiry does not report is still
                    // reachable by paging. Go back to it rather than inquiring
                    // for the rest of the boot.
                    if self.policy.resume_bond() {
                        info!("inquiry: paging the bonded speaker again");
                    }
                    self.schedule_retry(now);
                }
            }
            Event::Connected { handle, addr, .. } => {
                // Only the bonded speaker or the address being paged may become
                // the link: anything else that connected by itself is a stray
                // peer, and letting it in would pin the board to a device that
                // has nothing to play.
                if !self.policy.is_known(*addr) {
                    warn!(
                        "connected to {}, which is not our speaker; dropping it",
                        addr
                    );
                    self.drop_link = Some(*handle);
                    return;
                }
                info!("connected to {}", addr);
                // `on_connected` starts authentication; the manager answers the
                // controller's prompts from its own service pass.
                self.security.on_connected(*handle);
                self.policy.connected(*addr);
                self.connected = Some((*handle, *addr));
                self.stage = Stage::Connected;
                self.retry_at = None;
            }
            Event::ConnectionFailed { addr, status } => {
                warn!("connection to {} failed: {}", addr, status);
                if *status == Status::CONNECTION_ALREADY_EXISTS {
                    // The peer opened the link inbound while our page was in
                    // flight. This is common when a headset that already
                    // remembers us reconnects on its own: the page loses the
                    // race, but the inbound request is the connection we
                    // wanted. Keep the address as the target so that request
                    // is accepted instead of blacklisting the peer as a dead
                    // candidate.
                    info!(
                        "{} is already connecting inbound; keeping it as the target",
                        addr
                    );
                    self.connected = None;
                    self.schedule_retry(now);
                    return;
                }
                if *status == Status::PAGE_TIMEOUT {
                    // Nothing at the baseband level answered. Without an
                    // inquiry the controller has no clock offset for a stored
                    // address, so it waits for the peer's next page scan window.
                    info!(
                        "{} did not answer; it is off, out of range, or connected to another device",
                        addr
                    );
                }
                self.connected = None;
                match self.policy.connection_failed(*addr) {
                    TargetAfterFailure::Keep => {}
                    TargetAfterFailure::Rejected => {
                        info!("{} did not answer; skipping it", addr);
                    }
                    TargetAfterFailure::Abandoned => {
                        info!("{} is not answering; searching for a speaker again", addr);
                    }
                }
                self.schedule_retry(now);
            }
            Event::Disconnected { addr, reason, .. } => {
                info!("disconnected from {}: {}", addr, reason);
                // A peer that refused the stored key disconnects with one of
                // these reasons, often without a failed `Authentication
                // Complete`: the flash record would fail the same way next
                // boot, so forget it here too.
                if *reason == Status::AUTHENTICATION_FAILURE
                    || *reason == Status::PIN_OR_KEY_MISSING
                {
                    self.security.clear_link_key();
                    self.pending_bond = None;
                    self.forget_bond = true;
                }
                self.security.reset();
                self.connected = None;
                self.schedule_retry(now);
            }
            Event::AuthenticationComplete {
                addr,
                status: result,
                ..
            } => {
                // A stored key the peer no longer accepts would otherwise fail
                // authentication on every attempt: drop it so the next try
                // pairs afresh instead of paging into a dead bond.
                if !result.is_success() {
                    warn!("authentication with {} failed: {}", addr, result);
                    self.security.clear_link_key();
                    // The same key would be restored from flash on the next
                    // boot and fail the same way: erase the record once the
                    // link is quiet so the next attempt pairs afresh.
                    self.pending_bond = None;
                    self.forget_bond = true;
                }
            }
            Event::PairingRequest { addr } => {
                if self.is_our_peer(*addr) {
                    info!("pairing: accepting request from {}", addr);
                    self.security.accept_pairing(*addr);
                } else {
                    info!("pairing: refusing request from unknown {}", addr);
                    self.security
                        .reject_pairing(*addr, Status::PAIRING_NOT_ALLOWED);
                }
                return;
            }
            // Only the peer this link chose is worth remembering: a stray
            // pairing from another device must not replace the speaker's bond.
            Event::LinkKeyNotification { addr, key, .. } if self.is_our_peer(*addr) => {
                info!("bond: link key received for {}, storing when idle", addr);
                self.pending_bond = Some((*addr, *key));
            }
            Event::LinkKeyNotification { addr, .. } => {
                info!("bond: ignoring the link key for unknown {}", addr);
            }
            _ => {}
        }

        // The security manager answers the controller's pairing prompts.
        if let Some(notice) = self.security.handle_event(event) {
            debug!("security: {:?}", defmt::Debug2Format(&notice));
        }
    }

    /// Drives paging and discovery.
    pub fn service(&mut self, now: Instant, stack: &mut DefaultStack) {
        self.security.service(now, stack);

        self.drop_links(stack);

        if !self.ready {
            return;
        }

        self.answer_incoming(stack);

        match self.stage {
            Stage::Idle => {
                if let Some(at) = self.retry_at
                    && !Instant::reached(now, at)
                {
                    return;
                }
                self.retry_at = None;
                match self.policy.target() {
                    Some(addr) => self.page(now, stack, addr),
                    None => self.inquire(now, stack),
                }
            }
            Stage::Discovering => {
                if let Some(addr) = self.discovered.take() {
                    self.policy.candidate(addr);
                    let _ = stack.cancel_inquiry();
                    self.page(now, stack, addr);
                }
            }
            Stage::Connecting | Stage::Connected => {}
        }
    }

    /// Gives up on the current peer after its stream could not be set up.
    ///
    /// Called by the application when the A2DP facade reports a terminal
    /// error: the speaker stays connected but refuses the stream, so the link
    /// is dropped and the search starts over with a different device.
    pub fn on_profile_failure(&mut self, now: Instant) {
        let Some((handle, addr)) = self.connected else {
            return;
        };
        warn!("{} refused the audio stream; trying another device", addr);
        self.policy.reject(addr);
        self.connected = None;
        self.stage = Stage::Idle;
        self.drop_link = Some(handle);
        self.schedule_retry(now);
    }

    /// Returns the next deadline: when the next attempt may start.
    pub fn next_deadline(&self) -> Option<Instant> {
        match self.stage {
            Stage::Idle => self.retry_at,
            _ => None,
        }
    }

    /// Persists a freshly generated link key once the link is quiet.
    ///
    /// Writing flash stalls the core for tens of milliseconds with interrupts
    /// off, so it is deferred out of the event path and only done while no
    /// stream is playing. The same pass erases a stored key the peer rejected,
    /// so a stale bond does not survive a reboot.
    pub fn flush_bond(&mut self, streaming: bool) {
        if streaming {
            return;
        }
        if core::mem::take(&mut self.forget_bond) {
            match self.bonds.clear() {
                Ok(()) => info!("bond: erased; the next connection pairs afresh"),
                Err(error) => {
                    warn!("bond: erasing the stored link key failed: {}", error);
                    self.forget_bond = true;
                }
            }
        }

        let Some((addr, key)) = self.pending_bond else {
            return;
        };
        match self.bonds.save(addr, key) {
            Ok(()) => {
                info!("bond: link key stored for {}", addr);
                self.policy.bonded_to(addr);
                self.pending_bond = None;
            }
            Err(error) => warn!("bond: storing the link key failed: {}", error),
        }
    }

    /// Tears down a link the application no longer wants.
    ///
    /// A failed `Disconnect` can leave the link up, so the handle is kept until
    /// the controller confirms the teardown or reports the link gone.
    /// Forgetting it here would let a phantom link keep a connection slot and
    /// the application page another device as if nothing were wrong.
    fn drop_links(&mut self, stack: &mut DefaultStack) {
        let Some(handle) = self.drop_link else {
            return;
        };
        match stack.disconnect(handle, Status::SUCCESS) {
            // Queued, or already in flight: `Disconnected` clears the entry.
            Ok(()) | Err(CoreError::WouldBlock) => {}
            // The link is already gone, so there is nothing left to tear down.
            Err(CoreError::NotFound) => self.drop_link = None,
            Err(error) => debug!("disconnect of {} failed: {}; retrying", handle, error),
        }
    }

    /// Accepts or refuses a pending inbound connection request.
    fn answer_incoming(&mut self, stack: &mut DefaultStack) {
        let Some((addr, accept)) = self.incoming.take() else {
            return;
        };
        let result = if accept {
            stack.accept_connection(addr, ACCEPT_ROLE)
        } else {
            stack.reject_connection(addr, REJECT_REASON)
        };
        match result {
            Ok(()) => {}
            // The request expired before it could be answered; nothing to do.
            Err(CoreError::NotFound) => {}
            Err(error) => warn!("answering the link request from {} failed: {}", addr, error),
        }
    }

    /// Records an inbound link request for [`Link::service`] to answer.
    ///
    /// The stack reports the request here instead of accepting it, so the link
    /// only ever lets in the speaker it bonded with (or is paging); a phone, a
    /// re-paired speaker's old peer, or anything else nearby is refused.
    fn on_incoming(&mut self, addr: BdAddr, cod: ClassOfDevice) {
        let accept = self.policy.is_known(addr);
        if accept {
            info!("incoming link from {} ({}), accepting", addr, cod);
        } else {
            info!(
                "incoming link from {} ({}), refusing: not the bonded speaker",
                addr, cod
            );
        }
        self.incoming = Some((addr, accept));
    }

    /// Records a device the running inquiry reported.
    ///
    /// Every result is logged, including the ones that are skipped: when a
    /// speaker cannot be found, the log has to say why.
    fn on_discovered(&mut self, info: bt_classic_core::gap::DeviceInfo<'_>) {
        if self.stage != Stage::Discovering {
            return;
        }

        let name = info.name.unwrap_or("<unnamed>");
        info!(
            "inquiry: {} ({}, {})",
            info.addr, name, info.class_of_device
        );

        // The bonded speaker wins over a candidate that answered first, so a
        // room with several speakers does not silently switch devices.
        if self.policy.bonded() == Some(info.addr) {
            if self.discovered != Some(info.addr) {
                info!("inquiry: found the bonded speaker {}", info.addr);
            }
            self.discovered = Some(info.addr);
            return;
        }
        if self.discovered.is_some() {
            return;
        }
        if self.policy.blacklisted(info.addr) {
            info!("inquiry: skipping {}: rejected earlier", info.addr);
            return;
        }
        if !is_audio_sink(info.class_of_device) {
            info!(
                "inquiry: skipping {}: it does not advertise audio rendering",
                info.addr
            );
            return;
        }
        self.discovered = Some(info.addr);
    }

    /// Pages `addr`.
    fn page(&mut self, now: Instant, stack: &mut DefaultStack, addr: BdAddr) {
        info!("paging {}", addr);
        self.stage = Stage::Connecting;
        if let Err(error) = stack.connect(now, addr) {
            warn!("paging {} failed: {}", addr, error);
            self.schedule_retry(now);
        }
    }

    /// Starts an inquiry for a nearby audio sink.
    fn inquire(&mut self, now: Instant, stack: &mut DefaultStack) {
        info!("inquiry: looking for an audio sink");
        self.stage = Stage::Discovering;
        self.discovered = None;
        let params = InquiryParams::new(InquiryAccessCode::GIAC, INQUIRY_DURATION, 0);
        if let Err(error) = stack.start_inquiry(now, params) {
            warn!("inquiry failed: {}", error);
            self.schedule_retry(now);
        }
    }

    /// Returns to `Idle` and books the next attempt.
    fn schedule_retry(&mut self, now: Instant) {
        self.stage = Stage::Idle;
        self.discovered = None;
        self.retry_at = Some(now.wrapping_add(RETRY_DELAY));
    }

    /// Returns whether `addr` is the peer this link is working with.
    fn is_our_peer(&self, addr: BdAddr) -> bool {
        self.policy.is_known(addr) || self.connected.is_some_and(|(_, peer)| peer == addr)
    }
}
