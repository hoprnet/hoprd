use std::{
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

use clap::{ArgAction, Parser, builder::ValueParser};
use hopr_chain_connector::Address;
use hopr_lib::config::{HostConfig, HostType};
use hoprd_api::config::Auth;
use serde::{Deserialize, Serialize};

use anyhow::{Context, anyhow};

use crate::config::HoprdConfig;

pub const DEFAULT_API_HOST: &str = "localhost";
pub const DEFAULT_API_PORT: u16 = 3001;

pub const MINIMAL_API_TOKEN_LENGTH: usize = 8;

/// Sentinel host for the session listen host that triggers local-IP auto-detection.
///
/// Used by container deployments that cannot know their routable IP ahead of time:
/// `auto` (or `auto:<port>`) is resolved by `pick_local_ip` in [`HoprdConfig::try_from`].
/// Native deployments that leave the value unset keep the `127.0.0.1:0` default.
pub const SESSION_LISTEN_HOST_AUTO: &str = "auto";

fn parse_host(s: &str) -> Result<HostConfig, String> {
    HostConfig::from_str(s)
        .map_err(|e| format!("{e}; expected <ipv4>:<port>, [<ipv6>]:<port> or <domain>:<port>"))
}

/// Parses the session listen host, additionally accepting the [`SESSION_LISTEN_HOST_AUTO`]
/// sentinel (`auto` or `auto:<port>`). The sentinel is carried as a `Domain` host and
/// resolved to a concrete IP when the effective config is built.
fn parse_session_listen_host(s: &str) -> Result<HostConfig, String> {
    let (host, port) = match s.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        _ => (s, None),
    };

    if host.eq_ignore_ascii_case(SESSION_LISTEN_HOST_AUTO) {
        let port = match port {
            Some(p) => p
                .parse::<u16>()
                .map_err(|e| format!("invalid port '{p}' in session listen host: {e}"))?,
            _ => 0,
        };
        return Ok(HostConfig {
            address: HostType::Domain(SESSION_LISTEN_HOST_AUTO.to_string()),
            port,
        });
    }

    parse_host(s)
}

/// Resolves [`SESSION_LISTEN_HOST_AUTO`] to a local address chosen by [`pick_local_ip`].
fn detect_local_ip() -> anyhow::Result<IpAddr> {
    let addresses = if_addrs::get_if_addrs()
        .context("failed to enumerate network interfaces")?
        .into_iter()
        .map(|iface| iface.ip());

    pick_local_ip(addresses).ok_or_else(|| {
        anyhow!("no non-loopback IPv4 or routable IPv6 address found for session listen host")
    })
}

/// The first non-loopback IPv4, like the entrypoint's former `hostname -i`, or on an IPv6-only
/// host the first IPv6 that is neither loopback nor link-local.
fn pick_local_ip(addresses: impl IntoIterator<Item = IpAddr>) -> Option<IpAddr> {
    let (ipv4, ipv6): (Vec<IpAddr>, Vec<IpAddr>) = addresses
        .into_iter()
        .filter(|ip| !ip.is_loopback())
        .partition(IpAddr::is_ipv4);

    ipv4.into_iter().next().or_else(|| {
        ipv6.into_iter()
            .find(|ip| matches!(ip, IpAddr::V6(ipv6) if !ipv6.is_unicast_link_local()))
    })
}

/// Builds the API host from `--apiHost`: a host without a port, IPv6 with or without brackets.
fn api_host_config(host: &str, port: u16) -> anyhow::Result<HostConfig> {
    let bare = host
        .strip_prefix('[')
        .and_then(|bracketed| bracketed.strip_suffix(']'))
        .unwrap_or(host);
    let host = if bare.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{bare}]")
    } else if host.contains(':') {
        return Err(anyhow!(
            "invalid api host '{host}': expected an address or domain without a port (use --apiPort)"
        ));
    } else {
        host.to_owned()
    };

    HostConfig::from_str(&format!("{host}:{port}")).map_err(|e| anyhow!("invalid api host: {e}"))
}

fn resolve_session_listen_host(
    host: HostConfig,
    detect_local_ip: impl FnOnce() -> anyhow::Result<IpAddr>,
) -> anyhow::Result<std::net::SocketAddr> {
    match host.address {
        HostType::IPv4(addr) | HostType::IPv6(addr) => IpAddr::from_str(&addr)
            .map(|ip| std::net::SocketAddr::new(ip, host.port))
            .map_err(|_| anyhow!("invalid default session listen IP address")),
        HostType::Domain(ref d) if d.eq_ignore_ascii_case(SESSION_LISTEN_HOST_AUTO) => {
            detect_local_ip().map(|ip| std::net::SocketAddr::new(ip, host.port))
        }
        HostType::Domain(_) => Err(anyhow!("default session listen must be an IP")),
    }
}

fn parse_api_token(mut s: &str) -> Result<String, String> {
    if s.len() < MINIMAL_API_TOKEN_LENGTH {
        return Err(format!(
            "Length of API token is too short, minimally required {MINIMAL_API_TOKEN_LENGTH} but given {}",
            s.len()
        ));
    }

    match (s.starts_with('\''), s.ends_with('\'')) {
        (true, true) => {
            s = s
                .strip_prefix('\'')
                .ok_or("failed to parse strip prefix part")?;
            s = s
                .strip_suffix('\'')
                .ok_or("failed to parse strip suffix part")?;

            Ok(s.into())
        }
        (true, false) => Err("Found leading quote but no trailing quote".into()),
        (false, true) => Err("Found trailing quote but no leading quote".into()),
        (false, false) => Ok(s.into()),
    }
}

fn parse_blokli_dns_override(value: &str) -> Result<(IpAddr, Option<u16>), String> {
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Ok((ip, None));
    }

    if let Ok(addr) = value.parse::<SocketAddr>() {
        return Ok((addr.ip(), Some(addr.port())));
    }

    Err(format!(
        "invalid DNS override '{value}', expected <IP_ADDRESS>, <IP_ADDRESS>:<PORT>, or [<IPv6>]:<PORT>"
    ))
}

/// Takes all CLI arguments whose structure is known at compile-time.
/// Arguments whose structure, e.g., their default values depend on
/// file contents, need to be specified using `clap`'s builder API
#[derive(Serialize, Deserialize, Clone, Parser)]
#[command(author, version, about, long_about = None)]
pub struct CliArgs {
    // Identity details
    #[arg(
        long,
        env = "HOPRD_IDENTITY",
        help = "The path to the identity file",
        required = false
    )]
    pub identity: Option<String>,

    // Identity details
    #[arg(
        long,
        env = "HOPRD_DATA",
        help = "Specifies the directory to hold all the data",
        required = false
    )]
    pub data: Option<String>,

    #[arg(
        long,
        env = "HOPRD_HOST",
        help = "Host to listen on for P2P connections",
        value_parser = ValueParser::new(parse_host),
    )]
    pub host: Option<HostConfig>,

    #[arg(
        long,
        env = "HOPRD_ANNOUNCE",
        help = "Announce the node on chain with a public address",
        action = ArgAction::Count
    )]
    pub announce: u8,

    #[arg(
        long,
        env = "HOPRD_API",
        help = format!("Expose the API on {}:{}", DEFAULT_API_HOST, DEFAULT_API_PORT),
        action = ArgAction::Count
    )]
    pub api: u8,

    #[arg(
        long = "apiHost",
        value_name = "HOST",
        help = "Set host IP to which the API server will bind",
        env = "HOPRD_API_HOST"
    )]
    pub api_host: Option<String>,

    #[arg(
        long = "apiPort",
        value_parser = clap::value_parser ! (u16),
        value_name = "PORT",
        help = "Set port to which the API server will bind",
        env = "HOPRD_API_PORT"
    )]
    pub api_port: Option<u16>,

    #[arg(
        long = "defaultSessionListenHost",
        env = "HOPRD_DEFAULT_SESSION_LISTEN_HOST",
        help = "Default Session listening host for Session IP forwarding",
        value_parser = ValueParser::new(parse_session_listen_host),
    )]
    pub default_session_listen_host: Option<HostConfig>,

    #[arg(
        long = "enableExplicitPathSessions",
        env = "HOPRD_ENABLE_EXPLICIT_PATH_SESSIONS",
        help = "Enable the deprecated explicit-path session creation REST endpoint",
        action = ArgAction::SetTrue
    )]
    pub enable_explicit_path_sessions: bool,

    #[arg(
        long = "disableApiAuthentication",
        help = "Completely disables the token authentication for the API, overrides any apiToken if set",
        env = "HOPRD_DISABLE_API_AUTHENTICATION",
        hide = true,
        action = ArgAction::Count
    )]
    pub disable_api_authentication: u8,

    #[arg(
        long = "apiToken",
        alias = "api-token",
        help = "A REST API token and for user authentication",
        value_name = "TOKEN",
        value_parser = ValueParser::new(parse_api_token),
        env = "HOPRD_API_TOKEN"
    )]
    pub api_token: Option<String>,

    #[arg(
        long,
        env = "HOPRD_PASSWORD",
        help = "A password to encrypt your keys",
        value_name = "PASSWORD"
    )]
    pub password: Option<String>,

    #[arg(
        long = "blokliUrl",
        alias = "blokli-url",
        help = "URL for Blokli provider to be used for the node to connect to blockchain",
        env = "HOPRD_BLOKLI_URL",
        value_name = "BLOKLI_URL"
    )]
    pub blokli_url: Option<String>,

    #[arg(
        long = "blokliDnsOverride",
        alias = "blokli-dns-override",
        help = "Override the DNS resolution for the Blokli provider, in the format <IP_ADDRESS>[:<PORT>] (use [IPv6]:PORT for IPv6 with port, e.g. [2001:db8::1]:8080)",
        env = "HOPRD_BLOKLI_DNS_OVERRIDE",
        value_name = "BLOKLI_DNS_OVERRIDE",
        value_parser = ValueParser::new(parse_blokli_dns_override),
    )]
    pub blokli_dns_override: Option<(IpAddr, Option<u16>)>,

    #[arg(
        long,
        help = "initialize a database if it doesn't already exist",
        env = "HOPRD_INIT",
        action = ArgAction::Count
    )]
    pub init: u8,

    #[arg(
        long = "forceInit",
        help = "initialize a database, even if it already exists",
        env = "HOPRD_FORCE_INIT",
        action = ArgAction::Count
    )]
    pub force_init: u8,

    #[arg(
        long = "privateKey",
        hide = true,
        help = "A private key to be used for the node",
        env = "HOPRD_PRIVATE_KEY",
        value_name = "PRIVATE_KEY"
    )]
    pub private_key: Option<String>,

    #[arg(
        long = "testAnnounceLocalAddresses",
        env = "HOPRD_TEST_ANNOUNCE_LOCAL_ADDRESSES",
        help = "For testing local testnets. Announce local addresses",
        hide = true,
        action = ArgAction::Count
    )]
    pub test_announce_local_addresses: u8,

    #[arg(
        long = "testPreferLocalAddresses",
        env = "HOPRD_TEST_PREFER_LOCAL_ADDRESSES",
        help = "For testing local testnets. Prefer local peers to remote",
        hide = true,
        action = ArgAction::Count
    )]
    pub test_prefer_local_addresses: u8,

    #[arg(
        long = "probeRecheckThreshold",
        help = "Timeframe in seconds after which it is reasonable to recheck the nearest neighbor",
        value_name = "SECONDS",
        value_parser = clap::value_parser ! (u64),
        env = "HOPRD_PROBE_RECHECK_THRESHOLD",
    )]
    pub probe_recheck_threshold: Option<u64>,

    #[arg(
        long = "configurationFilePath",
        required = false,
        help = "Path to a file containing the entire HOPRd configuration",
        value_name = "CONFIG_FILE_PATH",
        value_parser = clap::value_parser ! (String),
        env = "HOPRD_CONFIGURATION_FILE_PATH"
    )]
    pub configuration_file_path: Option<String>,

    #[arg(
        long = "safeAddress",
        value_name = "HOPRD_SAFE_ADDR",
        help = "Address of Safe that safeguards tokens",
        env = "HOPRD_SAFE_ADDRESS"
    )]
    pub safe_address: Option<String>,

    #[arg(
        long = "moduleAddress",
        value_name = "HOPRD_MODULE_ADDR",
        help = "Address of the node management module",
        env = "HOPRD_MODULE_ADDRESS"
    )]
    pub module_address: Option<String>,

    #[cfg(feature = "tile-pipeline")]
    #[arg(
        long = "tilePipeline",
        alias = "tile-pipeline",
        env = "HOPRD_TILE_PIPELINE",
        help = "Enable the tile-based packet Data Plane engine",
        action = ArgAction::SetTrue
    )]
    #[serde(default)]
    pub tile_pipeline: bool,
}

impl TryFrom<CliArgs> for HoprdConfig {
    type Error = anyhow::Error;

    fn try_from(value: CliArgs) -> Result<Self, Self::Error> {
        let mut cfg: HoprdConfig = if let Some(cfg_path) = value.configuration_file_path {
            tracing::debug!(cfg_path, "fetching configuration from file");
            let yaml_configuration = std::fs::read_to_string(cfg_path.as_str())
                .with_context(|| format!("failed to read config file '{cfg_path}'"))?;
            serde_saphyr::from_str(&yaml_configuration).context("failed to parse config YAML")?
        } else {
            tracing::debug!("loading default configuration");
            HoprdConfig::default()
        };
        cfg.api.host = crate::config::normalize_host_type(cfg.api.host);

        // host
        if let Some(x) = value.host {
            cfg.hopr.host = x
        };

        // hopr.transport
        if value.test_announce_local_addresses > 0 {
            cfg.hopr.network.announce_local_addresses = true;
        }
        if value.test_prefer_local_addresses > 0 {
            cfg.hopr.network.prefer_local_addresses = true;
        }

        if let Some(host) = value.default_session_listen_host {
            cfg.session_ip_forwarding.default_entry_listen_host =
                resolve_session_listen_host(host, detect_local_ip)?;
        }
        if value.enable_explicit_path_sessions {
            cfg.api.enable_explicit_path_sessions = true;
        }

        // db
        if let Some(data) = value.data {
            cfg.db.data = data
        }
        if value.init > 0 {
            cfg.db.initialize = true;
        }
        if value.force_init > 0 {
            cfg.db.force_initialize = true;
        }

        // api
        if value.api > 0 {
            cfg.api.enable = true;
        }
        if value.disable_api_authentication > 0 && cfg.api.auth != Auth::None {
            cfg.api.auth = Auth::None;
        };
        if let Some(x) = value.api_token {
            cfg.api.auth = Auth::Token(x);
        };
        if let Some(x) = value.api_host {
            cfg.api.host = api_host_config(&x, hoprd_api::config::DEFAULT_API_PORT)?;
        }
        if let Some(x) = value.api_port {
            cfg.api.host.port = x
        };

        // probe
        if let Some(x) = value.probe_recheck_threshold {
            cfg.hopr.network.probe_recheck_threshold = std::time::Duration::from_secs(x)
        };

        // identity
        if let Some(identity) = value.identity {
            cfg.identity.file = identity;
        }
        if let Some(x) = value.password {
            cfg.identity.password = x
        };
        if let Some(x) = value.private_key {
            cfg.identity.private_key = Some(x)
        };

        // chain
        if value.announce > 0 {
            cfg.hopr.announce = true;
        }

        if let Some(x) = value.blokli_url {
            cfg.blokli_url = x;
        }

        if let Some(x) = value.blokli_dns_override {
            cfg.blokli_dns_override = Some(x);
        }

        if let Some(x) = value.safe_address {
            cfg.hopr.safe_module.safe_address =
                Address::from_str(&x).with_context(|| format!("invalid safe address '{x}'"))?
        };
        if let Some(x) = value.module_address {
            cfg.hopr.safe_module.module_address =
                Address::from_str(&x).with_context(|| format!("invalid module address '{x}'"))?
        };

        #[cfg(feature = "tile-pipeline")]
        if value.tile_pipeline
            && cfg.hopr.network.pipeline_engine == hopr_lib::config::PipelineEngine::Legacy
        {
            cfg.hopr.network.pipeline_engine = hopr_lib::config::PipelineEngine::Tile(
                hopr_lib::config::TilePipelineConfig::default(),
            );
        }

        // additional updates
        let home_symbol = '~';
        if cfg.db.data.starts_with(home_symbol) {
            cfg.db.data = home::home_dir()
                .map(|h| h.as_path().display().to_string())
                .expect("home dir for a user must be specified")
                + &cfg.db.data[1..];
        }
        if cfg.identity.file.starts_with(home_symbol) {
            cfg.identity.file = home::home_dir()
                .map(|h| h.as_path().display().to_string())
                .expect("home dir for a user must be specified")
                + &cfg.identity.file[1..];
        }
        if let Some(file) = cfg.hopr.ticket_storage_file.as_mut()
            && file.starts_with(home_symbol)
        {
            *file = home::home_dir()
                .map(|h| h.as_path().display().to_string())
                .expect("home dir for a user must be specified")
                + &file[1..];
        }

        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use validator::Validate;

    use super::*;
    use crate::config::HoprdConfig;

    #[test]
    fn ticket_storage_file_expands_a_leading_tilde() -> anyhow::Result<()> {
        let home = home::home_dir().context("home dir for a user must be specified")?;
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "blokli_url: http://localhost:8080\nhopr:\n  ticket_storage_file: \"~/hoprd/tickets.redb\"\n",
        )?;
        let args = CliArgs::try_parse_from([
            "hoprd",
            "--configurationFilePath",
            &file.path().to_string_lossy(),
        ])?;

        let cfg = HoprdConfig::try_from(args)?;

        assert_eq!(
            cfg.hopr.ticket_storage_file.as_deref(),
            Some(
                home.join("hoprd")
                    .join("tickets.redb")
                    .to_string_lossy()
                    .as_ref()
            ),
            "a leading tilde must resolve against the home directory, like db.data and identity.file"
        );
        Ok(())
    }

    #[test]
    fn auto_sentinel_resolves_to_non_loopback_ipv4_with_given_port() -> anyhow::Result<()> {
        let args = CliArgs::try_parse_from(["hoprd", "--defaultSessionListenHost", "auto:1234"])?;
        let host = resolve_session_listen_host(
            args.default_session_listen_host
                .expect("session listen host must be parsed"),
            || Ok("10.20.30.40".parse()?),
        )?;

        assert!(host.is_ipv4(), "expected an IPv4 address, got {host}");
        assert!(
            !host.ip().is_loopback(),
            "expected a non-loopback address, got {host}"
        );
        assert_eq!(host.port(), 1234);

        Ok(())
    }

    #[test]
    fn auto_sentinel_without_port_defaults_to_zero() -> anyhow::Result<()> {
        let args = CliArgs::try_parse_from(["hoprd", "--defaultSessionListenHost", "auto"])?;
        let host = resolve_session_listen_host(
            args.default_session_listen_host
                .expect("session listen host must be parsed"),
            || Ok("10.20.30.40".parse()?),
        )?;

        assert_eq!(host.port(), 0);

        Ok(())
    }

    #[test]
    fn concrete_ipv4_listen_host_passes_through() -> anyhow::Result<()> {
        let args =
            CliArgs::try_parse_from(["hoprd", "--defaultSessionListenHost", "10.20.30.40:9091"])?;
        let cfg = HoprdConfig::try_from(args)?;

        assert_eq!(
            cfg.session_ip_forwarding.default_entry_listen_host,
            "10.20.30.40:9091".parse::<SocketAddr>()?
        );

        Ok(())
    }

    #[test]
    fn non_auto_domain_listen_host_is_rejected() -> anyhow::Result<()> {
        // A domain is accepted by CLI parsing but rejected when the effective config is built,
        // because the session listen host must resolve to a concrete IP.
        let args =
            CliArgs::try_parse_from(["hoprd", "--defaultSessionListenHost", "example.com:9091"])?;

        assert!(HoprdConfig::try_from(args).is_err());

        Ok(())
    }

    #[test]
    fn concrete_ipv6_listen_host_passes_through() -> anyhow::Result<()> {
        let args = CliArgs::try_parse_from(["hoprd", "--defaultSessionListenHost", "[::1]:1234"])?;
        let cfg = HoprdConfig::try_from(args)?;

        assert_eq!(
            cfg.session_ip_forwarding.default_entry_listen_host,
            "[::1]:1234".parse::<SocketAddr>()?
        );

        Ok(())
    }

    #[test]
    fn bracketed_ipv6_p2p_host_is_parsed() -> anyhow::Result<()> {
        let args = CliArgs::try_parse_from(["hoprd", "--host", "[2001:db8::1]:9091"])?;

        assert_eq!(
            args.host,
            Some(HostConfig {
                address: HostType::IPv6("2001:db8::1".into()),
                port: 9091,
            })
        );

        Ok(())
    }

    #[test]
    fn unbracketed_ipv6_p2p_host_is_rejected_with_a_bracket_hint() -> anyhow::Result<()> {
        let Err(error) = CliArgs::try_parse_from(["hoprd", "--host", "2001:db8::1:9091"]) else {
            anyhow::bail!("an unbracketed IPv6 host must be rejected");
        };

        assert!(
            error.to_string().contains("[<ipv6>]:<port>"),
            "unexpected error: {error}"
        );

        Ok(())
    }

    #[test]
    fn api_host_with_a_port_is_rejected_with_a_port_hint() -> anyhow::Result<()> {
        let args = CliArgs::try_parse_from(["hoprd", "--apiHost", "0.0.0.0:3001"])?;
        let Err(error) = HoprdConfig::try_from(args) else {
            anyhow::bail!("an api host with a port must be rejected");
        };

        assert!(
            error.to_string().contains("--apiPort"),
            "unexpected error: {error}"
        );

        Ok(())
    }

    #[test]
    fn api_host_with_a_mismatched_type_in_the_config_file_is_re_typed() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "blokli_url: http://localhost:8080\napi:\n  host:\n    address:\n      IPv4: localhost\n    port: 3001\n",
        )?;
        let args = CliArgs::try_parse_from([
            "hoprd",
            "--configurationFilePath",
            &file.path().to_string_lossy(),
        ])?;

        let cfg = HoprdConfig::try_from(args)?;

        assert_eq!(cfg.api.host.address, HostType::Domain("localhost".into()));
        cfg.api.validate()?;

        Ok(())
    }

    #[rstest::rstest]
    #[case(&["--apiHost", "::1"], "[::1]:3001")]
    #[case(&["--apiHost", "[::1]"], "[::1]:3001")]
    #[case(&["--apiHost", "::1", "--apiPort", "4000"], "[::1]:4000")]
    #[case(&["--apiHost", "0.0.0.0"], "0.0.0.0:3001")]
    #[case(&["--apiHost", "localhost"], "localhost:3001")]
    fn api_host_is_bound_with_brackets_around_ipv6(
        #[case] flags: &[&str],
        #[case] listen_address: &str,
    ) -> anyhow::Result<()> {
        let args = CliArgs::try_parse_from(std::iter::once("hoprd").chain(flags.iter().copied()))?;
        let cfg = HoprdConfig::try_from(args)?;

        assert_eq!(cfg.api.host.to_string(), listen_address);

        Ok(())
    }

    #[rstest::rstest]
    #[case(&["127.0.0.1", "::1", "fe80::1", "10.1.2.3", "2001:db8::5"], Some("10.1.2.3"))]
    #[case(&["127.0.0.1", "::1", "fe80::1", "2001:db8::5"], Some("2001:db8::5"))]
    #[case(&["::1", "fd00::7"], Some("fd00::7"))]
    #[case(&["127.0.0.1", "::1", "fe80::1"], None)]
    fn local_ip_prefers_ipv4_and_falls_back_to_a_routable_ipv6(
        #[case] interfaces: &[&str],
        #[case] expected: Option<&str>,
    ) -> anyhow::Result<()> {
        let addresses = interfaces
            .iter()
            .map(|ip| ip.parse::<IpAddr>())
            .collect::<Result<Vec<_>, _>>()?;
        let expected = expected.map(str::parse::<IpAddr>).transpose()?;

        assert_eq!(pick_local_ip(addresses), expected);

        Ok(())
    }

    #[test]
    fn blokli_dns_override_accepts_bare_ipv4() -> anyhow::Result<()> {
        let (ip, port) = parse_blokli_dns_override("127.0.0.1").map_err(anyhow::Error::msg)?;

        assert_eq!(ip, "127.0.0.1".parse::<IpAddr>()?);
        assert_eq!(port, None);

        Ok(())
    }

    #[test]
    fn blokli_dns_override_accepts_ipv4_with_port() -> anyhow::Result<()> {
        let (ip, port) = parse_blokli_dns_override("127.0.0.1:8080").map_err(anyhow::Error::msg)?;

        assert_eq!(ip, "127.0.0.1".parse::<IpAddr>()?);
        assert_eq!(port, Some(8080));

        Ok(())
    }

    #[test]
    fn blokli_dns_override_accepts_bare_ipv6() -> anyhow::Result<()> {
        let (ip, port) = parse_blokli_dns_override("2001:db8::1").map_err(anyhow::Error::msg)?;

        assert_eq!(ip, "2001:db8::1".parse::<IpAddr>()?);
        assert_eq!(port, None);

        Ok(())
    }

    #[test]
    fn blokli_dns_override_accepts_bracketed_ipv6_with_port() -> anyhow::Result<()> {
        let (ip, port) =
            parse_blokli_dns_override("[2001:db8::1]:9000").map_err(anyhow::Error::msg)?;

        assert_eq!(ip, "2001:db8::1".parse::<IpAddr>()?);
        assert_eq!(port, Some(9000));

        Ok(())
    }

    #[test]
    fn blokli_dns_override_treats_unbracketed_ipv6_with_trailing_segment_as_bare_address()
    -> anyhow::Result<()> {
        // `2001:db8::1:9000` is itself a valid IPv6 address, so it parses as a
        // bare address without a port. An IPv6 address with a port must use
        // brackets, e.g. `[2001:db8::1]:9000`.
        let (ip, port) =
            parse_blokli_dns_override("2001:db8::1:9000").map_err(anyhow::Error::msg)?;

        assert_eq!(ip, "2001:db8::1:9000".parse::<IpAddr>()?);
        assert_eq!(port, None);

        Ok(())
    }

    #[test]
    fn blokli_dns_override_rejects_invalid_inputs() {
        for value in [
            "not-an-ip",
            "",
            "example.com",
            "127.0.0.1:99999",
            // Bracketed IPv6 without a port matches neither accepted form.
            "[::1]",
        ] {
            assert!(
                parse_blokli_dns_override(value).is_err(),
                "expected '{value}' to be rejected"
            );
        }
    }

    #[cfg(feature = "tile-pipeline")]
    #[test]
    fn tile_pipeline_flag_enables_tile_engine_without_overwriting_yaml_tuning() -> anyhow::Result<()>
    {
        use hopr_lib::config::{PipelineEngine, TilePipelineConfig};

        let args = CliArgs::try_parse_from(["hoprd", "--tile-pipeline"])?;
        let cfg = HoprdConfig::try_from(args)?;
        assert_eq!(
            cfg.hopr.network.pipeline_engine,
            PipelineEngine::Tile(TilePipelineConfig::default())
        );

        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            r#"
blokli_url: http://localhost:8080
hopr:
  network:
    pipeline_engine:
      tile:
        decode_tiles: 2
        pin_cores: true
"#,
        )?;
        let args = CliArgs::try_parse_from([
            "hoprd",
            "--configurationFilePath",
            &file.path().to_string_lossy(),
            "--tile-pipeline",
        ])?;
        let cfg = HoprdConfig::try_from(args)?;
        assert_eq!(
            cfg.hopr.network.pipeline_engine,
            PipelineEngine::Tile(TilePipelineConfig {
                decode_tiles: Some(2),
                pin_cores: true,
                ..TilePipelineConfig::default()
            })
        );
        Ok(())
    }
}
