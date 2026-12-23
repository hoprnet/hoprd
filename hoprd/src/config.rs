use std::{net::IpAddr, time::Duration};

use hopr_lib::{
    api::{
        node::PixPoolId,
        types::{internal::tickets::WinningProbability, primitive::prelude::HoprBalance},
    },
    config::{
        HoprLibConfig, HoprPacketPipelineConfig, HostConfig, HostType, MixerConfig, ProbeConfig,
        SafeModule, SessionGlobalConfig, TransportConfig, looks_like_domain,
    },
    exports::transport::{
        HoprProtocolConfig, TagAllocatorConfig,
        config::{HoprCodecConfig, PixGlobalConfig},
        output_priority::OutputPriorityConfig,
        path::PathPlannerConfig,
        protocol::PacketPipelineConfig,
        session::{
            IncomingPixPoolConfig, IncomingSessionPixConfig, PixFillConfig, SupervisorConfig,
        },
    },
    mixer::{MixerType, UniformConfig},
};
use hopr_session_server_forwarder::config::SessionIpForwardingConfig;
use hoprd_api::config::{Api, Auth};
use proc_macro_regex::regex;
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError, ValidationErrors};

pub const DEFAULT_HOST: &str = "0.0.0.0";
pub const DEFAULT_PORT: u16 = 9091;

// Validate that the path is a valid UTF-8 path.
//
// Also used to perform the identity file existence check on the
// specified path, which is now circumvented but could
// return in the future workflows of setting up a node.
fn validate_file_path(_s: &str) -> Result<(), ValidationError> {
    Ok(())

    // if std::path::Path::new(_s).is_file() {
    //     Ok(())
    // } else {
    //     Err(ValidationError::new(
    //         "Invalid file path specified, the file does not exist or is not a file",
    //     ))
    // }
}

fn validate_password(s: &str) -> Result<(), ValidationError> {
    if !s.is_empty() {
        Ok(())
    } else {
        Err(ValidationError::new("No password could be found"))
    }
}

regex!(is_private_key "^(0[xX])?[a-fA-F0-9]{128}$");

pub(crate) fn validate_private_key(s: &str) -> Result<(), ValidationError> {
    if is_private_key(s) {
        Ok(())
    } else {
        Err(ValidationError::new("No valid private key could be found"))
    }
}

fn validate_optional_private_key(s: &str) -> Result<(), ValidationError> {
    validate_private_key(s)
}

// Ensures the node has an identity source to load or create keys from: either a
// non-empty identity file path or a private key. Without this, an empty file path
// (the default) only surfaces as an opaque filesystem error at keypair creation.
fn validate_identity_source(identity: &Identity) -> Result<(), ValidationError> {
    let has_file = !identity.file.trim().is_empty();
    let has_key = identity
        .private_key
        .as_ref()
        .is_some_and(|k| !k.trim().is_empty());

    if has_file || has_key {
        return Ok(());
    }

    let mut error = ValidationError::new("identity_source_missing");
    error.message = Some(
        "no identity source configured: provide an identity file via --identity \
         (HOPRD_IDENTITY) or a private key via --privateKey (HOPRD_PRIVATE_KEY)"
            .into(),
    );
    Err(error)
}

#[derive(Default, Serialize, Deserialize, Validate, Clone, PartialEq)]
#[validate(schema(function = "validate_identity_source", skip_on_field_errors = false))]
#[serde(deny_unknown_fields)]
pub struct Identity {
    #[validate(custom(function = "validate_file_path"))]
    #[serde(default)]
    pub file: String,
    #[validate(custom(function = "validate_password"))]
    #[serde(default)]
    pub password: String,
    #[validate(custom(function = "validate_optional_private_key"))]
    #[serde(default)]
    pub private_key: Option<String>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let obfuscated: String = "<REDACTED>".into();

        f.debug_struct("Identity")
            .field("file", &self.file)
            .field("password", &obfuscated)
            .field("private_key", &obfuscated)
            .finish()
    }
}

#[derive(
    Debug, Clone, PartialEq, smart_default::SmartDefault, Serialize, Deserialize, Validate,
)]
#[serde(deny_unknown_fields)]
pub struct Db {
    /// Path to the directory containing the database
    #[serde(default)]
    pub data: String,
    /// Determines whether the database should be initialized upon startup.
    #[serde(default = "just_true")]
    #[default = true]
    pub initialize: bool,
    /// Determines whether the database should be forcibly-initialized if it exists upon startup.
    #[serde(default)]
    pub force_initialize: bool,
}

fn default_session_idle_timeout() -> Duration {
    HoprLibConfig::default().protocol.session.idle_timeout
}

fn default_session_establish_max_retries() -> usize {
    HoprLibConfig::default()
        .protocol
        .session
        .establish_max_retries
}

fn default_probe_recheck_threshold() -> Duration {
    Duration::from_secs(120)
}

fn default_loopback_window() -> Duration {
    Duration::from_secs(120)
}

// hoprd's own probing defaults, pinned rather than read from upstream: together they set what a
// node spends on probe tickets, which an upstream default change must not raise silently. At these
// values a node sends about 2 generated probes per second.
fn default_probe_pace() -> Duration {
    Duration::from_millis(500)
}

fn default_probe_dial() -> f64 {
    1.0
}

fn default_probe_share() -> f64 {
    0.1
}

fn default_outgoing_ticket_winning_prob() -> Option<f64> {
    HoprLibConfig::default()
        .protocol
        .packet
        .codec
        .outgoing_win_prob
        .map(|p| p.as_f64())
}

/// hoprd only ever exposes the uniform-delay engine's knobs (`min_delay`, `delay_range`), never
/// `hopr_lib`'s Poisson tuning, so this builds `MixerType::Uniform` explicitly rather than relying
/// on `MixerConfig::default()`'s own engine choice.
fn build_mixer_cfg_from_env() -> MixerConfig {
    let defaults = UniformConfig::default();
    let min_delay = std::env::var("HOPR_INTERNAL_MIXER_MINIMUM_DELAY_IN_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(defaults.min_delay);
    let delay_range = std::env::var("HOPR_INTERNAL_MIXER_DELAY_RANGE_IN_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(defaults.delay_range);
    let capacity = std::env::var("HOPR_INTERNAL_MIXER_CAPACITY")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&c| c > 0)
        .unwrap_or(MixerConfig::default().capacity);

    MixerConfig {
        capacity,
        mixer_type: MixerType::Uniform(UniformConfig {
            min_delay,
            delay_range,
        }),
    }
}

/// The pre-#8569 flat mixer shape: `min_delay`/`delay_range`/`capacity` directly on the mixer
/// section, uniform-only (hoprd never exposed any other engine). Kept only so
/// [`deserialize_mixer_config`] can still load a config file saved before the upstream
/// `MixerConfig` refactor into `{ capacity, mixer_type }`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
struct LegacyMixerConfig {
    #[serde(with = "humantime_serde")]
    min_delay: Duration,
    #[serde(with = "humantime_serde")]
    delay_range: Duration,
    capacity: usize,
}

impl Default for LegacyMixerConfig {
    fn default() -> Self {
        let uniform = UniformConfig::default();
        Self {
            min_delay: uniform.min_delay,
            delay_range: uniform.delay_range,
            capacity: MixerConfig::default().capacity,
        }
    }
}

/// The current `{ capacity, mixer_type }` shape with `mixer_type` optional. Upstream's serde default
/// for an absent `mixer_type` is Poisson, so [`deserialize_mixer_config`] fills in the uniform
/// engine instead.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentMixerConfig {
    capacity: usize,
    mixer_type: Option<MixerType>,
}

/// Accepts either the current `{ capacity, mixer_type }` mixer shape or the pre-#8569 flat
/// `{ min_delay, delay_range, capacity }` shape, so an existing node's saved config.yaml keeps
/// loading across the upstream mixer-engine refactor. Legacy configs always map onto the uniform
/// engine, matching their pre-refactor (and only ever) behavior.
fn deserialize_mixer_config<'de, D>(deserializer: D) -> Result<MixerConfig, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MixerConfigCompat {
        Current(CurrentMixerConfig),
        Legacy(LegacyMixerConfig),
    }

    Ok(match MixerConfigCompat::deserialize(deserializer)? {
        MixerConfigCompat::Current(cfg) => MixerConfig {
            capacity: cfg.capacity,
            mixer_type: cfg
                .mixer_type
                .unwrap_or_else(|| MixerType::Uniform(UniformConfig::default())),
        },
        MixerConfigCompat::Legacy(legacy) => MixerConfig {
            capacity: legacy.capacity,
            mixer_type: MixerType::Uniform(UniformConfig {
                min_delay: legacy.min_delay,
                delay_range: legacy.delay_range,
            }),
        },
    })
}

/// User-facing PIX global configuration (wraps upstream [`PixGlobalConfig`] which has `serde(skip)`).
#[derive(Debug, Clone, PartialEq, smart_default::SmartDefault, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPixGlobalConfig {
    /// Number of parts an SSA is split into.
    ///
    /// Default is 4096.
    #[default(4096)]
    #[serde(default = "default_pix_num_ssa_parts")]
    pub num_ssa_parts: usize,
    /// Number of shares required to reconstruct an SSA part.
    ///
    /// Default is 128.
    #[default(128)]
    #[serde(default = "default_pix_ssa_part_size")]
    pub ssa_part_size: usize,
    /// Number of additional shares sent beyond `ssa_part_size`, to absorb packet loss.
    ///
    /// **Leave unset unless you have measured your return-path loss.** Unset derives the
    /// surplus from `ssa_part_size`, sized to absorb 20 % of a polynomial's shares going
    /// missing. An absolute count means a different loss tolerance at every `ssa_part_size`,
    /// which is why upstream stopped defaulting it to one — so this passes `None` through
    /// rather than resolving it here, where `ssa_part_size` might not be the one in effect.
    ///
    /// The surplus is billed: it travels in the negotiated `PixParams`, so the per-SSA quota
    /// counts it and the deposit pays for it whether or not any share is lost. Raising it buys
    /// loss tolerance and costs money.
    ///
    /// Default is unset.
    #[serde(default = "default_pix_additional_shares")]
    pub additional_shares: Option<usize>,
    /// Maximum number of SSA commitments this node, acting as an Entry, accepts in one request
    /// from an Exit. Each accepted entry costs its own commitment, packet burst and on-chain
    /// deposit, so this caps how much work one inbound packet can amplify into.
    ///
    /// Must be at least the `incoming_session_pix.ssas_per_request` of every Exit this node
    /// uses: the batch size is not negotiated, so an Exit batching above this has every request
    /// refused and loses the Session. Raise the two together.
    ///
    /// Clamped upstream to 1..=`MAX_SSA_BATCH_SIZE`, which hoprnet lowered from 20 to 9: each
    /// entry in a batch costs the Entry a full commitment and its own on-chain deposit, and the
    /// Exit a live reconstructor cycle of ~49 MiB.
    ///
    /// Default is 2.
    #[default(default_pix_max_ssas_per_request())]
    #[serde(default = "default_pix_max_ssas_per_request")]
    pub max_ssas_per_request: usize,
}

fn default_pix_num_ssa_parts() -> usize {
    PixGlobalConfig::default().num_ssa_parts
}
fn default_pix_ssa_part_size() -> usize {
    PixGlobalConfig::default().ssa_part_size
}
fn default_pix_additional_shares() -> Option<usize> {
    PixGlobalConfig::default().additional_shares
}
fn default_pix_max_ssas_per_request() -> usize {
    PixGlobalConfig::default().max_ssas_per_request
}

/// User-facing incoming session PIX configuration (a flattened, curated [`IncomingSessionPixConfig`]).
///
/// Two things are flattened. The quota window is a `RangeInclusive` upstream, which no YAML file
/// can state, so it is split into its two bounds. And the deadlines and batch settings moved one
/// level down into a [`SupervisorConfig`] — upstream groups them because they are validated against
/// each other and against the Exit's reconstructor as a set — which this block hoists back up, so
/// an existing `incoming_session_pix` stanza keeps parsing unchanged.
///
/// The subset is deliberate rather than an omission. hoprd pins the Exit-side reconstructor to
/// upstream's defaults (see `reconstructor` in the conversion below), so the supervision dials that
/// only mean something *relative to it* — `max_recovery_idle`, `tombstone_retention_window` — are
/// left at defaults chosen to pair with those. What is exposed here is what an operator can move
/// without also having to move something hoprd does not surface.
#[derive(Debug, Clone, PartialEq, smart_default::SmartDefault, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserIncomingSessionPixConfig {
    /// Reject incoming Sessions that do not opt into PIX.
    ///
    /// Off by default, so a production Exit must enable it: otherwise a Session without PIX is
    /// served unpaid.
    #[default(false)]
    #[serde(default)]
    pub enforce_pix: bool,
    /// Minimum acceptable PIX data quota in bytes.
    ///
    /// What this is compared against depends on
    /// [`allow_dynamic_ssa_batches`](Self::allow_dynamic_ssa_batches): with it on, the Exit looks
    /// for a batch size whose *total* `batch × quota_per_ssa` lands in this window; with it off,
    /// the Entry's per-SSA quota itself has to.
    ///
    /// Default is upstream's, ≈162 MiB.
    #[default(default_pix_quota_range_min())]
    #[serde(default = "default_pix_quota_range_min")]
    pub quota_range_min: u64,
    /// Maximum acceptable PIX data quota in bytes.
    ///
    /// Widening this is not free, and not only in traffic: upstream refuses a configuration whose
    /// [`max_recovery_time`](Self::max_recovery_time) cannot leave one cycle at the top of this
    /// window time to complete, or whose [`max_live_cycle_bytes`](Self::max_live_cycle_bytes) could not hold a
    /// single Session offering it. Both are exposed below precisely so that raising this one stays
    /// possible.
    ///
    /// Default is upstream's, ≈908 MiB.
    #[default(default_pix_quota_range_max())]
    #[serde(default = "default_pix_quota_range_max")]
    pub quota_range_max: u64,
    /// Maximum time to wait for SSA commitment delivery.
    ///
    /// Default is 20 seconds.
    #[default(default_pix_max_ssa_delivery_time())]
    #[serde(
        default = "default_pix_max_ssa_delivery_time",
        with = "humantime_serde"
    )]
    pub max_ssa_delivery_time: Duration,
    /// Maximum time to wait for deposit into SSA.
    ///
    /// Default is 60 seconds.
    #[default(default_pix_max_deposit_wait())]
    #[serde(default = "default_pix_max_deposit_wait", with = "humantime_serde")]
    pub max_deposit_wait: Duration,
    /// How long the Exit keeps a funded PIX Session after its data plane ends, so a client
    /// reconnecting under the same pseudonym can take it over and keep its paid cycle.
    ///
    /// Once the window ends without a takeover, the Session drains or closes as
    /// [`drain_after_close`](Self::drain_after_close) says, and a later reconnect under the same
    /// pseudonym is refused as not resumable: the client continues under a fresh one and pays
    /// again. `0` disables detaching, and with it every takeover.
    ///
    /// Capped at half the session idle timeout
    /// ([`session_idle_timeout`](UserHoprNetworkConfig::session_idle_timeout)), which would
    /// otherwise evict the slot before the window ran out. The cap is applied by upstream at
    /// runtime, with a warning logged when it takes effect; the configured value is passed through
    /// unchanged and is not rejected here.
    ///
    /// Not free: a detached Session keeps its slot, its cycle budget
    /// ([`max_live_cycle_bytes`](Self::max_live_cycle_bytes)) and its SURBs, and the fill keeps
    /// spending them into the funded cycle for up to this long, at the cost of some of the client's
    /// quota.
    ///
    /// Default is upstream's, 60 seconds.
    #[default(default_pix_resume_window())]
    #[serde(default = "default_pix_resume_window", with = "humantime_serde")]
    pub resume_window: Duration,
    /// Ceiling on the live Exit-side reconstructor state this node commits to, in bytes.
    ///
    /// This, and not `maximum_sessions`, is what bounds how many PIX Sessions the node accepts: a
    /// Session reserves against this budget when it is admitted, at the dimensions the *peer*
    /// offered, and one that does not fit is refused before any state is allocated for it.
    ///
    /// Default is upstream's 3 GiB, which admits ≈37 concurrent Sessions at the default PIX
    /// dimensions.
    #[default(default_pix_max_live_cycle_bytes())]
    #[serde(default = "default_pix_max_live_cycle_bytes")]
    pub max_live_cycle_bytes: u64,
    /// Absolute per-SSA recovery deadline: a resource backstop on the Session slot and the
    /// reconstructor state a cycle holds, not the anti-drip mechanism.
    ///
    /// It has to cover a whole cycle at the widest quota this node accepts, so it is tied to
    /// [`quota_range_max`](Self::quota_range_max) and validated against it at load.
    ///
    /// Default is 2 hours.
    #[default(default_pix_max_recovery_time())]
    #[serde(default = "default_pix_max_recovery_time", with = "humantime_serde")]
    pub max_recovery_time: Duration,
    /// Pipeline slack of the Exit's egress credit: packets its gate serves for the front cycle
    /// beyond what the PIX shares returned so far have earned. It covers shares in flight or lost,
    /// and SURBs without a share spent after funding, and bounds what an Entry that returns nothing
    /// gets served.
    ///
    /// **This has to clear the Session's SURB buffer whenever that buffer is deeper than one
    /// cycle's paid surplus, and nothing validates that it does.** A PIX share is bound to a SURB
    /// when the SURB is minted, and the Exit spends its buffer roughly in order, so the buffer is a
    /// pipeline delay between a share being generated and being delivered. When a cycle recovers,
    /// the SURBs already queued still carry *its* shares, and the successor's first share is that
    /// whole queue away.
    ///
    /// Upstream credits part of that drain as liveness — the recovered cycle is kept as the paid
    /// front until its FIFO tail passes — but only up to `num_ssa_parts × additional_shares`, the
    /// surplus the cycle was actually paid for. That cap is a security bound, not a shortfall:
    /// reconstruction releases the share set, so duplicate detection is gone and an uncapped
    /// allowance would let an Entry replay one completed polynomial for unbounded service.
    ///
    /// So a Session whose SURB buffer exceeds that surplus volume has a remainder no protocol rule
    /// can credit, and this is the only thing standing between it and a deadlock: the gate blocks
    /// partway through the drain, and a blocked Exit spends no SURBs, which is the only thing that
    /// was draining it. The Session then sits until upstream's 60-second `max_recovery_idle` closes
    /// it, having recovered exactly one cycle.
    ///
    /// The default suits a Session buffering a few thousand SURBs. One provisioning a deep buffer
    /// for throughput has to raise this to match it — see `session_pix_soak.rs`, which derives both
    /// from the same rate.
    ///
    /// Default is upstream's 2048 packets.
    #[default(default_pix_max_served_without_progress())]
    #[serde(default = "default_pix_max_served_without_progress")]
    pub max_served_without_progress: u64,
    /// Packets the Exit serves a Session for free while its current front cycle is unfunded, before
    /// its egress gate blocks until the deposit confirms on chain.
    ///
    /// The free allowance an Exit grants so the application is not held up for as long as a deposit
    /// takes to land. A Session gets it when it starts, and again for an unfunded successor after a
    /// paid cycle leaves the front; retiring an unfunded front does not grant it again. Each packet
    /// carries up to 1452 bytes of Session data, so the 10000 default is ≈14.5 MB.
    ///
    /// `0` is strict prepay: the Exit answers nothing until a sufficient deposit is confirmed. The
    /// funding handshake bypasses the gate, so a zero budget stalls the application but never the
    /// deposit. Upstream caps the effective budget at `target_useful_shares - 1`, which is in the
    /// hundreds of thousands at production PIX dimensions.
    ///
    /// Default is upstream's 10000 packets.
    #[default(default_pix_max_predeposit_packets())]
    #[serde(default = "default_pix_max_predeposit_packets")]
    pub max_predeposit_packets: u64,
    /// Number of SSAs this node, acting as an Exit, asks the Entry to commit to in one request.
    ///
    /// Batching amortizes the round trip over several deposit cycles, at the cost of holding that
    /// many reconstructor cycles at once and serving that many SSA quotas unincentivized before
    /// the first deposit lands. The kill switch scales with it: each cycle in a batch is given
    /// `ssas_per_request × (max_deposit_wait + max_ssa_delivery_time)`.
    ///
    /// With [`allow_dynamic_ssa_batches`](Self::allow_dynamic_ssa_batches) on — the default — this
    /// is a *ceiling* rather than the size asked for; see there.
    ///
    /// Must not exceed the peer Entry's `pix.max_ssas_per_request` — see that field.
    ///
    /// Clamped upstream to 1..=`MAX_SSA_BATCH_SIZE`, which hoprnet lowered from 20 to 9: each
    /// entry in a batch costs the Entry a full commitment and its own on-chain deposit, and the
    /// Exit a live reconstructor cycle of ~41 MiB.
    ///
    /// Default is 1, which reproduces the unbatched exchange exactly.
    #[default(default_pix_ssas_per_request())]
    #[serde(default = "default_pix_ssas_per_request")]
    pub ssas_per_request: usize,
    /// Let Session admission derive the batch size from the quota the Entry offered, instead of
    /// always asking for [`ssas_per_request`](Self::ssas_per_request) of them.
    ///
    /// On, the Exit tries batch sizes from one upwards and takes the first whose total quota fits
    /// the window above — the smallest fit, so it asks for no more Entry work, deposits or Exit
    /// memory than the offer needs, and is less likely to cross the Entry's unadvertised cap.
    ///
    /// Off, `ssas_per_request` is the exact batch size and the per-SSA quota alone has to fit the
    /// window. That is the behaviour before upstream added this, and it is what a deployment
    /// wanting a *known* batch size — a test asserting on one, say — has to select.
    ///
    /// Default is upstream's, on.
    #[default(default_pix_allow_dynamic_ssa_batches())]
    #[serde(default = "default_pix_allow_dynamic_ssa_batches")]
    pub allow_dynamic_ssa_batches: bool,
    /// Keep spending buffered SURBs on a funded cycle after the Session has closed at this Exit.
    ///
    /// Upstream's `fill.drain_after_close`, hoisted like the rest of this block. A Session can end
    /// long before the cycle it was paid for does — the forwarder closing it, an operator closing
    /// it, or the peer reporting an error — and the deposit that cycle carries is only released once
    /// its whole emission has ridden back to the Entry. Since the deposit address derives from both
    /// nodes' commitments, a cycle abandoned midway strands money both sides have already parted
    /// with. With this on, the Exit answers such a close by keeping its keep-alive stream running
    /// until the cycle recovers, spending SURBs it already holds on shares it has already been paid
    /// for.
    ///
    /// It is entered only when the SURBs the Exit still has, net of the reserve fill must leave
    /// behind, cover the cycle's whole remaining emission — a drain that runs out partway spends the
    /// reserve and recovers nothing. It is bounded by the same ceiling and reserve as ordinary fill,
    /// and ended by [`max_recovery_time`](Self::max_recovery_time) whether or not it succeeds.
    ///
    /// It needs [`fill_enabled`](Self::fill_enabled) on. Upstream gates the drain on
    /// `fill.enabled && fill.drain_after_close`: a drain is fill on the close path, planned by the
    /// same rate law and carried by the same stream, so switching fill off leaves this field inert
    /// rather than in conflict with it. [`fill_max_rate`](Self::fill_max_rate) is the ceiling it
    /// runs under. The rest of the rate law — the heartbeat, the two fractions, the SURB reserve —
    /// is not exposed, for the reason the supervision deadlines above are not: it is sized against
    /// the reconstructor and the SURB buffer, neither of which hoprd surfaces. Turning this off
    /// restores the immediate teardown on every close path.
    ///
    /// Default is upstream's, on.
    #[default(default_pix_drain_after_close())]
    #[serde(default = "default_pix_drain_after_close")]
    pub drain_after_close: bool,
    /// Whether the Exit sends its own keep-alives to carry a funded cycle to completion when the
    /// application is not sending enough return traffic to finish it.
    ///
    /// A PIX Exit is paid per return packet, and a cycle only recovers its deposit once its whole
    /// emission has gone back. Nothing in the protocol makes the *application* send those packets,
    /// so an idle or read-heavy Session strands the deposit at `max_recovery_time` — and because
    /// the address derives from both sides' commitments, the money is stranded rather than
    /// refunded. With this on, the Exit makes up the shortfall itself; the client pays one quota
    /// per deadline while idle, which is the tariff it implicitly accepts by opening the Session.
    ///
    /// Turning it off restores the pre-fill behaviour and is how a deployment measures what fill
    /// actually contributes.
    ///
    /// Default is upstream's, on.
    #[default(default_pix_fill_enabled())]
    #[serde(default = "default_pix_fill_enabled")]
    pub fill_enabled: bool,
    /// Ceiling on the Exit's self-generated fill traffic, in packets per second.
    ///
    /// The one bound on egress this node originates for itself, so it is refused rather than
    /// silently clamped: `validate_incoming_session_pix_config` rejects a ceiling below what a
    /// cycle of the widest accepted quota needs to finish inside
    /// `fill.finish_fraction × max_recovery_time`, which is 64 packets/s at the shipped defaults.
    ///
    /// Raising it only matters for a Session that has fallen behind; the planner asks for the rate
    /// the deadline needs and no more.
    ///
    /// Default is upstream's 250 packets/s, about 2.9 Mbps of Session data.
    #[default(default_pix_fill_max_rate())]
    #[serde(default = "default_pix_fill_max_rate")]
    pub fill_max_rate: u32,
    /// Fraction of `max_recovery_time` by which fill aims to have an under-served cycle finished,
    /// in `(0, 1]`.
    ///
    /// The rest of the budget is margin: for loss beyond the planner's allowance, for a mixnet
    /// delay spike, and for the successor's commitment and deposit round trip. A lower fraction
    /// finishes idle cycles sooner at a proportionally higher fill rate, and `fill_max_rate` is
    /// validated against that rate.
    ///
    /// An operator setting, rather than pinned with the other fill dials, because it is what sets
    /// the idle tariff's *timing* for a given `max_recovery_time`: a test Exit can keep a realistic
    /// deadline and still finish an idle cycle in a wait a test can afford.
    ///
    /// Default is upstream's, 0.75.
    #[default(default_pix_fill_finish_fraction())]
    #[serde(default = "default_pix_fill_finish_fraction")]
    pub fill_finish_fraction: f64,
    /// The PIX deposit pools this node serves as an Exit, by their id in the network's pool
    /// registry. A Session that offers any other pool is refused.
    ///
    /// Once the node runs any `Pix` strategy, every pool listed needs a `Pix` stanza whose pool has
    /// the same `pool_id`; the node refuses to start otherwise.
    ///
    /// Default is the original pool alone, id 0, on the node-wide terms.
    #[default(default_pix_pools())]
    #[serde(default = "default_pix_pools")]
    pub pools: Vec<UserIncomingPixPoolConfig>,
}

/// One deposit pool this node serves as an Exit, and what it narrows for that pool's Sessions.
///
/// ```yaml
/// incoming_session_pix:
///   pools:
///     - id: 0
///     - id: 7
///       quota_range_max: 268435456
///       ssas_per_request: 1
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserIncomingPixPoolConfig {
    /// The pool's id in the network's pool registry; 0 is the original pool.
    pub id: PixPoolId,
    /// Lower bound of the quota this pool accepts, at least the node-wide `quota_range_min`.
    /// Default is the node-wide bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_range_min: Option<u64>,
    /// Upper bound of the quota this pool accepts, at most the node-wide `quota_range_max`.
    /// Default is the node-wide bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_range_max: Option<u64>,
    /// SSAs asked for in one request in this pool, at most the node-wide `ssas_per_request`.
    /// Default is the node-wide value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssas_per_request: Option<usize>,
}

impl UserIncomingPixPoolConfig {
    /// The upstream form, with an unset bound of the quota range taken from the node-wide one.
    fn to_upstream(&self, node_wide: &std::ops::RangeInclusive<u64>) -> IncomingPixPoolConfig {
        let mut pool = IncomingPixPoolConfig::new(self.id);
        if self.quota_range_min.is_some() || self.quota_range_max.is_some() {
            pool.quota_range = Some(
                self.quota_range_min.unwrap_or(*node_wide.start())
                    ..=self.quota_range_max.unwrap_or(*node_wide.end()),
            );
        }
        pool.ssas_per_request = self.ssas_per_request;
        pool
    }
}

fn default_pix_pools() -> Vec<UserIncomingPixPoolConfig> {
    IncomingSessionPixConfig::default()
        .pools
        .into_iter()
        .map(|pool| UserIncomingPixPoolConfig {
            id: pool.id,
            quota_range_min: pool.quota_range.as_ref().map(|range| *range.start()),
            quota_range_max: pool.quota_range.as_ref().map(|range| *range.end()),
            ssas_per_request: pool.ssas_per_request,
        })
        .collect()
}

// Every default below is read from upstream rather than restated, and the `#[default]` attributes
// call the same functions the `#[serde(default)]` ones do. Restating them let the two drift: the
// quota bounds carried a literal 128 MB / 512 MB here while a config file omitting them got
// upstream's ≈162 MiB / ≈649 MiB, so `UserIncomingSessionPixConfig::default()` and an empty stanza
// meant different things.
fn default_pix_quota_range_min() -> u64 {
    let range = IncomingSessionPixConfig::default().quota_range;
    *range.start()
}
fn default_pix_quota_range_max() -> u64 {
    let range = IncomingSessionPixConfig::default().quota_range;
    *range.end()
}
fn default_pix_max_live_cycle_bytes() -> u64 {
    IncomingSessionPixConfig::default().max_live_cycle_bytes
}
fn default_pix_max_ssa_delivery_time() -> Duration {
    SupervisorConfig::default().max_ssa_delivery_time
}
fn default_pix_max_deposit_wait() -> Duration {
    SupervisorConfig::default().max_deposit_wait
}
fn default_pix_resume_window() -> Duration {
    IncomingSessionPixConfig::default().resume_window
}
fn default_pix_max_recovery_time() -> Duration {
    SupervisorConfig::default().max_recovery_time
}
fn default_pix_ssas_per_request() -> usize {
    SupervisorConfig::default().ssas_per_request
}
fn default_pix_max_served_without_progress() -> u64 {
    SupervisorConfig::default().max_served_without_progress
}
fn default_pix_max_predeposit_packets() -> u64 {
    SupervisorConfig::default().max_predeposit_packets
}
fn default_pix_allow_dynamic_ssa_batches() -> bool {
    SupervisorConfig::default().allow_dynamic_ssa_batches
}
fn default_pix_drain_after_close() -> bool {
    SupervisorConfig::default().fill.drain_after_close
}
fn default_pix_fill_enabled() -> bool {
    SupervisorConfig::default().fill.enabled
}
fn default_pix_fill_max_rate() -> u32 {
    SupervisorConfig::default().fill.max_rate
}
fn default_pix_fill_finish_fraction() -> f64 {
    SupervisorConfig::default().fill.finish_fraction
}

/// Subset of various selected HOPR library network-related configuration options.
#[serde_with::serde_as]
#[derive(Debug, Clone, PartialEq, smart_default::SmartDefault, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserHoprNetworkConfig {
    /// How long it takes before HOPR Session is considered idle and is closed automatically
    #[default(default_session_idle_timeout())]
    #[serde(default = "default_session_idle_timeout", with = "humantime_serde")]
    pub session_idle_timeout: Duration,
    /// Deprecated and ignored: hopr-lib removed the Session tag partition this limit configured
    /// (hoprnet#8837). Kept so existing configs still load; it will be removed in a later release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_sessions: Option<usize>,
    /// How many retries are made to establish an outgoing HOPR Session
    #[default(default_session_establish_max_retries())]
    #[serde(default = "default_session_establish_max_retries")]
    pub session_establish_max_retries: usize,
    /// The time interval for which to consider peer re-probing in seconds
    #[default(default_probe_recheck_threshold())]
    #[serde(default = "default_probe_recheck_threshold", with = "humantime_serde")]
    pub probe_recheck_threshold: Duration,
    /// Deprecated and ignored.
    ///
    /// Probes are generated on demand since hopr-ct-full-network 0.12 and paced by hopr-lib's
    /// `ProbeConfig::pace`, so no probing round is left for this interval to time. It is still
    /// accepted, with any value, so that configs written for earlier versions keep the node
    /// starting; the node logs a warning when it is set.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "humantime_serde"
    )]
    pub probe_interval: Option<Duration>,
    /// Spacing between generated probes at a `probe_dial` of 1.0.
    ///
    /// Probes are generated on demand, so this is the only clock on probing: probes go out
    /// `probe_pace / probe_dial` apart. `0s` removes the spacing, and probes then go out as fast as
    /// the parallel-probe limit allows.
    #[default(default_probe_pace())]
    #[serde(default = "default_probe_pace", with = "humantime_serde")]
    pub probe_pace: Duration,
    /// Multiplier on the probing rate set by `probe_pace`, applied when the node starts.
    ///
    /// `2.0` probes twice as often, `0.1` a tenth as often. `0` stops generated probing; manual
    /// pings still work. Must be a finite number that is not negative.
    #[default(default_probe_dial())]
    #[serde(default = "default_probe_dial")]
    pub probe_dial: f64,
    /// Share of the outgoing packet slots kept for probes while session data is queued.
    ///
    /// A floor, not a cap: when no session data waits, probes go out at the `probe_pace` /
    /// `probe_dial` rate. `0.1` lets 9 session packets go before each probe; `0` sends probes only
    /// when no session data waits. Must be finite and in `0.0..=0.5`.
    #[default(default_probe_share())]
    #[serde(default = "default_probe_share")]
    pub probe_share: f64,
    /// How long the loopback probe outcomes over a channel are counted.
    ///
    /// A longer window delays noticing that a relay stopped returning probes by up to the added span.
    #[default(default_loopback_window())]
    #[serde(default = "default_loopback_window", with = "humantime_serde")]
    pub loopback_window: Duration,
    /// Candidate-path and weighting policy used by CT traffic and automatic routing.
    ///
    /// A CT node that must keep remote relayers observable can raise
    /// `latency_halflife` and `max_cached_paths`: the first avoids making a
    /// high-RTT path effectively weightless and the second widens the enumerated
    /// candidate set; whether a slow path is then dropped is decided by the
    /// latency prune controlled by `min_paths_anonymity_floor`.
    #[serde(default)]
    pub path_planner: PathPlannerConfig,
    /// Should local addresses be announced on-chain?
    #[serde(default)]
    pub announce_local_addresses: bool,
    /// Should local addresses be preferred when dialing a peer?
    #[serde(default)]
    pub prefer_local_addresses: bool,
    /// Outgoing ticket winning probability.
    #[default(default_outgoing_ticket_winning_prob())]
    #[serde(default = "default_outgoing_ticket_winning_prob")]
    pub outgoing_ticket_winning_prob: Option<f64>,
    /// Outgoing ticket price.
    #[serde(default)]
    #[serde_as(as = "Option<serde_with::DisplayFromStr>")]
    pub outgoing_ticket_price: Option<HoprBalance>,
    /// Minimum incoming ticket price.
    ///
    /// The value cannot be lower than the minimum network ticket price multiplied by the node's path position,
    /// and will default to that value whenever it is lower.
    #[serde(default)]
    #[serde_as(as = "Option<serde_with::DisplayFromStr>")]
    pub min_incoming_ticket_price: Option<HoprBalance>,
    /// Packet mixer configuration.
    ///
    /// Controls the minimum delay, delay spread, and buffer capacity of the HOPR packet mixer.
    /// When omitted from the config file, falls back to `HOPR_INTERNAL_MIXER_*` env vars,
    /// then to compiled-in defaults (0 ms min, 20 ms spread, 20 000 capacity). Accepts either the
    /// current nested shape or the pre-#8569 flat one.
    #[default(build_mixer_cfg_from_env())]
    #[serde(
        default = "build_mixer_cfg_from_env",
        deserialize_with = "deserialize_mixer_config"
    )]
    pub mixer: MixerConfig,
    /// PIX global configuration.
    #[serde(default)]
    pub pix: UserPixGlobalConfig,
    /// PIX configuration for incoming sessions (Exit node).
    #[serde(default)]
    pub incoming_session_pix: UserIncomingSessionPixConfig,
}

/// Subset of the [`HoprLibConfig`] that is tuned to be user-facing and more user-friendly.
#[derive(Debug, Clone, PartialEq, smart_default::SmartDefault, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserHoprLibConfig {
    /// Determines whether the node should be advertised publicly on-chain.
    #[default(just_true())]
    #[serde(default = "just_true")]
    pub announce: bool,
    /// Configuration related to host specifics
    #[default(default_host())]
    #[serde(default = "default_host")]
    pub host: HostConfig,
    /// Safe and Module configuration
    #[serde(default)]
    pub safe_module: SafeModule,
    /// Various HOPR-network and transport-related configuration options.
    #[serde(default)]
    pub network: UserHoprNetworkConfig,
    /// Path to a file that stores the unredeemed incoming tickets and the outgoing ticket indices.
    ///
    /// The file will be in the `redb` file format and can contain already existing tickets.
    /// If the file does not exist, it will be created.
    ///
    /// If omitted, `tickets.redb` inside the data directory (`db.data`) is used. If no data directory
    /// is set either, a temporary file is created and deleted on application exit: the node then loses
    /// its unredeemed tickets and issues already used outgoing ticket indices again after a restart.
    ///
    /// The file must not be shared between nodes. Make sure the file is secure and not accessible
    /// by unauthorized users on production.
    #[serde(default)]
    pub ticket_storage_file: Option<String>,
}

// NOTE: this intentionally does not validate (0.0.0.0) to force user to specify
// their external IP.
#[inline]
fn default_host() -> HostConfig {
    HostConfig {
        address: HostType::IPv4(hopr_lib::config::DEFAULT_HOST.to_owned()),
        port: hopr_lib::config::DEFAULT_PORT,
    }
}

/// Re-types a host whose declared type does not match its content. Upstream rejects such hosts
/// but older hoprd accepted them. Anything else is left to fail validation.
pub(crate) fn normalize_host_type(host: HostConfig) -> HostConfig {
    let address = retyped_ipv6_literal(&host.address)
        .unwrap_or_else(|| retyped_as_ipv4_or_domain(host.address));
    HostConfig {
        address,
        port: host.port,
    }
}

/// An IPv6 literal of any type, bracketed or not, as canonical `IPv6`; IPv4-mapped as `IPv4`.
fn retyped_ipv6_literal(address: &HostType) -> Option<HostType> {
    let (HostType::Domain(value) | HostType::IPv4(value) | HostType::IPv6(value)) = address;
    let trimmed = value.trim();
    let ip: std::net::Ipv6Addr = trimmed
        .strip_prefix('[')
        .and_then(|bracketed| bracketed.strip_suffix(']'))
        .unwrap_or(trimmed)
        .parse()
        .ok()?;

    let retyped = match ip.to_ipv4_mapped() {
        Some(ipv4) => HostType::IPv4(ipv4.to_string()),
        None => HostType::IPv6(ip.to_string()),
    };
    if &retyped != address {
        tracing::warn!(host = %value, ?retyped, "host does not match its type, re-typing it");
    }
    Some(retyped)
}

/// Swaps a `Domain` holding an IPv4 literal and an `IPv4` holding a DNS name.
fn retyped_as_ipv4_or_domain(address: HostType) -> HostType {
    match address {
        HostType::Domain(value) if value.trim().parse::<std::net::Ipv4Addr>().is_ok() => {
            tracing::warn!(host = %value, "host is configured as a domain but is an IPv4 address, using the IPv4 type");
            HostType::IPv4(value.trim().to_owned())
        }
        HostType::IPv4(value)
            if value.trim().parse::<std::net::Ipv4Addr>().is_err()
                && looks_like_domain(value.trim()) =>
        {
            tracing::warn!(host = %value, "host is configured as an IPv4 address but is a domain name, using the domain type");
            HostType::Domain(value.trim().to_owned())
        }
        other => other,
    }
}

impl From<UserHoprLibConfig> for HoprLibConfig {
    fn from(value: UserHoprLibConfig) -> Self {
        let supervision_defaults = SupervisorConfig::default();
        HoprLibConfig {
            host: normalize_host_type(value.host),
            publish: value.announce,
            safe_module: value.safe_module,
            protocol: HoprProtocolConfig {
                transport: TransportConfig {
                    announce_local_addresses: value.network.announce_local_addresses,
                    prefer_local_addresses: value.network.prefer_local_addresses,
                },
                packet: HoprPacketPipelineConfig {
                    codec: HoprCodecConfig {
                        outgoing_win_prob: value
                            .network
                            .outgoing_ticket_winning_prob
                            .and_then(|v| WinningProbability::try_from_f64(v).ok()),
                        outgoing_ticket_price: value.network.outgoing_ticket_price,
                        min_incoming_ticket_price: value.network.min_incoming_ticket_price,
                        // Bounded replay detection, added upstream with hoprnet#8590: a sharded
                        // tag filter whose capacity and shard count are sized upstream against the
                        // deployed profile. Named so a new upstream field fails to compile here.
                        replay_filter: Default::default(),
                    },
                    pipeline: PacketPipelineConfig {
                        // Tighter than the library default, which errs long because it cannot know
                        // the session frame timeout. Ours is 3 s, past which a held return packet
                        // is discarded by the receiver anyway -- so waiting longer cannot deliver
                        // it and only holds up every other packet this node originates, since
                        // routing resolution preserves submission order.
                        surb_resolution_wait: Some(Duration::from_secs(1)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                // Simulated transit-latency shim (testing only); production leaves it disabled.
                transit_latency: None,
                probe: ProbeConfig {
                    pace: value.network.probe_pace,
                    recheck_threshold: value.network.probe_recheck_threshold,
                    ..Default::default()
                },
                session: SessionGlobalConfig {
                    idle_timeout: value.network.session_idle_timeout,
                    establish_max_retries: value.network.session_establish_max_retries,
                    tag_allocator: TagAllocatorConfig::default(),
                    ..Default::default()
                },
                pix: PixGlobalConfig {
                    num_ssa_parts: value.network.pix.num_ssa_parts,
                    ssa_part_size: value.network.pix.ssa_part_size,
                    additional_shares: value.network.pix.additional_shares,
                    max_ssas_per_request: value.network.pix.max_ssas_per_request,
                    // Exit-side reconstructor capacity is not yet exposed in `UserPixGlobalConfig`,
                    // so operators get upstream's defaults. Listed rather than swept up by
                    // `..Default::default()` on purpose: the exhaustive literal is what turns a new
                    // upstream field into a compile error here instead of a silent default.
                    reconstructor: Default::default(),
                },
                incoming_session_pix_config: IncomingSessionPixConfig {
                    enforce_pix: value.network.incoming_session_pix.enforce_pix,
                    quota_range: value.network.incoming_session_pix.quota_range_min
                        ..=value.network.incoming_session_pix.quota_range_max,
                    pools: value
                        .network
                        .incoming_session_pix
                        .pools
                        .iter()
                        .map(|pool| {
                            pool.to_upstream(
                                &(value.network.incoming_session_pix.quota_range_min
                                    ..=value.network.incoming_session_pix.quota_range_max),
                            )
                        })
                        .collect(),
                    max_live_cycle_bytes: value.network.incoming_session_pix.max_live_cycle_bytes,
                    resume_window: value.network.incoming_session_pix.resume_window,
                    supervision: SupervisorConfig {
                        max_ssa_delivery_time: value
                            .network
                            .incoming_session_pix
                            .max_ssa_delivery_time,
                        max_deposit_wait: value.network.incoming_session_pix.max_deposit_wait,
                        max_recovery_time: value.network.incoming_session_pix.max_recovery_time,
                        ssas_per_request: value.network.incoming_session_pix.ssas_per_request,
                        allow_dynamic_ssa_batches: value
                            .network
                            .incoming_session_pix
                            .allow_dynamic_ssa_batches,
                        max_served_without_progress: value
                            .network
                            .incoming_session_pix
                            .max_served_without_progress,
                        max_predeposit_packets: value
                            .network
                            .incoming_session_pix
                            .max_predeposit_packets,
                        // Upstream defaults, named so a new upstream field fails to compile here.
                        // Some pair with the pinned reconstructor; exposing them breaks `validate`.
                        // Three more only apply at a batch size of two or more, not hoprd's default.
                        // `commitment_recommit_interval` is sized upstream for the deployed profile.
                        max_failed_cycles: supervision_defaults.max_failed_cycles,
                        max_recovery_idle: supervision_defaults.max_recovery_idle,
                        max_recovery_silence: supervision_defaults.max_recovery_silence,
                        max_shareless_surbs: supervision_defaults.max_shareless_surbs,
                        max_off_front_share_fraction: supervision_defaults
                            .max_off_front_share_fraction,
                        min_share_order_sample: supervision_defaults.min_share_order_sample,
                        tombstone_retention_window: supervision_defaults.tombstone_retention_window,
                        commitment_recommit_interval: supervision_defaults
                            .commitment_recommit_interval,
                        ssa_request_resend_interval: supervision_defaults
                            .ssa_request_resend_interval,
                        max_opening_ssa_request_resends: supervision_defaults
                            .max_opening_ssa_request_resends,
                        // Four of the seven are hoprd dials: whether the Exit fills at all, the
                        // ceiling on what it originates for itself, whether a close mid-cycle
                        // drains or tears down, and where in `max_recovery_time` fill aims to be
                        // done. All four are deployment choices an operator can make from the
                        // outside; the aim point sets when an idle cycle completes, which is what a
                        // test Exit with a realistic deadline needs to move.
                        //
                        // The remaining three are the rate law's own shape rather than a deployment
                        // choice, and are named for the same reason everything above is.
                        // `heartbeat` is the floor while the application covers the need, and it is
                        // what refreshes the Entry's idle eviction; `loss_margin` pays for
                        // return-path loss and is validated against a range an operator cannot
                        // usefully explore from the outside; `min_surb_reserve` is a ceiling on a
                        // value the Exit derives per Session from the buffer the *Entry* announced,
                        // so a number set here is not the number that binds.
                        fill: PixFillConfig {
                            enabled: value.network.incoming_session_pix.fill_enabled,
                            max_rate: value.network.incoming_session_pix.fill_max_rate,
                            drain_after_close: value.network.incoming_session_pix.drain_after_close,
                            heartbeat: supervision_defaults.fill.heartbeat,
                            finish_fraction: value
                                .network
                                .incoming_session_pix
                                .fill_finish_fraction,
                            loss_margin: supervision_defaults.fill.loss_margin,
                            min_surb_reserve: supervision_defaults.fill.min_surb_reserve,
                        },
                    },
                },
                path_planner: value.network.path_planner,
                counter_flush_interval: HoprProtocolConfig::default().counter_flush_interval,
                // Same standing as `counter_flush_interval` above: an interval at which telemetry
                // is folded into the network graph, not a knob hoprd exposes. Taken from upstream's
                // default rather than restated, so the number lives in one place.
                surb_flush_interval: HoprProtocolConfig::default().surb_flush_interval,
                // How often the transport rechecks the graph for SURB-starved peers and confirms
                // them with a loopback (hoprnet#8885). Upstream's default, as the intervals above.
                surb_collapse_recheck_interval: HoprProtocolConfig::default()
                    .surb_collapse_recheck_interval,
                // Relayer health is the path planner's mitigation for a relayer that stops replying
                // (hoprnet#8595). Both knobs stay at upstream's defaults: `1.0` is "as judged", and
                // `4` is how many races are remembered when judging a relayer. Named rather than
                // swept up by `..Default::default()` for the same reason as the fields above.
                latency_race_memory: HoprProtocolConfig::default().latency_race_memory,
                relayer_health_weight: HoprProtocolConfig::default().relayer_health_weight,
                // hoprnet#8780's silence detector only observes, so it keeps upstream's defaults.
                return_relayer_silence: HoprProtocolConfig::default().return_relayer_silence,
                output_priority: OutputPriorityConfig {
                    probe_share: value.network.probe_share,
                    ..HoprProtocolConfig::default().output_priority
                },
                mixer: value.network.mixer,
                stream: Default::default(),
            },
            ..Default::default()
        }
    }
}

impl Validate for UserHoprLibConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let lib_cfg = HoprLibConfig::from(self.clone());
        let mut errors = match lib_cfg.validate() {
            Ok(()) => ValidationErrors::new(),
            Err(errors) => errors,
        };

        // The node applies the same checks at startup, so fail here instead of after chain sync.
        let network = &self.network;
        if let Err(error) = hopr_network_graph::validate_loopback_window(network.loopback_window) {
            errors.add(
                "loopback_window",
                ValidationError::new("loopback_window").with_message(error.into()),
            );
        }
        if !(network.probe_dial.is_finite() && network.probe_dial >= 0.0) {
            errors.add(
                "probe_dial",
                ValidationError::new("probe_dial").with_message(
                    "probe_dial must be a finite number, 0 or above (0 stops generated probing)"
                        .into(),
                ),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// The `Pix` strategies have to cover the pools the Exit serves; see
/// [`MultiStrategyConfig::validate_pix_pools`](crate::strategy::MultiStrategyConfig::validate_pix_pools).
#[cfg(feature = "pix")]
fn validate_pix_pools(cfg: &HoprdConfig) -> Result<(), ValidationError> {
    let served: Vec<PixPoolId> = cfg
        .hopr
        .network
        .incoming_session_pix
        .pools
        .iter()
        .map(|pool| pool.id)
        .collect();
    cfg.strategy.validate_pix_pools(&served)
}

/// The main configuration object of the entire node.
///
/// The configuration is composed of individual configurations of corresponding
/// component configuration objects.
///
/// A default configuration YAML can be generated via `hoprd-cfg --default`.
#[derive(
    Debug, Serialize, Deserialize, Validate, Clone, PartialEq, smart_default::SmartDefault,
)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "pix", validate(schema(function = "validate_pix_pools")))]
pub struct HoprdConfig {
    /// Configuration related to hopr-lib functionality
    #[validate(nested)]
    #[serde(default)]
    pub hopr: UserHoprLibConfig,
    /// Configuration regarding the identity of the node
    #[validate(nested)]
    #[serde(default)]
    pub identity: Identity,
    /// Configuration of the underlying database engine
    #[validate(nested)]
    #[serde(default)]
    pub db: Db,
    /// Configuration relevant for the API of the node
    #[validate(nested)]
    #[serde(default)]
    pub api: Api,
    /// Configuration of the Session entry/exit node IP protocol forwarding.
    #[validate(nested)]
    #[serde(default)]
    pub session_ip_forwarding: SessionIpForwardingConfig,
    /// Blokli provider URL to connect to.
    #[validate(url)]
    #[default(default_blokli_url())]
    pub blokli_url: String,
    /// Optional override for the DNS resolution of the Blokli provider
    #[serde(default)]
    pub blokli_dns_override: Option<(IpAddr, Option<u16>)>,
    /// Maximum time to wait for the chain connector to sync the on-chain graph at startup.
    ///
    /// Nodes with many open channels need a longer window. Defaults to 5 minutes.
    #[serde(default = "default_connection_sync_timeout", with = "humantime_serde")]
    #[default(default_connection_sync_timeout())]
    pub connection_sync_timeout: Duration,
    /// Percentage (1..=100) of the on-chain accounts and channels that must be synced before the
    /// chain connector reports ready. Defaults to 100.
    ///
    /// Values below 100 can make the node purge the persisted tickets and outgoing ticket indices
    /// of channels that were not yet seen, losing unredeemed tickets.
    ///
    /// A lower value only makes sense on Entry nodes (and possibly Exit nodes) that want a faster
    /// startup. Relay nodes must keep 100.
    #[validate(range(min = 1, max = 100))]
    #[serde(default = "default_sync_tolerance")]
    #[default(default_sync_tolerance())]
    pub sync_tolerance: usize,
    /// How many times the node tries to connect to Blokli and sync the on-chain graph at startup
    /// before it exits, each within `connection_sync_timeout`. Attempts are separated by a delay
    /// that starts at 10 seconds and doubles up to 1 minute. Defaults to 3.
    #[validate(range(min = 1))]
    #[serde(default = "default_connection_attempts")]
    #[default(default_connection_attempts())]
    pub connection_attempts: u32,
    /// Configuration of underlying node behavior in the form strategies
    ///
    /// Strategies represent automatically executable behavior performed by
    /// the node given pre-configured triggers.
    #[validate(nested)]
    #[serde(default = "crate::strategy::hopr_default_strategies")]
    #[default(crate::strategy::hopr_default_strategies())]
    pub strategy: crate::strategy::MultiStrategyConfig,
}

impl HoprdConfig {
    pub fn as_redacted(&self) -> Self {
        let mut ret = self.clone();
        // redacting sensitive information
        match ret.api.auth {
            Auth::None => {}
            Auth::Token(_) => ret.api.auth = Auth::Token("<REDACTED>".to_owned()),
        }

        if ret.identity.private_key.is_some() {
            ret.identity.private_key = Some("<REDACTED>".to_owned());
        }

        "<REDACTED>".clone_into(&mut ret.identity.password);

        ret
    }

    pub fn as_redacted_string(&self) -> anyhow::Result<String> {
        let redacted_cfg = self.as_redacted();
        Ok(serde_json::to_string(&redacted_cfg)?)
    }
}

fn just_true() -> bool {
    true
}

// Local Blokli endpoint default; suitable for development. Production deployments must override via config or CLI.
fn default_blokli_url() -> String {
    "http://localhost:8080".to_string()
}

/// Default percentage of the on-chain state that must be synced at startup.
pub fn default_sync_tolerance() -> usize {
    100
}

/// Default number of attempts to connect to Blokli and sync at startup.
pub fn default_connection_attempts() -> u32 {
    3
}

/// Default maximum time to wait for the chain connector to sync at startup.
pub fn default_connection_sync_timeout() -> Duration {
    Duration::from_mins(5)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        str::FromStr,
    };

    use anyhow::Context;
    use clap::{Args, Command, FromArgMatches, Parser};
    use hopr_lib::{
        api::{
            graph::{
                NetworkGraphUpdate, NetworkGraphWrite,
                traits::{EdgeObservableWrite, EdgeWeightType},
            },
            types::{
                crypto::prelude::{Keypair, OffchainKeypair},
                primitive::prelude::Address,
            },
        },
        exports::transport::path::{HoprGraphPathSelector, traits::PathSelector},
    };
    use hopr_network_graph::ChannelGraph;
    use rstest::rstest;
    use tempfile::NamedTempFile;

    use super::*;

    #[rstest]
    #[case(HostType::Domain("1.2.3.45".into()), HostType::IPv4("1.2.3.45".into()))]
    #[case(HostType::Domain(" 34.12.9.101".into()), HostType::IPv4("34.12.9.101".into()))]
    #[case(HostType::IPv4("example.com".into()), HostType::Domain("example.com".into()))]
    #[case(HostType::IPv4("1.2.3.4".into()), HostType::IPv4("1.2.3.4".into()))]
    #[case(HostType::Domain("example.com".into()), HostType::Domain("example.com".into()))]
    #[case(HostType::Domain("".into()), HostType::Domain("".into()))]
    #[case(HostType::Domain("::1".into()), HostType::IPv6("::1".into()))]
    #[case(HostType::Domain("[2001:DB8::1]".into()), HostType::IPv6("2001:db8::1".into()))]
    #[case(HostType::IPv4(" 2001:db8:0::1".into()), HostType::IPv6("2001:db8::1".into()))]
    #[case(HostType::IPv6("2001:db8::1".into()), HostType::IPv6("2001:db8::1".into()))]
    #[case(HostType::Domain("[not-an-ip]".into()), HostType::Domain("[not-an-ip]".into()))]
    #[case(HostType::IPv6("[2001:DB8::1]".into()), HostType::IPv6("2001:db8::1".into()))]
    #[case(HostType::IPv4("::ffff:1.2.3.4".into()), HostType::IPv4("1.2.3.4".into()))]
    #[case(HostType::Domain("::ffff:1.2.3.4".into()), HostType::IPv4("1.2.3.4".into()))]
    fn host_type_is_resolved_from_content(#[case] given: HostType, #[case] expected: HostType) {
        let host = normalize_host_type(HostConfig {
            address: given,
            port: 9091,
        });
        assert_eq!(host.address, expected);
        assert_eq!(host.port, 9091);
    }

    pub fn example_cfg() -> anyhow::Result<HoprdConfig> {
        let safe_module = hopr_lib::config::SafeModule {
            safe_address: Address::from_str("0x0000000000000000000000000000000000000000")?,
            module_address: Address::from_str("0x0000000000000000000000000000000000000000")?,
        };

        let identity = Identity {
            file: "path/to/identity.file".to_string(),
            password: "change_me".to_owned(),
            private_key: None,
        };

        let host = HostConfig {
            address: HostType::IPv4("1.2.3.4".into()),
            port: 9091,
        };

        Ok(HoprdConfig {
            hopr: UserHoprLibConfig {
                host,
                safe_module,
                ..Default::default()
            },
            db: Db {
                data: "/app/db".to_owned(),
                ..Default::default()
            },
            identity,
            ..HoprdConfig::default()
        })
    }

    /// Every PIX knob this module hoists must survive the trip into [`HoprLibConfig`].
    ///
    /// The conversion is a hand-written literal of ~20 fields, half of them taken from the user
    /// config and half deliberately pinned to upstream's defaults, and the two halves look
    /// identical at the call site. So a field can stop being read — by a bad merge, or by a
    /// rewrite of one arm of the literal — while it still parses, still validates, still
    /// round-trips through YAML, and still carries a doc comment describing what it does. Nothing
    /// else in the tree notices: `localcluster` writes these knobs into a config file and asserts
    /// on node behaviour, which is downstream of the value hoprd actually passed.
    ///
    /// That is not hypothetical. `fill_enabled` and `fill_max_rate` were wired on `main`, and the
    /// merge that brought them onto the branch adding `drain_after_close` took the new fields from
    /// one side and the conversion block from the other — leaving both settable and inert, through
    /// a green CI and a full localcluster run.
    ///
    /// Hence: set every hoisted field to something that is *not* its default, convert once, and
    /// assert each one arrived. A field pinned to an upstream default on purpose does not belong
    /// here — the point is the ones that claim to be operator-facing.
    #[test]
    fn hoisted_pix_knobs_reach_the_library_config() {
        let mut cfg = UserHoprLibConfig::default();
        let pix = &mut cfg.network.pix;
        pix.num_ssa_parts = 2048;
        pix.ssa_part_size = 64;
        pix.additional_shares = Some(9);
        pix.max_ssas_per_request = 7;

        let exit = &mut cfg.network.incoming_session_pix;
        exit.enforce_pix = true;
        exit.quota_range_min = 111_000;
        exit.quota_range_max = 222_000;
        exit.max_ssa_delivery_time = Duration::from_secs(11);
        exit.max_deposit_wait = Duration::from_secs(13);
        exit.resume_window = Duration::from_secs(17);
        exit.max_live_cycle_bytes = 17_000_000;
        exit.max_recovery_time = Duration::from_secs(1900);
        exit.max_served_without_progress = 19;
        exit.max_predeposit_packets = 23;
        exit.ssas_per_request = 3;
        exit.allow_dynamic_ssa_batches = !exit.allow_dynamic_ssa_batches;
        exit.drain_after_close = !exit.drain_after_close;
        exit.fill_enabled = !exit.fill_enabled;
        exit.fill_max_rate = 137;
        exit.fill_finish_fraction = 0.6;

        // Cloned so the assertions below read against what was set, not a moved-from value.
        let (pix, exit) = (
            cfg.network.pix.clone(),
            cfg.network.incoming_session_pix.clone(),
        );
        let lib = HoprLibConfig::from(cfg);
        let global = &lib.protocol.pix;
        let incoming = &lib.protocol.incoming_session_pix_config;
        let supervision = &incoming.supervision;

        assert_eq!(global.num_ssa_parts, pix.num_ssa_parts);
        assert_eq!(global.ssa_part_size, pix.ssa_part_size);
        assert_eq!(global.additional_shares, pix.additional_shares);
        assert_eq!(global.max_ssas_per_request, pix.max_ssas_per_request);

        assert_eq!(incoming.enforce_pix, exit.enforce_pix);
        assert_eq!(
            incoming.quota_range,
            exit.quota_range_min..=exit.quota_range_max
        );
        assert_eq!(incoming.max_live_cycle_bytes, exit.max_live_cycle_bytes);
        assert_eq!(incoming.resume_window, exit.resume_window);

        assert_eq!(
            supervision.max_ssa_delivery_time,
            exit.max_ssa_delivery_time
        );
        assert_eq!(supervision.max_deposit_wait, exit.max_deposit_wait);
        assert_eq!(supervision.max_recovery_time, exit.max_recovery_time);
        assert_eq!(supervision.ssas_per_request, exit.ssas_per_request);
        assert_eq!(
            supervision.allow_dynamic_ssa_batches,
            exit.allow_dynamic_ssa_batches
        );
        assert_eq!(
            supervision.max_served_without_progress,
            exit.max_served_without_progress
        );
        assert_eq!(
            supervision.max_predeposit_packets,
            exit.max_predeposit_packets
        );

        assert_eq!(supervision.fill.enabled, exit.fill_enabled);
        assert_eq!(supervision.fill.max_rate, exit.fill_max_rate);
        assert_eq!(supervision.fill.finish_fraction, exit.fill_finish_fraction);
        assert_eq!(supervision.fill.drain_after_close, exit.drain_after_close);
    }

    /// The PIX resume window defaults to upstream's, parses as humantime, and is passed through
    /// unchanged, however large: upstream caps it against the session idle timeout at runtime.
    #[test]
    fn the_pix_resume_window_is_exposed_and_passed_through() -> anyhow::Result<()> {
        let default = UserIncomingSessionPixConfig::default();
        assert_eq!(
            default.resume_window,
            IncomingSessionPixConfig::default().resume_window
        );

        let parsed: UserIncomingSessionPixConfig = serde_saphyr::from_str("resume_window: 2m\n")?;
        assert_eq!(parsed.resume_window, Duration::from_secs(120));

        for window in [
            Duration::ZERO,
            Duration::from_secs(10),
            Duration::from_secs(86_400),
        ] {
            let mut cfg = UserHoprLibConfig::default();
            cfg.network.incoming_session_pix.resume_window = window;
            cfg.network.session_idle_timeout = Duration::from_secs(60);
            let lib = HoprLibConfig::from(cfg);
            assert_eq!(
                lib.protocol.incoming_session_pix_config.resume_window,
                window
            );
        }
        Ok(())
    }

    /// The pools an Exit serves reach the library config, each with what it narrows; a bound a
    /// pool leaves out is the node-wide one. Left out altogether, the node serves the original pool.
    #[test]
    fn the_served_pix_pools_reach_the_library_config() -> anyhow::Result<()> {
        let default = HoprLibConfig::from(UserHoprLibConfig::default());
        assert_eq!(
            default.protocol.incoming_session_pix_config.pools,
            IncomingSessionPixConfig::default().pools
        );

        let parsed: UserIncomingSessionPixConfig = serde_saphyr::from_str(
            "quota_range_min: 1000\nquota_range_max: 9000\nssas_per_request: 3\npools:\n  - id: 0\n  - id: 7\n    \
             quota_range_max: 5000\n    ssas_per_request: 1\n",
        )?;
        let mut cfg = UserHoprLibConfig::default();
        cfg.network.incoming_session_pix = parsed;
        let pools = HoprLibConfig::from(cfg)
            .protocol
            .incoming_session_pix_config
            .pools;

        assert_eq!(pools.len(), 2);
        assert_eq!(pools[0], IncomingPixPoolConfig::new(PixPoolId::ORIGINAL));
        assert_eq!(pools[1].id, PixPoolId::new(7));
        assert_eq!(pools[1].quota_range, Some(1000..=5000));
        assert_eq!(pools[1].ssas_per_request, Some(1));
        Ok(())
    }

    /// Once a node runs `Pix` strategies, every pool it serves as an Exit needs one, and no two
    /// strategies may run the same pool. A node without any PIX strategy is left alone.
    #[cfg(feature = "pix")]
    #[test]
    fn the_pix_strategies_have_to_cover_the_served_pools() -> anyhow::Result<()> {
        let with = |served: &[u8], strategies: &[u8]| -> anyhow::Result<HoprdConfig> {
            let mut cfg = HoprdConfig::default();
            cfg.hopr.network.incoming_session_pix.pools = served
                .iter()
                .map(|id| serde_saphyr::from_str(&format!("id: {id}\n")))
                .collect::<Result<_, _>>()?;
            cfg.strategy = serde_saphyr::from_str(&format!(
                "strategies: [{}]\n",
                strategies
                    .iter()
                    .map(|id| format!("{{ Pix: {{ pool: {{ pool_id: {id} }} }} }}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))?;
            Ok(cfg)
        };

        assert!(
            validate_pix_pools(&with(&[0], &[])?).is_ok(),
            "no PIX strategy at all"
        );
        assert!(validate_pix_pools(&with(&[0, 7], &[0, 7])?).is_ok());
        assert!(
            validate_pix_pools(&with(&[0], &[0, 7])?).is_ok(),
            "an Entry may use more pools"
        );

        let uncovered =
            validate_pix_pools(&with(&[0, 7], &[0])?).expect_err("pool 7 has no strategy");
        assert_eq!(uncovered.code, "pix_pool_without_strategy");
        let repeated =
            validate_pix_pools(&with(&[0], &[0, 0])?).expect_err("pool 0 has two strategies");
        assert_eq!(repeated.code, "pix_pool_repeated");
        Ok(())
    }

    /// The free predeposit budget defaults to upstream's, and zero — strict prepay — parses rather
    /// than being refused, because upstream supports it on purpose.
    #[test]
    fn the_pix_predeposit_budget_defaults_to_upstream_and_accepts_strict_prepay()
    -> anyhow::Result<()> {
        let parsed: UserIncomingSessionPixConfig = serde_saphyr::from_str("enforce_pix: true\n")?;
        assert_eq!(
            parsed.max_predeposit_packets,
            SupervisorConfig::default().max_predeposit_packets
        );

        let parsed: UserIncomingSessionPixConfig =
            serde_saphyr::from_str("max_predeposit_packets: 0\n")?;
        assert_eq!(parsed.max_predeposit_packets, 0);
        Ok(())
    }

    /// CT nodes must be able to trade locality for reachability. The fixture contains 60 healthy
    /// 20-ms relayers and one equally healthy 2-s relayer. It is intentionally implausible: the
    /// exaggerated RTT makes it clear that the remote route survived due to configuration rather
    /// than a chance ordering of similar routes.
    #[test]
    fn ct_remote_path_policy_reaches_the_transport_planner() -> anyhow::Result<()> {
        let network: UserHoprNetworkConfig = serde_saphyr::from_str(
            r#"
path_planner:
  # A deliberately generous half-life: a New-Zealand-scale RTT should remain useful to CT.
  latency_halflife: "10s"
  # Keep the remote candidate after the selector has enumerated 60 nearby alternatives.
  max_cached_paths: 128
  # Do not re-prune the retained set back to only the fastest relayers.
  min_paths_anonymity_floor: 0
  return_path_exploration: 0.25
"#,
        )?;

        let lib = HoprLibConfig::from(UserHoprLibConfig {
            network,
            ..Default::default()
        });
        let planner = lib.protocol.path_planner;

        assert_eq!(planner.latency_halflife, Duration::from_secs(10));
        assert_eq!(planner.max_cached_paths, 128);
        assert_eq!(planner.min_paths_anonymity_floor, 0);
        assert_eq!(planner.return_path_exploration, 0.25);
        assert!(lib.validate().is_ok(), "the tuned CT policy must be valid");

        let me = offchain_key(1);
        let destination = offchain_key(2);
        let remote = offchain_key(3);
        let graph = ChannelGraph::new(me);
        graph.set_ticket_face_value(hopr_lib::api::graph::traits::Balance::from(1u64));
        graph.add_node(destination);

        // 60 nearby relayers exceed both the default candidate cap (50) and the default
        // consistency floor (8). The final relayer models the remote region.
        for index in 3..=63 {
            let relay = offchain_key(index);
            graph.add_node(relay);
            let latency = if relay == remote { 2_000 } else { 20 };
            add_healthy_edge(&graph, &me, &relay, latency);
            add_healthy_edge(&graph, &relay, &destination, latency);
        }

        let defaults = PathPlannerConfig::default();
        let default_selector = HoprGraphPathSelector::new(
            me,
            graph.clone(),
            defaults.max_cached_paths,
            defaults.edge_penalty,
            defaults.min_ack_rate,
            defaults.min_paths_anonymity_floor,
        );
        let default_paths = default_selector.select_path(me, destination, 1)?;
        assert!(
            !default_paths
                .iter()
                .any(|path| path.path.first() == Some(&remote)),
            "the deliberately remote relayer must demonstrate the default latency-only exclusion"
        );

        let tuned_selector = HoprGraphPathSelector::new(
            me,
            graph,
            planner.max_cached_paths,
            planner.edge_penalty,
            planner.min_ack_rate,
            planner.min_paths_anonymity_floor,
        );
        let tuned_paths = tuned_selector.select_path(me, destination, 1)?;
        assert!(
            tuned_paths
                .iter()
                .any(|path| path.path.first() == Some(&remote)),
            "the CT policy must retain a healthy remote relayer among its candidates"
        );

        Ok(())
    }

    fn offchain_key(byte: u8) -> hopr_lib::api::OffchainPublicKey {
        *OffchainKeypair::from_secret(&[byte; 32])
            .expect("a non-zero test scalar is a valid offchain key")
            .public()
    }

    fn add_healthy_edge(
        graph: &ChannelGraph,
        source: &hopr_lib::api::OffchainPublicKey,
        destination: &hopr_lib::api::OffchainPublicKey,
        latency_ms: u64,
    ) {
        graph.upsert_edge(source, destination, |observation| {
            observation.record(EdgeWeightType::Connected(true));
            observation.record(EdgeWeightType::Immediate(Ok(Duration::from_millis(
                latency_ms,
            ))));
            observation.record(EdgeWeightType::Intermediate(Ok(Duration::from_millis(
                latency_ms,
            ))));
            observation.record(EdgeWeightType::Balance(Some(
                hopr_lib::api::graph::traits::Balance::from(1_000u64),
            )));
        });
        graph
            .add_edge(source, destination)
            .expect("test edge must be added");
    }

    #[test]
    fn absent_path_planner_settings_keep_transport_defaults() {
        let lib = HoprLibConfig::from(UserHoprLibConfig::default());
        assert_eq!(lib.protocol.path_planner, PathPlannerConfig::default());
    }

    /// The other half of the literal: the fields hoprd pins on purpose stay pinned.
    ///
    /// Without this, "wire everything up" would be a passing answer to the test above, and the
    /// reasoning recorded in that block — that `max_recovery_idle` and
    /// `tombstone_retention_window` pair with a reconstructor hoprd does not surface, that the
    /// fill rate law is sized against that same reconstructor — would be enforced by nothing.
    #[test]
    fn unhoisted_pix_policy_stays_at_upstream_defaults() {
        let defaults = SupervisorConfig::default();
        let lib = HoprLibConfig::from(UserHoprLibConfig::default());
        let supervision = &lib.protocol.incoming_session_pix_config.supervision;

        assert_eq!(supervision.max_failed_cycles, defaults.max_failed_cycles);
        assert_eq!(supervision.max_recovery_idle, defaults.max_recovery_idle);
        assert_eq!(
            supervision.max_shareless_surbs,
            defaults.max_shareless_surbs
        );
        assert_eq!(
            supervision.max_off_front_share_fraction,
            defaults.max_off_front_share_fraction
        );
        assert_eq!(
            supervision.min_share_order_sample,
            defaults.min_share_order_sample
        );
        assert_eq!(
            supervision.tombstone_retention_window,
            defaults.tombstone_retention_window
        );
        assert_eq!(
            supervision.commitment_recommit_interval,
            defaults.commitment_recommit_interval
        );

        assert_eq!(supervision.fill.heartbeat, defaults.fill.heartbeat);
        assert_eq!(supervision.fill.loss_margin, defaults.fill.loss_margin);
        assert_eq!(
            supervision.fill.min_surb_reserve,
            defaults.fill.min_surb_reserve
        );

        assert_eq!(lib.protocol.pix.reconstructor, Default::default());
    }

    #[test]
    fn custom_ticket_parameters_should_parse_from_yaml_and_reach_the_library_config()
    -> anyhow::Result<()> {
        let network: UserHoprNetworkConfig = serde_saphyr::from_str(
            r#"
outgoing_ticket_winning_prob: 0.5
outgoing_ticket_price: "0.03 wxHOPR"
min_incoming_ticket_price: "0.06 wxHOPR"
"#,
        )?;

        assert_eq!(network.outgoing_ticket_winning_prob, Some(0.5));
        assert_eq!(
            network.outgoing_ticket_price,
            Some(HoprBalance::from_str("0.03 wxHOPR")?)
        );
        assert_eq!(
            network.min_incoming_ticket_price,
            Some(HoprBalance::from_str("0.06 wxHOPR")?)
        );

        let lib = HoprLibConfig::from(UserHoprLibConfig {
            network: network.clone(),
            ..Default::default()
        });
        let codec = &lib.protocol.packet.codec;

        assert_eq!(
            codec.outgoing_win_prob.map(|p| p.as_f64()),
            network.outgoing_ticket_winning_prob
        );
        assert_eq!(codec.outgoing_ticket_price, network.outgoing_ticket_price);
        assert_eq!(
            codec.min_incoming_ticket_price,
            network.min_incoming_ticket_price
        );
        Ok(())
    }

    #[rstest]
    #[case(
        "api:\n  host:\n    address:\n      IPv6: \"::1\"\n    port: 3001\n",
        "[::1]:3001"
    )]
    #[case(
        "api:\n  host:\n    address: !IPv6 \"2001:db8::1\"\n    port: 3001\n",
        "[2001:db8::1]:3001"
    )]
    fn ipv6_api_host_should_parse_from_yaml_into_a_bindable_address(
        #[case] api_section: &str,
        #[case] listen_address: &str,
    ) -> anyhow::Result<()> {
        let cfg: HoprdConfig =
            serde_saphyr::from_str(&format!("blokli_url: http://localhost:8080\n{api_section}"))?;

        assert_eq!(cfg.api.host.to_string(), listen_address);
        listen_address.parse::<std::net::SocketAddr>()?;
        cfg.api.validate()?;

        Ok(())
    }

    #[test]
    fn ipv6_p2p_host_should_parse_from_yaml_and_reach_the_library_config() -> anyhow::Result<()> {
        let cfg: HoprdConfig = serde_saphyr::from_str(
            "blokli_url: http://localhost:8080\nhopr:\n  host:\n    address:\n      IPv6: 2001:db8::1\n    port: 9091\n",
        )?;

        let lib_cfg = HoprLibConfig::from(cfg.hopr);
        assert_eq!(
            lib_cfg.host,
            HostConfig {
                address: HostType::IPv6("2001:db8::1".into()),
                port: 9091,
            }
        );
        assert!(lib_cfg.host.validate().is_ok());

        Ok(())
    }

    #[test]
    fn connection_sync_timeout_should_default_to_five_minutes_when_omitted() -> anyhow::Result<()> {
        let cfg: HoprdConfig = serde_saphyr::from_str("blokli_url: http://localhost:8080\n")?;

        assert_eq!(cfg.connection_sync_timeout, Duration::from_secs(300));
        assert_eq!(
            HoprdConfig::default().connection_sync_timeout,
            Duration::from_secs(300)
        );

        Ok(())
    }

    #[test]
    fn connection_sync_timeout_should_be_read_from_config_when_present() -> anyhow::Result<()> {
        let cfg: HoprdConfig = serde_saphyr::from_str(
            "blokli_url: http://localhost:8080\nconnection_sync_timeout: 10m\n",
        )?;

        assert_eq!(cfg.connection_sync_timeout, Duration::from_secs(600));

        Ok(())
    }

    #[test]
    fn sync_tolerance_should_default_to_100_when_omitted() -> anyhow::Result<()> {
        let cfg: HoprdConfig = serde_saphyr::from_str("blokli_url: http://localhost:8080\n")?;

        assert_eq!(cfg.sync_tolerance, 100);
        assert_eq!(HoprdConfig::default().sync_tolerance, 100);

        Ok(())
    }

    #[test]
    fn sync_tolerance_should_be_read_from_config_when_present() -> anyhow::Result<()> {
        let cfg: HoprdConfig =
            serde_saphyr::from_str("blokli_url: http://localhost:8080\nsync_tolerance: 90\n")?;

        assert_eq!(cfg.sync_tolerance, 90);

        Ok(())
    }

    #[test]
    fn connection_attempts_should_default_to_3_and_be_read_from_config() -> anyhow::Result<()> {
        let cfg: HoprdConfig = serde_saphyr::from_str("blokli_url: http://localhost:8080\n")?;
        assert_eq!(cfg.connection_attempts, 3);

        let cfg: HoprdConfig =
            serde_saphyr::from_str("blokli_url: http://localhost:8080\nconnection_attempts: 5\n")?;
        assert_eq!(cfg.connection_attempts, 5);

        let cfg = HoprdConfig {
            connection_attempts: 0,
            ..Default::default()
        };
        assert!(
            cfg.validate()
                .is_err_and(|e| e.field_errors().contains_key("connection_attempts"))
        );

        Ok(())
    }

    #[rstest]
    #[case(0, false)]
    #[case(1, true)]
    #[case(100, true)]
    #[case(101, false)]
    fn sync_tolerance_should_be_validated_within_1_to_100(
        #[case] value: usize,
        #[case] valid: bool,
    ) {
        let cfg = HoprdConfig {
            sync_tolerance: value,
            ..Default::default()
        };

        let errors = cfg
            .validate()
            .err()
            .map(|e| e.field_errors().contains_key("sync_tolerance"));
        assert_eq!(errors.unwrap_or(false), !valid);
    }

    #[test]
    fn custom_ticket_parameters_should_default_when_omitted() -> anyhow::Result<()> {
        let network: UserHoprNetworkConfig = serde_saphyr::from_str("{}")?;

        assert_eq!(
            network.outgoing_ticket_winning_prob,
            default_outgoing_ticket_winning_prob()
        );
        assert_eq!(network.outgoing_ticket_price, None);
        assert_eq!(network.min_incoming_ticket_price, None);
        assert_eq!(network, UserHoprNetworkConfig::default());
        Ok(())
    }

    #[test]
    fn custom_ticket_prices_should_round_trip_through_yaml() -> anyhow::Result<()> {
        let mut cfg = example_cfg()?;
        cfg.hopr.network.outgoing_ticket_winning_prob = Some(0.25);
        cfg.hopr.network.outgoing_ticket_price = Some(HoprBalance::from_str("0.03 wxHOPR")?);
        cfg.hopr.network.min_incoming_ticket_price = Some(HoprBalance::from_str("0.06 wxHOPR")?);

        let yaml = serde_saphyr::to_string(&cfg)?;
        let from_yaml: HoprdConfig = serde_saphyr::from_str(&yaml)?;

        assert_eq!(cfg, from_yaml);
        Ok(())
    }

    #[test]
    fn custom_ticket_prices_should_reject_malformed_balances() {
        for bad in [
            "outgoing_ticket_price: \"not a balance\"",
            "outgoing_ticket_price: 0.03",
            "min_incoming_ticket_price: \"0.06 xDAI\"",
        ] {
            assert!(
                serde_saphyr::from_str::<UserHoprNetworkConfig>(bad).is_err(),
                "`{bad}` must not parse"
            );
        }
    }

    /// The ticket parameters ship commented out in the sample configs, so the plain parse tests
    /// above never see them. Uncomment them here so the documented values stay valid.
    #[test]
    fn sample_config_ticket_examples_should_parse_when_uncommented() -> anyhow::Result<()> {
        for (name, sample) in [
            (
                "compose",
                include_str!("../../deploy/compose/hoprd/conf/hoprd.cfg.yaml"),
            ),
            (
                "nfpm",
                include_str!("../../deploy/nfpm/hoprd-sample.cfg.yaml"),
            ),
        ] {
            let uncommented = sample
                .lines()
                .map(|l| {
                    [
                        "outgoing_ticket_winning_prob:",
                        "outgoing_ticket_price:",
                        "min_incoming_ticket_price:",
                    ]
                    .iter()
                    .find_map(|key| {
                        l.trim_start()
                            .strip_prefix(&format!("# {key}"))
                            .map(|v| (key, v))
                    })
                    .map_or_else(|| l.to_owned(), |(key, v)| format!("    {key}{v}"))
                })
                .collect::<Vec<_>>()
                .join("\n");

            let cfg = serde_saphyr::from_str::<HoprdConfig>(&uncommented)
                .with_context(|| format!("{name} sample with ticket examples must deserialize"))?;
            let network = &cfg.hopr.network;
            assert!(network.outgoing_ticket_winning_prob.is_some(), "{name}");
            assert!(network.outgoing_ticket_price.is_some(), "{name}");
            assert!(network.min_incoming_ticket_price.is_some(), "{name}");
        }
        Ok(())
    }

    #[test]
    fn test_config_should_be_serializable_into_string() -> anyhow::Result<()> {
        let cfg = example_cfg()?;
        let yaml = serde_saphyr::to_string(&cfg)?;
        let from_yaml: HoprdConfig = serde_saphyr::from_str(&yaml)?;
        assert_eq!(cfg, from_yaml);
        Ok(())
    }

    /// The sample configs are what operators copy, so each must parse, have valid strategies and
    /// keep the Safe allowance topped up.
    #[rstest]
    #[case::compose(include_str!("../../deploy/compose/hoprd/conf/hoprd.cfg.yaml"))]
    #[case::nfpm(include_str!("../../deploy/nfpm/hoprd-sample.cfg.yaml"))]
    fn sample_config_should_parse_validate_and_run_auto_approval(
        #[case] sample: &str,
    ) -> anyhow::Result<()> {
        let cfg = serde_saphyr::from_str::<HoprdConfig>(sample)
            .context("sample config must deserialize")?;
        // Only the strategy section: the compose sample leaves the identity password to the
        // environment, so the full config validates only for nfpm (tested below).
        cfg.strategy
            .validate()
            .context("sample strategies must validate")?;
        #[cfg(feature = "runtime-tokio")]
        assert!(
            cfg.strategy.strategies.iter().any(|s| matches!(
                s,
                crate::strategy::StrategyKind::AutoApproval(c) if *c == Default::default()
            )),
            "sample config must run AutoApproval with the default amounts"
        );
        Ok(())
    }

    #[test]
    fn nfpm_sample_config_should_parse_and_validate() -> anyhow::Result<()> {
        let cfg = serde_saphyr::from_str::<HoprdConfig>(include_str!(
            "../../deploy/nfpm/hoprd-sample.cfg.yaml"
        ))
        .context("nfpm sample config must deserialize")?;
        cfg.validate().context("nfpm sample config must validate")?;
        Ok(())
    }

    fn hopr_cfg_with_loopback_window(window: Duration) -> UserHoprLibConfig {
        let mut cfg = UserHoprLibConfig::default();
        cfg.network.loopback_window = window;
        cfg
    }

    #[test]
    fn default_hopr_config_should_validate_and_leave_the_probe_interval_unset() {
        let cfg = UserHoprLibConfig::default();
        assert_eq!(cfg.network.probe_interval, None);
        assert!(cfg.validate().is_ok());
    }

    /// A node upgraded with a config written for an earlier version must keep starting: the
    /// deprecated `probe_interval` is accepted with any value, including ones earlier versions
    /// rejected, and does not reach the probing configuration.
    #[rstest]
    #[case::earlier_default("60s")]
    #[case::localcluster("3s")]
    #[case::below_the_probe_timeout("500ms")]
    #[case::not_fitting_twice_in_the_window("61s")]
    fn a_config_with_the_deprecated_probe_interval_should_still_load_and_validate(
        #[case] interval: &str,
    ) -> anyhow::Result<()> {
        let network: UserHoprNetworkConfig = serde_saphyr::from_str(&format!(
            "probe_interval: \"{interval}\"\nprobe_recheck_threshold: \"120s\"\n"
        ))?;
        assert!(network.probe_interval.is_some());

        let cfg = UserHoprLibConfig {
            network,
            ..Default::default()
        };
        cfg.validate()
            .context("a legacy probe_interval must not fail validation")?;
        assert_eq!(
            HoprLibConfig::from(cfg).protocol.probe.interval,
            ProbeConfig::default().interval
        );
        Ok(())
    }

    #[test]
    fn probing_settings_should_reach_the_lib_config_with_pinned_defaults() -> anyhow::Result<()> {
        // Pinned in hoprd, not read from upstream: these three set the node's probe ticket spend.
        let defaults = HoprLibConfig::from(UserHoprLibConfig::default());
        assert_eq!(defaults.protocol.probe.pace, Duration::from_millis(500));
        assert_eq!(defaults.protocol.output_priority.probe_share, 0.1);
        assert_eq!(UserHoprNetworkConfig::default().probe_dial, 1.0);

        let network: UserHoprNetworkConfig =
            serde_saphyr::from_str("probe_pace: \"250ms\"\nprobe_dial: 0.25\nprobe_share: 0.4\n")?;
        assert_eq!(network.probe_dial, 0.25);
        let lib = HoprLibConfig::from(UserHoprLibConfig {
            network,
            ..Default::default()
        });
        assert_eq!(lib.protocol.probe.pace, Duration::from_millis(250));
        assert_eq!(lib.protocol.output_priority.probe_share, 0.4);
        Ok(())
    }

    #[rstest]
    #[case::zero(0.0, true)]
    #[case::half(0.5, true)]
    #[case::above_half(0.51, false)]
    #[case::negative(-0.1, false)]
    #[case::nan(f64::NAN, false)]
    fn probe_share_should_accept_only_values_up_to_half(#[case] share: f64, #[case] valid: bool) {
        let mut cfg = UserHoprLibConfig::default();
        cfg.network.probe_share = share;
        assert_eq!(cfg.validate().is_ok(), valid, "probe_share {share}");
    }

    #[rstest]
    #[case::off(0.0, true)]
    #[case::low(0.1, true)]
    #[case::ultra(3.0, true)]
    #[case::negative(-1.0, false)]
    #[case::nan(f64::NAN, false)]
    #[case::infinite(f64::INFINITY, false)]
    fn probe_dial_should_accept_only_finite_values_from_zero(
        #[case] dial: f64,
        #[case] valid: bool,
    ) {
        let mut cfg = UserHoprLibConfig::default();
        cfg.network.probe_dial = dial;
        match cfg.validate() {
            Ok(()) => assert!(valid, "{dial} must be rejected"),
            Err(errors) => {
                assert!(!valid, "{dial} must be accepted, got {errors}");
                assert!(errors.field_errors().contains_key("probe_dial"));
            }
        }
    }

    #[rstest]
    #[case::window_below_minimum(Duration::from_secs(5))]
    #[case::window_above_maximum(Duration::from_secs(3601))]
    fn hopr_config_should_reject_a_loopback_window_outside_the_range(
        #[case] window: Duration,
    ) -> anyhow::Result<()> {
        let errors = hopr_cfg_with_loopback_window(window)
            .validate()
            .expect_err("a window outside the range must be rejected");
        anyhow::ensure!(
            errors.field_errors().contains_key("loopback_window"),
            "expected a loopback_window error, got {errors}"
        );
        Ok(())
    }

    #[rstest]
    #[case::default_window(Duration::from_secs(120))]
    #[case::longer_window(Duration::from_secs(300))]
    #[case::short_window(Duration::from_secs(30))]
    fn hopr_config_should_validate_a_loopback_window_in_the_range(#[case] window: Duration) {
        assert!(hopr_cfg_with_loopback_window(window).validate().is_ok());
    }

    #[test]
    fn test_config_should_be_deserializable_from_a_string_in_a_file() -> anyhow::Result<()> {
        let mut config_file = NamedTempFile::new()?;
        let mut prepared_config_file = config_file.reopen()?;

        let cfg = example_cfg()?;
        let yaml = serde_saphyr::to_string(&cfg)?;
        config_file.write_all(yaml.as_bytes())?;

        let mut buf = String::new();
        prepared_config_file.read_to_string(&mut buf)?;
        let deserialized_cfg: HoprdConfig = serde_saphyr::from_str(&buf)?;

        assert_eq!(deserialized_cfg, cfg);

        Ok(())
    }

    /// TODO: This test attempts to deserialize the data structure incorrectly in the native build
    /// (`confirmations`` are an extra field), as well as misses the native implementation for the
    /// version satisfies check
    #[test]
    #[ignore]
    fn test_config_is_extractable_from_the_cli_arguments() -> anyhow::Result<()> {
        let pwnd = "rpc://pawned!";

        let mut config_file = NamedTempFile::new()?;

        let mut cfg = example_cfg()?;
        cfg.blokli_url = pwnd.to_owned();

        let yaml = serde_saphyr::to_string(&cfg)?;
        config_file.write_all(yaml.as_bytes())?;
        let cfg_file_path = config_file
            .path()
            .to_str()
            .context("file path should have a string representation")?
            .to_string();

        let cli_args = vec!["hoprd", "--configurationFilePath", cfg_file_path.as_str()];

        let mut cmd = Command::new("hoprd").version("0.0.0");
        cmd = crate::cli::CliArgs::augment_args(cmd);
        let derived_matches = cmd.try_get_matches_from(cli_args)?;
        let args = crate::cli::CliArgs::from_arg_matches(&derived_matches)?;

        // skipping validation
        let cfg = HoprdConfig::try_from(args)?;

        assert_eq!(cfg.blokli_url, pwnd.to_owned());

        Ok(())
    }

    /// Writes `cfg` to a temporary YAML file and returns the file (kept alive by
    /// the caller) together with its path.
    fn write_cfg_file(cfg: &HoprdConfig) -> anyhow::Result<(NamedTempFile, String)> {
        let mut config_file = NamedTempFile::new()?;
        let yaml = serde_saphyr::to_string(cfg)?;
        config_file.write_all(yaml.as_bytes())?;
        let path = config_file
            .path()
            .to_str()
            .context("file path should have a string representation")?
            .to_string();
        Ok((config_file, path))
    }

    #[test]
    fn validation_should_fail_when_required_values_are_missing_from_the_file() -> anyhow::Result<()>
    {
        let mut cfg = example_cfg()?;
        // Blank the password so the file on its own is genuinely invalid.
        cfg.identity.password = String::new();

        let (_file, cfg_path) = write_cfg_file(&cfg)?;

        let cli_args = crate::cli::CliArgs::try_parse_from([
            "hoprd",
            "--configurationFilePath",
            cfg_path.as_str(),
        ])?;
        let effective = HoprdConfig::try_from(cli_args)?;

        assert!(
            effective.validate().is_err(),
            "config with an empty password must fail validation on its own"
        );

        Ok(())
    }

    #[test]
    fn validation_should_pass_when_required_values_are_supplied_via_overrides() -> anyhow::Result<()>
    {
        let mut cfg = example_cfg()?;
        // Same file as the negative test: invalid on its own due to the empty password.
        cfg.identity.password = String::new();

        let (_file, cfg_path) = write_cfg_file(&cfg)?;

        // The password is supplied as a CLI/environment override (the exact code
        // path that `HOPRD_PASSWORD` feeds into), so the effective config is valid.
        let cli_args = crate::cli::CliArgs::try_parse_from([
            "hoprd",
            "--configurationFilePath",
            cfg_path.as_str(),
            "--password",
            "a-securely-provided-password",
        ])?;
        let effective = HoprdConfig::try_from(cli_args)?;

        assert!(
            effective.validate().is_ok(),
            "config must validate once the missing password is supplied via override"
        );

        Ok(())
    }

    #[test]
    fn validation_fails_when_no_identity_source() -> anyhow::Result<()> {
        let mut cfg = example_cfg()?;
        cfg.identity.file = String::new();
        cfg.identity.private_key = None;

        let err = cfg
            .validate()
            .expect_err("a config without any identity source must fail validation");
        let rendered = format!("{err:?}");
        assert!(
            rendered.contains("identity_source_missing"),
            "unexpected error: {rendered}"
        );

        Ok(())
    }

    #[test]
    fn validation_passes_with_private_key_and_no_file() -> anyhow::Result<()> {
        let mut cfg = example_cfg()?;
        cfg.identity.file = String::new();
        // A valid 128-hex private key satisfies both the source requirement and the key format.
        cfg.identity.private_key = Some(format!("0x{}", "a".repeat(128)));

        cfg.validate()
            .context("a private key alone should satisfy the identity source requirement")?;

        Ok(())
    }

    #[test]
    fn validation_passes_with_identity_file_and_no_key() -> anyhow::Result<()> {
        // `example_cfg` sets `identity.file` and leaves `private_key` unset.
        let cfg = example_cfg()?;

        cfg.validate()
            .context("an identity file alone should satisfy the identity source requirement")?;

        Ok(())
    }

    /// Pulls the uniform engine's `delay_range` out of a `MixerConfig`; panics on `Poisson`, since
    /// hoprd only ever builds the uniform engine (see `build_mixer_cfg_from_env`).
    fn uniform_delay_range(cfg: &hopr_lib::config::MixerConfig) -> Duration {
        match cfg.mixer_type {
            MixerType::Uniform(uniform) => uniform.delay_range,
            #[allow(unreachable_patterns)]
            _ => panic!("hoprd's mixer config must select the Uniform engine"),
        }
    }

    #[test]
    fn explicit_mixer_section_round_trips() -> anyhow::Result<()> {
        use std::time::Duration;

        let mut cfg = example_cfg()?;
        cfg.hopr.network.mixer = hopr_lib::config::MixerConfig {
            capacity: 5_000,
            mixer_type: MixerType::Uniform(UniformConfig {
                min_delay: Duration::from_millis(0),
                delay_range: Duration::from_millis(15),
            }),
        };
        let yaml = serde_saphyr::to_string(&cfg)?;
        let from_yaml: HoprdConfig = serde_saphyr::from_str(&yaml)?;
        assert_eq!(cfg, from_yaml);
        assert!(!yaml.contains("metric_delay_window"));
        let lib_cfg: HoprLibConfig = cfg.hopr.into();
        assert_eq!(
            uniform_delay_range(&lib_cfg.protocol.mixer),
            Duration::from_millis(15)
        );

        Ok(())
    }

    /// A config.yaml saved before #8569's `MixerConfig` refactor has `min_delay`/`delay_range`
    /// flat on the mixer section. It must still load, mapped onto the uniform engine.
    #[test]
    fn legacy_flat_mixer_section_still_loads() -> anyhow::Result<()> {
        let yaml = r#"
            mixer:
              min_delay: 5ms
              delay_range: 15ms
              capacity: 5000
        "#;
        let cfg: UserHoprNetworkConfig = serde_saphyr::from_str(yaml)?;

        assert_eq!(cfg.mixer.capacity, 5_000);
        assert_eq!(
            cfg.mixer.mixer_type,
            MixerType::Uniform(UniformConfig {
                min_delay: Duration::from_millis(5),
                delay_range: Duration::from_millis(15),
            })
        );

        Ok(())
    }

    /// Upstream defaults an absent `mixer_type` to Poisson; hoprd must keep the uniform engine.
    #[test]
    fn mixer_section_without_mixer_type_selects_uniform() -> anyhow::Result<()> {
        let cfg: UserHoprNetworkConfig = serde_saphyr::from_str("mixer:\n  capacity: 5000\n")?;

        assert_eq!(cfg.mixer.capacity, 5_000);
        assert_eq!(
            cfg.mixer.mixer_type,
            MixerType::Uniform(UniformConfig::default())
        );

        Ok(())
    }

    #[test]
    fn the_surb_resolution_wait_should_be_tightened_for_hoprd() -> anyhow::Result<()> {
        use std::time::Duration;

        // hoprd knows something the library cannot: its sessions time frames out at 3 s, past which
        // a held return packet is discarded by the receiver anyway. The library default errs long
        // for want of that knowledge, so leaving it unset would stall every other packet this node
        // originates behind one that can no longer be delivered.
        let cfg = example_cfg()?;
        let lib_cfg: HoprLibConfig = cfg.hopr.into();

        assert_eq!(
            lib_cfg.protocol.packet.pipeline.surb_resolution_wait,
            Some(Duration::from_secs(1)),
            "hoprd must override the library default rather than inherit it"
        );
        Ok(())
    }

    #[test]
    fn mixer_env_var_fallback_is_read() {
        use std::time::Duration;

        // Baseline: no env vars → compiled-in defaults.
        let base = build_mixer_cfg_from_env();
        assert_eq!(
            uniform_delay_range(&base),
            UniformConfig::default().delay_range
        );

        // With env var set → value is picked up.
        unsafe { std::env::set_var("HOPR_INTERNAL_MIXER_DELAY_RANGE_IN_MS", "42") };
        let with_env = build_mixer_cfg_from_env();
        unsafe { std::env::remove_var("HOPR_INTERNAL_MIXER_DELAY_RANGE_IN_MS") };
        assert_eq!(uniform_delay_range(&with_env), Duration::from_millis(42));

        // SmartDefault path (hopr.network absent from YAML) also reads env vars.
        unsafe { std::env::set_var("HOPR_INTERNAL_MIXER_DELAY_RANGE_IN_MS", "7") };
        let default_net = UserHoprNetworkConfig::default();
        unsafe { std::env::remove_var("HOPR_INTERNAL_MIXER_DELAY_RANGE_IN_MS") };
        assert_eq!(
            uniform_delay_range(&default_net.mixer),
            Duration::from_millis(7)
        );
    }
}
