use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};

use super::stratum_v1::{validate_share, StratumV1Backend, V1Job};
use super::stratum_v2::StratumV2Backend;
use super::*;
use crate::config::schema::Config;

#[derive(Default)]
struct RecordingSink {
    credits: Mutex<Vec<(String, u64, u64)>>,
    calls: AtomicUsize,
}
impl CreditSink for RecordingSink {
    fn credit_session(&self, mac: &str, bytes: u64, millis: u64) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.credits
            .lock()
            .unwrap()
            .push((mac.to_string(), bytes, millis));
        Ok(())
    }
}

struct RecordingTokens(Mutex<Vec<(String, String, String)>>);
impl TokenSink for RecordingTokens {
    fn on_token(&self, mac: &str, token: &str, unit: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .push((mac.to_string(), token.to_string(), unit.to_string()));
        Ok(())
    }
}

fn test_v1_config(port: u16, pool: String) -> MiningConfig {
    let mut cfg = MiningConfig::default();
    cfg.enabled = true;
    cfg.backend = BACKEND_STRATUM_V1.to_string();
    cfg.listen_port = port;
    cfg.upstream_pool = pool;
    cfg.stratum_v1.credit_bytes_per_difficulty = 100_000_000;
    cfg.stratum_v1.credit_millis_per_difficulty = 10_000_000;
    cfg.stratum_v1.min_share_difficulty = 0.000001;
    cfg
}

fn deps_with(credit: Arc<dyn CreditSink>, tokens: Option<Arc<dyn TokenSink>>) -> MiningDeps {
    MiningDeps {
        credit_sink: credit,
        token_sink: tokens,
        resolver: Arc::new(|_ip| Ok("AA:BB:CC:DD:EE:FF".to_string())),
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn mining_config_contract_matches_go_defaults() {
    let cfg: Config = serde_json::from_str("{}").unwrap();
    assert!(!cfg.mining.enabled);
    assert_eq!(cfg.mining.backend, "stratum_v1");
    assert_eq!(cfg.mining.listen_port, 3333);
    assert!(cfg.mining.stratum_v1.validate_shares);
    assert_eq!(cfg.mining.stratum_v1.min_share_difficulty, 1.0);
    assert!(!cfg.mining.stratum_v1.allow_preauth_stratum);
    assert_eq!(cfg.mining.stratum_v2.unit, "ehash");
    assert_eq!(
        cfg.mining.stratum_v2.cdk_socket,
        "/var/run/cdk-walletd.sock"
    );
    assert_eq!(
        cfg.mining.stratum_v2.sidecar_socket,
        "/var/run/tollgate-sv2-sidecar.sock"
    );

    let parsed: Config = serde_json::from_str(
        r#"{"mining":{"enabled":true,"backend":"stratum_v2","listen_port":4444,
            "upstream_pool":"pool.example:3333","pool_worker":"w",
            "stratum_v1":{"credit_bytes_per_difficulty":7,"validate_shares":false},
            "stratum_v2":{"ehash_mint_url":"https://mint.hashpool.dev","unit":"ehash-epoch",
                "mint_keyset_id":"ks","pool_noise_pubkey":"npub","cdk_socket":"/tmp/cdk.sock",
                "sidecar_socket":"/tmp/sv2.sock"}}}"#,
    )
    .unwrap();
    assert!(parsed.mining.enabled);
    assert_eq!(parsed.mining.backend, "stratum_v2");
    assert_eq!(parsed.mining.listen_port, 4444);
    assert_eq!(parsed.mining.stratum_v1.credit_bytes_per_difficulty, 7);
    assert!(!parsed.mining.stratum_v1.validate_shares);
    assert_eq!(parsed.mining.stratum_v2.unit, "ehash-epoch");
    // Serialisation keeps the Go field names.
    let raw = serde_json::to_value(&parsed.mining).unwrap();
    assert_eq!(raw["stratum_v1"]["credit_bytes_per_difficulty"], 7);
    assert_eq!(
        raw["stratum_v2"]["ehash_mint_url"],
        "https://mint.hashpool.dev"
    );
}

#[test]
fn mining_config_validation() {
    let mut cfg = MiningConfig::default();
    assert!(
        validate_config(&cfg).is_ok(),
        "disabled config must be accepted"
    );
    cfg.enabled = true;
    cfg.backend = "bogus".to_string();
    assert!(validate_config(&cfg).is_err());
    cfg.backend = BACKEND_STRATUM_V1.to_string();
    cfg.upstream_pool = String::new();
    assert!(validate_config(&cfg).is_err());
    cfg.upstream_pool = "pool.example:3333".to_string();
    assert!(validate_config(&cfg).is_ok());
    cfg.backend = BACKEND_STRATUM_V2.to_string();
    assert!(validate_config(&cfg).is_err(), "v2 without mint must fail");
    cfg.stratum_v2.ehash_mint_url = "https://mint.example".to_string();
    assert!(validate_config(&cfg).is_ok());
}

#[test]
fn ledger_caps_credit() {
    let sink = Arc::new(RecordingSink::default());
    let mut cfg = MiningConfig::default();
    cfg.stratum_v1.credit_bytes_per_difficulty = 100;
    cfg.stratum_v1.credit_millis_per_difficulty = 10;
    cfg.stratum_v1.max_session_credit_bytes = 250;
    cfg.stratum_v1.max_session_credit_millis = 40;
    let ledger = Ledger::new(&cfg, sink.clone());
    let mac = "aa:bb:cc:dd:ee:ff";
    assert_eq!(ledger.apply(mac, 2.0).unwrap(), (200, 20, true));
    assert_eq!(ledger.apply(mac, 2.0).unwrap(), (50, 20, true));
    assert_eq!(ledger.apply(mac, 2.0).unwrap(), (0, 0, false));
    assert_eq!(ledger.apply(mac, 0.5).unwrap(), (0, 0, false));
    assert_eq!(ledger.total_for(mac), (250, 40));
    assert_eq!(sink.calls.load(Ordering::Relaxed), 2);
}

#[test]
fn share_validation_rejects_bad_inputs() {
    let job = V1Job {
        id: "j".into(),
        prev_hash: "00".repeat(32),
        coinb1: "01000000".into(),
        coinb2: "00000000".into(),
        merkle_branch: vec![],
        version: "20000000".into(),
        nbits: "1d00ffff".into(),
        ntime: "5f5e1000".into(),
    };
    assert!(validate_share(None, "abcd", 4, "00000000", "5f5e1000", "00000000", 1.0).is_err());
    assert!(validate_share(Some(&job), "", 4, "00000000", "5f5e1000", "00000000", 1.0).is_err());
    assert!(validate_share(Some(&job), "abcd", 4, "0000", "5f5e1000", "00000000", 1.0).is_err());
    assert!(validate_share(
        Some(&job),
        "abcd",
        4,
        "00000000",
        "5f5e1000",
        "zzzzzzzz",
        1.0
    )
    .is_err());
    assert!(validate_share(
        Some(&job),
        "abcd",
        4,
        "00000000",
        "5f5e1000",
        "00000000",
        0.0
    )
    .is_err());
    // difficulty 1e9 -> impossible target for nonce 0.
    assert!(validate_share(
        Some(&job),
        "abcd",
        4,
        "00000000",
        "5f5e1000",
        "00000000",
        1e9
    )
    .is_err());
}

fn mine_nonce(job: &V1Job, difficulty: f64) -> String {
    for i in 0..2_000_000u64 {
        let nonce = format!("{i:08x}");
        if validate_share(
            Some(job),
            "abcdef01",
            4,
            "00000000",
            "5f5e1000",
            &nonce,
            difficulty,
        )
        .is_ok()
        {
            return nonce;
        }
    }
    panic!("could not find a test nonce");
}

#[tokio::test]
async fn stratum_v1_e2e_credits_pool_accepted_shares() {
    let pool = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pool_addr = pool.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = pool.accept().await {
            tokio::spawn(serve_mock_pool(stream));
        }
    });

    let sink = Arc::new(RecordingSink::default());
    let cfg = test_v1_config(free_port(), pool_addr.to_string());
    let backend = StratumV1Backend::start(cfg, deps_with(sink.clone(), None))
        .await
        .unwrap();
    let addr = backend.addr();

    let stream = TcpStream::connect(addr).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    write_half
        .write_all(b"{\"id\":1,\"method\":\"mining.subscribe\",\"params\":[\"test/1.0\"]}\n")
        .await
        .unwrap();
    // Read until notify arrives (pool pushes subscribe response, difficulty, notify).
    loop {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("proxy response timeout")
            .unwrap()
            .expect("proxy closed");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("mining.notify") {
            break;
        }
    }
    let job = V1Job {
        id: "job1".into(),
        prev_hash: "00".repeat(32),
        coinb1: "01000000".into(),
        coinb2: "00000000".into(),
        merkle_branch: vec![],
        version: "20000000".into(),
        nbits: "1d00ffff".into(),
        ntime: "5f5e1000".into(),
    };
    let nonce = mine_nonce(&job, 0.000001);
    let submit = json!({"id":2,"method":"mining.submit","params":["worker","job1","00000000","5f5e1000",nonce]});
    write_half
        .write_all(format!("{}\n", submit).as_bytes())
        .await
        .unwrap();
    loop {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("submit response timeout")
            .unwrap()
            .expect("proxy closed");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(2)) {
            break;
        }
    }
    for _ in 0..200 {
        if backend.stats().credited >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stats = backend.stats();
    assert_eq!(stats.credited, 1, "stats after valid share: {stats:?}");
    assert_eq!(stats.credited_bytes, 100);
    assert_eq!(stats.credited_millis, 10);
    let credits = sink.credits.lock().unwrap().clone();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].0, "aa:bb:cc:dd:ee:ff");

    // Duplicate submit is forwarded but not credited again.
    let dup = json!({"id":3,"method":"mining.submit","params":["worker","job1","00000000","5f5e1000",nonce]});
    write_half
        .write_all(format!("{}\n", dup).as_bytes())
        .await
        .unwrap();
    for _ in 0..200 {
        if backend.stats().duplicate >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(backend.stats().credited, 1);
    assert!(backend.stats().duplicate >= 1);

    // Unknown job accepted by pool but not credited.
    let bad = json!({"id":4,"method":"mining.submit","params":["worker","missing","00000000","5f5e1000",nonce]});
    write_half
        .write_all(format!("{}\n", bad).as_bytes())
        .await
        .unwrap();
    for _ in 0..200 {
        if backend.stats().invalid >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(backend.stats().credited, 1);
    assert!(backend.stats().invalid >= 1);
    backend.stop().await;
}

async fn serve_mock_pool(stream: TcpStream) {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        match msg.get("method").and_then(Value::as_str) {
            Some("mining.subscribe") => {
                let resp = json!({"id": id, "result": [[["mining.set_difficulty","x"]],"abcdef01",4], "error": null});
                let _ = write_half.write_all(format!("{resp}\n").as_bytes()).await;
                let _ = write_half
                    .write_all(b"{\"id\":null,\"method\":\"mining.set_difficulty\",\"params\":[0.000001]}\n")
                    .await;
                let notify = json!({"id": null, "method": "mining.notify", "params": [
                    "job1", "00".repeat(32), "01000000", "00000000", [],
                    "20000000", "1d00ffff", "5f5e1000", true
                ]});
                let _ = write_half.write_all(format!("{notify}\n").as_bytes()).await;
            }
            _ => {
                let resp = json!({"id": id, "result": true, "error": null});
                let _ = write_half.write_all(format!("{resp}\n").as_bytes()).await;
            }
        }
    }
}

#[tokio::test]
async fn stratum_v2_sidecar_bridge_credits_and_tokens() {
    let dir = std::env::temp_dir().join(format!(
        "tollgate-mining-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("sv2.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let mut cfg = MiningConfig::default();
    cfg.enabled = true;
    cfg.backend = BACKEND_STRATUM_V2.to_string();
    cfg.listen_port = 3333;
    cfg.pool_password = "super-secret-pool-password".to_string();
    cfg.stratum_v1.credit_bytes_per_difficulty = 100;
    cfg.stratum_v1.credit_millis_per_difficulty = 10;
    cfg.stratum_v1.max_session_credit_bytes = 300;
    cfg.stratum_v2.ehash_mint_url = "https://mint.hashpool.dev".to_string();
    cfg.stratum_v2.unit = "ehash-epoch".to_string();
    cfg.stratum_v2.sidecar_socket = sock.to_string_lossy().to_string();
    cfg.stratum_v2.cdk_socket = dir.join("cdk.sock").to_string_lossy().to_string();
    cfg.stratum_v2.mint_keyset_id = "keyset-1".to_string();

    let sink = Arc::new(RecordingSink::default());
    let tokens = Arc::new(RecordingTokens(Mutex::new(Vec::new())));
    let deps = MiningDeps {
        credit_sink: sink.clone(),
        token_sink: Some(tokens.clone()),
        resolver: Arc::new(|_ip| Ok("AA:BB:CC:DD:EE:11".to_string())),
    };

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();
        let handshake = lines.next_line().await.unwrap().unwrap();
        let hs: Value = serde_json::from_str(&handshake).unwrap();
        assert_eq!(hs["type"], "config");
        assert_eq!(hs["protocol_version"], 1);
        assert_eq!(hs["ehash_mint_url"], "https://mint.hashpool.dev");
        assert_eq!(hs["unit"], "ehash-epoch");
        assert!(hs.get("pool_password").is_none());
        assert!(!handshake.contains("super-secret"));
        for ev in [
            r#"{"type":"share","client_mac":"AA:BB:CC:DD:EE:11","difficulty":2,"accepted":true,"ehash_token":"cashuBtoken","unit":"ehash-epoch"}"#,
            r#"{"type":"share","client_ip":"10.0.0.5","difficulty":2,"accepted":true}"#,
            r#"{"type":"share","client_mac":"AA:BB:CC:DD:EE:11","difficulty":2,"accepted":false}"#,
            "not-json",
        ] {
            write_half
                .write_all(format!("{ev}\n").as_bytes())
                .await
                .unwrap();
        }
        // Keep the socket open until the backend aborts the read task.
        let _ = lines.next_line().await;
    });

    let backend = StratumV2Backend::start(cfg, deps).await.unwrap();
    for _ in 0..200 {
        if backend.stats().credited >= 2 && backend.stats().ehash_tokens >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stats = backend.stats();
    assert_eq!(stats.accepted, 2, "stats: {stats:?}");
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.submits, 3);
    assert_eq!(stats.credited_bytes, 300);
    assert_eq!(stats.credited_millis, 40);
    let tok = tokens.0.lock().unwrap().clone();
    assert_eq!(tok.len(), 1);
    assert_eq!(tok[0].0, "aa:bb:cc:dd:ee:11");
    assert_eq!(tok[0].1, "cashuBtoken");
    assert_eq!(tok[0].2, "ehash-epoch");
    backend.stop().await;
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn canonical_mac_and_resolver_edges() {
    assert_eq!(
        canonical_mac("AA-BB-CC-DD-EE-FF").unwrap(),
        "aa:bb:cc:dd:ee:ff"
    );
    assert!(canonical_mac("nope").is_err());
    assert!(default_mac_resolver("").is_err());
}
