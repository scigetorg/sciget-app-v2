//! Opt-in anonymous PostHog telemetry with strict property allowlisting.

use std::collections::BTreeMap;

use sciget_core::TelemetryConsent;
use serde::Serialize;

const ALLOWED_KEYS: &[&str] = &[
    "app_version",
    "platform",
    "arch",
    "engine",
    "mini_app_id",
    "outcome",
    "gpu_mode",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TelemetryEvent {
    pub event: String,
    pub distinct_id: String,
    pub properties: BTreeMap<String, String>,
}

/// Builds an allowlisted telemetry payload only when consent is explicitly `On`.
/// Rejects URLs, file paths, tokens, environment values, and any non-allowlisted key.
pub fn build_telemetry_event(
    consent: TelemetryConsent,
    distinct_id: &str,
    event_name: &str,
    raw_props: &[(&str, &str)],
) -> Option<TelemetryEvent> {
    if consent != TelemetryConsent::On {
        return None;
    }
    let mut properties = BTreeMap::new();
    for &(k, v) in raw_props {
        if ALLOWED_KEYS.contains(&k) {
            properties.insert(k.to_owned(), v.to_owned());
        }
    }
    Some(TelemetryEvent {
        event: event_name.to_owned(),
        distinct_id: distinct_id.to_owned(),
        properties,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_telemetry_unless_explicitly_opted_in_and_strips_disallowed_keys() {
        assert!(build_telemetry_event(
            TelemetryConsent::Unset,
            "anon-1",
            "session_started",
            &[("engine", "builtin-vm")],
        )
        .is_none());

        assert!(build_telemetry_event(
            TelemetryConsent::Off,
            "anon-1",
            "session_started",
            &[("engine", "builtin-vm")],
        )
        .is_none());

        let ev = build_telemetry_event(
            TelemetryConsent::On,
            "anon-1",
            "session_started",
            &[
                ("engine", "builtin-vm"),
                ("mini_app_id", "neurodesk"),
                ("jupyter_token", "SECRET"),
                ("storage_path", "/Users/alice/secret"),
            ],
        )
        .unwrap();
        assert_eq!(ev.properties.len(), 2);
        assert!(!ev.properties.contains_key("jupyter_token"));
        assert!(!ev.properties.contains_key("storage_path"));
    }
}
