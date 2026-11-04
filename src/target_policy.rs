//! Which peer the link is working with, and which peers it has given up on.
//!
//! [`TargetPolicy`] is the decision state behind the link: the address to page,
//! the bond it came from, the addresses an inquiry must skip after a failure,
//! and when to stop insisting on a stored speaker that is no longer reachable.
//! It touches no stack and no hardware, so the rules are tested on the host; see
//! `host-tests`.

use bt_classic_core::{BdAddr, ClassOfDevice};

/// How many recently rejected addresses to skip while searching.
pub const BLACKLIST: usize = 4;

/// How many consecutive page failures a trusted target tolerates before the
/// link falls back to discovery.
///
/// One attempt costs the page timeout (10.24 s) plus the link's five-second
/// retry delay, so this is about a minute of a speaker being away. The bond
/// survives the fallback, and the link resumes paging it when an inquiry finds
/// nothing, so a speaker that is simply not discoverable is still reached.
pub const TRUSTED_GIVE_UP: u8 = 4;

/// The Major Device Class of the Audio/Video category.
const MAJOR_AUDIO_VIDEO: u32 = 0x04;

/// Major Service Class bits that mark a device as playing audio.
///
/// The Core Spec puts Rendering at bit 16 (`0x01_0000`) and Audio at bit 19
/// (`0x08_0000`). Real speakers and headsets are inconsistent and very commonly
/// advertise bits 18 and 21 instead (this project's sibling sink included), so
/// those are accepted too: paging a device that turns out not to be a sink
/// costs one AVDTP discovery, while filtering out a working speaker leaves the
/// board searching forever.
const SERVICE_AUDIO: u32 = (1 << 16) | (1 << 18) | (1 << 19) | (1 << 21);

/// What a failed page did to the target.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TargetAfterFailure {
    /// The address is still the target; try it again later.
    Keep,
    /// A candidate from an inquiry did not answer; it is blacklisted.
    Rejected,
    /// The stored speaker stopped answering; the link searches again.
    Abandoned,
}

/// The target address, the bond behind it, and the reject list.
pub struct TargetPolicy {
    /// The bonded speaker. Kept even after the link stops targeting it, so an
    /// inbound reconnection is still recognized.
    bonded: Option<BdAddr>,
    /// The address to page; `None` means "search for one".
    target: Option<BdAddr>,
    /// Whether `target` came from the bond or a previous link, so a failed page
    /// keeps it instead of looking for another device.
    trusted: bool,
    /// Consecutive page failures against a trusted target.
    failures: u8,
    /// Addresses to skip while searching, newest first.
    blacklist: [Option<BdAddr>; BLACKLIST],
}

impl TargetPolicy {
    /// Creates the policy from the stored bond, if any.
    pub const fn new(bonded: Option<BdAddr>) -> Self {
        Self {
            bonded,
            target: bonded,
            trusted: bonded.is_some(),
            failures: 0,
            blacklist: [None; BLACKLIST],
        }
    }

    /// Returns the address to page, or `None` to run an inquiry.
    pub const fn target(&self) -> Option<BdAddr> {
        self.target
    }

    /// Returns the bonded speaker, even when it is not the current target.
    pub const fn bonded(&self) -> Option<BdAddr> {
        self.bonded
    }

    /// Returns whether `addr` is the peer this link is working with or bonded
    /// to, which is what makes an inbound link acceptable.
    pub fn is_known(&self, addr: BdAddr) -> bool {
        self.bonded == Some(addr) || self.target == Some(addr)
    }

    /// Records a device the running inquiry reported.
    pub fn candidate(&mut self, addr: BdAddr) {
        self.target = Some(addr);
        self.trusted = false;
        self.failures = 0;
    }

    /// Records an established link.
    pub fn connected(&mut self, addr: BdAddr) {
        self.target = Some(addr);
        self.trusted = true;
        self.failures = 0;
    }

    /// Records a freshly stored bond.
    pub fn bonded_to(&mut self, addr: BdAddr) {
        self.bonded = Some(addr);
        self.connected(addr);
    }

    /// Records a failed page and reports what happened to the target.
    pub fn connection_failed(&mut self, addr: BdAddr) -> TargetAfterFailure {
        if self.target != Some(addr) {
            return TargetAfterFailure::Keep;
        }
        if !self.trusted {
            self.reject(addr);
            return TargetAfterFailure::Rejected;
        }

        self.failures = self.failures.saturating_add(1);
        if self.failures < TRUSTED_GIVE_UP {
            return TargetAfterFailure::Keep;
        }

        // Stop insisting on the stored address, but keep the bond: the speaker
        // is found again by inquiry if it returns.
        self.target = None;
        self.trusted = false;
        self.failures = 0;
        TargetAfterFailure::Abandoned
    }

    /// Forgets `addr` as the target and refuses to pick it in an inquiry.
    pub fn reject(&mut self, addr: BdAddr) {
        if !self.blacklist.contains(&Some(addr)) {
            // Keep the newest entry and drop the oldest.
            self.blacklist.rotate_right(1);
            self.blacklist[0] = Some(addr);
        }
        if self.target == Some(addr) {
            self.target = None;
            self.trusted = false;
            self.failures = 0;
        }
    }

    /// Returns whether `addr` was recently rejected.
    pub fn blacklisted(&self, addr: BdAddr) -> bool {
        self.blacklist.contains(&Some(addr))
    }

    /// Returns to paging the bonded speaker after an inquiry found nothing.
    ///
    /// A headset only answers inquiries in pairing mode, so a bonded speaker
    /// that an inquiry does not report is still reachable by paging. Without
    /// this the link would inquire for the rest of the boot and never page the
    /// speaker again once it has given up on the stored address. Returns
    /// whether the bond is the target again.
    pub fn resume_bond(&mut self) -> bool {
        let Some(bonded) = self.bonded else {
            return false;
        };
        // The inquiry owns the decision while it has a candidate or a device
        // is being paged, and a speaker the link rejected stays rejected until
        // the next boot.
        if self.target.is_some() || self.blacklisted(bonded) {
            return false;
        }

        self.target = Some(bonded);
        self.trusted = true;
        self.failures = 0;
        true
    }
}

/// Returns whether `cod` describes a device that renders audio.
///
/// Speakers, headphones, and car kits advertise the Audio/Video major device
/// class together with an audio service bit. Media players and phones announce
/// a different major class, so this keeps the inquiry from picking another
/// source. A device that passes but turns out not to offer an A2DP sink fails
/// AVDTP endpoint discovery and is skipped by the link.
pub fn is_audio_sink(cod: ClassOfDevice) -> bool {
    let raw = cod.raw();
    (raw >> 8) & 0x1f == MAJOR_AUDIO_VIDEO && raw & SERVICE_AUDIO != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(last: u8) -> BdAddr {
        BdAddr::new([0, 0, 0, 0, 0, last])
    }

    #[test]
    fn a_bond_starts_trusted() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        assert_eq!(policy.target(), Some(addr(1)));
        assert_eq!(policy.bonded(), Some(addr(1)));
        assert!(policy.is_known(addr(1)));
        assert!(!policy.is_known(addr(2)));
        assert_eq!(policy.connection_failed(addr(1)), TargetAfterFailure::Keep);
    }

    #[test]
    fn a_bonded_speaker_that_never_answers_falls_back_to_discovery() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        for _ in 0..TRUSTED_GIVE_UP - 1 {
            assert_eq!(policy.connection_failed(addr(1)), TargetAfterFailure::Keep);
            assert_eq!(policy.target(), Some(addr(1)));
        }

        assert_eq!(
            policy.connection_failed(addr(1)),
            TargetAfterFailure::Abandoned
        );
        assert_eq!(policy.target(), None);
        // The bond survives, so the speaker can still reconnect inbound and is
        // recognized if the inquiry finds it again.
        assert_eq!(policy.bonded(), Some(addr(1)));
        assert!(policy.is_known(addr(1)));
    }

    #[test]
    fn connecting_resets_the_failure_budget() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        for _ in 0..TRUSTED_GIVE_UP - 1 {
            assert_eq!(policy.connection_failed(addr(1)), TargetAfterFailure::Keep);
        }

        policy.connected(addr(1));
        for _ in 0..TRUSTED_GIVE_UP - 1 {
            assert_eq!(policy.connection_failed(addr(1)), TargetAfterFailure::Keep);
        }
        assert_eq!(policy.target(), Some(addr(1)));
    }

    #[test]
    fn a_candidate_that_does_not_answer_is_blacklisted() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        policy.candidate(addr(2));
        assert_eq!(policy.target(), Some(addr(2)));

        assert_eq!(
            policy.connection_failed(addr(2)),
            TargetAfterFailure::Rejected
        );
        assert_eq!(policy.target(), None);
        assert!(policy.blacklisted(addr(2)));
        // The bond is untouched.
        assert_eq!(policy.bonded(), Some(addr(1)));
    }

    #[test]
    fn a_failure_for_another_address_does_not_touch_the_target() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        assert_eq!(policy.connection_failed(addr(2)), TargetAfterFailure::Keep);
        assert_eq!(policy.target(), Some(addr(1)));
        assert!(!policy.blacklisted(addr(2)));
    }

    #[test]
    fn the_blacklist_keeps_the_newest_entries() {
        let mut policy = TargetPolicy::new(None);
        for last in 0..=BLACKLIST as u8 {
            policy.reject(addr(last));
        }
        assert!(!policy.blacklisted(addr(0)));
        for last in 1..=BLACKLIST as u8 {
            assert!(policy.blacklisted(addr(last)));
        }
    }

    #[test]
    fn a_new_bond_replaces_the_old_peer() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        policy.bonded_to(addr(2));
        assert_eq!(policy.bonded(), Some(addr(2)));
        assert_eq!(policy.target(), Some(addr(2)));
        assert!(policy.is_known(addr(2)));
        assert!(!policy.is_known(addr(1)));
    }

    #[test]
    fn an_inquiry_that_finds_nothing_returns_to_the_bond() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        for _ in 0..TRUSTED_GIVE_UP {
            policy.connection_failed(addr(1));
        }
        assert_eq!(policy.target(), None);

        assert!(policy.resume_bond());
        assert_eq!(policy.target(), Some(addr(1)));
        // Paging the bond is trusted again, so one failure keeps it.
        assert_eq!(policy.connection_failed(addr(1)), TargetAfterFailure::Keep);
        assert_eq!(policy.target(), Some(addr(1)));
    }

    #[test]
    fn a_speaker_the_link_rejected_is_not_resumed() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        policy.reject(addr(1));
        assert!(!policy.resume_bond());
        assert_eq!(policy.target(), None);
    }

    #[test]
    fn resuming_keeps_the_current_target() {
        let mut policy = TargetPolicy::new(Some(addr(1)));
        policy.candidate(addr(2));
        assert!(!policy.resume_bond());
        assert_eq!(policy.target(), Some(addr(2)));

        let mut policy = TargetPolicy::new(None);
        assert!(!policy.resume_bond());
        assert_eq!(policy.target(), None);
    }

    #[test]
    fn audio_renderers_are_recognized() {
        // Audio/Video major class with the bits real speakers advertise,
        // including this project's sibling sink.
        assert!(is_audio_sink(ClassOfDevice::new(0x24_0414)));
        assert!(is_audio_sink(ClassOfDevice::new(0x24_0404)));
        // The spec's Rendering (bit 16) and Audio (bit 19).
        assert!(is_audio_sink(ClassOfDevice::new(0x09_0404)));
        assert!(is_audio_sink(ClassOfDevice::new(0x08_0414)));
        // A phone is not a renderer, whatever its service bits.
        assert!(!is_audio_sink(ClassOfDevice::new(0x5a_020c)));
        // Audio/Video with no audio service class at all.
        assert!(!is_audio_sink(ClassOfDevice::new(0x00_0404)));
        // A printer renders, but is not an audio device.
        assert!(!is_audio_sink(ClassOfDevice::new(0x00_0680)));
    }
}
