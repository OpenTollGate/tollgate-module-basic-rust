//! Bridge to an external Stratum V2 / ehash translator + CDK wallet sidecar.
//!
//! Mirrors the Go sidecar protocol v1: one JSON config line without secrets,
//! then newline-delimited `share` events (`accepted`, optional `ehash_token`).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

use super::{
    normalize_config, resolve_mac, AtomicStats, Ledger, MiningConfig, MiningDeps,
    SIDECAR_PROTOCOL_VERSION,
};

pub struct StratumV2Backend {
    shared: Arc<Shared>,
    join: Mutex<Option<JoinHandle<()>>>,
}

struct Shared {
    cfg: MiningConfig,
    deps: MiningDeps,
    ledger: Arc<Ledger>,
    stats: Arc<AtomicStats>,
}

impl StratumV2Backend {
    pub async fn start(mut cfg: MiningConfig, deps: MiningDeps) -> Result<Self, String> {
        normalize_config(&mut cfg);
        let stream = UnixStream::connect(&cfg.stratum_v2.sidecar_socket)
            .await
            .map_err(|e| {
                format!(
                    "mining stratum_v2 connect sidecar {}: {e}",
                    cfg.stratum_v2.sidecar_socket
                )
            })?;
        let ledger = Arc::new(Ledger::new(&cfg, deps.credit_sink.clone()));
        let stats = Arc::new(AtomicStats::default());
        let shared = Arc::new(Shared {
            cfg,
            deps,
            ledger,
            stats,
        });

        // Handshake: never serialise pool_password (or any mint secret).
        let handshake = json!({
            "type": "config",
            "protocol_version": SIDECAR_PROTOCOL_VERSION,
            "ehash_mint_url": shared.cfg.stratum_v2.ehash_mint_url,
            "mint_keyset_id": shared.cfg.stratum_v2.mint_keyset_id,
            "unit": shared.cfg.stratum_v2.unit,
            "pool_noise_pubkey": shared.cfg.stratum_v2.pool_noise_pubkey,
            "cdk_socket": shared.cfg.stratum_v2.cdk_socket,
            "upstream_pool": shared.cfg.upstream_pool,
            "pool_worker": shared.cfg.pool_worker,
        });
        let mut stream = stream;
        let line = format!("{}\n", handshake);
        stream
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("mining stratum_v2 send handshake: {e}"))?;

        let task_shared = shared.clone();
        let join = tokio::spawn(async move {
            let reader = BufReader::new(stream);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(ev) => handle_event(&task_shared, &ev),
                    Err(e) => eprintln!("mining stratum_v2: malformed sidecar event: {e}"),
                }
            }
        });
        Ok(StratumV2Backend {
            shared,
            join: Mutex::new(Some(join)),
        })
    }

    pub fn stats(&self) -> super::Stats {
        self.shared.stats.snapshot()
    }

    pub async fn stop(&self) {
        let handle = self.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            h.abort();
            let _ = h.await;
        }
    }
}

fn handle_event(shared: &Shared, ev: &Value) {
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("share");
    match kind {
        "share" | "" => {
            shared.stats.submits.fetch_add(1, Ordering::Relaxed);
            let accepted = ev.get("accepted").and_then(Value::as_bool) == Some(true);
            if !accepted {
                shared.stats.rejected.fetch_add(1, Ordering::Relaxed);
                return;
            }
            shared.stats.accepted.fetch_add(1, Ordering::Relaxed);
            let client_mac = ev.get("client_mac").and_then(Value::as_str).unwrap_or("");
            let client_ip = ev.get("client_ip").and_then(Value::as_str).unwrap_or("");
            let mac = resolve_mac(&shared.deps.resolver, client_mac, client_ip);
            let token = ev.get("ehash_token").and_then(Value::as_str).unwrap_or("");
            if !token.is_empty() {
                shared.stats.ehash_tokens.fetch_add(1, Ordering::Relaxed);
                if let Some(sink) = &shared.deps.token_sink {
                    let unit = ev
                        .get("unit")
                        .and_then(Value::as_str)
                        .filter(|u| !u.is_empty())
                        .unwrap_or(&shared.cfg.stratum_v2.unit);
                    if let Err(e) = sink.on_token(&mac, token, unit) {
                        eprintln!("mining stratum_v2 token sink: {e}");
                    }
                }
            }
            let difficulty = ev.get("difficulty").and_then(Value::as_f64).unwrap_or(0.0);
            if difficulty < shared.cfg.stratum_v1.min_share_difficulty {
                shared.stats.invalid.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if mac.is_empty() {
                return;
            }
            match shared.ledger.apply(&mac, difficulty) {
                Ok((bytes, millis, true)) => {
                    shared.stats.credited.fetch_add(1, Ordering::Relaxed);
                    shared.stats.add_bytes(bytes);
                    shared.stats.add_millis(millis);
                }
                Ok(_) => {}
                Err(e) => eprintln!("mining stratum_v2 credit {mac}: {e}"),
            }
        }
        "error" => {
            if let Some(msg) = ev.get("error").and_then(Value::as_str) {
                eprintln!("mining stratum_v2 sidecar error: {msg}");
            }
        }
        _ => {}
    }
}
