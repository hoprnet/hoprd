use std::str::FromStr;

use hopr_lib::config::HostConfig;
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

pub const DEFAULT_API_HOST: &str = "127.0.0.1";
pub const DEFAULT_API_PORT: u16 = 3001;
pub const MINIMAL_API_TOKEN_LENGTH: usize = 8;

fn validate_api_auth(token: &Auth) -> Result<(), ValidationError> {
    match &token {
        Auth::None => Ok(()),
        Auth::Token(token) => {
            if token.len() >= MINIMAL_API_TOKEN_LENGTH {
                Ok(())
            } else {
                Err(ValidationError::new("The API token is too short"))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, smart_default::SmartDefault, Serialize, Deserialize)]
pub enum Auth {
    #[default]
    None,
    Token(String),
}

#[derive(
    Debug, Clone, PartialEq, smart_default::SmartDefault, Validate, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct Api {
    /// Selects whether the REST API is enabled
    #[serde(default)]
    pub enable: bool,
    /// Auth enum holding the API auth configuration
    #[validate(custom(function = "validate_api_auth"))]
    #[serde(default)]
    pub auth: Auth,
    /// Host and port combination where the REST API should be located
    #[validate(nested)]
    #[serde(default = "default_api_host")]
    #[default(default_api_host())]
    pub host: HostConfig,
    /// Enables the deprecated explicit-path session creation endpoint.
    #[serde(default)]
    pub enable_explicit_path_sessions: bool,
    /// Flow-control (AIMD send-window) profile applied to reliable sessions this node initiates
    /// as a client through the session API (`off` | `clean` | `robust`).
    ///
    /// Applies only to sessions with `Segmentation` and either `Retransmission` or
    /// `RetransmissionAckOnly` (TCP sessions by default). Stateless and NACK-only sessions, such as
    /// default UDP sessions, stay unpaced.
    ///
    /// Flow control runs on the entry (sending) side: relays and exit nodes never run it, so this
    /// setting has no effect on nodes used only for relaying or exiting. Default is `robust`, the
    /// tail-tolerance profile for throttled or high-latency multi-hop paths.
    #[serde(default)]
    pub session_flow_control: SessionFlowControl,
}

/// Flow-control profile for reliable node-initiated sessions. See `api.session_flow_control`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    smart_default::SmartDefault,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SessionFlowControl {
    /// Flow control disabled. Sends are paced by the caller.
    Off,
    /// The verified clean profile (`FlowControlConfig::default`).
    Clean,
    /// The tail-tolerance bundle (persist probe, raised frame-retransmission budget, and a 2 s
    /// frame-age bound) for throttled or high-latency multi-hop paths
    /// (`FlowControlConfig::robust`).
    #[default]
    Robust,
}

impl SessionFlowControl {
    /// Default frame-age bound paired with the `robust` profile on reliable sessions.
    pub const ROBUST_MAX_FRAME_AGE: std::time::Duration = std::time::Duration::from_secs(2);

    /// Maps the profile to the protocol-level flow-control configuration.
    pub fn to_config(self) -> Option<hopr_lib::exports::transport::FlowControlConfig> {
        use hopr_lib::exports::transport::FlowControlConfig;
        match self {
            SessionFlowControl::Off => None,
            SessionFlowControl::Clean => Some(FlowControlConfig::default()),
            SessionFlowControl::Robust => Some(FlowControlConfig::robust()),
        }
    }

    /// Maps the profile to the frame-age staleness bound paired with it on reliable sessions.
    ///
    /// Returns `Some(2s)` for [`Self::Robust`] so the raised retransmission budget does not hold
    /// stale frames across transport stalls, and `None` for [`Self::Off`] and [`Self::Clean`].
    pub fn max_frame_age(self) -> Option<std::time::Duration> {
        match self {
            SessionFlowControl::Robust => Some(Self::ROBUST_MAX_FRAME_AGE),
            SessionFlowControl::Off | SessionFlowControl::Clean => None,
        }
    }
}

#[inline]
fn default_api_host() -> HostConfig {
    HostConfig::from_str(format!("{DEFAULT_API_HOST}:{DEFAULT_API_PORT}").as_str())
        .expect("default credentials should always work")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::Context;
    use hopr_lib::exports::transport::FlowControlConfig;

    use super::*;

    #[test]
    fn session_flow_control_deserializes_from_lowercase_strings() -> anyhow::Result<()> {
        for (input, expected) in [
            ("\"off\"", SessionFlowControl::Off),
            ("\"clean\"", SessionFlowControl::Clean),
            ("\"robust\"", SessionFlowControl::Robust),
        ] {
            let parsed: SessionFlowControl = serde_json::from_str(input)
                .with_context(|| format!("should deserialize {input}"))?;
            assert_eq!(parsed, expected, "{input} should map to {expected:?}");
        }
        Ok(())
    }

    #[test]
    fn session_flow_control_default_is_robust() {
        assert_eq!(SessionFlowControl::default(), SessionFlowControl::Robust);
    }

    #[test]
    fn api_omitting_session_flow_control_defaults_to_robust() -> anyhow::Result<()> {
        let api: Api = serde_json::from_str("{}")
            .context("empty object should deserialize into Api defaults")?;
        assert_eq!(api.session_flow_control, SessionFlowControl::Robust);
        Ok(())
    }

    #[test]
    fn to_config_maps_each_profile() {
        assert_eq!(SessionFlowControl::Off.to_config(), None);
        assert_eq!(
            SessionFlowControl::Clean.to_config(),
            Some(FlowControlConfig::default())
        );
        assert_eq!(
            SessionFlowControl::Robust.to_config(),
            Some(FlowControlConfig::robust())
        );
    }

    /// Pins the 2 s frame-age staleness bound paired with the `robust` profile so a change does
    /// not silently alter node behavior.
    #[test]
    fn robust_profile_should_bound_frame_age_at_two_seconds() {
        assert_eq!(
            SessionFlowControl::Robust.max_frame_age(),
            Some(Duration::from_secs(2))
        );
        assert_eq!(SessionFlowControl::Clean.max_frame_age(), None);
        assert_eq!(SessionFlowControl::Off.max_frame_age(), None);
    }

    /// The production default path: `api.session_flow_control` is `#[serde(default)]`, so a node
    /// that omits it uses `Robust` with both its flow-control config and 2 s frame-age bound.
    #[test]
    fn node_default_profile_should_be_robust_and_carry_its_bound() {
        let default_profile = SessionFlowControl::default();
        assert_eq!(default_profile, SessionFlowControl::Robust);
        assert_eq!(
            default_profile.to_config(),
            Some(FlowControlConfig::robust())
        );
        assert_eq!(
            default_profile.max_frame_age(),
            Some(Duration::from_secs(2))
        );
    }
}
