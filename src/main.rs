//! tollgate-module-basic-rust — main entry point.

use std::path::PathBuf;
use std::sync::Arc;
use tollgate_module_basic_rust::{
    cli, config, http, identity, mining, payment_journal, session, tracing_setup, wallet,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Poll backoff for one unsettled quote: exponential from base 4s, factor 2,
/// capped at 60s, with ±20% jitter so a cohort of quotes never synchronizes
/// (the PRTA backoff suite's contract: first interval >= 4s, second >= 8s,
/// jitter observable across intervals).
fn quote_poll_delay(previous_secs: u64, mint_unreachable: bool) -> u64 {
    let base = if mint_unreachable {
        (previous_secs.max(4) * 2).min(60)
    } else {
        4
    };
    let span = (base / 5).max(1);
    (base + rand::random::<u64>() % (span * 2 + 1)).saturating_sub(span)
}

#[tokio::main]
async fn main() {
    // Initialize tracing — must happen before anything else
    tracing_setup::init();

    tracing::info!("RunInitialProbe: tollgate-module-basic-rust v{VERSION} starting");

    // Load config
    // Load config. A config that EXISTS but cannot be read or parsed fails
    // closed (exit 78, like the session store): serving `Config::default()`
    // would silently re-point the gateway at the default accepted mint — an
    // arbitrary production mint — for as long as the bad read lasts. A
    // config that is missing or empty is a first boot and keeps the
    // default-config path.
    //
    // Torn writes (e.g. a non-atomic replace from another tool) are
    // transient by nature: a bounded retry rides out the sub-second window
    // so an operator mid-rewrite does not see a restart loop. Only a config
    // that stays unreadable fails closed.
    let mut config_load_error = String::new();
    let config_obj = {
        let mut loaded = None;
        for attempt in 0..4 {
            match config::load_config() {
                Ok(Some(cfg)) => {
                    loaded = Some(cfg);
                    break;
                }
                Ok(None) => {
                    loaded = Some(config::Config::default());
                    break;
                }
                Err(e) => {
                    config_load_error = e;
                    if attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_millis(150));
                    }
                }
            }
        }
        match loaded {
            Some(cfg) => cfg,
            None => {
                eprintln!(
                    "FATAL: cannot load {} (4 attempts): {config_load_error}",
                    config::config_path().display()
                );
                std::process::exit(78); // EX_CONFIG
            }
        }
    };
    tracing::info!(
        metric = %config_obj.metric,
        mints = config_obj.accepted_mints.len(),
        "config loaded"
    );

    // Load or generate merchant identity
    let identity = identity::MerchantIdentity::load_or_generate()
        .expect("failed to load/generate merchant identity");
    tracing::info!(pubkey = %identity.pubkey_hex(), "merchant identity loaded");

    // Load or generate wallet seed
    let db_dir = PathBuf::from("/etc/tollgate");
    let seed_path = db_dir.join("wallet_seed.bin");
    if let Some(parent) = seed_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // First-boot auto-migration: if gonuts bbolt wallet.db exists AND CDK
    // wallet.sqlite does NOT exist AND migration marker is absent:
    // 1. Run gonuts-export → tokens.jsonl
    // 2. Import tokens via wallet.receive()
    // 3. Write .migration_complete marker
    // 4. Rename wallet.db → wallet.db.pre-migration
    let old_db = db_dir.join("wallet.db");
    let new_db = db_dir.join("wallet.sqlite");
    let migration_marker = db_dir.join(".migration_complete");

    if old_db.exists() && !new_db.exists() && !migration_marker.exists() {
        tracing::info!("detected gonuts bbolt wallet, attempting auto-migration");
        let export_tool = std::env::var("GONUTS_EXPORT_PATH")
            .unwrap_or_else(|_| "/usr/bin/gonuts-export".to_string());
        let tokens_file = db_dir.join("tokens.jsonl");

        let export_result = tokio::process::Command::new(&export_tool)
            .arg(&old_db)
            .arg(&tokens_file)
            .output()
            .await;

        match export_result {
            Ok(output) if output.status.success() => {
                tracing::info!("gonuts-export completed, importing tokens");
                // Tokens will be imported on next CLI `migrate` command
                // or when mint connectivity allows wallet.receive()
                tracing::info!(tokens_file = %tokens_file.display(), "tokens exported, run 'migrate <path>' via CLI to import");
            }
            Ok(output) => {
                tracing::warn!(
                    stderr = String::from_utf8_lossy(&output.stderr).to_string(),
                    "gonuts-export failed, starting with empty wallet"
                );
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    export_tool = %export_tool,
                    "gonuts-export not found or failed, starting with empty wallet. \
                     Operator can run migration manually: gonuts-export wallet.db tokens.jsonl && \
                     echo 'migrate /etc/tollgate/tokens.jsonl' | nc -U /var/run/tollgate.sock"
                );
            }
        }
    }

    let seed = wallet::TollWallet::load_or_create_seed(&seed_path)
        .await
        .expect("failed to load/create wallet seed");

    // Build wallet with accepted mints from config
    let mint_urls: Vec<String> = config_obj
        .accepted_mints
        .iter()
        .map(|m| m.url.clone())
        .collect();
    let mut toll_wallet = wallet::TollWallet::new(seed, mint_urls, db_dir.clone());
    for mint in &config_obj.accepted_mints {
        match toll_wallet.ensure_mint(&mint.url).await {
            Ok(()) => tracing::info!(mint = %mint.url, "wallet registered for mint"),
            Err(e) => tracing::warn!(mint = %mint.url, error = %e, "failed to register mint"),
        }
    }

    // P1: durable session/quote store. Same directory as the wallet database so a
    // single backup (or a single drained volume) covers both.
    let state_db_path = {
        let p = std::env::var("TOLLGATE_STATE_DB")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| db_dir.join("tollgate.db"));
        tracing::info!(path = %p.display(), "durable session store");
        p
    };

    // Build app state
    let state = Arc::new(http::AppState {
        config: Arc::new(config_obj),
        identity: Arc::new(identity),
        wallet: Arc::new(tokio::sync::Mutex::new(Some(std::sync::Arc::new(
            toll_wallet,
        )))),
        sessions: Arc::new(tokio::sync::Mutex::new(
            session::SessionManager::open(&state_db_path).unwrap_or_else(|e| {
                // FAIL CLOSED: an unreadable store must never be read as "no
                // sessions" — starting empty would grant fresh access to every
                // client. Refusing to start is strictly safer than that.
                eprintln!("FATAL: cannot open session store: {e}");
                std::process::exit(78); // EX_CONFIG
            }),
        )),
        quotes: Arc::new(std::sync::Mutex::new(
            http::routes::quote::MintQuoteRegistry::new(),
        )),
    });

    // Opt-in mining tariff / ehash settlement. Disabled by default; a config
    // error or unreachable sidecar logs and leaves the base TollGate running.
    let (mining_backend, mining_credit_rx) = if state.config.mining.enabled {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<mining::CreditGrant>();
        let deps = mining::MiningDeps {
            credit_sink: Arc::new(mining::ChannelCreditSink { tx }),
            token_sink: None,
            resolver: Arc::new(mining::default_mac_resolver),
        };
        match mining::Backend::start(state.config.mining.clone(), deps).await {
            Ok(backend) => {
                tracing::info!(
                    backend = %state.config.mining.backend,
                    port = state.config.mining.listen_port,
                    "mining backend started"
                );
                (Some(backend), Some(rx))
            }
            Err(e) => {
                tracing::error!(error = %e, "mining backend not started; continuing without mining");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    if let Some(mut rx) = mining_credit_rx {
        let credit_state = state.clone();
        tokio::spawn(async move {
            while let Some(grant) = rx.recv().await {
                let metric = if credit_state.config.metric == "milliseconds" {
                    "milliseconds"
                } else {
                    "bytes"
                };
                let amount = if metric == "milliseconds" {
                    grant.millis
                } else {
                    grant.bytes
                };
                if amount == 0 {
                    continue;
                }
                {
                    let mut sessions = credit_state.sessions.lock().await;
                    sessions.grant_additive(&grant.mac, amount, metric, 3600);
                }
                match tollgate_module_basic_rust::metering::open_gate(&grant.mac).await {
                    tollgate_module_basic_rust::metering::GateOutcome::Opened => {
                        tracing::info!(mac = %grant.mac, amount, metric, "mining credit granted and gate opened");
                    }
                    other => {
                        tracing::warn!(mac = %grant.mac, outcome = ?other, "mining credit granted but gate open failed");
                    }
                }
            }
        });
    }

    // Start HTTP server + CLI socket
    let http_state = state.clone();
    let http_handle = tokio::spawn(async move {
        let app = http::create_router((*http_state).clone());
        // A8: the bind address is overridable so a conformance runner can drive
        // the real binary on an ephemeral port. The default remains the
        // protocol's :2121 on every interface, because a captive portal bound to
        // loopback cannot be reached by any LAN client.
        let bind = std::env::var("TOLLGATE_BIND").unwrap_or_else(|_| "0.0.0.0:2121".to_string());
        let listener = tokio::net::TcpListener::bind(&bind)
            .await
            .unwrap_or_else(|e| panic!("failed to bind {bind}: {e}"));
        tracing::info!(bind = %bind, "HTTP server listening");
        // ADR-0007: ConnectInfo must reach the handlers, so the app is wrapped here.
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("HTTP server error");
    });

    // ADR-0006 §5 (continuity): a module restart is our fault, not the customer's.
    // Restore the gate for every still-valid session: deauth first to clear any state
    // that a module-only restart left behind, then auth to re-open it. Sessions that
    // expired or exhausted while down are closed by close_expired() at open() time and
    // are deliberately NOT re-authed.
    {
        let sessions = state.sessions.lock().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let valid: Vec<String> = sessions
            .snapshot()
            .into_iter()
            .filter(|s| s.expiry > now && s.used < s.allotment)
            .map(|s| s.mac)
            .collect();
        drop(sessions);
        for mac in &valid {
            let _ = tollgate_module_basic_rust::metering::close_gate(mac).await; // clear stale state
            match tollgate_module_basic_rust::metering::open_gate(mac).await {
                tollgate_module_basic_rust::metering::GateOutcome::Opened => {
                    tracing::info!(mac = %mac, "restored gate for valid session at boot")
                }
                other => tracing::warn!(
                    mac = %mac,
                    outcome = ?other,
                    "could not restore gate at boot; client will re-trigger the portal"
                ),
            }
        }
        if !valid.is_empty() {
            tracing::info!(count = valid.len(), "boot continuity: gates re-opened");
        }
    }

    // Value settlement at boot: an `unpaid` quote the mint reports PAID or
    // ISSUED for is money this wallet has not taken yet. Before durable
    // quotes existed, every pre-restart quote was forgotten on restart — a
    // paid invoice's sats stayed at the mint with the quote id lost. The
    // store row is durable now, so walk the outstanding ones and mint the
    // value into the wallet. No session is granted here: the store schema
    // records no MAC for a quote, so the customer's session is granted by
    // their next poll (which sees `issued` and grants without re-minting).
    // Single-mint deployments only (`default_mint`): the quotes table carries
    // no mint column — multi-mint settlement lands with that schema work.
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let candidates: Vec<_> = {
            let sessions = state.sessions.lock().await;
            match sessions.store() {
                Some(st) => st
                    .quotes_in_state("unpaid")
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, "boot settle: store read failed");
                        Vec::new()
                    })
                    .into_iter()
                    .filter(|q| q.expires_at > now)
                    .collect(),
                None => Vec::new(),
            }
        };
        if !candidates.is_empty() {
            tracing::info!(
                count = candidates.len(),
                "boot settle: checking outstanding quotes"
            );
            let mut minted: Vec<(String, u64)> = Vec::new();
            {
                // Clone the Arc, release the container lock — the mint
                // round trips below must never hold it (issue #30).
                let wallet = {
                    let guard = state.wallet.lock().await;
                    guard.as_ref().map(std::sync::Arc::clone)
                };
                if let (Some(w), Some(mint)) = (
                    wallet.as_ref(),
                    wallet.as_ref().and_then(|w| w.default_mint()),
                ) {
                    for q in &candidates {
                        let mint_word = match w.check_mint_quote(&mint, &q.quote_id).await {
                            Ok(s) => s.to_uppercase(),
                            Err(e) => {
                                tracing::warn!(quote = %q.quote_id, error = %e, "boot settle: mint check failed; retried next boot");
                                continue;
                            }
                        };
                        if !(mint_word.contains("PAID") || mint_word.contains("ISSUED")) {
                            continue;
                        }
                        match w.mint_tokens(&mint, &q.quote_id).await {
                            Ok(sats) => minted.push((q.quote_id.clone(), sats)),
                            Err(e) => {
                                tracing::warn!(quote = %q.quote_id, error = %e, "boot settle: mint failed; retried next boot")
                            }
                        }
                    }
                }
            }
            for (quote_id, sats) in &minted {
                let sessions = state.sessions.lock().await;
                if let Some(st) = sessions.store() {
                    if let Err(e) = st.set_quote_state(quote_id, "issued") {
                        tracing::error!(quote = %quote_id, error = %e, "boot settle: state write failed; quote may re-mint idempotently next boot");
                    }
                }
                tracing::info!(quote = %quote_id, sats, "boot settle: minted a paid quote left behind by a restart");
            }
        }
    }

    // Payment-journal reconciliation: every undecided payment — an `intent`
    // whose process died between receive and the 200, or a `timeout-unknown`
    // — is decided against the mint's own NUT-07 word. Spent means the
    // customer paid: the owed session is granted durably and the gate
    // opened. Unspent means nothing was taken: the row closes. Unreachable
    // stays undecided and is retried next boot, never failed — the outcome
    // is unknown, not negative.
    {
        let undecided_count = {
            let sessions = state.sessions.lock().await;
            sessions
                .store()
                .and_then(|st| {
                    st.payments_in_phase(&payment_journal::UNDECIDED_PHASES)
                        .ok()
                })
                .map(|v| v.len())
                .unwrap_or(0)
        };
        if undecided_count > 0 {
            tracing::info!(
                count = undecided_count,
                "payment journal: deciding undecided payments at boot"
            );
            let mints: Vec<String> = state
                .config
                .accepted_mints
                .iter()
                .map(|m| m.url.clone())
                .collect();
            let verifier = wallet::verify::TokenVerifier::new(mints);
            let report = payment_journal::settle_undecided(&state.sessions, |t| {
                let v = &verifier;
                async move { v.check_state(&t).await }
            })
            .await;
            tracing::info!(
                granted = report.granted,
                closed_unspent = report.closed_unspent,
                zero_steps = report.zero_steps,
                undecided = report.undecided,
                "payment journal reconciled"
            );
        }
    }

    // Lightning quote monitor (Go parity): settle paid quotes in the
    // background so value lands in the wallet and the customer's session is
    // granted on their next poll — without the poller, a paid invoice whose
    // owner stops polling leaves the sats stranded at the mint. Polling uses
    // exponential backoff with jitter per quote (base 4s, factor 2, cap 60s,
    // ±20% jitter): a mint under load is not hammered (the PRTA backoff
    // suite's exact contract — first interval >= 4s, second >= 8s, jitter
    // observable), and a settling quote costs one request per interval.
    {
        let monitor_state = state.clone();
        tokio::spawn(async move {
            let mut backoff: std::collections::HashMap<String, u64> =
                std::collections::HashMap::new();
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(4));
            loop {
                tick.tick().await;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let due: Vec<crate::session::store::StoredQuote> = {
                    let sessions = monitor_state.sessions.lock().await;
                    match sessions.store() {
                        Some(st) => st
                            .quotes_in_state("unpaid")
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|q| {
                                q.expires_at > now && now >= *backoff.get(&q.quote_id).unwrap_or(&0)
                            })
                            .collect(),
                        None => Vec::new(),
                    }
                };
                for q in due {
                    let wallet = {
                        let guard = monitor_state.wallet.lock().await;
                        guard.as_ref().map(std::sync::Arc::clone)
                    };
                    let Some(w) = wallet.as_ref() else { break };
                    let Some(mint) = w.default_mint() else { break };
                    let mint_word = w.check_mint_quote(mint, &q.quote_id).await;
                    let mint_reachable = mint_word.is_ok();
                    drop(wallet);
                    let next = match mint_word {
                        Ok(word) => {
                            let upper = word.to_uppercase();
                            if upper.contains("PAID") || upper.contains("ISSUED") {
                                // Settle: mint the value durably; the boot
                                // settle + customer poll handle the grant.
                                let wallet = {
                                    let guard = monitor_state.wallet.lock().await;
                                    guard.as_ref().map(std::sync::Arc::clone)
                                };
                                if let (Some(w), Some(mint)) = (
                                    wallet.as_ref(),
                                    wallet.as_ref().and_then(|w| w.default_mint()),
                                ) {
                                    if let Ok(sats) = w.mint_tokens(mint, &q.quote_id).await {
                                        tracing::info!(
                                            quote = %q.quote_id,
                                            sats,
                                            "quote monitor: minted a paid quote in the background"
                                        );
                                        let sessions = monitor_state.sessions.lock().await;
                                        if let Some(st) = sessions.store() {
                                            let _ = st.set_quote_state(&q.quote_id, "issued");
                                        }
                                    }
                                }
                                continue; // settled: no more polling
                            }
                            // Still unpaid: reset to base (the mint answered).
                            4
                        }
                        Err(_) => {
                            // Mint unreachable: back off exponentially.
                            let prev = backoff.get(&q.quote_id).copied().unwrap_or(4).max(4);
                            (prev * 2).min(60)
                        }
                    };
                    // Jitter ±20% so a cohort of quotes does not synchronize.
                    let prev_interval = backoff.get(&q.quote_id).copied().unwrap_or(4);
                    let next_at = now + quote_poll_delay(prev_interval, !mint_reachable);
                    backoff.insert(q.quote_id.clone(), next_at);
                }
                // Drop settled quotes from the backoff map.
                let settled: Vec<String> = {
                    let sessions = monitor_state.sessions.lock().await;
                    sessions
                        .store()
                        .map(|st| {
                            st.quotes_in_state("issued")
                                .unwrap_or_default()
                                .into_iter()
                                .map(|q| q.quote_id)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                for id in settled {
                    backoff.remove(&id);
                }
            }
        });
    }

    // Keyset hygiene (R10): every boot and each 6h, per configured mint —
    // refresh the keyset list, warn about unspent proofs parked on keysets
    // the mint retired (they can still be spent but will never be issued to
    // again) and about HELD keysets expiring within 30 days, and rotate
    // retired-keyset proofs to the active keyset (same-mint self-swap —
    // value never leaves the mint). Read-only checks log; errors defer to
    // the next sweep. Payout safety falls out of rotation: melts and sends
    // select from active-keyset proofs.
    {
        let sweep_state = state.clone();
        tokio::spawn(async move {
            async fn hygiene_pass(state: &Arc<http::AppState>) {
                let mints: Vec<String> = state
                    .config
                    .accepted_mints
                    .iter()
                    .map(|m| m.url.clone())
                    .collect();
                for mint in &mints {
                    let wallet = {
                        let guard = state.wallet.lock().await;
                        guard.as_ref().map(std::sync::Arc::clone)
                    };
                    let Some(w) = wallet.as_ref() else {
                        continue;
                    };
                    match w.keyset_hygiene(mint, 30).await {
                        Ok(h) => {
                            if h.proofs_on_inactive_keysets > 0 {
                                tracing::warn!(
                                    mint = %mint,
                                    proofs = h.proofs_on_inactive_keysets,
                                    "keyset hygiene: unspent proofs on retired keysets — rotating"
                                );
                                match w.rotate_inactive_keyset_proofs(mint).await {
                                    Ok(n) => {
                                        tracing::info!(mint = %mint, rotated = n, "keyset hygiene: rotated proofs to the active keyset")
                                    }
                                    Err(e) => {
                                        tracing::warn!(mint = %mint, error = %e, "keyset hygiene: rotation failed; retried next sweep")
                                    }
                                }
                            }
                            if !h.soonest_expiry_keysets.is_empty() {
                                tracing::warn!(
                                    mint = %mint,
                                    keysets = ?h.soonest_expiry_keysets,
                                    "keyset hygiene: held keysets expire within 30 days — plan rotation"
                                );
                            }
                        }
                        Err(e) => {
                            tracing::debug!(mint = %mint, error = %e, "keyset hygiene unavailable (mint unreachable?)")
                        }
                    }
                }
            }
            hygiene_pass(&sweep_state).await;
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(6 * 60 * 60));
            loop {
                tick.tick().await;
                hygiene_pass(&sweep_state).await;
            }
        });
    }

    // ADR-0006 §1/§3/§4: periodic gate-close sweep. Before this, close_expired ran
    // ONLY at startup, so a session could expire or exhaust while the daemon ran and
    // the client kept the access it paid for. The sweep closes terminal sessions and
    // their gates every 30s (operator-accepted interval).
    let sweep_state = state.clone();
    let sweep_handle = tokio::spawn(async move {
        let mut tick =
            tokio::time::interval(std::time::Duration::from_secs(session::SWEEP_INTERVAL_SECS));
        // The first tick fires immediately; that is fine — it is a no-op when nothing
        // is terminal, and it closes anything that slipped in during startup.
        loop {
            tick.tick().await;
            // STEP 1: snapshot the active sessions WITHOUT live counters. The
            // in-memory `used` is only ever a fallback — the truth lives in
            // nodogsplash — so exhaustion can ONLY be detected after syncing the
            // live counters in. Without this sync the sweep never saw exhaustion:
            // `used` stayed 0 in memory while the client had transferred bytes.
            // (Same silent-zero class as #40/#42/#43; found by measuring on A04E.)
            let (active, now) = {
                let sessions = sweep_state.sessions.lock().await;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let active: Vec<(String, u64, u64, u64)> = sessions
                    .map_ref()
                    .iter()
                    .filter(|(_, s)| s.expiry > now && s.used < s.allotment)
                    .map(|(mac, s)| (mac.clone(), s.allotment, s.used, s.expiry))
                    .collect();
                (active, now)
            };

            // STEP 2: poll live usage per active session, OUTSIDE the lock. One
            // ndsctl exec per active session per tick — cheap, and the exec is
            // already the metering mechanism.
            let mut live_readings: Vec<(String, u64)> = Vec::with_capacity(active.len());
            for (mac, _allotment, _used, _expiry) in &active {
                match tollgate_module_basic_rust::metering::poll_usage_reading(mac).await {
                    Ok(r) => live_readings.push((mac.clone(), r.used)),
                    Err(e) => {
                        // Absence is NOT zero: if ndsctl has no record we keep the
                        // stored counter rather than pretending the client
                        // transferred nothing (or something it did not).
                        tracing::debug!(mac = %mac, error = %e, "sweep: no live reading, keeping stored counter");
                    }
                }
            }

            // STEP 3: write the live counters back, THEN decide terminal. Only now
            // can `used >= allotment` be true from real traffic.
            let terminal = {
                let mut sessions = sweep_state.sessions.lock().await;
                for (mac, used) in &live_readings {
                    sessions.update_usage(mac, *used);
                }
                let terminal = session::terminal_sessions(sessions.map_ref(), now);
                for mac in &terminal {
                    // Flush the exact final usage BEFORE removing the row: the
                    // terminal value is what a dispute would be settled against
                    // (ADR-0002).
                    sessions.flush_for_sweep(mac);
                    sessions.revoke_session(mac);
                }
                terminal
            };
            if terminal.is_empty() {
                continue;
            }
            // Close the gates AFTER releasing the lock: ndsctl exec must never hold
            // the session mutex, or a slow deauth stalls every HTTP handler.
            for mac in &terminal {
                match tollgate_module_basic_rust::metering::close_gate(mac).await {
                    tollgate_module_basic_rust::metering::GateOutcome::Closed => {
                        tracing::info!(mac = %mac, "gate closed for terminal session")
                    }
                    tollgate_module_basic_rust::metering::GateOutcome::UnknownClient => {
                        // SUCCESS for a close: nodogsplash already forgot this client.
                        tracing::debug!(mac = %mac, "gate already closed (client unknown)")
                    }
                    other => {
                        // §2: never propagate. Log with the tool's own words; the next
                        // sweep retries. A quiet leak gets a counter, not a failure.
                        tracing::warn!(mac = %mac, outcome = ?other, "gate close failed; will retry next sweep");
                    }
                }
            }
        }
    });

    let cli_state = state.clone();
    let cli_handle = tokio::spawn(async move {
        if let Err(e) = cli::serve(cli_state).await {
            tracing::error!(error = %e, "CLI socket server error");
        }
    });

    // Wait for shutdown signal
    let shutdown_int = tokio::signal::ctrl_c();

    tokio::pin!(shutdown_int);

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to install SIGTERM handler");

    tokio::select! {
        _ = shutdown_int => {
            tracing::info!("SIGINT received, shutting down");
        }
        _ = sigterm.recv() => {
            tracing::info!("SIGTERM received, shutting down");
        }
    }

    // Cleanup
    let socket_path = cli::socket_path();
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }

    http_handle.abort();
    cli_handle.abort();
    if let Some(backend) = &mining_backend {
        backend.stop().await;
    }
    tracing::info!("shutdown complete");
}

#[cfg(test)]
mod quote_backoff_tests {
    use super::quote_poll_delay;

    #[test]
    fn reachable_mint_resets_to_base() {
        for _ in 0..50 {
            let d = quote_poll_delay(60, false);
            assert!(d >= 3 && d <= 5, "base 4s ± 20% jitter, got {d}");
        }
    }

    #[test]
    fn unreachable_mint_backs_off_exponentially() {
        // first: 4 -> 8 window, second: 8 -> 16 window (both ±20%)
        for _ in 0..50 {
            let first = quote_poll_delay(4, true);
            assert!(first >= 6 && first <= 10, "8 ± 20%, got {first}");
            let second = quote_poll_delay(first, true);
            assert!(second >= first && second <= 22, "16 ± 20%, got {second}");
        }
    }

    #[test]
    fn backoff_is_capped() {
        for _ in 0..50 {
            let d = quote_poll_delay(60, true);
            assert!(d <= 72, "cap 60 + 20% jitter, got {d}");
        }
    }
}
