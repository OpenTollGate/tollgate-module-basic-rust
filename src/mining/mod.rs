//! Opt-in proof-of-work tariff and ehash settlement layer.
//!
//! Mirrors the Go `mining` package's config contract and lifecycle while using
//! the in-process CDK wallet that this Rust module already ships:
//!
//! * `stratum_v1` — pure-Rust Stratum V1 proxy with local share validation and
//!   difficulty-weighted session credit.
//! * `stratum_v2` — sidecar socket bridge to an external Stratum V2 / ehash
//!   translator + CDK wallet (the Go-compatible v1 JSON protocol). Native
//!   SV2/Cashu BDHKE ehash minting lives behind the same backend seam for a
//!   capable build/sidecar; the config contract is identical.
//!
//! Mining is disabled by default and independent of the base TollGate path.

pub mod ehash;
pub mod stratum_v1;
pub mod stratum_v2;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::schema::MiningConfig;

pub use ehash::{EhashIssuer, EhashKeyset, EhashWallet, NativeEhashEngine};
pub use stratum_v1::StratumV1Backend;
pub use stratum_v2::StratumV2Backend;

pub const BACKEND_STRATUM_V1: &str = "stratum_v1";
pub const BACKEND_STRATUM_V2: &str = "stratum_v2";
pub const SIDECAR_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub connections: u64,
    pub submits: u64,
    pub accepted: u64,
    pub rejected: u64,
    pub credited: u64,
    pub invalid: u64,
    pub duplicate: u64,
    pub credited_bytes: u64,
    pub credited_millis: u64,
    pub ehash_tokens: u64,
}

#[derive(Debug, Default)]
pub struct AtomicStats {
    pub connections: AtomicU64,
    pub submits: AtomicU64,
    pub accepted: AtomicU64,
    pub rejected: AtomicU64,
    pub credited: AtomicU64,
    pub invalid: AtomicU64,
    pub duplicate: AtomicU64,
    pub credited_bytes: AtomicU64,
    pub credited_millis: AtomicU64,
    pub ehash_tokens: AtomicU64,
}

impl AtomicStats {
    pub fn snapshot(&self) -> Stats {
        Stats {
            connections: self.connections.load(Ordering::Relaxed),
            submits: self.submits.load(Ordering::Relaxed),
            accepted: self.accepted.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            credited: self.credited.load(Ordering::Relaxed),
            invalid: self.invalid.load(Ordering::Relaxed),
            duplicate: self.duplicate.load(Ordering::Relaxed),
            credited_bytes: self.credited_bytes.load(Ordering::Relaxed),
            credited_millis: self.credited_millis.load(Ordering::Relaxed),
            ehash_tokens: self.ehash_tokens.load(Ordering::Relaxed),
        }
    }

    pub fn add_bytes(&self, n: u64) {
        self.credited_bytes.fetch_add(n, Ordering::Relaxed);
    }

    pub fn add_millis(&self, n: u64) {
        self.credited_millis.fetch_add(n, Ordering::Relaxed);
    }
}

/// A session credit sink. The main binary bridges this to `SessionManager` and
/// `metering::open_gate`; tests use a recording implementation.
pub trait CreditSink: Send + Sync {
    fn credit_session(&self, mac: &str, bytes: u64, millis: u64) -> Result<(), String>;
}

/// Observation hook for ehash tokens received from the SV2 sidecar.
pub trait TokenSink: Send + Sync {
    fn on_token(&self, mac: &str, token: &str, unit: &str) -> Result<(), String>;
}

pub struct NoopCreditSink;
impl CreditSink for NoopCreditSink {
    fn credit_session(&self, _: &str, _: u64, _: u64) -> Result<(), String> {
        Ok(())
    }
}

pub struct NoopTokenSink;
impl TokenSink for NoopTokenSink {
    fn on_token(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// A credit grant emitted by the mining ledger for the main binary to apply to
/// the durable session manager and NDS gate.
#[derive(Debug, Clone)]
pub struct CreditGrant {
    pub mac: String,
    pub bytes: u64,
    pub millis: u64,
}

/// Credit sink that forwards grants to an async task (used by main()).
pub struct ChannelCreditSink {
    pub tx: tokio::sync::mpsc::UnboundedSender<CreditGrant>,
}

impl CreditSink for ChannelCreditSink {
    fn credit_session(&self, mac: &str, bytes: u64, millis: u64) -> Result<(), String> {
        self.tx
            .send(CreditGrant {
                mac: mac.to_string(),
                bytes,
                millis,
            })
            .map_err(|e| format!("credit channel closed: {e}"))
    }
}

pub type MacResolver = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

#[derive(Clone)]
pub struct MiningDeps {
    pub credit_sink: Arc<dyn CreditSink>,
    pub token_sink: Option<Arc<dyn TokenSink>>,
    pub resolver: MacResolver,
}

impl Default for MiningDeps {
    fn default() -> Self {
        MiningDeps {
            credit_sink: Arc::new(NoopCreditSink),
            token_sink: None,
            resolver: Arc::new(default_mac_resolver),
        }
    }
}

/// Canonical lower-case colon MAC, validated with the same simple parser the
/// router neighbor table produces.
pub fn canonical_mac(raw: &str) -> Result<String, String> {
    let hex_only: String = raw
        .chars()
        .filter(|c| *c != ':' && *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    if hex_only.len() != 12 || !hex_only.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("invalid MAC {raw:?}"));
    }
    let mut out = String::with_capacity(17);
    for (i, chunk) in hex_only.as_bytes().chunks(2).enumerate() {
        if i > 0 {
            out.push(':');
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or("00"));
    }
    Ok(out)
}

/// Default resolver: parse `ip neigh show <ip>` output for `lladdr`.
pub fn default_mac_resolver(ip: &str) -> Result<String, String> {
    if ip.trim().is_empty() {
        return Err("empty client IP".to_string());
    }
    let out = std::process::Command::new("ip")
        .args(["neigh", "show", ip])
        .output()
        .map_err(|e| format!("ip neigh show {ip}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        for w in fields.windows(2) {
            if w[0] == "lladdr" {
                return canonical_mac(w[1]);
            }
        }
    }
    Err(format!("no neighbor MAC for {ip}"))
}

pub fn resolve_mac(resolver: &MacResolver, mac: &str, ip: &str) -> String {
    if !mac.trim().is_empty() {
        if let Ok(c) = canonical_mac(mac) {
            return c;
        }
    }
    if ip.trim().is_empty() {
        return String::new();
    }
    resolver(ip)
        .ok()
        .and_then(|m| canonical_mac(&m).ok())
        .unwrap_or_default()
}

pub fn normalize_config(cfg: &mut MiningConfig) {
    if cfg.backend.is_empty() {
        cfg.backend = BACKEND_STRATUM_V1.to_string();
        cfg.stratum_v1.validate_shares = true;
    }
    if cfg.listen_port == 0 {
        cfg.listen_port = 3333;
    }
    if cfg.stratum_v1.min_share_difficulty == 0.0 {
        cfg.stratum_v1.min_share_difficulty = 1.0;
    }
    if cfg.stratum_v2.unit.is_empty() {
        cfg.stratum_v2.unit = "ehash".to_string();
    }
    if cfg.stratum_v2.cdk_socket.is_empty() {
        cfg.stratum_v2.cdk_socket = "/var/run/cdk-walletd.sock".to_string();
    }
    if cfg.stratum_v2.sidecar_socket.is_empty() {
        cfg.stratum_v2.sidecar_socket = "/var/run/tollgate-sv2-sidecar.sock".to_string();
    }
}

pub fn validate_config(cfg: &MiningConfig) -> Result<(), String> {
    if !cfg.enabled {
        return Ok(());
    }
    if cfg.backend != BACKEND_STRATUM_V1 && cfg.backend != BACKEND_STRATUM_V2 {
        return Err(format!(
            "mining.backend must be {BACKEND_STRATUM_V1} or {BACKEND_STRATUM_V2}"
        ));
    }
    if cfg.listen_port == 0 {
        return Err("mining.listen_port must be 1..65535".to_string());
    }
    match cfg.backend.as_str() {
        BACKEND_STRATUM_V1 => {
            if hashu_proxy::upstream::normalize_upstream(&cfg.upstream_pool).is_none() {
                return Err("stratum_v1 requires upstream_pool as host:port, tls://, or sv2://host:port/<authority-key>".to_string());
            }
            if cfg.stratum_v1.min_share_difficulty < 0.0 {
                return Err("min_share_difficulty must be >= 0".to_string());
            }
            if cfg.stratum_v2.sidecar_socket == "native" {
                if !(cfg.stratum_v2.ehash_mint_url.starts_with("https://")
                    || cfg.stratum_v2.ehash_mint_url.starts_with("http://"))
                {
                    return Err(
                        "native in-process ehash requires ehash_mint_url (http/https)".to_string(),
                    );
                }
                if cfg.stratum_v2.unit.trim().is_empty() {
                    return Err("native in-process ehash requires a non-empty unit".to_string());
                }
            }
        }
        BACKEND_STRATUM_V2 => {
            if !(cfg.stratum_v2.ehash_mint_url.starts_with("https://")
                || cfg.stratum_v2.ehash_mint_url.starts_with("http://"))
            {
                return Err("stratum_v2 requires ehash_mint_url (http/https)".to_string());
            }
            if cfg.stratum_v2.unit.trim().is_empty() {
                return Err("stratum_v2 requires a non-empty unit".to_string());
            }
            if cfg.stratum_v2.sidecar_socket.trim().is_empty() {
                return Err("stratum_v2 requires sidecar_socket".to_string());
            }
            if cfg.stratum_v2.cdk_socket.trim().is_empty() {
                return Err("stratum_v2 requires cdk_socket".to_string());
            }
        }
        _ => {}
    }
    Ok(())
}

/// Difficulty-weighted local credit ledger (mirrors the Go implementation).
pub struct Ledger {
    min_share_difficulty: f64,
    bytes_per_diff: u64,
    millis_per_diff: u64,
    max_bytes: u64,
    max_millis: u64,
    sink: Arc<dyn CreditSink>,
    state: Mutex<HashMap<String, (u64, u64)>>,
}

impl Ledger {
    pub fn new(cfg: &MiningConfig, sink: Arc<dyn CreditSink>) -> Self {
        Ledger {
            min_share_difficulty: cfg.stratum_v1.min_share_difficulty,
            bytes_per_diff: cfg.stratum_v1.credit_bytes_per_difficulty,
            millis_per_diff: cfg.stratum_v1.credit_millis_per_difficulty,
            max_bytes: cfg.stratum_v1.max_session_credit_bytes,
            max_millis: cfg.stratum_v1.max_session_credit_millis,
            sink,
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn apply(&self, mac: &str, difficulty: f64) -> Result<(u64, u64, bool), String> {
        if mac.is_empty() || difficulty <= 0.0 || difficulty < self.min_share_difficulty {
            return Ok((0, 0, false));
        }
        if self.bytes_per_diff == 0 && self.millis_per_diff == 0 {
            return Ok((0, 0, false));
        }
        let mut bytes = (difficulty * self.bytes_per_diff as f64).floor() as u64;
        let mut millis = (difficulty * self.millis_per_diff as f64).floor() as u64;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = state.entry(mac.to_string()).or_insert((0, 0));
        if self.max_bytes > 0 {
            let remaining = self.max_bytes.saturating_sub(entry.0);
            bytes = bytes.min(remaining);
        }
        if self.max_millis > 0 {
            let remaining = self.max_millis.saturating_sub(entry.1);
            millis = millis.min(remaining);
        }
        if bytes == 0 && millis == 0 {
            return Ok((0, 0, false));
        }
        self.sink
            .credit_session(mac, bytes, millis)
            .map_err(|e| format!("credit session {mac}: {e}"))?;
        entry.0 += bytes;
        entry.1 += millis;
        Ok((bytes, millis, true))
    }

    pub fn total_for(&self, mac: &str) -> (u64, u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(mac)
            .copied()
            .unwrap_or((0, 0))
    }
}

pub enum Backend {
    Disabled,
    V1(StratumV1Backend),
    V2(StratumV2Backend),
}

impl Backend {
    pub async fn start(mut cfg: MiningConfig, deps: MiningDeps) -> Result<Self, String> {
        normalize_config(&mut cfg);
        validate_config(&cfg)?;
        if !cfg.enabled {
            return Ok(Backend::Disabled);
        }
        match cfg.backend.as_str() {
            BACKEND_STRATUM_V1 => Ok(Backend::V1(StratumV1Backend::start(cfg, deps).await?)),
            BACKEND_STRATUM_V2 => Ok(Backend::V2(StratumV2Backend::start(cfg, deps).await?)),
            other => Err(format!("unknown mining backend {other:?}")),
        }
    }

    pub fn stats(&self) -> Stats {
        match self {
            Backend::Disabled => Stats::default(),
            Backend::V1(b) => b.stats(),
            Backend::V2(b) => b.stats(),
        }
    }

    pub async fn stop(&self) {
        match self {
            Backend::Disabled => {}
            Backend::V1(b) => b.stop().await,
            Backend::V2(b) => b.stop().await,
        }
    }
}
