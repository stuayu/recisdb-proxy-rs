//! Web API endpoints for monitoring and configuration.
//!
//! docs/SYSTEM_REVIEW_2026-07.md Phase 8 (M3): this used to be a single
//! ~2950-line `api.rs`. It is now split into domain submodules purely for
//! readability — every handler and public type is re-exported here so
//! `web/mod.rs`'s routes (`api::get_tuners`, etc.) and any other caller
//! keep working unchanged.

mod alerts;
mod bndp_tokens;
mod bondrivers;
mod channels;
mod client_view;
mod clients;
mod configs;
mod epg;
mod epg_events;
mod error;
mod logs;
mod nodes;
mod programs;
mod service;
mod statics;
mod system_metrics;
mod tuners;
mod update;

pub use bndp_tokens::*;
pub use alerts::*;
pub use bondrivers::*;
pub use channels::*;
pub use client_view::*;
pub use clients::*;
pub use configs::*;
pub use epg::*;
pub use epg_events::*;
pub use error::*;
pub use logs::*;
pub use nodes::*;
pub use programs::*;
pub use service::*;
pub use statics::*;
pub use system_metrics::*;
pub use tuners::*;
pub use update::*;

/// Deserialize a present field (including `null`) as `Some(..)`.
///
/// Plain serde maps `null` on an `Option<Option<T>>` field to the outer `None`,
/// which reads as "leave unchanged" and makes a clear request a silent no-op.
/// Use it with `#[serde(default, deserialize_with = "deserialize_present")]`:
/// absent = `None` (unchanged), `null` = `Some(None)` (clear), value = `Some(Some(v))`.
pub(crate) fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize<'de>>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod present_field_tests {
    use super::channels::{BatchUpdateItem, UpdateChannelRequest};
    use super::configs::UpdateEncodeProfileRequest;

    #[test]
    fn encode_profile_fields_distinguish_omitted_null_and_value() {
        let omitted: UpdateEncodeProfileRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.target_bitrate, None);
        assert_eq!(omitted.extra_args, None);

        let cleared: UpdateEncodeProfileRequest =
            serde_json::from_str(r#"{"target_bitrate":null,"extra_args":null}"#).unwrap();
        assert_eq!(cleared.target_bitrate, Some(None));
        assert_eq!(cleared.extra_args, Some(None));

        let set: UpdateEncodeProfileRequest =
            serde_json::from_str(r#"{"target_bitrate":4000,"extra_args":"-x"}"#).unwrap();
        assert_eq!(set.target_bitrate, Some(Some(4000)));
        assert_eq!(set.extra_args, Some(Some("-x".to_string())));
    }

    #[test]
    fn channel_update_fields_distinguish_omitted_null_and_value() {
        let omitted: UpdateChannelRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.bon_space, None);
        assert_eq!(omitted.bon_channel, None);

        let cleared: UpdateChannelRequest =
            serde_json::from_str(r#"{"bon_space":null,"bon_channel":null}"#).unwrap();
        assert_eq!(cleared.bon_space, Some(None));
        assert_eq!(cleared.bon_channel, Some(None));

        // 0 is a real BonDriver space/channel number, not "unset".
        let zero: UpdateChannelRequest =
            serde_json::from_str(r#"{"bon_space":0,"bon_channel":3}"#).unwrap();
        assert_eq!(zero.bon_space, Some(Some(0)));
        assert_eq!(zero.bon_channel, Some(Some(3)));
    }

    #[test]
    fn batch_item_fields_distinguish_omitted_null_and_value() {
        let omitted: BatchUpdateItem = serde_json::from_str(r#"{"id":1}"#).unwrap();
        assert_eq!(omitted.bon_space, None);
        assert_eq!(omitted.bon_channel, None);

        let cleared: BatchUpdateItem =
            serde_json::from_str(r#"{"id":1,"bon_space":null,"bon_channel":null}"#).unwrap();
        assert_eq!(cleared.bon_space, Some(None));
        assert_eq!(cleared.bon_channel, Some(None));
    }
}
