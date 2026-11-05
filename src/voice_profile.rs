//! The HFP-preferred, HSP-fallback discovery policy.
//!
//! A voice link is established over HFP when the peer has a Hands-Free record
//! and over HSP when it does not. The combined Audio Gateway can listen for
//! either profile at the same time, but it can only *initiate* one service
//! discovery at a time, so this state machine decides which record to look for
//! and when to give up.
//!
//! The state machine is pure: the caller reports “the profile I asked for was
//! not found” and “an SLC is up”, and [`VoiceDiscovery::next_step`] returns the
//! profile to search for exactly once per step. It never retries a failed
//! discovery by itself, which keeps a peer without a voice profile from being
//! searched on every service pass.

/// The voice profile that carries a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceProfile {
    /// Hands-Free Profile.
    Hfp,
    /// Headset Profile, the fallback.
    Hsp,
}

impl VoiceProfile {
    /// The name used in the log.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hfp => "HFP",
            Self::Hsp => "HSP",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Nothing requested yet.
    Idle,
    /// HFP should be discovered on the next service pass.
    StartHfp,
    /// HFP discovery is in flight.
    AwaitHfp,
    /// HSP should be discovered on the next service pass.
    StartHsp,
    /// HSP discovery is in flight.
    AwaitHsp,
    /// A voice profile is connected.
    Found(VoiceProfile),
    /// Neither profile is available on this peer.
    Unavailable,
}

/// Tracks the HFP-preferred, HSP-fallback discovery of a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceDiscovery {
    state: State,
}

impl VoiceDiscovery {
    /// Creates an idle discovery.
    #[must_use]
    pub const fn new() -> Self {
        Self { state: State::Idle }
    }

    /// Starts the search from the beginning.
    ///
    /// The profile itself is returned by the next [`Self::next_step`] call,
    /// which keeps “start searching” and “connect to the peer” separate. A
    /// start after an SLC is already connected is ignored, so a late prewarm
    /// cannot discard a profile the peer opened itself.
    pub fn start(&mut self) {
        if self.state == State::Idle {
            self.state = State::StartHfp;
        }
    }

    /// Returns the profile to discover on this service pass, once per step.
    ///
    /// A `None` means the caller has nothing to do: either a discovery is
    /// already in flight, a profile is connected, or the search is over.
    pub fn next_step(&mut self) -> Option<VoiceProfile> {
        match self.state {
            State::StartHfp => {
                self.state = State::AwaitHfp;
                Some(VoiceProfile::Hfp)
            }
            State::StartHsp => {
                self.state = State::AwaitHsp;
                Some(VoiceProfile::Hsp)
            }
            _ => None,
        }
    }

    /// Reports that `profile` has no usable record.
    ///
    /// HFP falls back to HSP; a missing HSP record ends the search. A report
    /// for a profile that is not the one in flight (for example a late HFP
    /// error after the search already moved on to HSP) is ignored, so a stale
    /// event cannot end a valid search.
    pub fn not_found(&mut self, profile: VoiceProfile) {
        self.state = match (self.state, profile) {
            (State::AwaitHfp, VoiceProfile::Hfp) => State::StartHsp,
            (State::AwaitHsp, VoiceProfile::Hsp) => State::Unavailable,
            (other, _) => other,
        };
    }

    /// Reports that the discovery step for `profile` could not even start.
    ///
    /// This is the same fallback as [`Self::not_found`]: the peer is not
    /// searched for the same profile again.
    pub fn step_failed(&mut self, profile: VoiceProfile) {
        self.not_found(profile);
    }

    /// Returns the profile whose discovery is currently in flight.
    ///
    /// Used to report which record was missing. It is `None` between steps
    /// and once a profile is connected or the search is over.
    #[must_use]
    pub const fn pending(&self) -> Option<VoiceProfile> {
        match self.state {
            State::AwaitHfp => Some(VoiceProfile::Hfp),
            State::AwaitHsp => Some(VoiceProfile::Hsp),
            _ => None,
        }
    }

    /// Reports that an SLC is up, whichever side opened it.
    pub fn connected(&mut self, profile: VoiceProfile) {
        self.state = State::Found(profile);
    }

    /// Returns the connected voice profile, if any.
    ///
    /// The call service tracks the open SLC separately, so this accessor is
    /// currently exercised by the host tests and is the natural query for the
    /// M2 mode gate.
    #[allow(dead_code)]
    #[must_use]
    pub const fn profile(&self) -> Option<VoiceProfile> {
        match self.state {
            State::Found(profile) => Some(profile),
            _ => None,
        }
    }

    /// Forgets everything, for example when the ACL link goes away.
    pub fn reset(&mut self) {
        self.state = State::Idle;
    }
}

impl Default for VoiceDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hfp_is_preferred_and_found() {
        let mut discovery = VoiceDiscovery::new();
        discovery.start();
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hfp));
        // The step is only handed out once.
        assert_eq!(discovery.next_step(), None);
        discovery.connected(VoiceProfile::Hfp);
        assert_eq!(discovery.profile(), Some(VoiceProfile::Hfp));
        assert_eq!(discovery.next_step(), None);
    }

    #[test]
    fn a_missing_hfp_record_falls_back_to_hsp() {
        let mut discovery = VoiceDiscovery::new();
        discovery.start();
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hfp));
        assert_eq!(discovery.pending(), Some(VoiceProfile::Hfp));
        discovery.not_found(VoiceProfile::Hfp);
        assert_eq!(discovery.pending(), None);
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hsp));
        assert_eq!(discovery.pending(), Some(VoiceProfile::Hsp));
        assert_eq!(discovery.next_step(), None);
        discovery.connected(VoiceProfile::Hsp);
        assert_eq!(discovery.profile(), Some(VoiceProfile::Hsp));
    }

    #[test]
    fn a_missing_hsp_record_ends_the_search_without_spam() {
        let mut discovery = VoiceDiscovery::new();
        discovery.start();
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hfp));
        discovery.not_found(VoiceProfile::Hfp);
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hsp));
        discovery.not_found(VoiceProfile::Hsp);
        assert_eq!(discovery.profile(), None);
        assert_eq!(discovery.pending(), None);
        // No further attempts, no matter how often the service pass runs.
        for _ in 0..10 {
            assert_eq!(discovery.next_step(), None);
        }
    }

    #[test]
    fn a_step_that_cannot_start_uses_the_same_fallback() {
        let mut discovery = VoiceDiscovery::new();
        discovery.start();
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hfp));
        discovery.step_failed(VoiceProfile::Hfp);
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hsp));
    }

    #[test]
    fn an_inbound_slc_cancels_the_pending_search() {
        let mut discovery = VoiceDiscovery::new();
        discovery.start();
        discovery.connected(VoiceProfile::Hsp);
        assert_eq!(discovery.profile(), Some(VoiceProfile::Hsp));
        assert_eq!(discovery.next_step(), None);
        // A late HFP error after the search found HSP changes nothing.
        discovery.not_found(VoiceProfile::Hfp);
        assert_eq!(discovery.profile(), Some(VoiceProfile::Hsp));
        assert_eq!(discovery.pending(), None);
    }

    #[test]
    fn a_late_start_does_not_discard_an_inbound_slc() {
        let mut discovery = VoiceDiscovery::new();
        discovery.connected(VoiceProfile::Hsp);
        discovery.start();
        assert_eq!(discovery.profile(), Some(VoiceProfile::Hsp));
        assert_eq!(discovery.next_step(), None);
    }

    #[test]
    fn reset_starts_over() {
        let mut discovery = VoiceDiscovery::new();
        discovery.start();
        discovery.next_step();
        discovery.not_found(VoiceProfile::Hfp);
        discovery.next_step();
        discovery.not_found(VoiceProfile::Hsp);
        assert_eq!(discovery.profile(), None);
        assert_eq!(discovery.pending(), None);

        discovery.reset();
        assert_eq!(discovery.profile(), None);
        assert_eq!(discovery.pending(), None);
        discovery.start();
        assert_eq!(discovery.next_step(), Some(VoiceProfile::Hfp));
    }
}
