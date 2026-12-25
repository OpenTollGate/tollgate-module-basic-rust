//! Pure-Rust Stratum V1 proxy with local share validation/accounting.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use num_bigint::BigUint;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::ehash::NativeEhashEngine;
use super::{normalize_config, resolve_mac, AtomicStats, Ledger, MiningConfig, MiningDeps};

#[derive(Debug, Clone)]
pub struct V1Job {
    pub id: String,
    pub prev_hash: String,
    pub coinb1: String,
    pub coinb2: String,
    pub merkle_branch: Vec<String>,
    pub version: String,
    pub nbits: String,
    pub ntime: String,
}

#[derive(Debug, Clone)]
struct PendingSubmit {
    valid: bool,
    difficulty: f64,
}

#[derive(Debug, Default)]
struct SessionState {
    extranonce1: String,
    extranonce2_size: usize,
    difficulty: f64,
    jobs: HashMap<String, V1Job>,
    pending: HashMap<String, PendingSubmit>,
    seen: HashSet<String>,
}

struct Shared {
    cfg: MiningConfig,
    deps: MiningDeps,
    ledger: Arc<Ledger>,
    stats: Arc<AtomicStats>,
    /// Optional native in-process Cashu BDHKE ehash engine. Enabled when the
    /// config selects the native sidecar socket (`stratum_v2.sidecar_socket:
    /// "native"`): accepted shares then mint ehash tokens in-process instead
    /// of calling an external sidecar.
    native_ehash: Option<Arc<NativeEhashEngine>>,
}

pub struct StratumV1Backend {
    shared: Arc<Shared>,
    addr: SocketAddr,
    stop: Arc<Notify>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl StratumV1Backend {
    pub async fn start(mut cfg: MiningConfig, deps: MiningDeps) -> Result<Self, String> {
        normalize_config(&mut cfg);
        let listener = TcpListener::bind(("0.0.0.0", cfg.listen_port))
            .await
            .map_err(|e| format!("mining stratum_v1 bind :{}: {e}", cfg.listen_port))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("mining stratum_v1 local_addr: {e}"))?;
        let ledger = Arc::new(Ledger::new(&cfg, deps.credit_sink.clone()));
        let stats = Arc::new(AtomicStats::default());
        let native_ehash = if cfg.stratum_v2.sidecar_socket == "native" {
            let keyset_id = if cfg.stratum_v2.mint_keyset_id.trim().is_empty() {
                "00abcdefabcdef01"
            } else {
                cfg.stratum_v2.mint_keyset_id.trim()
            };
            Some(Arc::new(NativeEhashEngine::new(
                &cfg.stratum_v2.ehash_mint_url,
                &cfg.stratum_v2.unit,
                keyset_id,
            )?))
        } else {
            None
        };
        let shared = Arc::new(Shared {
            cfg,
            deps,
            ledger,
            stats,
            native_ehash,
        });
        let stop = Arc::new(Notify::new());
        let accept_shared = shared.clone();
        let accept_stop = stop.clone();
        let join = tokio::spawn(async move {
            accept_loop(listener, accept_shared, accept_stop).await;
        });
        Ok(StratumV1Backend {
            shared,
            addr,
            stop,
            join: Mutex::new(Some(join)),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stats(&self) -> super::Stats {
        self.shared.stats.snapshot()
    }

    pub async fn stop(&self) {
        self.stop.notify_waiters();
        let handle = self.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            h.abort();
            let _ = h.await;
        }
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>, stop: Arc<Notify>) {
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            res = listener.accept() => {
                let Ok((stream, peer)) = res else { break };
                let shared = shared.clone();
                tokio::spawn(async move {
                    handle_conn(stream, peer, shared).await;
                });
            }
        }
    }
}

async fn handle_conn(client: TcpStream, peer: SocketAddr, shared: Arc<Shared>) {
    shared.stats.connections.fetch_add(1, Ordering::Relaxed);
    let ip = peer.ip().to_string();
    let mac = resolve_mac(&shared.deps.resolver, "", &ip);
    // Upstream can be plain Stratum V1 TCP, TLS, or a native Stratum V2 pool
    // URL (`sv2://host:port/<authority-key>` / `stratum2+tcp://...`). The
    // latter is translated to SV1 lines by the SRI Noise/SV2 transport in
    // hashu-proxy, so downstream miners still speak plain SV1 to this proxy.
    let normalized_upstream =
        match hashu_proxy::upstream::normalize_upstream(&shared.cfg.upstream_pool) {
            Some(u) => u,
            None => {
                eprintln!(
                    "mining stratum_v1: unsupported upstream pool {:?}",
                    shared.cfg.upstream_pool
                );
                return;
            }
        };
    let upstream = match hashu_proxy::upstream::dial(&normalized_upstream).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "mining stratum_v1: dial upstream pool {}: {e}",
                shared.cfg.upstream_pool
            );
            return;
        }
    };
    let (client_read, mut client_write) = client.into_split();
    let (upstream_read, mut upstream_write) = tokio::io::split(upstream);
    let session = Arc::new(Mutex::new(SessionState {
        difficulty: 1.0,
        ..Default::default()
    }));

    let client_to_upstream = {
        let shared = shared.clone();
        let session = session.clone();
        async move {
            let mut reader = BufReader::new(client_read);
            let mut line = String::new();
            loop {
                line.clear();
                let n = match reader.read_line(&mut line).await {
                    Ok(n) => n,
                    Err(_) => break,
                };
                if n == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
                    if msg.get("method").and_then(Value::as_str) == Some("mining.submit") {
                        note_submit(&shared, &session, &msg);
                    }
                }
                if upstream_write
                    .write_all(format!("{trimmed}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    };
    let upstream_to_client = {
        let shared = shared.clone();
        let session = session.clone();
        let mac = mac.clone();
        let ip = ip.clone();
        async move {
            let mut reader = BufReader::new(upstream_read);
            let mut line = String::new();
            loop {
                line.clear();
                let n = match reader.read_line(&mut line).await {
                    Ok(n) => n,
                    Err(_) => break,
                };
                if n == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
                    note_server_message(&shared, &session, &mac, &ip, &msg);
                }
                if client_write
                    .write_all(format!("{trimmed}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    };
    tokio::select! {
        _ = client_to_upstream => {},
        _ = upstream_to_client => {},
    }
}

fn id_key(msg: &Value) -> Option<String> {
    let id = msg.get("id")?;
    if id.is_null() {
        return None;
    }
    Some(serde_json::to_string(id).unwrap_or_default())
}

fn note_submit(shared: &Shared, session: &Arc<Mutex<SessionState>>, msg: &Value) {
    shared.stats.submits.fetch_add(1, Ordering::Relaxed);
    let params = match msg.get("params").and_then(Value::as_array) {
        Some(p) if p.len() >= 5 => p,
        _ => {
            shared.stats.invalid.fetch_add(1, Ordering::Relaxed);
            register_pending(session, msg, false, 1.0);
            return;
        }
    };
    let (worker, job_id, ex2, ntime, nonce) = match (
        params[0].as_str(),
        params[1].as_str(),
        params[2].as_str(),
        params[3].as_str(),
        params[4].as_str(),
    ) {
        (Some(a), Some(b), Some(c), Some(d), Some(e)) => (a, b, c, d, e),
        _ => {
            shared.stats.invalid.fetch_add(1, Ordering::Relaxed);
            register_pending(session, msg, false, 1.0);
            return;
        }
    };

    let (difficulty, job, ex1, ex2_size, duplicate) = {
        let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
        let difficulty = if st.difficulty <= 0.0 {
            1.0
        } else {
            st.difficulty
        };
        let key = format!("{worker}|{job_id}|{ex2}|{ntime}|{nonce}");
        if st.seen.contains(&key) {
            (difficulty, None, String::new(), 0usize, true)
        } else {
            if st.seen.len() > 100_000 {
                st.seen.clear();
            }
            st.seen.insert(key);
            (
                difficulty,
                st.jobs.get(job_id).cloned(),
                st.extranonce1.clone(),
                st.extranonce2_size,
                false,
            )
        }
    };
    if duplicate {
        shared.stats.duplicate.fetch_add(1, Ordering::Relaxed);
        register_pending(session, msg, false, difficulty);
        return;
    }
    let mut valid = difficulty >= shared.cfg.stratum_v1.min_share_difficulty;
    if valid && shared.cfg.stratum_v1.validate_shares {
        valid = validate_share(job.as_ref(), &ex1, ex2_size, ex2, ntime, nonce, difficulty).is_ok();
    }
    if !valid {
        shared.stats.invalid.fetch_add(1, Ordering::Relaxed);
    }
    register_pending(session, msg, valid, difficulty);
}

fn register_pending(session: &Arc<Mutex<SessionState>>, msg: &Value, valid: bool, difficulty: f64) {
    let Some(key) = id_key(msg) else { return };
    let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
    st.pending.insert(key, PendingSubmit { valid, difficulty });
}

fn note_server_message(
    shared: &Shared,
    session: &Arc<Mutex<SessionState>>,
    mac: &str,
    ip: &str,
    msg: &Value,
) {
    match msg.get("method").and_then(Value::as_str) {
        Some("mining.set_difficulty") => {
            if let Some(d) = msg
                .get("params")
                .and_then(Value::as_array)
                .and_then(|p| p.first())
                .and_then(Value::as_f64)
            {
                if d > 0.0 {
                    let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
                    st.difficulty = d;
                }
            }
            return;
        }
        Some("mining.notify") => {
            if let Some(params) = msg.get("params").and_then(Value::as_array) {
                if let Some((job, clean)) = parse_notify_job(params) {
                    let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
                    if clean {
                        st.jobs.clear();
                    }
                    st.jobs.insert(job.id.clone(), job);
                }
            }
            return;
        }
        _ => {}
    }

    if let Some(result) = msg.get("result").and_then(Value::as_array) {
        if result.len() >= 3 {
            if let (Some(ex1), Some(size)) =
                (result[1].as_str(), result[2].as_u64().map(|n| n as usize))
            {
                if !ex1.is_empty() && size > 0 {
                    let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
                    st.extranonce1 = ex1.to_string();
                    st.extranonce2_size = size;
                }
            }
        }
    }

    let Some(key) = id_key(msg) else { return };
    let pending = {
        let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
        st.pending.remove(&key)
    };
    let Some(pending) = pending else { return };
    let accepted = msg.get("result").and_then(Value::as_bool) == Some(true)
        && msg.get("error").map(Value::is_null).unwrap_or(true);
    if !accepted {
        shared.stats.rejected.fetch_add(1, Ordering::Relaxed);
        return;
    }
    shared.stats.accepted.fetch_add(1, Ordering::Relaxed);
    if !pending.valid {
        return;
    }
    let mac = if mac.is_empty() {
        resolve_mac(&shared.deps.resolver, "", ip)
    } else {
        mac.to_string()
    };
    if mac.is_empty() {
        return;
    }
    // Native in-process ehash minting: a valid accepted share mints one-unit
    // ehash proofs/token through the BDHKE engine and forwards the serialised
    // token to the optional sink. This path never needs a sidecar process.
    if let Some(engine) = &shared.native_ehash {
        let count = if pending.difficulty >= 1.0 {
            pending.difficulty.floor() as u64
        } else {
            1
        };
        match engine.mint_for_work(count.max(1)) {
            Ok(minted) => {
                shared.stats.ehash_tokens.fetch_add(1, Ordering::Relaxed);
                if let Some(sink) = &shared.deps.token_sink {
                    if let Err(e) = sink.on_token(&mac, &minted.token, engine.unit()) {
                        eprintln!("mining stratum_v1 token sink: {e}");
                    }
                }
            }
            Err(e) => eprintln!("mining stratum_v1 native ehash mint: {e}"),
        }
    }
    match shared.ledger.apply(&mac, pending.difficulty) {
        Ok((bytes, millis, true)) => {
            shared.stats.credited.fetch_add(1, Ordering::Relaxed);
            shared.stats.add_bytes(bytes);
            shared.stats.add_millis(millis);
        }
        Ok(_) => {}
        Err(e) => eprintln!("mining stratum_v1 credit {mac}: {e}"),
    }
}

fn parse_notify_job(params: &[Value]) -> Option<(V1Job, bool)> {
    if params.len() < 9 {
        return None;
    }
    let id = params[0].as_str()?.to_string();
    let prev_hash = params[1].as_str()?.to_string();
    let coinb1 = params[2].as_str()?.to_string();
    let coinb2 = params[3].as_str()?.to_string();
    let merkle_branch = params[4]
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    let version = params[5].as_str()?.to_string();
    let nbits = params[6].as_str()?.to_string();
    let ntime = params[7].as_str()?.to_string();
    let clean = params[8].as_bool().unwrap_or(false);
    Some((
        V1Job {
            id,
            prev_hash,
            coinb1,
            coinb2,
            merkle_branch,
            version,
            nbits,
            ntime,
        },
        clean,
    ))
}

fn decode_hex_field(name: &str, value: &str, want: Option<usize>) -> Result<Vec<u8>, String> {
    let bytes = hex::decode(value).map_err(|e| format!("{name}: invalid hex: {e}"))?;
    if let Some(w) = want {
        if bytes.len() != w {
            return Err(format!("{name}: decoded {} bytes, want {w}", bytes.len()));
        }
    }
    Ok(bytes)
}

fn reverse_bytes(input: &[u8]) -> Vec<u8> {
    input.iter().rev().copied().collect()
}

fn sha256d(data: &[u8]) -> [u8; 32] {
    let first = Sha256::digest(data);
    let second = Sha256::digest(first);
    let mut out = [0u8; 32];
    out.copy_from_slice(&second);
    out
}

fn diff1_target() -> BigUint {
    BigUint::parse_bytes(
        b"00000000ffff0000000000000000000000000000000000000000000000000000",
        16,
    )
    .expect("valid diff1 target")
}

/// Decompose a positive finite f64 into (mantissa, exponent) with value =
/// mantissa * 2^exponent, exactly (IEEE-754 bits).
fn difficulty_parts(d: f64) -> (u64, i32) {
    let bits = d.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0 {
        (frac, 1 - 1023 - 52)
    } else {
        ((1u64 << 52) | frac, exp - 1023 - 52)
    }
}

fn hash_meets_difficulty(hash: &[u8; 32], difficulty: f64) -> bool {
    if !(difficulty > 0.0) || !difficulty.is_finite() {
        return false;
    }
    let hash_int = BigUint::from_bytes_be(&reverse_bytes(hash));
    let (mantissa, exp) = difficulty_parts(difficulty);
    let m = BigUint::from(mantissa);
    let target = diff1_target();
    if exp >= 0 {
        (hash_int * m) << (exp as usize) <= target
    } else {
        hash_int * m <= target << ((-exp) as usize)
    }
}

/// Reconstruct the 80-byte block header from a tracked job + extranonce +
/// submit fields and verify sha256d(header) against the share difficulty.
pub fn validate_share(
    job: Option<&V1Job>,
    extranonce1: &str,
    extranonce2_size: usize,
    extranonce2: &str,
    ntime: &str,
    nonce: &str,
    difficulty: f64,
) -> Result<(), String> {
    let job = job.ok_or_else(|| "unknown job id".to_string())?;
    if extranonce1.is_empty() || extranonce2_size == 0 {
        return Err("subscribe response has not provided extranonce state".to_string());
    }
    if !(difficulty > 0.0) || !difficulty.is_finite() {
        return Err("non-positive share difficulty".to_string());
    }
    let ex1 = decode_hex_field("extranonce1", extranonce1, None)?;
    let ex2 = decode_hex_field("extranonce2", extranonce2, Some(extranonce2_size))?;
    let coinb1 = decode_hex_field("coinb1", &job.coinb1, None)?;
    let coinb2 = decode_hex_field("coinb2", &job.coinb2, None)?;
    let mut coinbase = Vec::with_capacity(coinb1.len() + ex1.len() + ex2.len() + coinb2.len());
    coinbase.extend_from_slice(&coinb1);
    coinbase.extend_from_slice(&ex1);
    coinbase.extend_from_slice(&ex2);
    coinbase.extend_from_slice(&coinb2);
    let mut merkle = sha256d(&coinbase).to_vec();
    for branch_hex in &job.merkle_branch {
        let branch = decode_hex_field("merkle_branch", branch_hex, Some(32))?;
        let mut both = merkle;
        both.extend_from_slice(&branch);
        merkle = sha256d(&both).to_vec();
    }
    let prev_hash = decode_hex_field("prevhash", &job.prev_hash, Some(32))?;
    let version = decode_hex_field("version", &job.version, Some(4))?;
    let nbits = decode_hex_field("nbits", &job.nbits, Some(4))?;
    let ntime_bytes = decode_hex_field("ntime", ntime, Some(4))?;
    let nonce_bytes = decode_hex_field("nonce", nonce, Some(4))?;

    let mut header = Vec::with_capacity(80);
    header.extend_from_slice(&reverse_bytes(&version));
    header.extend_from_slice(&prev_hash);
    header.extend_from_slice(&merkle);
    header.extend_from_slice(&reverse_bytes(&ntime_bytes));
    header.extend_from_slice(&reverse_bytes(&nbits));
    header.extend_from_slice(&reverse_bytes(&nonce_bytes));
    if header.len() != 80 {
        return Err(format!(
            "constructed header length {}, want 80",
            header.len()
        ));
    }
    let hash = sha256d(&header);
    if !hash_meets_difficulty(&hash, difficulty) {
        return Err(format!("share hash does not meet difficulty {difficulty}"));
    }
    Ok(())
}
