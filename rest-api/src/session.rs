use std::{fmt::Formatter, hash::Hash, net::IpAddr, str::FromStr, sync::Arc};

use axum::{
    extract::{Json, Path, State},
    http::status::StatusCode,
    response::{IntoResponse, Response},
};
use base64::Engine;
use hopr_lib::api::chain::ChainKeyOperations;
use hopr_lib::api::node::HasChainApi;
use hopr_lib::{
    HopRouting, HoprSessionClientConfig,
    api::types::primitive::{errors::GeneralError, prelude::Address, traits::ToHex},
    errors::HoprLibError,
    exports::transport::{
        SESSION_MTU, SURB_SIZE, ServiceId, SessionCapabilities, SessionId, SessionTarget,
        SurbBalancerConfig,
    },
};
#[allow(deprecated)]
use hopr_lib::{HoprSessionClientExplicitPathConfig, api::types::internal::NodeId};
use hopr_utils_session::{
    ListenerId, build_binding_host, create_tcp_client_binding, create_udp_client_binding,
};
use serde::{Deserialize, Serialize};
// Imported for some IDEs to not treat the `json!` macro inside the `schema` macro as an error
#[allow(unused_imports)]
use serde_json::json;
use serde_with::{DisplayFromStr, serde_as};

use crate::{ApiError, ApiErrorStatus, BASE_PATH, InternalState};

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, utoipa::ToSchema)]
#[schema(
    example = json!({"Plain": "example.com:80"}),
    example = json!({"Sealed": "SGVsbG9Xb3JsZA"}), // base64 for "HelloWorld"
    example = json!({"Service": 0})
)]
/// Session target specification.
pub enum SessionTargetSpec {
    Plain(String),
    Sealed(#[serde_as(as = "serde_with::base64::Base64")] Vec<u8>),
    #[schema(value_type = u32)]
    Service(ServiceId),
}

impl std::fmt::Display for SessionTargetSpec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionTargetSpec::Plain(t) => write!(f, "{t}"),
            SessionTargetSpec::Sealed(t) => {
                write!(f, "$${}", base64::prelude::BASE64_URL_SAFE.encode(t))
            }
            SessionTargetSpec::Service(t) => write!(f, "#{t}"),
        }
    }
}

impl FromStr for SessionTargetSpec {
    type Err = HoprLibError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(if let Some(stripped) = s.strip_prefix("$$") {
            Self::Sealed(
                base64::prelude::BASE64_URL_SAFE
                    .decode(stripped)
                    .map_err(|e| HoprLibError::GeneralError(e.to_string()))?,
            )
        } else if let Some(stripped) = s.strip_prefix("#") {
            Self::Service(
                stripped
                    .parse()
                    .map_err(|_| HoprLibError::GeneralError("cannot parse service id".into()))?,
            )
        } else {
            Self::Plain(s.to_owned())
        })
    }
}

impl From<SessionTargetSpec> for hopr_utils_session::SessionTargetSpec {
    fn from(spec: SessionTargetSpec) -> Self {
        match spec {
            SessionTargetSpec::Plain(t) => Self::Plain(t),
            SessionTargetSpec::Sealed(t) => Self::Sealed(t),
            SessionTargetSpec::Service(t) => Self::Service(t),
        }
    }
}

#[repr(u8)]
#[derive(
    Debug,
    Clone,
    strum::EnumIter,
    strum::Display,
    strum::EnumString,
    Serialize,
    Deserialize,
    PartialEq,
    utoipa::ToSchema,
)]
#[schema(example = "Segmentation")]
/// Session capabilities that can be negotiated with the target peer.
pub enum SessionCapability {
    /// Frame segmentation
    Segmentation,
    /// Frame retransmission (ACK and NACK-based)
    Retransmission,
    /// Frame retransmission (only ACK-based)
    RetransmissionAckOnly,
    /// Disable packet buffering
    NoDelay,
    /// Disable SURB-based egress rate control at the Exit.
    NoRateControl,
    /// Use the Protocol for Incentivization of eXits (PIX).
    UsePIX,
}

impl From<SessionCapability> for SessionCapabilities {
    fn from(cap: SessionCapability) -> SessionCapabilities {
        match cap {
            SessionCapability::Segmentation => {
                hopr_lib::exports::transport::SessionCapability::Segmentation.into()
            }
            SessionCapability::Retransmission => {
                hopr_lib::exports::transport::SessionCapability::RetransmissionNack
                    | hopr_lib::exports::transport::SessionCapability::RetransmissionAck
            }
            SessionCapability::RetransmissionAckOnly => {
                hopr_lib::exports::transport::SessionCapability::RetransmissionAck.into()
            }
            SessionCapability::NoDelay => {
                hopr_lib::exports::transport::SessionCapability::NoDelay.into()
            }
            SessionCapability::NoRateControl => {
                hopr_lib::exports::transport::SessionCapability::NoRateControl.into()
            }
            SessionCapability::UsePIX => {
                hopr_lib::exports::transport::SessionCapability::UsePIX.into()
            }
        }
    }
}

#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(example = json!({ "Hops": 1 }))]
pub enum RoutingOptions {
    Hops(usize),
    IntermediatePath(Vec<String>),
}

impl TryFrom<RoutingOptions> for HopRouting {
    type Error = GeneralError;

    /// Converts API routing options into protocol-level hop routing.
    fn try_from(value: RoutingOptions) -> Result<Self, Self::Error> {
        match value {
            RoutingOptions::Hops(hops) => HopRouting::try_from(hops),
            RoutingOptions::IntermediatePath(_) => Err(GeneralError::ParseError(
                "explicit path routing is only supported on /session/{protocol}/explicit-path"
                    .into(),
            )),
        }
    }
}

impl From<HopRouting> for RoutingOptions {
    fn from(opts: HopRouting) -> Self {
        RoutingOptions::Hops(opts.hop_count())
    }
}

impl From<hopr_lib::api::types::internal::routing::RoutingOptions> for RoutingOptions {
    fn from(opts: hopr_lib::api::types::internal::routing::RoutingOptions) -> Self {
        match opts {
            hopr_lib::api::types::internal::routing::RoutingOptions::Hops(hops) => {
                RoutingOptions::Hops(usize::from(hops))
            }
            hopr_lib::api::types::internal::routing::RoutingOptions::IntermediatePath(path) => {
                RoutingOptions::IntermediatePath(
                    path.into_iter().map(|id| id.to_string()).collect(),
                )
            }
        }
    }
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(example = json!({
        "destination": "0x1B482420Afa04aeC1Ef0e4a00C18451E84466c75",
        "forwardPath": { "Hops": 1 },
        "returnPath": { "Hops": 1 },
        "target": {"Plain": "localhost:8080"},
        "listenHost": "127.0.0.1:10000",
        "capabilities": ["Retransmission", "Segmentation"],
        "responseBuffer": "2 MB",
        "maxSurbUpstream": "2000 kb/s",
        "sessionPool": 0,
        "maxClientSessions": 2
    }))]
#[serde(rename_all = "camelCase")]
/// Request body for creating a new client session.
pub(crate) struct SessionClientRequest {
    /// Address of the Exit node.
    #[serde_as(as = "DisplayFromStr")]
    #[schema(value_type = String)]
    pub destination: Address,
    /// The forward path for the Session.
    pub forward_path: RoutingOptions,
    /// The return path for the Session.
    pub return_path: RoutingOptions,
    /// Target for the Session.
    pub target: SessionTargetSpec,
    /// Listen host (`ip:port`) for the Session socket at the Entry node.
    ///
    /// Supports also partial specification (only `ip` or only `:port`) with the
    /// respective part replaced by the node's configured default.
    pub listen_host: Option<String>,
    #[serde_as(as = "Option<Vec<DisplayFromStr>>")]
    /// Capabilities for the Session protocol.
    ///
    /// Defaults to `Segmentation` and `Retransmission` for TCP and nothing for UDP.
    pub capabilities: Option<Vec<SessionCapability>>,
    /// The amount of response data the Session counterparty can deliver back to us,
    /// without us sending any SURBs to them.
    ///
    /// In other words, this size is recalculated to a number of SURBs delivered
    /// to the counterparty upfront and then maintained.
    /// The maintenance is dynamic, based on the number of responses we receive.
    ///
    /// All syntaxes like "2 MB", "128 kiB", "3MiB" are supported. The value must be
    /// at least the size of 2 Session packet payloads.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[schema(value_type = Option<String>)]
    pub response_buffer: Option<bytesize::ByteSize>,
    /// The maximum throughput at which artificial SURBs might be generated and sent
    /// to the recipient of the Session.
    ///
    /// On Sessions that rarely send data but receive a lot (= Exit node has high SURB consumption),
    /// this should roughly match the maximum retrieval throughput.
    ///
    /// All syntaxes like "2 MBps", "1.2Mbps", "300 kb/s", "1.23 Mb/s" are supported.
    #[serde(default)]
    #[serde(with = "human_bandwidth::option")]
    #[schema(value_type = Option<String>)]
    pub max_surb_upstream: Option<human_bandwidth::re::bandwidth::Bandwidth>,
    /// How many Sessions to pool for clients.
    ///
    /// If no sessions are pooled, they will be opened ad-hoc when a client connects.
    /// It has no effect on UDP sessions in the current implementation.
    ///
    /// Currently, the maximum value is 5.
    pub session_pool: Option<usize>,
    /// The maximum number of client sessions that the listener can spawn.
    ///
    /// This currently applies only to the TCP sessions, as UDP sessions cannot
    /// handle multiple clients (and spawn therefore always only a single session).
    ///
    /// If this value is smaller than the value specified in `session_pool`, it will
    /// be set to that value.
    ///
    /// The default value is 5.
    pub max_client_sessions: Option<usize>,
    /// Flow-control (AIMD send-window) profile for reliable sessions: `off` | `clean` | `robust`.
    ///
    /// Flow control paces the entry (sending) side of reliable sessions (`Segmentation` with
    /// `Retransmission` or `RetransmissionAckOnly`, TCP sessions by default). When omitted on a
    /// reliable session, the node uses `api.session_flow_control`. Stateless and NACK-only
    /// sessions (such as default UDP sessions) leave flow control disabled. Requesting `clean` or
    /// `robust` on those sessions returns an error.
    #[serde(default)]
    pub flow_control: Option<crate::config::SessionFlowControl>,
    /// The PIX deposit pool to settle this Session in, by its id in the network's pool registry.
    ///
    /// Only read for a Session with the `UsePIX` capability. The Exit refuses a pool it does not
    /// serve. When omitted, the original pool (id 0) is used. Not related to `sessionPool`.
    #[serde(default)]
    #[schema(value_type = Option<u8>)]
    pub pix_pool: Option<hopr_lib::api::node::PixPoolId>,
}

fn session_config_error_response(err: ApiErrorStatus) -> (StatusCode, ApiErrorStatus) {
    let status = match &err {
        ApiErrorStatus::InvalidInput | ApiErrorStatus::InvalidInputDetail(_) => {
            StatusCode::BAD_REQUEST
        }
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (status, err)
}

fn capabilities_support_flow_control(capabilities: SessionCapabilities) -> bool {
    use hopr_lib::exports::transport::SessionCapability as TransportCapability;
    capabilities
        .contains(TransportCapability::Segmentation | TransportCapability::RetransmissionAck)
}

/// Resolves flow-control and frame-age settings from the per-request override, node default, and
/// negotiated session capabilities.
///
/// Reliable sessions (those with segmentation and `RetransmissionAck`) inherit `node_default`
/// unless `requested` overrides it, and pair the resolved profile's `max_frame_age`. Stateless
/// sessions (such as default UDP sessions) run without flow control; explicitly requesting `clean`
/// or `robust` without `RetransmissionAck` returns [`ApiErrorStatus::InvalidInputDetail`].
fn resolve_session_flow_control(
    capabilities: SessionCapabilities,
    requested: Option<crate::config::SessionFlowControl>,
    node_default: crate::config::SessionFlowControl,
) -> Result<
    (
        Option<hopr_lib::exports::transport::FlowControlConfig>,
        Option<std::time::Duration>,
    ),
    ApiErrorStatus,
> {
    if capabilities_support_flow_control(capabilities) {
        let profile = requested.unwrap_or(node_default);
        Ok((profile.to_config(), profile.max_frame_age()))
    } else if matches!(
        requested,
        Some(crate::config::SessionFlowControl::Clean | crate::config::SessionFlowControl::Robust)
    ) {
        Err(ApiErrorStatus::InvalidInputDetail(
            "flow_control requires Segmentation with Retransmission or RetransmissionAckOnly and cannot be enabled on stateless or NACK-only sessions"
                .into(),
        ))
    } else {
        Ok((None, None))
    }
}

impl SessionClientRequest {
    /// Converts the API client session request into protocol-level session configuration.
    pub(crate) async fn into_protocol_session_config(
        self,
        target_protocol: IpProtocol,
        node_flow_control: crate::config::SessionFlowControl,
    ) -> Result<(Address, SessionTarget, HoprSessionClientConfig), ApiErrorStatus> {
        let target_spec: hopr_utils_session::SessionTargetSpec = self.target.clone().into();
        let capabilities = self
            .capabilities
            .map(|vs| {
                let mut caps = SessionCapabilities::empty();
                caps.extend(vs.into_iter().map(SessionCapabilities::from));
                caps
            })
            .unwrap_or_else(|| match target_protocol {
                IpProtocol::TCP => {
                    hopr_lib::exports::transport::SessionCapability::RetransmissionAck
                        | hopr_lib::exports::transport::SessionCapability::RetransmissionNack
                        | hopr_lib::exports::transport::SessionCapability::Segmentation
                }
                // Only Segmentation capability for UDP per default
                _ => SessionCapability::Segmentation.into(),
            });

        let (flow_control, max_frame_age) =
            resolve_session_flow_control(capabilities, self.flow_control, node_flow_control)?;

        Ok((
            self.destination,
            target_spec.into_target(target_protocol.into())?,
            HoprSessionClientConfig {
                forward_path: self.forward_path.try_into()?,
                return_path: self.return_path.try_into()?,
                capabilities,
                surb_management: SessionConfig {
                    response_buffer: self.response_buffer,
                    max_surb_upstream: self.max_surb_upstream,
                }
                .into(),
                flow_control,
                max_frame_age,
                pix_pool: self.pix_pool.unwrap_or_default(),
                ..Default::default()
            },
        ))
    }
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(example = json!({
        "destination": "0x1B482420Afa04aeC1Ef0e4a00C18451E84466c75",
        "forwardPath": ["0x1111111111111111111111111111111111111111", "0x2222222222222222222222222222222222222222"],
        "returnPath": ["0x1111111111111111111111111111111111111111", "0x2222222222222222222222222222222222222222"],
        "target": {"Plain": "localhost:8080"},
        "listenHost": "127.0.0.1:10000",
        "capabilities": ["Retransmission", "Segmentation"],
        "responseBuffer": "2 MB",
        "maxSurbUpstream": "2000 kb/s",
        "sessionPool": 0,
        "maxClientSessions": 2
    }))]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionClientExplicitPathRequest {
    #[serde_as(as = "DisplayFromStr")]
    #[schema(value_type = String)]
    pub destination: Address,
    pub forward_path: Vec<String>,
    pub return_path: Vec<String>,
    pub target: SessionTargetSpec,
    pub listen_host: Option<String>,
    #[serde_as(as = "Option<Vec<DisplayFromStr>>")]
    pub capabilities: Option<Vec<SessionCapability>>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[schema(value_type = Option<String>)]
    pub response_buffer: Option<bytesize::ByteSize>,
    #[serde(default)]
    #[serde(with = "human_bandwidth::option")]
    #[schema(value_type = Option<String>)]
    pub max_surb_upstream: Option<human_bandwidth::re::bandwidth::Bandwidth>,
    pub session_pool: Option<usize>,
    pub max_client_sessions: Option<usize>,
}

impl SessionClientExplicitPathRequest {
    #[allow(deprecated)]
    fn into_protocol_session_explicit_config<H>(
        self,
        hopr: &H,
        target_protocol: IpProtocol,
        node_flow_control: crate::config::SessionFlowControl,
    ) -> Result<
        (
            Address,
            SessionTarget,
            HoprSessionClientExplicitPathConfig,
            RoutingOptions,
            RoutingOptions,
        ),
        ApiErrorStatus,
    >
    where
        H: HasChainApi<ChainError = HoprLibError>,
    {
        let parse_node = |node: String| -> Result<NodeId, ApiErrorStatus> {
            let address = Address::from_str(&node).map_err(|err| {
                ApiErrorStatus::UnknownFailure(format!(
                    "invalid intermediate path node address '{node}': {err}"
                ))
            })?;
            let offchain_key = hopr
                .chain_api()
                .chain_key_to_packet_key(&address)
                .map_err(|err| {
                    ApiErrorStatus::UnknownFailure(format!(
                        "failed to resolve intermediate path node address '{node}': {err}"
                    ))
                })?
                .ok_or_else(|| {
                    ApiErrorStatus::UnknownFailure(format!(
                        "unknown intermediate path node address '{node}'"
                    ))
                })?;
            Ok(NodeId::from(offchain_key))
        };
        let forward_path = self
            .forward_path
            .clone()
            .into_iter()
            .map(parse_node)
            .collect::<Result<Vec<_>, _>>()?;
        let return_path = self
            .return_path
            .clone()
            .into_iter()
            .map(parse_node)
            .collect::<Result<Vec<_>, _>>()?;

        let target_spec: hopr_utils_session::SessionTargetSpec = self.target.clone().into();
        let capabilities = self
            .capabilities
            .map(|vs| {
                let mut caps = SessionCapabilities::empty();
                caps.extend(vs.into_iter().map(SessionCapabilities::from));
                caps
            })
            .unwrap_or_else(|| match target_protocol {
                IpProtocol::TCP => {
                    hopr_lib::exports::transport::SessionCapability::RetransmissionAck
                        | hopr_lib::exports::transport::SessionCapability::RetransmissionNack
                        | hopr_lib::exports::transport::SessionCapability::Segmentation
                }
                _ => SessionCapability::Segmentation.into(),
            });

        // The deprecated explicit-path endpoint has no per-request override, so reliable sessions
        // use the node default profile and stateless sessions stay unpaced.
        let (flow_control, max_frame_age) =
            resolve_session_flow_control(capabilities, None, node_flow_control)?;

        Ok((
            self.destination,
            target_spec.into_target(target_protocol.into())?,
            #[allow(deprecated)]
            {
                HoprSessionClientExplicitPathConfig {
                    forward_path,
                    return_path,
                    capabilities,
                    surb_management: SessionConfig {
                        response_buffer: self.response_buffer,
                        max_surb_upstream: self.max_surb_upstream,
                    }
                    .into(),
                    flow_control,
                    max_frame_age,
                    ..Default::default()
                }
            },
            RoutingOptions::IntermediatePath(self.forward_path),
            RoutingOptions::IntermediatePath(self.return_path),
        ))
    }
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(example = json!({
        "target": "example.com:80",
        "destination": "0x5112D584a1C72Fc250176B57aEba5fFbbB287D8F",
        "forwardPath": { "Hops": 1 },
        "returnPath": { "Hops": 1 },
        "protocol": "tcp",
        "ip": "127.0.0.1",
        "port": 5542,
        "hoprMtu": 1002,
        "surbLen": 398,
        "activeClients": [],
        "maxClientSessions": 2,
        "maxSurbUpstream": "2000 kb/s",
        "responseBuffer": "2 MB",
        "sessionPool": 0
    }))]
#[serde(rename_all = "camelCase")]
/// Response body for creating a new client session.
pub(crate) struct SessionClientResponse {
    #[schema(example = "example.com:80")]
    /// Target of the Session.
    pub target: String,
    /// Destination node (exit node) of the Session.
    #[serde_as(as = "DisplayFromStr")]
    #[schema(value_type = String)]
    pub destination: Address,
    /// Forward routing path.
    pub forward_path: RoutingOptions,
    /// Return routing path.
    pub return_path: RoutingOptions,
    /// IP protocol used by Session's listening socket.
    #[serde_as(as = "DisplayFromStr")]
    #[schema(example = "tcp")]
    pub protocol: IpProtocol,
    /// Listening IP address of the Session's socket.
    #[schema(example = "127.0.0.1")]
    pub ip: String,
    #[schema(example = 5542)]
    /// Listening port of the Session's socket.
    pub port: u16,
    /// MTU used by the underlying HOPR transport.
    pub hopr_mtu: usize,
    /// Size of a Single Use Reply Block used by the protocol.
    ///
    /// This is useful for SURB balancing calculations.
    pub surb_len: usize,
    /// Lists Session IDs of all active clients.
    ///
    /// Can contain multiple entries on TCP sessions, but currently
    /// always only a single entry on UDP sessions.
    pub active_clients: Vec<String>,
    /// The maximum number of client sessions that the listener can spawn.
    ///
    /// This currently applies only to the TCP sessions, as UDP sessions cannot
    /// have multiple clients (defaults to 1 for UDP).
    pub max_client_sessions: usize,
    /// The maximum throughput at which artificial SURBs might be generated and sent
    /// to the recipient of the Session.
    #[serde(default)]
    #[serde(with = "human_bandwidth::option")]
    #[schema(value_type = Option<String>)]
    pub max_surb_upstream: Option<human_bandwidth::re::bandwidth::Bandwidth>,
    /// The amount of response data the Session counterparty can deliver back to us, without us
    /// sending any SURBs to them.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[schema(value_type = Option<String>)]
    pub response_buffer: Option<bytesize::ByteSize>,
    /// How many Sessions to pool for clients.
    pub session_pool: Option<usize>,
}

/// Creates a new client session returning the given session listening host and port over TCP or UDP.
/// If no listening port is given in the request, the socket will be bound to a random free
/// port and returned in the response.
/// Different capabilities can be configured for the session, such as data segmentation or
/// retransmission.
///
/// Once the host and port are bound, it is possible to use the socket for bidirectional read/write
/// communication over the selected IP protocol and HOPR network routing with the given destination.
/// The destination HOPR node forwards all the data to the given target over the selected IP protocol.
///
/// Various services require different types of socket communications:
/// - services running over UDP usually do not require data retransmission, as it is already expected
/// that UDP does not provide these and is therefore handled at the application layer.
/// - On the contrary, services running over TCP *almost always* expect data segmentation and
/// retransmission capabilities, so these should be configured while creating a session that passes
/// TCP data.
#[utoipa::path(
        post,
        path = const_format::formatcp!("{BASE_PATH}/session/{{protocol}}"),
        description = "Creates a new client HOPR session that will start listening on a dedicated port. Once the port is bound, it is possible to use the socket for bidirectional read and write communication.",
        params(
            ("protocol" = String, Path, description = "IP transport protocol", example = "tcp"),
        ),
        request_body(
            content = SessionClientRequest,
            description = "Creates a new client HOPR session that will start listening on a dedicated port. Once the port is bound, it is possible to use the socket for bidirectional read and write communication.",
            content_type = "application/json"),
        responses(
            (status = 200, description = "Successfully created a new client session.", body = SessionClientResponse),
            (status = 400, description = "Invalid IP protocol.", body = ApiError),
            (status = 401, description = "Invalid authorization token.", body = ApiError),
            (status = 409, description = "Listening address and port already in use.", body = ApiError),
            (status = 422, description = "Unknown failure", body = ApiError),
        ),
        security(
            ("api_token" = []),
            ("bearer_token" = [])
        ),
        tag = "Session"
    )]
pub(crate) async fn create_client<H: crate::RestApiSessionFactory>(
    State(state): State<Arc<InternalState<H>>>,
    Path(protocol): Path<IpProtocol>,
    Json(args): Json<SessionClientRequest>,
) -> Result<impl IntoResponse, impl IntoResponse> {
    create_client_impl(state, protocol, args).await
}

#[deprecated(note = "Use POST /session/{protocol} with hop-based routing.")]
#[utoipa::path(
        post,
        path = const_format::formatcp!("{BASE_PATH}/session/{{protocol}}/explicit-path"),
        description = "Deprecated: creates a client HOPR session using explicit routing paths.",
        params(
            ("protocol" = String, Path, description = "IP transport protocol", example = "tcp"),
        ),
        request_body(
            content = SessionClientExplicitPathRequest,
            description = "Deprecated explicit-path session creation endpoint.",
            content_type = "application/json"),
        responses(
            (status = 200, description = "Successfully created a new client session.", body = SessionClientResponse),
            (status = 400, description = "Invalid input.", body = ApiError),
            (status = 401, description = "Invalid authorization token.", body = ApiError),
            (status = 409, description = "Listening address and port already in use.", body = ApiError),
            (status = 422, description = "Unknown failure", body = ApiError),
        ),
        security(
            ("api_token" = []),
            ("bearer_token" = [])
        ),
        tag = "Session"
    )]
pub(crate) async fn create_client_explicit_path<
    H: crate::RestApiSessionFactory + HasChainApi<ChainError = HoprLibError>,
>(
    State(state): State<Arc<InternalState<H>>>,
    Path(protocol): Path<IpProtocol>,
    Json(args): Json<SessionClientExplicitPathRequest>,
) -> Result<Response, (StatusCode, ApiErrorStatus)> {
    create_client_explicit_path_impl(state, protocol, args).await
}

async fn create_client_explicit_path_impl<
    H: crate::RestApiSessionFactory + HasChainApi<ChainError = HoprLibError>,
>(
    state: Arc<InternalState<H>>,
    protocol: IpProtocol,
    args: SessionClientExplicitPathRequest,
) -> Result<Response, (StatusCode, ApiErrorStatus)> {
    let bind_host: std::net::SocketAddr =
        build_binding_host(args.listen_host.as_deref(), state.default_listen_host);

    let listener_id = ListenerId(protocol.into(), bind_host);
    if bind_host.port() > 0 && state.open_listeners.0.contains_key(&listener_id) {
        return Err((StatusCode::CONFLICT, ApiErrorStatus::ListenHostAlreadyUsed));
    }

    let port_range = std::env::var(crate::env::HOPRD_SESSION_PORT_RANGE).ok();
    tracing::debug!(%protocol, %bind_host, ?port_range, "binding explicit-path session listening socket");

    match protocol {
        IpProtocol::TCP => {
            let session_pool = args.session_pool;
            let max_client_sessions = args.max_client_sessions;
            let target_spec: hopr_utils_session::SessionTargetSpec = args.target.clone().into();
            let (destination, _target, config, forward_path, return_path) = args
                .clone()
                .into_protocol_session_explicit_config(
                    &*state.hopr,
                    IpProtocol::TCP,
                    state.session_flow_control,
                )
                .map_err(session_config_error_response)?;

            let (bound_host, udp_session_id, max_client_sessions) = create_tcp_client_binding(
                bind_host,
                port_range,
                H::explicit_path_session_factory(state.hopr.clone()),
                state.open_listeners.clone(),
                destination,
                target_spec,
                config,
                session_pool,
                max_client_sessions,
            )
            .await
            .map_err(|e| match e {
                hopr_utils_session::BindError::ListenHostAlreadyUsed => {
                    (StatusCode::CONFLICT, ApiErrorStatus::ListenHostAlreadyUsed)
                }
                hopr_utils_session::BindError::UnknownFailure(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    ApiErrorStatus::UnknownFailure(format!(
                        "failed to start TCP listener on {bind_host}: {e}"
                    )),
                ),
            })?;

            Ok::<_, (StatusCode, ApiErrorStatus)>(
                (
                    StatusCode::OK,
                    Json(SessionClientResponse {
                        protocol,
                        ip: bound_host.ip().to_string(),
                        port: bound_host.port(),
                        target: args.target.to_string(),
                        destination: args.destination,
                        forward_path,
                        return_path,
                        hopr_mtu: SESSION_MTU,
                        surb_len: SURB_SIZE,
                        active_clients: udp_session_id.into_iter().map(|s| s.to_string()).collect(),
                        max_client_sessions,
                        max_surb_upstream: args.max_surb_upstream,
                        response_buffer: args.response_buffer,
                        session_pool: args.session_pool,
                    }),
                )
                    .into_response(),
            )
        }
        IpProtocol::UDP => {
            let target_spec: hopr_utils_session::SessionTargetSpec = args.target.clone().into();
            let (destination, _target, config, forward_path, return_path) = args
                .clone()
                .into_protocol_session_explicit_config(
                    &*state.hopr,
                    IpProtocol::UDP,
                    state.session_flow_control,
                )
                .map_err(session_config_error_response)?;

            let (bound_host, udp_session_id, max_client_sessions) = create_udp_client_binding(
                bind_host,
                port_range,
                H::explicit_path_session_factory(state.hopr.clone()),
                state.open_listeners.clone(),
                destination,
                target_spec,
                config,
            )
            .await
            .map_err(|e| match e {
                hopr_utils_session::BindError::ListenHostAlreadyUsed => {
                    (StatusCode::CONFLICT, ApiErrorStatus::ListenHostAlreadyUsed)
                }
                hopr_utils_session::BindError::UnknownFailure(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    ApiErrorStatus::UnknownFailure(format!(
                        "failed to start UDP listener on {bind_host}: {e}"
                    )),
                ),
            })?;

            Ok::<_, (StatusCode, ApiErrorStatus)>(
                (
                    StatusCode::OK,
                    Json(SessionClientResponse {
                        protocol,
                        ip: bound_host.ip().to_string(),
                        port: bound_host.port(),
                        target: args.target.to_string(),
                        destination: args.destination,
                        forward_path,
                        return_path,
                        hopr_mtu: SESSION_MTU,
                        surb_len: SURB_SIZE,
                        active_clients: udp_session_id.into_iter().map(|s| s.to_string()).collect(),
                        max_client_sessions,
                        max_surb_upstream: args.max_surb_upstream,
                        response_buffer: args.response_buffer,
                        session_pool: args.session_pool,
                    }),
                )
                    .into_response(),
            )
        }
    }
}

async fn create_client_impl<H: crate::RestApiSessionFactory>(
    state: Arc<InternalState<H>>,
    protocol: IpProtocol,
    args: SessionClientRequest,
) -> Result<Response, (StatusCode, ApiErrorStatus)> {
    let bind_host: std::net::SocketAddr =
        build_binding_host(args.listen_host.as_deref(), state.default_listen_host);

    let listener_id = ListenerId(protocol.into(), bind_host);
    if bind_host.port() > 0 && state.open_listeners.0.contains_key(&listener_id) {
        return Err((StatusCode::CONFLICT, ApiErrorStatus::ListenHostAlreadyUsed));
    }

    let port_range = std::env::var(crate::env::HOPRD_SESSION_PORT_RANGE).ok();
    tracing::debug!(%protocol, %bind_host, ?port_range, "binding session listening socket");

    let (bound_host, udp_session_id, max_clients) = match protocol {
        IpProtocol::TCP => {
            let session_pool = args.session_pool;
            let max_client_sessions = args.max_client_sessions;
            let target_spec: hopr_utils_session::SessionTargetSpec = args.target.clone().into();
            let (destination, _target, config) = args
                .clone()
                .into_protocol_session_config(IpProtocol::TCP, state.session_flow_control)
                .await
                .map_err(session_config_error_response)?;

            create_tcp_client_binding(
                bind_host,
                port_range,
                H::hop_session_factory(state.hopr.clone()),
                state.open_listeners.clone(),
                destination,
                target_spec,
                config,
                session_pool,
                max_client_sessions,
            )
            .await
            .map_err(|e| match e {
                hopr_utils_session::BindError::ListenHostAlreadyUsed => {
                    (StatusCode::CONFLICT, ApiErrorStatus::ListenHostAlreadyUsed)
                }
                hopr_utils_session::BindError::UnknownFailure(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    ApiErrorStatus::UnknownFailure(format!(
                        "failed to start TCP listener on {bind_host}: {e}"
                    )),
                ),
            })?
        }
        IpProtocol::UDP => {
            let target_spec: hopr_utils_session::SessionTargetSpec = args.target.clone().into();
            let (destination, _target, config) = args
                .clone()
                .into_protocol_session_config(IpProtocol::UDP, state.session_flow_control)
                .await
                .map_err(session_config_error_response)?;

            create_udp_client_binding(
                bind_host,
                port_range,
                H::hop_session_factory(state.hopr.clone()),
                state.open_listeners.clone(),
                destination,
                target_spec,
                config,
            )
            .await
            .map_err(|e| match e {
                hopr_utils_session::BindError::ListenHostAlreadyUsed => {
                    (StatusCode::CONFLICT, ApiErrorStatus::ListenHostAlreadyUsed)
                }
                hopr_utils_session::BindError::UnknownFailure(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    ApiErrorStatus::UnknownFailure(format!(
                        "failed to start UDP listener on {bind_host}: {e}"
                    )),
                ),
            })?
        }
    };

    Ok::<_, (StatusCode, ApiErrorStatus)>(
        (
            StatusCode::OK,
            Json(SessionClientResponse {
                protocol,
                ip: bound_host.ip().to_string(),
                port: bound_host.port(),
                target: args.target.to_string(),
                destination: args.destination,
                forward_path: args.forward_path.clone(),
                return_path: args.return_path.clone(),
                hopr_mtu: SESSION_MTU,
                surb_len: SURB_SIZE,
                active_clients: udp_session_id.into_iter().map(|s| s.to_string()).collect(),
                max_client_sessions: max_clients,
                max_surb_upstream: args.max_surb_upstream,
                response_buffer: args.response_buffer,
                session_pool: args.session_pool,
            }),
        )
            .into_response(),
    )
}

/// Lists existing Session listeners for the given IP protocol.
#[utoipa::path(
    get,
    path = const_format::formatcp!("{BASE_PATH}/session/{{protocol}}"),
    description = "Lists existing Session listeners for the given IP protocol.",
    params(
        ("protocol" = String, Path, description = "IP transport protocol", example = "tcp"),
    ),
    responses(
        (status = 200, description = "Opened session listeners for the given IP protocol.", body = Vec<SessionClientResponse>, example = json!([
            {
                "target": "example.com:80",
                "destination": "0x5112D584a1C72Fc250176B57aEba5fFbbB287D8F",
                "forwardPath": { "Hops": 1 },
                "returnPath": { "Hops": 1 },
                "protocol": "tcp",
                "ip": "127.0.0.1",
                "port": 5542,
                "surbLen": 400,
                "hoprMtu": 1020,
                "activeClients": [],
                "maxClientSessions": 2,
                "maxSurbUpstream": "2000 kb/s",
                "responseBuffer": "2 MB",
                "sessionPool": 0
            }
        ])),
        (status = 400, description = "Invalid IP protocol.", body = ApiError),
        (status = 401, description = "Invalid authorization token.", body = ApiError),
        (status = 422, description = "Unknown failure", body = ApiError)
    ),
    security(
        ("api_token" = []),
        ("bearer_token" = [])
    ),
    tag = "Session",
)]
pub(crate) async fn list_clients<H: Send + Sync + 'static>(
    State(state): State<Arc<InternalState<H>>>,
    Path(protocol): Path<IpProtocol>,
) -> Result<impl IntoResponse, impl IntoResponse> {
    let response = state
        .open_listeners
        .0
        .iter()
        .filter(|v| v.key().0 == protocol.into())
        .map(|v| {
            let ListenerId(_, addr) = *v.key();
            let entry = v.value();
            let forward_path = entry.forward_path.clone();
            let return_path = entry.return_path.clone();
            SessionClientResponse {
                protocol,
                ip: addr.ip().to_string(),
                port: addr.port(),
                target: entry.target.to_string(),
                forward_path: forward_path.into(),
                return_path: return_path.into(),
                destination: entry.destination,
                hopr_mtu: SESSION_MTU,
                surb_len: SURB_SIZE,
                active_clients: entry
                    .get_clients()
                    .iter()
                    .map(|e| e.key().to_string())
                    .collect(),
                max_client_sessions: entry.max_client_sessions,
                max_surb_upstream: entry.max_surb_upstream,
                response_buffer: entry.response_buffer,
                session_pool: entry.session_pool,
            }
        })
        .collect::<Vec<_>>();

    Ok::<_, (StatusCode, ApiErrorStatus)>((StatusCode::OK, Json(response)).into_response())
}

#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(example = json!({
    "responseBuffer": "2 MB",
    "maxSurbUpstream": "2 Mbps"
}))]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionConfig {
    /// The amount of response data the Session counterparty can deliver back to us,
    /// without us sending any SURBs to them.
    ///
    /// In other words, this size is recalculated to a number of SURBs delivered
    /// to the counterparty upfront and then maintained.
    /// The maintenance is dynamic, based on the number of responses we receive.
    ///
    /// All syntaxes like "2 MB", "128 kiB", "3MiB" are supported. The value must be
    /// at least the size of 2 Session packet payloads.
    #[serde(default)]
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[schema(value_type = String)]
    pub response_buffer: Option<bytesize::ByteSize>,
    /// The maximum throughput at which artificial SURBs might be generated and sent
    /// to the recipient of the Session.
    ///
    /// On Sessions that rarely send data but receive a lot (= Exit node has high SURB consumption),
    /// this should roughly match the maximum retrieval throughput.
    ///
    /// All syntaxes like "2 MBps", "1.2Mbps", "300 kb/s", "1.23 Mb/s" are supported.
    #[serde(default)]
    #[serde(with = "human_bandwidth::option")]
    #[schema(value_type = String)]
    pub max_surb_upstream: Option<human_bandwidth::re::bandwidth::Bandwidth>,
}

impl From<SessionConfig> for Option<SurbBalancerConfig> {
    /// Converts the API session config into protocol-level SURB balancer config.
    fn from(value: SessionConfig) -> Self {
        match value.response_buffer {
            // Buffer worth at least 2 reply packets
            Some(buffer_size) if buffer_size.as_u64() >= 2 * SESSION_MTU as u64 => {
                Some(SurbBalancerConfig {
                    target_surb_buffer_size: buffer_size.as_u64() / SESSION_MTU as u64,
                    max_surbs_per_sec: value
                        .max_surb_upstream
                        .map(|b| (b.as_bps() as usize / (8 * SURB_SIZE)) as u64)
                        .unwrap_or_else(|| SurbBalancerConfig::default().max_surbs_per_sec),
                    ..Default::default()
                })
            }
            // No additional SURBs are set up and maintained, useful for high-send low-reply sessions
            Some(_) => None,
            // Use defaults otherwise
            None => Some(SurbBalancerConfig::default()),
        }
    }
}

impl From<SurbBalancerConfig> for SessionConfig {
    /// Converts protocol-level SURB balancer config into the API session config format.
    fn from(value: SurbBalancerConfig) -> Self {
        Self {
            response_buffer: Some(bytesize::ByteSize::b(
                value.target_surb_buffer_size * SESSION_MTU as u64,
            )),
            max_surb_upstream: Some(human_bandwidth::re::bandwidth::Bandwidth::from_bps(
                value.max_surbs_per_sec * (8 * SURB_SIZE) as u64,
            )),
        }
    }
}

#[utoipa::path(
    post,
    path = const_format::formatcp!("{BASE_PATH}/session/config/{{id}}"),
    description = "Updates configuration of an existing active session.",
    params(
        ("id" = String, Path, description = "Session ID", example = "0x5112D584a1C72Fc25017:487"),
    ),
    request_body(
            content = SessionConfig,
            description = "Allows updating of several parameters of an existing active session.",
            content_type = "application/json"),
    responses(
            (status = 204, description = "Successfully updated the configuration"),
            (status = 400, description = "Invalid configuration.", body = ApiError),
            (status = 401, description = "Invalid authorization token.", body = ApiError),
            (status = 404, description = "Given session ID does not refer to an existing Session", body = ApiError),
            (status = 406, description = "Session cannot be reconfigured.", body = ApiError),
            (status = 422, description = "Unknown failure", body = ApiError),
    ),
    security(
            ("api_token" = []),
            ("bearer_token" = [])
    ),
    tag = "Session"
)]
pub(crate) async fn adjust_session<H: Send + Sync + 'static>(
    State(state): State<Arc<InternalState<H>>>,
    Path(session_id): Path<String>,
    Json(args): Json<SessionConfig>,
) -> Result<impl IntoResponse, impl IntoResponse> {
    let session_id = SessionId::from_hex(&session_id)
        .map_err(|_| (StatusCode::BAD_REQUEST, ApiErrorStatus::InvalidSessionId))?;

    if let Some(cfg) = Option::<SurbBalancerConfig>::from(args) {
        let configurator = state.open_listeners.find_configurator(&session_id);

        match configurator {
            Some(configurator) => match configurator.update_surb_balancer_config(cfg) {
                Ok(_) => Ok::<_, (StatusCode, ApiErrorStatus)>(
                    (StatusCode::NO_CONTENT, "").into_response(),
                ),
                Err(e) => Err((
                    StatusCode::NOT_ACCEPTABLE,
                    ApiErrorStatus::UnknownFailure(e.to_string()),
                )),
            },
            None => Err((StatusCode::NOT_FOUND, ApiErrorStatus::SessionNotFound)),
        }
    } else {
        Err::<_, (StatusCode, ApiErrorStatus)>((
            StatusCode::BAD_REQUEST,
            ApiErrorStatus::InvalidInput,
        ))
    }
}

#[utoipa::path(
    get,
    path = const_format::formatcp!("{BASE_PATH}/session/config/{{id}}"),
    description = "Gets configuration of an existing active session.",
    params(
        ("id" = String, Path, description = "Session ID", example = "0x5112D584a1C72Fc25017:487"),
    ),
    responses(
            (status = 200, description = "Retrieved session configuration.", body = SessionConfig),
            (status = 400, description = "Invalid session ID.", body = ApiError),
            (status = 401, description = "Invalid authorization token.", body = ApiError),
            (status = 404, description = "Given session ID does not refer to an existing Session", body = ApiError),
            (status = 422, description = "Unknown failure", body = ApiError),
    ),
    security(
            ("api_token" = []),
            ("bearer_token" = [])
    ),
    tag = "Session"
)]
pub(crate) async fn session_config<H: Send + Sync + 'static>(
    State(state): State<Arc<InternalState<H>>>,
    Path(session_id): Path<String>,
) -> Result<impl IntoResponse, impl IntoResponse> {
    let session_id = SessionId::from_hex(&session_id)
        .map_err(|_| (StatusCode::BAD_REQUEST, ApiErrorStatus::InvalidSessionId))?;

    // Find the configurator for this session across all listeners
    let configurator = state.open_listeners.0.iter().find_map(|entry| {
        entry
            .value()
            .get_clients()
            .get(&session_id)
            .map(|client| client.value().configurator.clone())
    });

    match configurator {
        Some(configurator) => match configurator.get_surb_balancer_config() {
            Ok(Some(cfg)) => Ok::<_, (StatusCode, ApiErrorStatus)>(
                (StatusCode::OK, Json(SessionConfig::from(cfg))).into_response(),
            ),
            Ok(None) => Err((StatusCode::NOT_FOUND, ApiErrorStatus::SessionNotFound)),
            Err(e) => Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                ApiErrorStatus::UnknownFailure(e.to_string()),
            )),
        },
        None => Err((StatusCode::NOT_FOUND, ApiErrorStatus::SessionNotFound)),
    }
}

#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    utoipa::ToSchema,
)]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
#[serde(rename_all = "lowercase")]
#[schema(example = "tcp")]
/// IP transport protocol
pub enum IpProtocol {
    #[allow(clippy::upper_case_acronyms)]
    TCP,
    #[allow(clippy::upper_case_acronyms)]
    UDP,
}

impl From<IpProtocol> for hopr_lib::exports::network::types::prelude::IpProtocol {
    fn from(protocol: IpProtocol) -> hopr_lib::exports::network::types::prelude::IpProtocol {
        match protocol {
            IpProtocol::TCP => hopr_lib::exports::network::types::prelude::IpProtocol::TCP,
            IpProtocol::UDP => hopr_lib::exports::network::types::prelude::IpProtocol::UDP,
        }
    }
}

#[serde_as]
#[derive(Debug, Serialize, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
pub struct SessionCloseClientQuery {
    #[serde_as(as = "DisplayFromStr")]
    #[schema(value_type = String, example = "tcp")]
    /// IP transport protocol
    pub protocol: IpProtocol,

    /// Listening IP address of the Session.
    #[schema(example = "127.0.0.1:8545")]
    pub ip: String,

    /// Session port used for the listener.
    #[schema(value_type = u16, example = 10101)]
    pub port: u16,
}

/// Closes an existing Session listener.
/// The listener must've been previously created and bound for the given IP protocol.
/// Once a listener is closed, no more socket connections can be made to it.
/// If the passed port number is 0, listeners on all ports of the given listening IP and protocol
/// will be closed.
#[utoipa::path(
    delete,
    path = const_format::formatcp!("{BASE_PATH}/session/{{protocol}}/{{ip}}/{{port}}"),
    description = "Closes an existing Session listener.",
    params(SessionCloseClientQuery),
    responses(
            (status = 204, description = "Listener closed successfully"),
            (status = 400, description = "Invalid IP protocol or port.", body = ApiError),
            (status = 401, description = "Invalid authorization token.", body = ApiError),
            (status = 404, description = "Listener not found.", body = ApiError),
            (status = 422, description = "Unknown failure", body = ApiError)
    ),
    security(
            ("api_token" = []),
            ("bearer_token" = [])
    ),
    tag = "Session",
)]
pub(crate) async fn close_client<H: Send + Sync + 'static>(
    State(state): State<Arc<InternalState<H>>>,
    Path(SessionCloseClientQuery { protocol, ip, port }): Path<SessionCloseClientQuery>,
) -> Result<impl IntoResponse, impl IntoResponse> {
    let listening_ip: IpAddr = ip
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, ApiErrorStatus::InvalidInput))?;

    {
        let open_listeners = &state.open_listeners.0;

        let mut to_remove = Vec::new();
        let protocol: hopr_lib::exports::network::types::prelude::IpProtocol = protocol.into();

        // Find all listeners with protocol, listening IP and optionally port number (if > 0)
        open_listeners
            .iter()
            .filter(|v| {
                let ListenerId(proto, addr) = v.key();
                protocol == *proto
                    && addr.ip() == listening_ip
                    && (addr.port() == port || port == 0)
            })
            .for_each(|v| to_remove.push(*v.key()));

        if to_remove.is_empty() {
            return Err((StatusCode::NOT_FOUND, ApiErrorStatus::InvalidInput));
        }

        for bound_addr in to_remove {
            let (_, entry) = open_listeners
                .remove(&bound_addr)
                .ok_or((StatusCode::NOT_FOUND, ApiErrorStatus::InvalidInput))?;

            // Explicitly close every client session bound to this listener so the
            // SessionManager invalidates its cache entries immediately. Otherwise
            // the entries linger until idle-timeout / LRU eviction and per-session
            // state (frame reassembly buffers, etc.) accumulates.
            let configurators: Vec<_> = entry
                .get_clients()
                .iter()
                .map(|c| c.value().configurator.clone())
                .collect();

            for cfg in &configurators {
                cfg.close();
            }

            entry.abort_handle.abort();
        }
    }

    Ok::<_, (StatusCode, ApiErrorStatus)>((StatusCode::NO_CONTENT, "").into_response())
}

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, http::Request, routing::get};
    use tower::ServiceExt;

    use super::*;
    use crate::testing::NoopNode;

    /// Flow-control precedence on reliable (TCP) sessions, exercised through the production
    /// function.
    ///
    /// The `off` case must disable both flow control and the robust profile's frame-age bound even
    /// when the node default is `robust`.
    #[tokio::test]
    async fn per_request_flow_control_should_override_the_node_default() -> anyhow::Result<()> {
        use std::time::Duration;

        use crate::config::SessionFlowControl;

        let request = |per_request: Option<SessionFlowControl>| SessionClientRequest {
            destination: Address::from([1u8; 20]),
            forward_path: RoutingOptions::Hops(1),
            return_path: RoutingOptions::Hops(1),
            target: SessionTargetSpec::Plain("127.0.0.1:8080".into()),
            listen_host: None,
            capabilities: None,
            response_buffer: None,
            max_surb_upstream: None,
            session_pool: None,
            max_client_sessions: None,
            flow_control: per_request,
            pix_pool: None,
        };

        let resolve = async |per_request| -> anyhow::Result<_> {
            let (_, _, cfg) = request(per_request)
                .into_protocol_session_config(IpProtocol::TCP, SessionFlowControl::Robust)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            Ok((cfg.flow_control, cfg.max_frame_age))
        };

        assert_eq!(
            (
                SessionFlowControl::Robust.to_config(),
                Some(Duration::from_secs(2))
            ),
            resolve(None).await?,
            "no per-request profile falls back to the node default"
        );
        assert_eq!(
            (SessionFlowControl::Clean.to_config(), None),
            resolve(Some(SessionFlowControl::Clean)).await?,
            "an explicit profile wins over the node default"
        );
        assert_eq!(
            (None, None),
            resolve(Some(SessionFlowControl::Off)).await?,
            "an explicit `off` disables flow control despite a node default that enables it"
        );
        Ok(())
    }

    #[tokio::test]
    async fn udp_stateless_session_should_omit_flow_control_and_reject_explicit_profiles()
    -> anyhow::Result<()> {
        use crate::config::SessionFlowControl;

        let request =
            |per_request: Option<SessionFlowControl>,
             capabilities: Option<Vec<SessionCapability>>| SessionClientRequest {
                destination: Address::from([1u8; 20]),
                forward_path: RoutingOptions::Hops(1),
                return_path: RoutingOptions::Hops(1),
                target: SessionTargetSpec::Plain("127.0.0.1:8080".into()),
                listen_host: None,
                capabilities,
                response_buffer: None,
                max_surb_upstream: None,
                session_pool: None,
                max_client_sessions: None,
                flow_control: per_request,
                pix_pool: None,
            };

        // Default UDP capabilities (Segmentation only) leave flow_control disabled even when the
        // node default is Robust.
        let (_, _, cfg) = request(None, None)
            .into_protocol_session_config(IpProtocol::UDP, SessionFlowControl::Robust)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(cfg.flow_control, None);
        assert_eq!(cfg.max_frame_age, None);

        // Explicit `off` on stateless UDP is allowed and remains disabled.
        let (_, _, cfg) = request(Some(SessionFlowControl::Off), None)
            .into_protocol_session_config(IpProtocol::UDP, SessionFlowControl::Robust)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(cfg.flow_control, None);

        // Explicitly enabling `clean` or `robust` on a stateless session is rejected with 400.
        for profile in [SessionFlowControl::Clean, SessionFlowControl::Robust] {
            let err = request(Some(profile), None)
                .into_protocol_session_config(IpProtocol::UDP, SessionFlowControl::Robust)
                .await
                .expect_err("enabling flow_control on stateless UDP must fail");
            assert!(
                matches!(err, ApiErrorStatus::InvalidInputDetail(_)),
                "expected InvalidInputDetail for {profile:?}, got {err:?}"
            );
            assert_eq!(
                session_config_error_response(err).0,
                StatusCode::BAD_REQUEST
            );
        }

        // A UDP session that explicitly opts into Segmentation + Retransmission is reliable and
        // accepts flow control.
        let (_, _, cfg) = request(
            Some(SessionFlowControl::Clean),
            Some(vec![
                SessionCapability::Segmentation,
                SessionCapability::Retransmission,
            ]),
        )
        .into_protocol_session_config(IpProtocol::UDP, SessionFlowControl::Robust)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(cfg.flow_control, SessionFlowControl::Clean.to_config());

        // NACK-only sessions (without RetransmissionAck) do not produce ACKs and cannot run
        // window-based flow control.
        let nack_only = hopr_lib::exports::transport::SessionCapability::Segmentation
            | hopr_lib::exports::transport::SessionCapability::RetransmissionNack;
        assert_eq!(
            resolve_session_flow_control(nack_only, None, SessionFlowControl::Robust)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?,
            (None, None)
        );
        assert!(matches!(
            resolve_session_flow_control(
                nack_only,
                Some(SessionFlowControl::Robust),
                SessionFlowControl::Robust,
            ),
            Err(ApiErrorStatus::InvalidInputDetail(_))
        ));
        Ok(())
    }

    fn session_router() -> Router {
        let state: Arc<InternalState<NoopNode>> = Arc::new(InternalState {
            version: "test-version".to_string(),
            hoprd_cfg: serde_json::json!({}),
            auth: Arc::new(crate::config::Auth::None),
            hopr: Arc::new(NoopNode),
            open_listeners: Arc::new(hopr_utils_session::ListenerJoinHandles::default()),
            default_listen_host: "127.0.0.1:0".parse().unwrap(),
            session_flow_control: Default::default(),
        });
        Router::new()
            .route("/session/{protocol}", get(list_clients::<NoopNode>))
            .with_state(state)
    }

    #[test]
    fn session_id_to_string_round_trips_via_from_hex() {
        use hopr_lib::api::types::crypto_random::Randomizable;
        let id = SessionId::random();
        let hex = id.to_string();
        let parsed = SessionId::from_hex(&hex).expect("from_hex must accept to_string output");
        assert_eq!(id, parsed);
    }

    #[tokio::test]
    async fn list_clients_should_return_empty_when_no_sessions() -> anyhow::Result<()> {
        let app = session_router();
        let resp = app
            .oneshot(Request::get("/session/tcp").body(Body::empty())?)
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(body.as_array().unwrap().len(), 0);
        Ok(())
    }

    /// The pool of a PIX Session is the Entry's choice: the request's `pixPool` has to reach the
    /// Session configuration, and a request without one asks for the original pool.
    #[tokio::test]
    async fn the_requested_pix_pool_reaches_the_session_configuration() -> anyhow::Result<()> {
        use hopr_lib::api::node::PixPoolId;

        use crate::config::SessionFlowControl;

        let resolve = async |body: serde_json::Value| -> anyhow::Result<_> {
            let request: SessionClientRequest = serde_json::from_value(body)?;
            let (_, _, cfg) = request
                .into_protocol_session_config(IpProtocol::UDP, SessionFlowControl::Robust)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            Ok(cfg.pix_pool)
        };
        let body = |pix_pool: Option<u8>| {
            let mut body = serde_json::json!({
                "destination": "0x1B482420Afa04aeC1Ef0e4a00C18451E84466c75",
                "forwardPath": { "Hops": 1 },
                "returnPath": { "Hops": 1 },
                "target": { "Plain": "127.0.0.1:8080" },
                "capabilities": ["UsePIX"],
            });
            if let Some(pool) = pix_pool {
                body["pixPool"] = pool.into();
            }
            body
        };

        assert_eq!(resolve(body(Some(7))).await?, PixPoolId::new(7));
        assert_eq!(resolve(body(None)).await?, PixPoolId::ORIGINAL);
        Ok(())
    }

    #[test]
    fn use_pix_capability_maps_correctly() {
        let caps: SessionCapabilities = SessionCapability::UsePIX.into();
        assert!(caps.contains(hopr_lib::exports::transport::SessionCapability::UsePIX));
    }

    /// No request body names the SSA dimensions any more.
    ///
    /// They are the installed share generator's, read from `network.pix` at Session setup, and a
    /// body that still carried them could only describe a generator this node does not have. The
    /// assertion is on the published schema rather than on the generated client: a test over
    /// generated Rust would additionally fail on every progenitor or typify bump, and nothing
    /// regenerates that file in CI anyway. Both request types are checked because the
    /// explicit-path one never reaches `ApiDoc::openapi()` — only the spec served when
    /// `enable_explicit_path_sessions` is on — so a spec-level test could not see it.
    #[test]
    fn no_session_request_carries_the_ssa_dimensions() {
        for (name, schema) in [
            (
                "SessionClientRequest",
                <SessionClientRequest as utoipa::PartialSchema>::schema(),
            ),
            (
                "SessionClientExplicitPathRequest",
                <SessionClientExplicitPathRequest as utoipa::PartialSchema>::schema(),
            ),
        ] {
            let value = serde_json::to_value(schema).expect("schema serializes");
            assert!(
                value["properties"]["pixSsaQuota"].is_null(),
                "{name} should not publish a pixSsaQuota property"
            );
        }
    }
}
