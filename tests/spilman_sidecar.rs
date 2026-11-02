//! Local signer sidecar protocol (v1) — integration tests.
//!
//! Frame shape mirrors the wallet sidecar in the Go module
//! (`src/tollwallet/sidecar.go`): one JSON object per line,
//! `{"id","method","params"}` -> `{"id","ok","result"|"error"}`. Do not invent a
//! second transport shape.

use tollgate_module_basic_rust::spilman::sidecar::{auth_proof, SidecarSigner};

fn signer(mac: [u8; 32]) -> (cashu::nuts::SecretKey, SidecarSigner) {
    let key = cashu::nuts::SecretKey::generate();
    let s = SidecarSigner::new(key.clone(), mac);
    (key, s)
}

/// Drive one request line through the signer, returning the parsed response.
fn call(
    signer: &mut SidecarSigner,
    authed: &mut bool,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let line = serde_json::json!({ "id": id, "method": method, "params": params }).to_string();
    let out = signer
        .handle_line(&line, authed)
        .expect("every parseable request gets a response line");
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["id"], id, "response id must echo the request id");
    parsed
}

fn authenticate(signer: &mut SidecarSigner, authed: &mut bool, mac: [u8; 32]) -> bool {
    let info = call(signer, authed, 1, "info", serde_json::json!({}));
    let nonce = info["result"]["nonce"].as_str().unwrap().to_string();
    let proof = auth_proof(
        &mac,
        &nonce,
        info["result"]["signer_pubkey"].as_str().unwrap(),
    );
    let ack = call(
        signer,
        authed,
        2,
        "auth",
        serde_json::json!({ "nonce": nonce, "proof": proof }),
    );
    ack["ok"].as_bool().unwrap()
}

#[test]
fn info_advertises_a_capability_manifest_and_a_nonce() {
    let (_key, mut s) = signer([7; 32]);
    let mut authed = false;
    let info = call(&mut s, &mut authed, 1, "info", serde_json::json!({}));
    let result = &info["result"];
    assert_eq!(result["backend"], "spilman-signer");
    assert_eq!(result["kind"], "sidecar");
    assert_eq!(result["protocol_version"], 1);
    // Capability honesty: the sidecar signs, it does not derive channel secrets
    // and it holds no channel state. Go owns the ledger; the sidecar owns the key.
    assert_eq!(result["contract"]["sign_tweaked"], true);
    assert_eq!(result["contract"]["channel_secret_derivation"], false);
    assert_eq!(result["contract"]["channel_state"], false);
    assert_eq!(result["contract"]["cgo"], false);
    assert!(result["nonce"].as_str().unwrap().len() >= 32);
    assert_eq!(info["ok"], true);
}

#[test]
fn signing_before_auth_is_refused() {
    let (key, mut s) = signer([7; 32]);
    let mut authed = false;
    let response = call(
        &mut s,
        &mut authed,
        3,
        "sign_tweaked",
        serde_json::json!({
            "signer_pubkey": key.public_key().to_hex(),
            "message": "01".repeat(32),
            "tweak": "02".repeat(32),
        }),
    );
    assert_eq!(response["ok"], false);
    assert!(response["error"]
        .as_str()
        .unwrap()
        .contains("authentication required"));
}

#[test]
fn auth_with_the_wrong_mac_key_is_refused_and_leaves_the_session_unauthenticated() {
    let (key, mut s) = signer([7; 32]);
    let mut authed = false;
    assert!(!authenticate(&mut s, &mut authed, [8; 32]));
    let response = call(
        &mut s,
        &mut authed,
        4,
        "sign_tweaked",
        serde_json::json!({
            "signer_pubkey": key.public_key().to_hex(),
            "message": "01".repeat(32),
            "tweak": "02".repeat(32),
        }),
    );
    assert_eq!(response["ok"], false);
}

/// THE MONEY TEST: a signature from the sidecar must verify under the *tweaked*
/// public key, and must NOT verify under the untweaked one.
///
/// This deliberately does not compare bytes against a second call to upstream's
/// signer: `sign_with_tweaked_key_util` uses `Secp256k1::sign_schnorr`, which
/// draws a fresh BIP-340 aux rand per call, so two calls over identical inputs
/// return different (equally valid) signatures. Byte equality was an invalid
/// oracle and passed no information about correctness. Measured:
/// `reports/spilman-tollgate/sidecar-e2e/investigate-determinism.log`.
///
/// What actually matters is that the signature verifies for the exact
/// `(receiver key, digest, tweak)` the mint will check it under. A signer whose
/// arithmetic diverged here would produce signatures that look plausible locally
/// and are rejected at the mint — silent money loss.
#[test]
fn signing_verifies_under_the_tweaked_key_and_not_the_untweaked_one() {
    use secp256k1::schnorr::Signature;
    use secp256k1::{Message, Secp256k1};
    use std::str::FromStr;
    use tollgate_module_basic_rust::spilman::sidecar::{
        tweaked_pubkey_hex, verify_tweaked_signature,
    };

    // A key with ODD Y parity, so the negate-before-tweak branch is exercised.
    // (Parity is a coin flip per key; this vector was searched, not assumed.)
    let key = odd_parity_secret_key();
    let mut s = SidecarSigner::new(key.clone(), [7; 32]);
    let mut authed = false;
    assert!(authenticate(&mut s, &mut authed, [7; 32]));

    let message = "01".repeat(32);
    let tweak = "02".repeat(32);
    let response = call(
        &mut s,
        &mut authed,
        5,
        "sign_tweaked",
        serde_json::json!({
            "signer_pubkey": key.public_key().to_hex(),
            "message": message,
            "tweak": tweak,
        }),
    );
    let signature_hex = response["result"]["signature"].as_str().unwrap();
    assert_eq!(
        response["result"]["signer_pubkey"],
        key.public_key().to_hex()
    );

    // 1. The signer's output is valid under the independently derived tweaked key.
    verify_tweaked_signature(&key.public_key().to_hex(), &message, &tweak, signature_hex)
        .expect("sidecar signature must verify under the tweaked pubkey");

    // 2. It must NOT verify under the untweaked key: proving the tweak was
    //    actually applied, not silently dropped.
    let secp = Secp256k1::verification_only();
    // cashu emits a 33-byte compressed point; schnorr verifies against x-only.
    let untweaked = secp256k1::PublicKey::from_str(&key.public_key().to_hex())
        .unwrap()
        .x_only_public_key()
        .0;
    let digest: [u8; 32] = hex::decode(&message).unwrap().try_into().unwrap();
    assert!(
        secp.verify_schnorr(
            &Signature::from_str(signature_hex).unwrap(),
            &Message::from_digest(digest),
            &untweaked
        )
        .is_err(),
        "signature verified under the UNtweaked key: the tweak was not applied"
    );

    // 3. And the tweaked key is genuinely a different point.
    assert_ne!(
        tweaked_pubkey_hex(&key.public_key().to_hex(), &tweak).unwrap(),
        key.public_key().to_hex()
    );
}

/// Retry semantics, measured: a repeated `sign_tweaked` yields a *different*
/// signature, and both verify. This is safe for Spilman close (a second valid
/// signature over the same balance is not a second payment — the mint spends one
/// proof set either way), and it is what lets Go retry an ambiguous write.
/// Pinned so nobody later "fixes" the client by comparing signature strings.
#[test]
fn a_retried_sign_yields_a_different_but_equally_valid_signature() {
    use tollgate_module_basic_rust::spilman::sidecar::verify_tweaked_signature;

    let key = odd_parity_secret_key();
    let mut s = SidecarSigner::new(key.clone(), [7; 32]);
    let mut authed = false;
    assert!(authenticate(&mut s, &mut authed, [7; 32]));
    let pk = key.public_key().to_hex();
    let params = serde_json::json!({
        "signer_pubkey": pk,
        "message": "09".repeat(32),
        "tweak": "0a".repeat(32),
    });
    let first = call(&mut s, &mut authed, 20, "sign_tweaked", params.clone());
    let second = call(&mut s, &mut authed, 21, "sign_tweaked", params.clone());
    let a = first["result"]["signature"].as_str().unwrap();
    let b = second["result"]["signature"].as_str().unwrap();
    assert_ne!(
        a, b,
        "upstream sign_schnorr uses random aux rand; signatures must differ"
    );
    verify_tweaked_signature(&pk, &"09".repeat(32), &"0a".repeat(32), a).unwrap();
    verify_tweaked_signature(&pk, &"09".repeat(32), &"0a".repeat(32), b).unwrap();
}

/// Find a secret key whose public key has odd Y (the BIP-340 negate branch).
fn odd_parity_secret_key() -> cashu::nuts::SecretKey {
    use secp256k1::{Parity, PublicKey};
    use std::str::FromStr;
    for i in 1..=64u8 {
        let mut bytes = [0u8; 32];
        bytes[31] = i;
        let key = cashu::nuts::SecretKey::from_slice(&bytes).unwrap();
        let pubkey = PublicKey::from_str(&key.public_key().to_hex()).unwrap();
        if pubkey.x_only_public_key().1 == Parity::Odd {
            return key;
        }
    }
    panic!("no odd-parity key in the searched range");
}

#[test]
fn a_nonce_can_only_be_used_once() {
    let (key, mut s) = signer([7; 32]);
    let mut authed = false;
    let info = call(&mut s, &mut authed, 1, "info", serde_json::json!({}));
    let nonce = info["result"]["nonce"].as_str().unwrap().to_string();
    let proof = auth_proof(&[7; 32], &nonce, &key.public_key().to_hex());
    let first = call(
        &mut s,
        &mut authed,
        2,
        "auth",
        serde_json::json!({ "nonce": nonce, "proof": proof }),
    );
    assert_eq!(first["ok"], true);
    let mut second_session = false;
    let replay = call(
        &mut s,
        &mut second_session,
        3,
        "auth",
        serde_json::json!({ "nonce": nonce, "proof": proof }),
    );
    assert_eq!(replay["ok"], false);
    assert!(!second_session);
}

#[test]
fn a_request_for_another_identity_is_refused() {
    let (key, mut s) = signer([7; 32]);
    let mut authed = false;
    assert!(authenticate(&mut s, &mut authed, [7; 32]));
    let other = cashu::nuts::SecretKey::generate();
    let response = call(
        &mut s,
        &mut authed,
        9,
        "sign_tweaked",
        serde_json::json!({
            "signer_pubkey": other.public_key().to_hex(),
            "message": "01".repeat(32),
            "tweak": "02".repeat(32),
        }),
    );
    assert_eq!(response["ok"], false);
    assert!(response["error"]
        .as_str()
        .unwrap()
        .contains("does not match this sidecar"));
    // Pin the identity the sidecar actually holds so this cannot silently pass
    // by both keys being refused.
    assert_eq!(s.signer_pubkey_hex(), key.public_key().to_hex());
}

#[test]
fn unknown_methods_are_refused_and_the_allowlist_is_explicit() {
    let (_key, mut s) = signer([7; 32]);
    let mut authed = false;
    assert!(authenticate(&mut s, &mut authed, [7; 32]));
    // A Go-style method name from the wallet sidecar must not be silently
    // accepted: the signer has no wallet, so no method may move money.
    for method in ["send", "receive", "melt", "mint_tokens", "record_payment"] {
        let response = call(&mut s, &mut authed, 10, method, serde_json::json!({}));
        assert_eq!(response["ok"], false, "method {method} must be refused");
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("unknown method"));
    }
    assert_eq!(
        tollgate_module_basic_rust::spilman::sidecar::READ_ONLY_METHODS,
        &["info", "health"]
    );
}

#[test]
fn a_malformed_frame_is_refused_without_panicking() {
    let (_key, mut s) = signer([7; 32]);
    let mut authed = false;
    for bad in [
        "",
        "{}",
        "not json",
        "{\"id\":1}",
        "{\"id\":1,\"method\":5}",
    ] {
        let out = s.handle_line(bad, &mut authed).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["ok"], false, "frame {bad:?} must be refused");
    }
}
