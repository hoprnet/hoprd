//! Configurable artificial packet-loss model for the inter-node UDP relays.
//!
//! Mirrors [`crate::latency`]'s model exactly: a [`LossConfig`] maps a directed link
//! `src → dst` to the fraction of datagrams that should be dropped, resolved
//! `per_link` → `per_node` (keyed by destination) → `default`. It rides the same relay a
//! [`crate::cli::Latency`] already starts — `--loss` has no effect without `--latency` also
//! enabling the relay, since loss and delay shape the same forwarded datagram.

use std::collections::HashMap;

use rand::RngExt;

/// Per-link packet-loss configuration with global / per-node / per-link granularity.
///
/// A resolved value is a drop probability in `[0.0, 1.0]`.
#[derive(Clone, Debug, Default)]
pub struct LossConfig {
    /// Applied to any link without a more specific match.
    pub default: Option<f64>,
    /// Keyed by destination node; overrides `default`.
    pub per_node: HashMap<usize, f64>,
    /// Keyed by `(src, dst)` node pair; overrides `per_node`.
    pub per_link: HashMap<(usize, usize), f64>,
}

impl LossConfig {
    /// A config carrying only a single global loss rate.
    pub fn global(rate: f64) -> Self {
        Self {
            default: Some(rate),
            ..Default::default()
        }
    }

    /// Resolve the drop probability shaping the directed link `src → dst`.
    pub fn resolve(&self, src: usize, dst: usize) -> Option<f64> {
        self.per_link
            .get(&(src, dst))
            .or_else(|| self.per_node.get(&dst))
            .copied()
            .or(self.default)
    }

    /// True when no link would ever drop a datagram.
    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.per_node.is_empty() && self.per_link.is_empty()
    }

    /// Load a per-node / per-link config from YAML (see `docs/localcluster/README.md`).
    pub fn from_yaml(s: &str) -> Result<Self, String> {
        let raw: RawLossConfig =
            serde_saphyr::from_str(s).map_err(|e| format!("invalid loss config: {e}"))?;

        let default = raw.default.as_deref().map(parse_loss).transpose()?;
        let per_node = raw
            .per_node
            .iter()
            .map(|(node, spec)| Ok((*node, parse_loss(spec)?)))
            .collect::<Result<_, String>>()?;
        let per_link = raw
            .per_link
            .iter()
            .map(|link| Ok(((link.from, link.to), parse_loss(&link.loss)?)))
            .collect::<Result<_, String>>()?;

        Ok(Self {
            default,
            per_node,
            per_link,
        })
    }
}

#[derive(serde::Deserialize)]
struct RawLossConfig {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    per_node: HashMap<usize, String>,
    #[serde(default)]
    per_link: Vec<RawLink>,
}

#[derive(serde::Deserialize)]
struct RawLink {
    from: usize,
    to: usize,
    loss: String,
}

/// Parse a loss spec into a drop probability.
///
/// Accepted forms: `1%` / `1.5%` (percentage, `0..=100`) or `0.01` (fraction, `0.0..=1.0`).
pub fn parse_loss(s: &str) -> Result<f64, String> {
    let s = s.trim();
    if let Some(pct) = s.strip_suffix('%') {
        let value: f64 = pct
            .trim()
            .parse()
            .map_err(|_| format!("'{s}' is not a valid loss percentage"))?;
        if !(0.0..=100.0).contains(&value) {
            return Err(format!(
                "loss percentage must be between 0% and 100%, got '{s}'"
            ));
        }
        return Ok(value / 100.0);
    }

    let value: f64 = s
        .parse()
        .map_err(|_| format!("'{s}' is not a valid loss fraction"))?;
    if !(0.0..=1.0).contains(&value) {
        return Err(format!(
            "loss fraction must be between 0.0 and 1.0, got '{s}'"
        ));
    }
    Ok(value)
}

/// Roll the dice for one datagram against a resolved drop probability.
///
/// `None` (no configured loss on this link) never drops.
pub fn should_drop(rate: Option<f64>) -> bool {
    rate.is_some_and(|p| rand::rng().random::<f64>() < p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_percentage_and_fraction() {
        assert_eq!(parse_loss("1%").unwrap(), 0.01);
        assert_eq!(parse_loss("1.5%").unwrap(), 0.015);
        assert_eq!(parse_loss("0%").unwrap(), 0.0);
        assert_eq!(parse_loss("100%").unwrap(), 1.0);
        assert_eq!(parse_loss("0.02").unwrap(), 0.02);
        assert_eq!(parse_loss("1").unwrap(), 1.0);
    }

    #[test]
    fn rejects_out_of_range_and_garbage() {
        assert!(parse_loss("101%").is_err());
        assert!(parse_loss("-1%").is_err());
        assert!(parse_loss("1.1").is_err());
        assert!(parse_loss("-0.1").is_err());
        assert!(parse_loss("abc").is_err());
    }

    #[test]
    fn resolve_precedence_link_over_node_over_default() {
        let mut cfg = LossConfig::global(0.01);
        cfg.per_node.insert(2, 0.05);
        cfg.per_link.insert((0, 2), 0.10);

        // Link-specific wins.
        assert_eq!(cfg.resolve(0, 2), Some(0.10));
        // Falls back to per-node (destination 2) for other sources.
        assert_eq!(cfg.resolve(1, 2), Some(0.05));
        // Falls back to default for unrelated links.
        assert_eq!(cfg.resolve(0, 1), Some(0.01));
    }

    #[test]
    fn loads_yaml_config() {
        let yaml = r#"
default: "1%"
per_node:
  2: "5%"
per_link:
  - { from: 0, to: 1, loss: "10%" }
"#;
        let cfg = LossConfig::from_yaml(yaml).unwrap();
        assert_eq!(cfg.default, Some(0.01));
        assert_eq!(cfg.resolve(9, 2), Some(0.05));
        assert_eq!(cfg.resolve(0, 1), Some(0.10));
        assert!(!cfg.is_empty());
    }

    #[test]
    fn empty_config_is_empty_and_never_drops() {
        let cfg = LossConfig::default();
        assert!(cfg.is_empty());
        assert_eq!(cfg.resolve(0, 1), None);
        for _ in 0..1000 {
            assert!(!should_drop(cfg.resolve(0, 1)));
        }
    }

    #[test]
    fn a_rate_of_one_always_drops_and_zero_never_does() {
        for _ in 0..1000 {
            assert!(should_drop(Some(1.0)));
            assert!(!should_drop(Some(0.0)));
        }
    }

    #[test]
    fn a_rate_of_one_half_drops_roughly_half() {
        let dropped = (0..10_000).filter(|_| should_drop(Some(0.5))).count();
        // Binomial(10000, 0.5): stddev ~50, so ±500 is a ~10σ band — generous against flakiness.
        assert!(
            (4_500..=5_500).contains(&dropped),
            "expected roughly half of 10000 draws to drop, got {dropped}"
        );
    }
}
