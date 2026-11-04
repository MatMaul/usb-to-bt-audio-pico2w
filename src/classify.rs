//! How an A2DP setup failure is classified for the peer.
//!
//! The link keeps a peer that might work later and looks for another device
//! when it will not. Everything here is a pure function over the profile error,
//! so the rules are tested on the host; see `host-tests`.

use bt_classic_a2dp::Error as A2dpError;
use bt_classic_a2dp::avdtp::ProtocolError;

/// Returns whether `error` means the peer cannot carry a stream at all.
///
/// A sink with no SBC endpoint, capabilities that do not intersect ours, or a
/// configuration it rejects on principle will not behave differently on a
/// retry, so the link is better off looking for another device. Timeouts,
/// transport errors, and a busy peer may clear up and are retried in place.
pub fn is_permanent(error: A2dpError) -> bool {
    match error {
        A2dpError::NotFound
        | A2dpError::Sbc(_)
        | A2dpError::Unsupported
        | A2dpError::InvalidParameter => true,
        // A reject is only final when the peer objects to the configuration
        // itself. A SEP that is in use, a stale endpoint identifier, or a
        // momentarily wrong stream state all clear up, and treating them as
        // final would blacklist a working speaker until the next boot.
        A2dpError::Rejected(code) => matches!(
            code,
            ProtocolError::BadServiceCategory
                | ProtocolError::BadPayloadFormat
                | ProtocolError::NotSupportedCommand
                | ProtocolError::InvalidCapabilities
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_failures_are_permanent() {
        assert!(is_permanent(A2dpError::NotFound));
        assert!(is_permanent(A2dpError::Unsupported));
        assert!(is_permanent(A2dpError::InvalidParameter));
        assert!(is_permanent(A2dpError::Rejected(
            ProtocolError::BadServiceCategory
        )));
        assert!(is_permanent(A2dpError::Rejected(
            ProtocolError::InvalidCapabilities
        )));
        assert!(is_permanent(A2dpError::Rejected(
            ProtocolError::BadPayloadFormat
        )));
        assert!(is_permanent(A2dpError::Rejected(
            ProtocolError::NotSupportedCommand
        )));
    }

    #[test]
    fn a_busy_or_stale_peer_is_retried_in_place() {
        assert!(!is_permanent(A2dpError::Rejected(ProtocolError::SepInUse)));
        assert!(!is_permanent(A2dpError::Rejected(ProtocolError::BadState)));
        assert!(!is_permanent(A2dpError::Rejected(
            ProtocolError::BadAcpSeid
        )));
        assert!(!is_permanent(A2dpError::Rejected(
            ProtocolError::CodecSpecific(0xC0)
        )));
    }

    #[test]
    fn transport_and_resource_failures_are_transient() {
        assert!(!is_permanent(A2dpError::Timeout));
        assert!(!is_permanent(A2dpError::NoResources));
        assert!(!is_permanent(A2dpError::WouldBlock));
        assert!(!is_permanent(A2dpError::UnexpectedState));
        assert!(!is_permanent(A2dpError::InsufficientSecurity));
    }
}
