//! The voice-profile configuration shared by the firmware and the host tests.
//!
//! The board is an Audio Gateway for both HFP and HSP. Each profile owns an
//! RFCOMM server channel, and the SDP records must advertise the same channels,
//! feature mask, and version the runtime facades use. Keeping the constants and
//! the config constructors in one hardware-free module lets a host test compare
//! them, which is the only way to catch an SDP/runtime mismatch before a headset
//! notices it.
//!
//! The controller initialization routes synchronous audio over the HCI
//! transport (`StackConfig::sco_over_hci`). The CYW43439 defaults that audio to
//! its PCM/I2S interface, which is not wired on the Pico W, so without the
//! vendor routing command it acknowledges a synchronous setup with a success
//! `Command Status` and then never reports the link. The board log shows the
//! routing command (`0xFC1C`) accepted during initialization, so the wideband
//! path uses the enhanced eSCO setup that the reference capture uses.
//!
//! The SDP values, the runtime config, and `with_wideband` must move together;
//! a host test asserts it.

use bt_classic_core::{SecurityRequirements, ServiceRecord};
use bt_classic_hfp::{HfpConfig, HspConfig};

/// The RFCOMM server channel for the HFP Audio Gateway.
pub const HFP_SERVER_CHANNEL: u8 = 3;

/// The RFCOMM server channel for the HSP Audio Gateway.
///
/// HFP and HSP share one RFCOMM multiplexer and are distinguished by channel,
/// so the two values must differ.
pub const HSP_SERVER_CHANNEL: u8 = 4;

/// The HFP Audio Gateway feature mask, matching [`hfp_config`].
///
/// This is `HfpConfig::audio_gateway(HFP_SERVER_CHANNEL)
/// .with_wideband(true).ag_features()`: the default features plus the mSBC
/// codec-negotiation bits.
pub const HFP_AG_FEATURES: u16 = 0x0beb;

/// The advertised HFP version, matching [`hfp_config`].
///
/// `0x0106` is HFP 1.6, the version that advertises mSBC support.
pub const HFP_AG_VERSION: u16 = 0x0106;

/// The HFP Audio Gateway service record.
pub static HFP_AG_RECORD: [ServiceRecord; 1] =
    *bt_classic_hfp::hfp_audio_gateway_record!(HFP_SERVER_CHANNEL, HFP_AG_FEATURES, HFP_AG_VERSION);

/// The HSP Audio Gateway service record.
pub static HSP_AG_RECORD: [ServiceRecord; 1] =
    *bt_classic_hfp::hsp_audio_gateway_record!(HSP_SERVER_CHANNEL);

/// The runtime HFP Audio Gateway configuration.
///
/// The SDP feature mask and version in [`HFP_AG_RECORD`] must match this value;
/// a host test asserts it.
#[must_use]
pub fn hfp_config() -> HfpConfig {
    let mut config = HfpConfig::audio_gateway(HFP_SERVER_CHANNEL).with_wideband(true);
    // The voice SLC is gated exactly like A2DP: a headset that opens RFCOMM
    // before authentication is told to authenticate first.
    config.security = Some(SecurityRequirements::authenticated());
    config
}

/// The runtime HSP Audio Gateway configuration.
#[must_use]
pub fn hsp_config() -> HspConfig {
    let mut config = HspConfig::audio_gateway(HSP_SERVER_CHANNEL);
    config.security = Some(SecurityRequirements::authenticated());
    config
}

#[cfg(test)]
mod tests {
    use bt_classic_core::sdp::Value;
    use bt_classic_hfp::hfp::sdp::SUPPORTED_FEATURES;

    use super::*;

    #[test]
    fn the_hfp_record_matches_the_runtime_config() {
        let config = hfp_config();
        assert_eq!(config.server_channel, HFP_SERVER_CHANNEL);
        assert_eq!(config.ag_features(), HFP_AG_FEATURES);
        assert_eq!(config.profile_version(), HFP_AG_VERSION);
        assert!(config.codecs.cvsd, "CVSD is the fallback");
        assert!(config.codecs.msbc, "mSBC is what the Bose QC35 II accepts");
        assert!(config.accept_sco, "the AG must accept SCO");
    }

    #[test]
    fn the_hfp_record_advertises_the_runtime_features() {
        let record = &HFP_AG_RECORD[0];
        assert_eq!(
            record
                .attribute(SUPPORTED_FEATURES)
                .map(|attribute| attribute.value),
            Some(Value::Uint16(HFP_AG_FEATURES))
        );
    }

    #[test]
    fn the_msbc_link_uses_the_enhanced_setup_command() {
        let config = hfp_config();
        assert!(
            config.sco_msbc.esco.is_some(),
            "mSBC uses transparent eSCO, the setup the reference capture uses"
        );
    }

    #[test]
    fn the_profiles_use_distinct_channels_and_authenticated_links() {
        assert_ne!(HFP_SERVER_CHANNEL, HSP_SERVER_CHANNEL);
        assert_eq!(hsp_config().server_channel, HSP_SERVER_CHANNEL);
        assert!(hsp_config().accept_sco);
        assert_eq!(
            hfp_config().security,
            Some(SecurityRequirements::authenticated())
        );
        assert_eq!(
            hsp_config().security,
            Some(SecurityRequirements::authenticated())
        );
    }

    #[test]
    fn the_records_have_their_own_handles() {
        assert_eq!(
            HFP_AG_RECORD[0].handle,
            bt_classic_hfp::hfp::sdp::AUDIO_GATEWAY_HANDLE
        );
        assert_eq!(
            HSP_AG_RECORD[0].handle,
            bt_classic_hfp::hsp::sdp::AUDIO_GATEWAY_HANDLE
        );
        assert_ne!(HFP_AG_RECORD[0].handle, HSP_AG_RECORD[0].handle);
        assert_ne!(
            HFP_AG_RECORD[0].handle,
            bt_classic_a2dp::AUDIO_SOURCE_RECORD.handle
        );
    }
}
