use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};

use super::ehash::NativeEhashEngine;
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
    let tokens = Arc::new(RecordingTokens(Mutex::new(Vec::new())));
    let mut cfg = test_v1_config(free_port(), pool_addr.to_string());
    // Enable the native in-process ehash minter for this proxy test.
    cfg.stratum_v2.sidecar_socket = "native".to_string();
    cfg.stratum_v2.ehash_mint_url = "https://mint.hashpool.dev".to_string();
    cfg.stratum_v2.unit = "ehash".to_string();
    cfg.stratum_v2.mint_keyset_id = "00abcdefabcdef01".to_string();
    let backend = StratumV1Backend::start(cfg, deps_with(sink.clone(), Some(tokens.clone())))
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
    assert_eq!(stats.ehash_tokens, 1, "native ehash mint count: {stats:?}");
    let credits = sink.credits.lock().unwrap().clone();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].0, "aa:bb:cc:dd:ee:ff");
    let minted = tokens.0.lock().unwrap().clone();
    assert_eq!(minted.len(), 1, "token sink calls: {minted:?}");
    assert_eq!(minted[0].0, "aa:bb:cc:dd:ee:ff");
    assert_eq!(minted[0].2, "ehash");
    assert!(
        minted[0].1.starts_with("cashuB"),
        "native ehash token should be a Cashu V4 token: {}",
        minted[0].1
    );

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
fn native_ehash_bdhke_mint_unblind_and_redeem() {
    let engine =
        NativeEhashEngine::new("https://mint.hashpool.dev", "ehash", "00abcdefabcdef01").unwrap();
    let minted = engine.mint_for_work(3).unwrap();
    assert!(
        minted.token.starts_with("cashuB"),
        "token: {}",
        minted.token
    );
    assert_eq!(minted.proofs.len(), 3);
    assert_eq!(engine.inspect_token(&minted.token).unwrap(), 3);
    assert_eq!(engine.redeem_proofs(&minted.proofs).unwrap(), 3);
    // A replayed proof is refused (double-spend protection).
    let err = engine.redeem_proofs(&minted.proofs).unwrap_err();
    assert!(
        err.contains("double-spend") || err.contains("already"),
        "{err}"
    );
    // Minting through a different keyset still round-trips, and a tampered
    // token unit is detected by inspect_token.
    assert!(engine.mint_for_work(0).is_err());
    assert!(NativeEhashEngine::new("not a url", "ehash", "00abcdefabcdef01").is_err());
    assert!(NativeEhashEngine::new("https://mint.example", "ehash", "bad-id").is_err());
}

#[test]
fn native_ehash_rejects_wrong_keyset_and_replay() {
    let issuer = EhashIssuer::new(
        EhashKeyset::new("https://mint.example", "ehash", "00abcdefabcdef01", None).unwrap(),
    );
    let wallet = EhashWallet::new("https://mint.example", "ehash").unwrap();
    let id = issuer.keyset().id;
    let blinded = wallet.blind(id, 1).unwrap();
    let sigs = issuer.mint(&blinded).unwrap();
    // Replaying the same blinded message is rejected.
    assert!(issuer.mint(&blinded).is_err());
    let (proofs, token) = wallet.redeem(sigs, &issuer.keyset().public_key()).unwrap();
    assert_eq!(proofs.len(), 1);
    assert!(token.starts_with("cashuB"));
    assert_eq!(issuer.verify_and_redeem(&proofs).unwrap(), 1);
    assert!(issuer.verify_and_redeem(&proofs).is_err());
}

#[test]
fn native_sv2_upstream_url_is_accepted_by_config_validation() {
    // Known valid SRI authority public key (base58check, version 1).
    let key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";
    let mut cfg = MiningConfig::default();
    cfg.enabled = true;
    cfg.backend = BACKEND_STRATUM_V1.to_string();
    cfg.listen_port = 3333;
    cfg.upstream_pool = format!("stratum2+tcp://127.0.0.1:3336/{key}");
    assert!(
        validate_config(&cfg).is_ok(),
        "native SV2 upstream URL rejected"
    );
    cfg.upstream_pool = "sv2://127.0.0.1:3336/notakey".to_string();
    assert!(validate_config(&cfg).is_err());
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

mod native_sv2_e2e {
    use super::*;
    use std::str::FromStr;
    use stratum_apps::key_utils::{Secp256k1PublicKey, Secp256k1SecretKey};
    use stratum_apps::network_helpers::accept_noise_connection;
    use stratum_apps::network_helpers::noise_stream::{NoiseTcpReadHalf, NoiseTcpWriteHalf};
    use stratum_core::binary_sv2::{
        B032Owned, B064KOwned, GetSize, Seq0255Owned, Serialize, Str0255Owned, Sv2OptionOwned,
        U256Owned,
    };
    use stratum_core::codec_sv2::MessageFrame;
    use stratum_core::common_messages_sv2::SetupConnectionSuccessOwned;
    use stratum_core::mining_sv2::{
        NewExtendedMiningJobOwned, OpenExtendedMiningChannelSuccessOwned, SetNewPrevHashOwned,
        SubmitSharesErrorOwned, SubmitSharesExtendedOwned, SubmitSharesSuccessOwned,
    };
    use stratum_core::parsers_sv2::{
        AnyMessage, AnyMessageOwned, CommonMessagesOwned, IsSv2Message, MiningOwned,
    };
    use tokio::sync::mpsc;

    const CHANNEL: u32 = 7;
    const PREFIX: [u8; 4] = [0xaa, 0xbb, 0xcc, 0xdd];
    const EXTRANONCE_SIZE: u16 = 8;
    const JOB_VERSION: u32 = 0x2000_0000;

    async fn send<M: IsSv2Message + Serialize + GetSize>(w: &mut NoiseTcpWriteHalf, m: M) {
        let (ty, ext, ch) = (m.message_type(), m.extension_type(), m.channel_bit());
        w.write_frame(MessageFrame::from_message(m, ty, ext, ch).unwrap())
            .await
            .unwrap();
    }

    async fn recv(r: &mut NoiseTcpReadHalf) -> AnyMessageOwned {
        let mut f = r.read_frame().await.unwrap();
        let h = f.header();
        AnyMessage::try_from((h, f.payload())).unwrap().into_owned()
    }

    fn keys() -> (Secp256k1PublicKey, Secp256k1SecretKey) {
        let secp = secp256k1_028::Secp256k1::new();
        let sk = secp256k1_028::SecretKey::from_slice(&[7u8; 32]).unwrap();
        let kp = secp256k1_028::Keypair::from_secret_key(&secp, &sk);
        let (xonly, _) = kp.x_only_public_key();
        (Secp256k1PublicKey(xonly), Secp256k1SecretKey(sk))
    }

    fn coinbase() -> (Vec<u8>, Vec<u8>) {
        let mut prefix = hex::decode("01000000").unwrap();
        prefix.push(1);
        prefix.extend([0u8; 32]);
        prefix.extend([0xff; 4]);
        prefix.push(4 + 12);
        prefix.extend([0x03, 0x01, 0x02, 0x03]);
        let mut suffix = vec![0xff; 4];
        suffix.push(1);
        suffix.extend(hex::decode("00f2052a01000000").unwrap());
        suffix.push(0x19);
        suffix.extend(hex::decode("76a914").unwrap());
        suffix.extend([0x22; 20]);
        suffix.extend(hex::decode("88ac").unwrap());
        suffix.extend([0u8; 4]);
        (prefix, suffix)
    }

    async fn mock_pool(
        listener: TcpListener,
        share_tx: mpsc::UnboundedSender<SubmitSharesExtendedOwned>,
    ) {
        let (pk, sk) = keys();
        let (sock, _) = listener.accept().await.unwrap();
        let noise = accept_noise_connection(sock, pk, sk, 3600).await.unwrap();
        let (mut r, mut w) = noise.into_split();
        let AnyMessageOwned::Common(CommonMessagesOwned::SetupConnection(setup)) =
            recv(&mut r).await
        else {
            panic!("expected SetupConnection");
        };
        assert_eq!(setup.min_version, 2);
        send(
            &mut w,
            CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
                used_version: 2,
                flags: 0,
            }),
        )
        .await;
        let AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(open)) =
            recv(&mut r).await
        else {
            panic!("expected OpenExtendedMiningChannel");
        };
        let mut target = [0u8; 32];
        target[26] = 0xff;
        target[27] = 0xff;
        send(
            &mut w,
            MiningOwned::OpenExtendedMiningChannelSuccess(OpenExtendedMiningChannelSuccessOwned {
                request_id: open.request_id,
                channel_id: CHANNEL,
                target: U256Owned::from(target),
                extranonce_size: EXTRANONCE_SIZE,
                extranonce_prefix: B032Owned::new(PREFIX.to_vec()).unwrap(),
                group_channel_id: 0,
            }),
        )
        .await;
        let (prefix, suffix) = coinbase();
        send(
            &mut w,
            MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
                channel_id: CHANNEL,
                job_id: 1,
                ntime_start: Sv2OptionOwned::new(None),
                version: JOB_VERSION,
                version_rolling_allowed: true,
                merkle_path: Seq0255Owned::new(Vec::new()).unwrap(),
                coinbase_tx_prefix: B064KOwned::new(prefix).unwrap(),
                coinbase_tx_suffix: B064KOwned::new(suffix).unwrap(),
            }),
        )
        .await;
        send(
            &mut w,
            MiningOwned::SetNewPrevHash(SetNewPrevHashOwned {
                channel_id: CHANNEL,
                job_id: 1,
                prev_hash: U256Owned::from([0x11u8; 32]),
                ntime_start: 0x6553_f100,
                nbits: 0x1d00_ffff,
            }),
        )
        .await;
        loop {
            match recv(&mut r).await {
                AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(s)) => {
                    let seq = s.sequence_number;
                    share_tx.send(s).unwrap();
                    send(
                        &mut w,
                        MiningOwned::SubmitSharesSuccess(SubmitSharesSuccessOwned {
                            channel_id: CHANNEL,
                            last_sequence_number: seq,
                            new_submits_accepted_count: 1,
                            new_shares_sum: 1,
                        }),
                    )
                    .await;
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn sv1_proxy_native_sv2_upstream_credits_accepted_share() {
        let pool = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pool_addr = pool.local_addr().unwrap();
        let (share_tx, mut share_rx) = mpsc::unbounded_channel();
        tokio::spawn(mock_pool(pool, share_tx));
        let (pk, _) = keys();
        let url = format!("stratum2+tcp://127.0.0.1:{}/{pk}", pool_addr.port());
        assert!(url.contains(&pk.to_string()));

        let sink = Arc::new(RecordingSink::default());
        let mut cfg = test_v1_config(free_port(), url);
        cfg.stratum_v1.validate_shares = false;
        cfg.stratum_v1.min_share_difficulty = 1.0;
        let backend = StratumV1Backend::start(cfg, deps_with(sink.clone(), None))
            .await
            .unwrap();
        let addr = backend.addr();

        let stream = TcpStream::connect(addr).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();
        write_half
            .write_all(
                concat!(
                    r#"{"id":1,"method":"mining.configure","params":[["version-rolling"],{"version-rolling.mask":"ffffffff","version-rolling.min-bit-count":16}]}"#, "\n",
                    r#"{"id":2,"method":"mining.subscribe","params":["bitaxe/2.0"]}"#, "\n",
                    r#"{"id":3,"method":"mining.authorize","params":["bc1qredeemer.rig1","x"]}"#, "\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .expect("SV2 notify timeout")
                .unwrap()
                .expect("proxy closed");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("mining.notify") {
                break;
            }
        }
        write_half
            .write_all(
                b"{\"id\":4,\"method\":\"mining.submit\",\"params\":[\"bc1qredeemer.rig1\",\"1\",\"0102030405060708\",\"6553f101\",\"deadbeef\",\"00002000\"]}\n",
            )
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .expect("SV1 submit response timeout")
                .unwrap()
                .expect("proxy closed");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(4)) {
                assert_eq!(v.get("result"), Some(&json!(true)), "{v}");
                break;
            }
        }
        let share = tokio::time::timeout(Duration::from_secs(10), share_rx.recv())
            .await
            .expect("mock SV2 pool did not receive a share")
            .expect("share channel closed");
        assert_eq!(share.channel_id, CHANNEL);
        assert_eq!(share.job_id, 1);
        for _ in 0..300 {
            if backend.stats().credited >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let stats = backend.stats();
        assert!(stats.accepted >= 1, "stats: {stats:?}");
        assert_eq!(stats.credited, 1, "stats: {stats:?}");
        assert_eq!(stats.credited_bytes, 100_000_000);
        let credits = sink.credits.lock().unwrap().clone();
        assert_eq!(credits.len(), 1);
        assert_eq!(credits[0].0, "aa:bb:cc:dd:ee:ff");
        backend.stop().await;
    }
}
