//! Configurable artificial-latency model for the inter-node UDP relays.
//!
//! A [`DelayDist`] draws a per-datagram delay; a [`LatencyConfig`] maps a directed
//! link `src → dst` to the distribution that should shape it. Resolution order is
//! `per_link` → `per_node` (keyed by destination) → `default`, so a global delay can
//! be set once and selectively overridden for individual nodes or links.
//!
//! A [`NodeShape`] adds loss, a rate cap and overload behaviour to everything arriving at one
//! node, so a node can behave like a lossy, saturated or load-sensitive relay rather than only a
//! slow one.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rand::RngExt;

/// A delay distribution sampled once per forwarded datagram.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DelayDist {
    /// Constant delay.
    Fixed(Duration),
    /// Uniformly distributed delay in `[min, max)`.
    Uniform { min: Duration, max: Duration },
    /// Normally distributed delay, clamped to be non-negative.
    Normal { mean: Duration, stddev: Duration },
}

impl DelayDist {
    /// Human-readable one-line description, e.g. `200ms`, `70-130ms uniform`,
    /// `100ms±30ms normal`.
    pub fn describe(&self) -> String {
        let ms = |d: Duration| (d.as_secs_f64() * 1000.0).round() as u64;
        match *self {
            DelayDist::Fixed(d) => format!("{}ms", ms(d)),
            DelayDist::Uniform { min, max } => format!("{}-{}ms uniform", ms(min), ms(max)),
            DelayDist::Normal { mean, stddev } => {
                format!("{}ms±{}ms normal", ms(mean), ms(stddev))
            }
        }
    }

    /// Draw a delay. Never returns a negative duration.
    pub fn sample(&self) -> Duration {
        match *self {
            DelayDist::Fixed(d) => d,
            DelayDist::Uniform { min, max } => {
                let lo = min.as_secs_f64();
                let hi = max.as_secs_f64();
                if hi <= lo {
                    return min;
                }
                Duration::from_secs_f64(rand::rng().random_range(lo..hi))
            }
            DelayDist::Normal { mean, stddev } => {
                let sample = mean.as_secs_f64() + stddev.as_secs_f64() * standard_normal();
                Duration::from_secs_f64(sample.max(0.0))
            }
        }
    }
}

/// Standard-normal sample via the Box–Muller transform (avoids a `rand_distr` dep).
fn standard_normal() -> f64 {
    let mut rng = rand::rng();
    let u1: f64 = rng.random::<f64>().max(f64::MIN_POSITIVE);
    let u2: f64 = rng.random::<f64>();
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// Longest a datagram may queue behind a rate cap before it is dropped instead, unless the node
/// sets its own `backlog`.
pub const DEFAULT_BACKLOG: Duration = Duration::from_secs(1);

/// Time constant of the decayed arrival rate that [`Overload`] compares against.
pub const LOAD_WINDOW: Duration = Duration::from_secs(1);

/// Extra delay and loss while a node's (or its host's) inbound rate is above `above_pps`:
/// a relay that is fine when idle and degrades once traffic goes through it.
#[derive(Clone, Debug, PartialEq)]
pub struct Overload {
    pub above_pps: f64,
    pub delay: Option<DelayDist>,
    pub loss: f64,
}

/// Loss and capacity of one node, applied to every datagram arriving at it.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeShape {
    /// Long-run share of datagrams dropped, in `[0, 1]`.
    pub loss: f64,
    /// Mean number of consecutive drops (Gilbert-Elliott); `None` drops independently.
    pub burst: Option<f64>,
    /// Datagrams per second the node takes in; the excess queues, and drops after `backlog`.
    pub rate_pps: Option<f64>,
    /// Longest queue behind `rate_pps`; saturated production relays hold packets for seconds.
    pub backlog: Duration,
    /// Nodes naming the same host share one `rate_pps` budget and one load for `overload`,
    /// like relayers behind one uplink.
    pub host: Option<String>,
    pub overload: Option<Overload>,
}

impl NodeShape {
    fn new(
        loss: f64,
        burst: Option<f64>,
        rate_pps: Option<f64>,
        backlog: Option<Duration>,
        host: Option<String>,
        overload: Option<Overload>,
    ) -> Result<Self, String> {
        if !(0.0..=1.0).contains(&loss) {
            return Err(format!("loss {loss} must be within [0, 1]"));
        }
        if let Some(b) = burst
            && (b < 1.0 || loss >= 1.0 || loss / (1.0 - loss) > b)
        {
            // Leaving a burst with 1/b and entering with loss/(1-loss)/b needs that entry chance <= 1.
            return Err(format!(
                "burst {b} is too short for loss {loss} (needs >= loss / (1 - loss) and >= 1)"
            ));
        }
        if rate_pps.is_some_and(|r| r <= 0.0 || !r.is_finite()) {
            return Err(format!("rate_pps {rate_pps:?} must be positive"));
        }
        if backlog.is_some() && rate_pps.is_none() {
            return Err("backlog needs rate_pps".into());
        }
        if let Some(o) = &overload
            && (!(0.0..=1.0).contains(&o.loss) || o.above_pps < 0.0 || !o.above_pps.is_finite())
        {
            return Err(format!(
                "overload needs above_pps >= 0 and loss within [0, 1], got {o:?}"
            ));
        }
        Ok(Self {
            loss,
            burst,
            rate_pps,
            backlog: backlog.unwrap_or(DEFAULT_BACKLOG),
            host,
            overload,
        })
    }

    /// One-line description, e.g. `loss 20% (burst 3), 50 pps on host dc-a`.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.loss > 0.0 {
            let burst = self
                .burst
                .map(|b| format!(" (burst {b})"))
                .unwrap_or_default();
            parts.push(format!("loss {}%{burst}", (self.loss * 100.0).round()));
        }
        if let Some(rate) = self.rate_pps {
            let host = self
                .host
                .as_ref()
                .map(|h| format!(" on host {h}"))
                .unwrap_or_default();
            let backlog = if self.backlog == DEFAULT_BACKLOG {
                String::new()
            } else {
                format!(", backlog {}s", self.backlog.as_secs_f64())
            };
            parts.push(format!("{rate} pps{host}{backlog}"));
        }
        if let Some(o) = &self.overload {
            let delay = o.delay.map(|d| format!(" +{}", d.describe()));
            let loss = (o.loss > 0.0).then(|| format!(" loss {}%", (o.loss * 100.0).round()));
            parts.push(format!(
                "above {} pps:{}{}",
                o.above_pps,
                delay.unwrap_or_default(),
                loss.unwrap_or_default()
            ));
        }
        parts.join(", ")
    }

    /// Advance the node's loss state by one datagram and report whether it is dropped.
    fn drops(&self, in_burst: &mut bool) -> bool {
        let roll: f64 = rand::rng().random();
        *in_burst = match self.burst {
            None => roll < self.loss,
            Some(b) if *in_burst => roll >= 1.0 / b,
            Some(b) => roll < self.loss / (1.0 - self.loss) / b,
        };
        *in_burst
    }
}

/// Runtime state behind every [`NodeShape`]: shared by all relays, since a node's inbound
/// traffic reaches it through several of them.
#[derive(Debug, Default)]
struct ShapeState {
    in_burst: HashMap<usize, bool>,
    /// When each host's rate budget is next free.
    next_free: HashMap<String, Instant>,
    /// Each host's decayed arrival rate and when it was last updated.
    load: HashMap<String, (Instant, f64)>,
}

impl ShapeState {
    /// Count one arrival at `host` and return its arrival rate in datagrams per second.
    fn arrival_rate(&mut self, host: &str, now: Instant) -> f64 {
        let window = LOAD_WINDOW.as_secs_f64();
        let (last, rate) = self.load.entry(host.to_owned()).or_insert((now, 0.0));
        *rate = *rate * (-(now - *last).as_secs_f64() / window).exp() + 1.0 / window;
        *last = now;
        *rate
    }
}

/// Per-link latency configuration with global / per-node / per-link granularity.
#[derive(Clone, Debug, Default)]
pub struct LatencyConfig {
    /// Applied to any link without a more specific match.
    pub default: Option<DelayDist>,
    /// Keyed by destination node; overrides `default`.
    pub per_node: HashMap<usize, DelayDist>,
    /// Keyed by `(src, dst)` node pair; overrides `per_node`.
    pub per_link: HashMap<(usize, usize), DelayDist>,
    /// Loss and rate cap keyed by destination node.
    pub shape: HashMap<usize, NodeShape>,
    /// Independent loss keyed by `(src, dst)`, on top of the destination's own `shape`.
    pub link_loss: HashMap<(usize, usize), f64>,
    state: Arc<Mutex<ShapeState>>,
}

impl LatencyConfig {
    /// A config carrying only a single global delay.
    pub fn global(dist: DelayDist) -> Self {
        Self {
            default: Some(dist),
            ..Default::default()
        }
    }

    /// Resolve the distribution shaping the directed link `src → dst`.
    pub fn resolve(&self, src: usize, dst: usize) -> Option<DelayDist> {
        self.per_link
            .get(&(src, dst))
            .or_else(|| self.per_node.get(&dst))
            .copied()
            .or(self.default)
    }

    /// True when no delay, loss or rate cap would ever be applied.
    pub fn is_empty(&self) -> bool {
        self.default.is_none()
            && self.per_node.is_empty()
            && self.per_link.is_empty()
            && self.shape.is_empty()
            && self.link_loss.is_empty()
    }

    /// True when the directed link `src → dst` drops this datagram (`per_link` `loss`).
    pub fn drops_on_link(&self, src: usize, dst: usize) -> bool {
        self.link_loss
            .get(&(src, dst))
            .is_some_and(|&loss| rand::rng().random::<f64>() < loss)
    }

    /// Fate of a datagram arriving at `dst` now: `None` drops it, `Some(wait)` is how long it is
    /// held on top of the link delay (rate-cap queue of `dst` or its host, plus overload delay).
    pub fn admit(&self, dst: usize) -> Option<Duration> {
        let Some(shape) = self.shape.get(&dst) else {
            return Some(Duration::ZERO);
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        let host = shape.host.clone().unwrap_or_else(|| format!("node-{dst}"));
        let arrival_pps = state.arrival_rate(&host, now);
        if shape.drops(state.in_burst.entry(dst).or_default()) {
            return None;
        }
        let overload = shape
            .overload
            .as_ref()
            .filter(|o| arrival_pps > o.above_pps);
        if overload.is_some_and(|o| rand::rng().random::<f64>() < o.loss) {
            return None;
        }
        let extra = overload
            .and_then(|o| o.delay)
            .map(|d| d.sample())
            .unwrap_or_default();
        let Some(rate) = shape.rate_pps else {
            return Some(extra);
        };
        let free = state.next_free.entry(host).or_insert(now);
        let start = (*free).max(now);
        let wait = start - now;
        if wait > shape.backlog {
            return None;
        }
        *free = start + Duration::from_secs_f64(1.0 / rate);
        Some(wait + extra)
    }

    /// Describe the delay, loss and rate cap applied to traffic arriving at `node`.
    pub fn describe_inbound(&self, node: usize, num_nodes: usize) -> Option<String> {
        let delay = self.describe_inbound_delay(node, num_nodes);
        let shape = self
            .shape
            .get(&node)
            .map(NodeShape::describe)
            .filter(|s| !s.is_empty());
        match (delay, shape) {
            (Some(d), Some(s)) => Some(format!("{d}, {s}")),
            (d, s) => d.or(s),
        }
    }

    /// Returns a single description when every inbound link is delayed identically, or a
    /// per-source breakdown when they differ. `None` if no delay applies to this node.
    fn describe_inbound_delay(&self, node: usize, num_nodes: usize) -> Option<String> {
        let mut per_src: std::collections::BTreeMap<usize, String> = Default::default();
        for src in (0..num_nodes).filter(|&s| s != node) {
            if let Some(dist) = self.resolve(src, node) {
                per_src.insert(src, dist.describe());
            }
        }
        let first = per_src.values().next()?.clone();
        if per_src.values().all(|v| *v == first) {
            Some(first)
        } else {
            Some(
                per_src
                    .iter()
                    .map(|(src, desc)| format!("from {src}: {desc}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        }
    }

    /// Load a per-node / per-link config from YAML (see `docs/localcluster/README.md`).
    pub fn from_yaml(s: &str) -> Result<Self, String> {
        let raw: RawLatencyConfig =
            serde_saphyr::from_str(s).map_err(|e| format!("invalid latency config: {e}"))?;

        let default = raw.default.as_deref().map(parse_delay).transpose()?;
        let mut per_node = HashMap::new();
        let mut shape = HashMap::new();
        for (node, entry) in raw.per_node {
            let delay = match entry {
                RawNode::Delay(spec) => Some(spec),
                RawNode::Shaped(s) => {
                    let overload = s
                        .overload
                        .map(|o| {
                            Ok::<_, String>(Overload {
                                above_pps: o.above_pps,
                                delay: o.delay.as_deref().map(parse_delay).transpose()?,
                                loss: o.loss,
                            })
                        })
                        .transpose()
                        .map_err(|e| format!("node {node}: {e}"))?;
                    let backlog = s
                        .backlog
                        .as_deref()
                        .map(parse_duration)
                        .transpose()
                        .map_err(|e| format!("node {node}: {e}"))?;
                    let parsed =
                        NodeShape::new(s.loss, s.burst, s.rate_pps, backlog, s.host, overload)
                            .map_err(|e| format!("node {node}: {e}"))?;
                    shape.insert(node, parsed);
                    s.delay
                }
            };
            if let Some(spec) = delay {
                per_node.insert(node, parse_delay(&spec)?);
            }
        }
        let per_link = raw
            .per_link
            .iter()
            .filter_map(|link| Some(((link.from, link.to), link.delay.as_deref()?)))
            .map(|(key, spec)| Ok((key, parse_delay(spec)?)))
            .collect::<Result<_, String>>()?;
        let link_loss = raw
            .per_link
            .iter()
            .filter(|link| link.loss > 0.0)
            .map(|link| {
                if link.loss > 1.0 {
                    return Err(format!("per_link loss {} must be within [0, 1]", link.loss));
                }
                Ok(((link.from, link.to), link.loss))
            })
            .collect::<Result<_, String>>()?;

        Ok(Self {
            default,
            per_node,
            per_link,
            shape,
            link_loss,
            ..Default::default()
        })
    }
}

#[derive(serde::Deserialize)]
struct RawLatencyConfig {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    per_node: HashMap<usize, RawNode>,
    #[serde(default)]
    per_link: Vec<RawLink>,
}

/// A `per_node` entry: a bare delay spec, or a map that adds loss and a rate cap.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum RawNode {
    Delay(String),
    Shaped(RawShape),
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawShape {
    delay: Option<String>,
    #[serde(default)]
    loss: f64,
    burst: Option<f64>,
    rate_pps: Option<f64>,
    backlog: Option<String>,
    host: Option<String>,
    overload: Option<RawOverload>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOverload {
    above_pps: f64,
    delay: Option<String>,
    #[serde(default)]
    loss: f64,
}

#[derive(serde::Deserialize)]
struct RawLink {
    from: usize,
    to: usize,
    delay: Option<String>,
    #[serde(default)]
    loss: f64,
}

/// Parse a delay spec into a [`DelayDist`].
///
/// Accepted forms:
/// - `100ms`                  → fixed
/// - `100ms±30ms` / `100ms+-30ms` → uniform `[mean-jitter, mean+jitter]` (clamped ≥0)
/// - `uniform:50ms,150ms`     → uniform `[min, max)` (requires `max > min`)
/// - `normal:100ms,30ms`      → normal `{mean, stddev}`
///
/// Durations accept `us`/`µs`, `ms`, `s` suffixes (default `ms` if unit-less).
pub fn parse_delay(s: &str) -> Result<DelayDist, String> {
    let s = s.trim();

    if let Some(rest) = s.strip_prefix("uniform:") {
        let (min, max) = split_pair(rest)?;
        let (min, max) = (parse_duration(min)?, parse_duration(max)?);
        if max <= min {
            return Err(format!(
                "uniform delay max ({max:?}) must be > min ({min:?}); use a fixed delay for a degenerate range"
            ));
        }
        return Ok(DelayDist::Uniform { min, max });
    }
    if let Some(rest) = s.strip_prefix("normal:") {
        let (mean, stddev) = split_pair(rest)?;
        return Ok(DelayDist::Normal {
            mean: parse_duration(mean)?,
            stddev: parse_duration(stddev)?,
        });
    }

    let separator = if s.contains('±') {
        Some("±")
    } else if s.contains("+-") {
        Some("+-")
    } else {
        None
    };

    if let Some(sep) = separator {
        let (mean_s, jitter_s) = s.split_once(sep).expect("separator present");
        let mean = parse_duration(mean_s)?;
        let jitter = parse_duration(jitter_s)?;
        let min = mean.saturating_sub(jitter);
        let max = mean.saturating_add(jitter);
        return Ok(DelayDist::Uniform { min, max });
    }

    Ok(DelayDist::Fixed(parse_duration(s)?))
}

fn split_pair(s: &str) -> Result<(&str, &str), String> {
    s.split_once(',')
        .map(|(a, b)| (a.trim(), b.trim()))
        .ok_or_else(|| format!("expected two comma-separated durations, got '{s}'"))
}

fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let (value, unit) = if let Some(v) = s.strip_suffix("ms") {
        (v, "ms")
    } else if let Some(v) = s.strip_suffix("us").or_else(|| s.strip_suffix("µs")) {
        (v, "us")
    } else if let Some(v) = s.strip_suffix('s') {
        (v, "s")
    } else {
        (s, "ms")
    };

    let value: f64 = value
        .trim()
        .parse()
        .map_err(|_| format!("'{s}' is not a valid duration"))?;
    if value < 0.0 || !value.is_finite() {
        return Err(format!("duration must be a non-negative number, got '{s}'"));
    }

    let secs = match unit {
        "s" => value,
        "ms" => value / 1_000.0,
        "us" => value / 1_000_000.0,
        _ => unreachable!(),
    };
    Duration::try_from_secs_f64(secs).map_err(|_| format!("duration '{s}' is out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fixed_with_units() {
        assert_eq!(
            parse_delay("100ms").unwrap(),
            DelayDist::Fixed(Duration::from_millis(100))
        );
        assert_eq!(
            parse_delay("2s").unwrap(),
            DelayDist::Fixed(Duration::from_secs(2))
        );
        assert_eq!(
            parse_delay("500us").unwrap(),
            DelayDist::Fixed(Duration::from_micros(500))
        );
        // Unit-less defaults to milliseconds.
        assert_eq!(
            parse_delay("250").unwrap(),
            DelayDist::Fixed(Duration::from_millis(250))
        );
    }

    #[test]
    fn parses_jitter_as_uniform() {
        assert_eq!(
            parse_delay("100ms±30ms").unwrap(),
            DelayDist::Uniform {
                min: Duration::from_millis(70),
                max: Duration::from_millis(130)
            }
        );
        // Jitter larger than mean clamps the lower bound at zero.
        assert_eq!(
            parse_delay("10ms+-30ms").unwrap(),
            DelayDist::Uniform {
                min: Duration::ZERO,
                max: Duration::from_millis(40)
            }
        );
    }

    #[test]
    fn parses_explicit_distributions() {
        assert_eq!(
            parse_delay("uniform:50ms,150ms").unwrap(),
            DelayDist::Uniform {
                min: Duration::from_millis(50),
                max: Duration::from_millis(150)
            }
        );
        assert_eq!(
            parse_delay("normal:100ms,30ms").unwrap(),
            DelayDist::Normal {
                mean: Duration::from_millis(100),
                stddev: Duration::from_millis(30)
            }
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_delay("abc").is_err());
        assert!(parse_delay("uniform:10ms").is_err());
        // Degenerate range (max == min) is rejected; use a fixed delay instead.
        assert!(parse_delay("uniform:50ms,50ms").is_err());
        assert!(parse_delay("uniform:150ms,50ms").is_err());
    }

    #[test]
    fn fixed_sample_is_exact() {
        let d = DelayDist::Fixed(Duration::from_millis(42));
        assert_eq!(d.sample(), Duration::from_millis(42));
    }

    #[test]
    fn uniform_sample_within_bounds() {
        let d = DelayDist::Uniform {
            min: Duration::from_millis(50),
            max: Duration::from_millis(150),
        };
        for _ in 0..1000 {
            let s = d.sample();
            assert!(s >= Duration::from_millis(50) && s <= Duration::from_millis(150));
        }
    }

    #[test]
    fn normal_sample_never_negative() {
        let d = DelayDist::Normal {
            mean: Duration::from_millis(5),
            stddev: Duration::from_millis(50),
        };
        for _ in 0..1000 {
            assert!(d.sample() >= Duration::ZERO);
        }
    }

    #[test]
    fn resolve_precedence_link_over_node_over_default() {
        let mut cfg = LatencyConfig::global(DelayDist::Fixed(Duration::from_millis(10)));
        cfg.per_node
            .insert(2, DelayDist::Fixed(Duration::from_millis(20)));
        cfg.per_link
            .insert((0, 2), DelayDist::Fixed(Duration::from_millis(30)));

        // Link-specific wins.
        assert_eq!(
            cfg.resolve(0, 2),
            Some(DelayDist::Fixed(Duration::from_millis(30)))
        );
        // Falls back to per-node (destination 2) for other sources.
        assert_eq!(
            cfg.resolve(1, 2),
            Some(DelayDist::Fixed(Duration::from_millis(20)))
        );
        // Falls back to default for unrelated links.
        assert_eq!(
            cfg.resolve(0, 1),
            Some(DelayDist::Fixed(Duration::from_millis(10)))
        );
    }

    #[test]
    fn loads_yaml_config() {
        let yaml = r#"
default: "100ms±30ms"
per_node:
  2: "200ms"
per_link:
  - { from: 0, to: 1, delay: "500ms" }
"#;
        let cfg = LatencyConfig::from_yaml(yaml).unwrap();
        assert_eq!(
            cfg.default,
            Some(DelayDist::Uniform {
                min: Duration::from_millis(70),
                max: Duration::from_millis(130)
            })
        );
        assert_eq!(
            cfg.resolve(9, 2),
            Some(DelayDist::Fixed(Duration::from_millis(200)))
        );
        assert_eq!(
            cfg.resolve(0, 1),
            Some(DelayDist::Fixed(Duration::from_millis(500)))
        );
        assert!(!cfg.is_empty());
    }

    fn shaped(yaml: &str) -> anyhow::Result<LatencyConfig> {
        LatencyConfig::from_yaml(yaml).map_err(anyhow::Error::msg)
    }

    #[test]
    fn per_node_accepts_a_delay_string_or_a_shape_map() -> anyhow::Result<()> {
        let cfg = shaped(
            r#"
per_node:
  1: "20ms"
  2: { delay: "uniform:14ms,26ms", loss: 0.2, burst: 3, rate_pps: 50, host: dc-a }
  3: { loss: 0.5 }
"#,
        )?;
        assert_eq!(
            cfg.resolve(0, 1),
            Some(DelayDist::Fixed(Duration::from_millis(20)))
        );
        assert_eq!(
            cfg.resolve(0, 2),
            Some(DelayDist::Uniform {
                min: Duration::from_millis(14),
                max: Duration::from_millis(26)
            })
        );
        assert_eq!(
            cfg.resolve(0, 3),
            None,
            "a shape without delay adds no delay"
        );
        assert_eq!(
            cfg.shape.get(&2),
            Some(&NodeShape {
                loss: 0.2,
                burst: Some(3.0),
                rate_pps: Some(50.0),
                backlog: DEFAULT_BACKLOG,
                host: Some("dc-a".into()),
                overload: None,
            })
        );
        assert_eq!(
            cfg.describe_inbound(2, 4).as_deref(),
            Some("14-26ms uniform, loss 20% (burst 3), 50 pps on host dc-a")
        );
        assert_eq!(cfg.describe_inbound(3, 4).as_deref(), Some("loss 50%"));
        Ok(())
    }

    #[test]
    fn per_link_loss_should_drop_only_its_own_direction() -> anyhow::Result<()> {
        let cfg = shaped(
            "per_link:\n  - { from: 0, to: 1, loss: 0.5 }\n  - { from: 1, to: 0, delay: \"10ms\" }",
        )?;
        let dropped = (0..20_000).filter(|_| cfg.drops_on_link(0, 1)).count();
        assert!(
            (9_000..11_000).contains(&dropped),
            "0 -> 1 dropped {dropped} of 20000 at 50 %"
        );
        assert!(
            !(0..1_000).any(|_| cfg.drops_on_link(1, 0)),
            "1 -> 0 has no loss"
        );
        assert_eq!(cfg.resolve(0, 1), None, "a loss-only link adds no delay");
        assert!(cfg.resolve(1, 0).is_some());
        assert!(shaped("per_link:\n  - { from: 0, to: 1, loss: 1.5 }").is_err());
        Ok(())
    }

    #[test]
    fn invalid_shapes_are_rejected() {
        for bad in [
            "per_node: { 1: { loss: 1.5 } }",
            "per_node: { 1: { loss: 0.8, burst: 2 } }",
            "per_node: { 1: { rate_pps: 0 } }",
            "per_node: { 1: { lose: 0.1 } }",
            "per_node: { 1: { overload: { above_pps: 10, loss: 2 } } }",
            "per_node: { 1: { overload: { loss: 0.5 } } }",
            "per_node: { 1: { overload: { above_pps: 10, delay: \"x\" } } }",
            "per_node: { 1: { backlog: 5s } }",
            "per_node: { 1: { rate_pps: 1, backlog: soon } }",
        ] {
            assert!(LatencyConfig::from_yaml(bad).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn independent_loss_should_drop_the_configured_share() -> anyhow::Result<()> {
        let cfg = shaped("per_node: { 1: { loss: 0.3 } }")?;
        let dropped = (0..20_000).filter(|_| cfg.admit(1).is_none()).count();
        let share = dropped as f64 / 20_000.0;
        assert!((share - 0.3).abs() < 0.02, "dropped {share}");
        assert_eq!(
            cfg.admit(0),
            Some(Duration::ZERO),
            "an unshaped node keeps everything"
        );
        Ok(())
    }

    #[test]
    fn bursty_loss_should_keep_the_share_and_lengthen_the_runs() -> anyhow::Result<()> {
        let cfg = shaped("per_node: { 1: { loss: 0.2, burst: 4 } }")?;
        let drops: Vec<bool> = (0..50_000).map(|_| cfg.admit(1).is_none()).collect();
        let share = drops.iter().filter(|d| **d).count() as f64 / drops.len() as f64;
        let runs = drops.windows(2).filter(|w| w[0] && !w[1]).count();
        let mean_run = drops.iter().filter(|d| **d).count() as f64 / runs as f64;
        assert!((share - 0.2).abs() < 0.03, "dropped {share}");
        assert!((mean_run - 4.0).abs() < 0.6, "mean burst {mean_run}");
        Ok(())
    }

    #[test]
    fn rate_cap_should_queue_and_then_drop_past_the_backlog() -> anyhow::Result<()> {
        let cfg = shaped("per_node: { 1: { rate_pps: 2 } }")?;
        let waits: Vec<Option<Duration>> = (0..4).map(|_| cfg.admit(1)).collect();
        assert_eq!(waits[0], Some(Duration::ZERO));
        assert!(
            waits[1]
                .is_some_and(|w| w > Duration::from_millis(450) && w <= Duration::from_millis(500))
        );
        assert!(waits[2].is_some_and(|w| w > Duration::from_millis(950) && w <= DEFAULT_BACKLOG));
        assert_eq!(waits[3], None, "1.5 s of backlog exceeds DEFAULT_BACKLOG");
        Ok(())
    }

    #[test]
    fn a_deep_backlog_should_turn_overload_into_seconds_of_delay() -> anyhow::Result<()> {
        let cfg = shaped("per_node: { 1: { rate_pps: 2, backlog: 5s } }")?;
        let waits: Vec<Option<Duration>> = (0..12).map(|_| cfg.admit(1)).collect();
        assert!(
            waits[10].is_some_and(|w| w > Duration::from_millis(4950)),
            "{waits:?}"
        );
        assert_eq!(waits[11], None, "5.5 s of backlog exceeds 5 s");
        assert_eq!(
            cfg.describe_inbound(1, 2).as_deref(),
            Some("2 pps, backlog 5s")
        );
        Ok(())
    }

    #[test]
    fn nodes_on_one_host_should_share_its_rate() -> anyhow::Result<()> {
        let cfg = shaped(
            r#"
per_node:
  1: { rate_pps: 10, host: shared }
  2: { rate_pps: 10, host: shared }
  3: { rate_pps: 10 }
"#,
        )?;
        assert_eq!(cfg.admit(1), Some(Duration::ZERO));
        assert!(
            cfg.admit(2).is_some_and(|w| w > Duration::from_millis(90)),
            "node 2 waits behind node 1"
        );
        assert_eq!(
            cfg.admit(3),
            Some(Duration::ZERO),
            "node 3 has its own budget"
        );
        Ok(())
    }

    #[test]
    fn overload_should_start_above_the_threshold_and_end_when_traffic_stops() -> anyhow::Result<()>
    {
        let cfg = shaped(r#"per_node: { 1: { overload: { above_pps: 5, delay: "100ms" } } }"#)?;
        let burst: Vec<Option<Duration>> = (0..10).map(|_| cfg.admit(1)).collect();
        assert!(
            burst[..5].iter().all(|w| *w == Some(Duration::ZERO)),
            "{burst:?}"
        );
        assert!(
            burst[5..]
                .iter()
                .all(|w| *w == Some(Duration::from_millis(100))),
            "{burst:?}"
        );
        assert_eq!(
            cfg.describe_inbound(1, 2).as_deref(),
            Some("above 5 pps: +100ms")
        );

        std::thread::sleep(LOAD_WINDOW * 3);
        assert_eq!(cfg.admit(1), Some(Duration::ZERO), "idle again");
        Ok(())
    }

    #[test]
    fn overload_loss_should_count_the_whole_host() -> anyhow::Result<()> {
        let cfg = shaped(
            r#"
per_node:
  1: { host: h, overload: { above_pps: 4, loss: 1 } }
  2: { host: h, overload: { above_pps: 4, loss: 1 } }
"#,
        )?;
        let fates: Vec<bool> = [1, 2, 1, 2, 1, 2]
            .into_iter()
            .map(|n| cfg.admit(n).is_some())
            .collect();
        assert_eq!(fates, [true, true, true, true, false, false]);
        Ok(())
    }

    #[test]
    fn a_json_document_should_load_like_yaml() -> anyhow::Result<()> {
        // Profile libraries are JSON; JSON is YAML, but its object keys are quoted strings.
        let cfg = shaped(
            r#"{"default": "12ms", "per_node": {"1": {"delay": "20ms", "loss": 0.5, "rate_pps": 50, "host": "a"}}}"#,
        )?;
        assert_eq!(
            cfg.resolve(0, 1),
            Some(DelayDist::Fixed(Duration::from_millis(20)))
        );
        assert_eq!(cfg.shape.get(&1).map(|s| s.loss), Some(0.5));
        Ok(())
    }
}
