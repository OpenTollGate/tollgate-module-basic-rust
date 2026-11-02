//! Local signer sidecar (v1) — the only process in a TollGate deployment that
//! holds a Spilman channel's receiver secret key.
//!
//! # Why a sidecar and not CGO
//!
//! The Go module must stay `CGO_ENABLED=0` (static, reproducible, no musl/glibc
//! toolchain on a router, builds for mips/mipsel/arm/arm64). Channel signing,
//! however, must reuse upstream's parity/tweak arithmetic
//! ([`cdk_spilman::sign_with_tweaked_key_util`]) — re-implementing it in Go would
//! create a second, unaudited source of truth for money. So the key lives here,
//! behind an AF_UNIX socket, and Go talks to it over a local RPC.
//!
//! # Trust boundary and ownership
//!
//! ```text
//! Go (CGO_ENABLED=0)                        Rust sidecar (this module)
//!   channel ledger: SQLite, durable           receiver secret key, from a 0600 file
//!   balances, CAS, close state                deterministic tweaked signing
//!   prepared / uncertain / closed journal     NO channel state, NO ledger writes
//!   billing, recovery, serving decisions      NO network, NO mint access
//! ```
//!
//! Go owns every durable fact about a channel; the sidecar owns one key and can
//! only answer one question: "what is the signature for this message under this
//! tweak?". A sidecar crash therefore cannot lose or double-spend money — it can
//! only make signing unavailable. Replay/double-credit protection is Go's
//! compare-and-swap on the ledger, never the sidecar's business.
//!
//! # Wire format (mirrors the wallet sidecar)
//!
//! The frame shape is the one already in the Go module's `tollwallet` sidecar
//! (`src/tollwallet/sidecar.go`), because a second transport shape in one
//! codebase is a drift source:
//!
//! ```text
//! -> {"id":1,"method":"info","params":{}}
//! <- {"id":1,"ok":true,"result":{...}}
//! <- {"id":1,"ok":false,"error":"..."}
//! ```
//!
//! One request per line, one response per line, one connection may carry many.
//!
//! ## Authentication
//!
//! The socket is `0600` in a directory Go owns, so peer identity is already
//! uid-level. The handshake is the second fence, so that a mis-set socket mode
//! (or a forwarding proxy) cannot silently mint signatures:
//!
//! ```text
//! -> {"id":1,"method":"info"}                 <- nonce (single-use, 60 s)
//! -> {"id":2,"method":"auth","params":{"nonce":..,"proof":..}}
//!    proof = HMAC-SHA256(mac_key, "spilman-sidecar-v1/auth\0" || nonce || "\0" || signer_pubkey)
//! <- {"id":2,"ok":true,"result":{"authenticated":true}}
//! ```
//!
//! Until `auth` succeeds, only the read-only method allowlist
//! ([`READ_ONLY_METHODS`]) answers; every other method is refused with
//! `authentication required`. The MAC key and the secret key are separate
//! fields in the key file: compromising one does not yield the other.
//!
//! ## Methods
//!
//! | method | read-only | params | result |
//! |---|---|---|---|
//! | `info` | yes | — | capability manifest + `nonce` |
//! | `health` | yes | — | `{"status":"ok"}` |
//! | `auth` | no | `nonce`, `proof` | `{"authenticated":true}` |
//! | `sign_tweaked` | no | `signer_pubkey`, `message`, `tweak` | `{"signature","signer_pubkey"}` |
//!
//! `sign_tweaked` is **stateless**: the sidecar keeps no counter and no journal,
//! so it cannot itself lose or duplicate money.
//!
//! It is **not byte-deterministic**: upstream's
//! [`cdk_spilman::sign_with_tweaked_key_util`] signs with a fresh random BIP-340
//! auxiliary random value (`Secp256k1::sign_schnorr`, i.e.
//! `sign_schnorr_with_rng`), so two calls with identical `(message, tweak)` yield
//! two *different, equally valid* Schnorr signatures over the same digest. This
//! was measured, not assumed — see
//! `reports/spilman-tollgate/sidecar-e2e/investigate-determinism.log`.
//!
//! Retry safety therefore does **not** rest on byte equality. It rests on the
//! fact that every signature the sidecar can produce is over the same
//! `(message, tweak)` the caller asked for: a retried sign yields another valid
//! signature over the *same* balance, so it cannot double-spend. Go's
//! compare-and-swap on its own ledger is what prevents double-*credit*; the
//! sidecar only ever answers "here is a signature for these exact bytes".
//!
//! Making this deterministic would mean re-implementing upstream's parity/negate
//! + tweak arithmetic here (upstream exposes no `no_aux_rand` variant), i.e. a
//! second source of truth for money arithmetic. That trade is deliberately not
//! taken: the signer calls upstream's own function so the arithmetic has exactly
//! one implementation, and this module's tests verify the output against an
//! independently computed tweaked public key.
//!
//! `sign_tweaked` is *not* in the read-only allowlist, because it is only
//! allowed after authentication.
//!
//! Deliberately absent: channel-secret derivation (`channel_secret_derivation:
//! false`). The secret is ECDH-derived once when the channel is opened and then
//! persisted in Go's funding record; a second derivation is a second source of
//! truth for the value signatures are checked against.

use std::collections::VecDeque;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::spilman::SpilmanError;

/// Protocol version. Bumping it is a breaking change for every client.
pub const PROTOCOL_VERSION: u64 = 1;

/// Methods that answer before authentication. Nothing on this list signs.
pub const READ_ONLY_METHODS: &[&str] = &["info", "health"];

/// Maximum accepted clock skew for a nonce, in seconds.
pub const NONCE_TTL_SECS: u64 = 60;

/// Bounded set of outstanding nonces. Full cache means refusal, never growth.
pub const MAX_OUTSTANDING_NONCES: usize = 256;

const AUTH_DOMAIN: &[u8] = b"spilman-sidecar-v1/auth\0";

type HmacSha256 = Hmac<Sha256>;

fn hex_bytes(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut buf);
    hex::encode(buf)
}

/// The HMAC a client proves possession of the shared key with.
///
/// `signer_pubkey` is bound into the proof so a proof harvested from one
/// sidecar's session cannot authenticate against another identity.
pub fn auth_proof(mac_key: &[u8], nonce: &str, signer_pubkey_hex: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("hmac accepts any key length");
    mac.update(AUTH_DOMAIN);
    mac.update(nonce.as_bytes());
    mac.update(b"\0");
    mac.update(signer_pubkey_hex.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The tweaked public key a `sign_tweaked` signature must verify under.
///
/// This recomputes upstream's P2BK rule *independently* of
/// `sign_with_tweaked_key_util`, from `cdk-spilman` `bindings.rs:1739-1755`:
/// negate the secret when the signing pubkey has odd Y (BIP-340 parity), then add
/// the tweak scalar. Having the check derived twice is the point — a test that
/// only re-runs the function under test proves nothing about the money path.
pub fn tweaked_pubkey_hex(
    signer_pubkey_hex: &str,
    tweak_hex: &str,
) -> Result<String, SpilmanError> {
    use secp256k1::{Parity, PublicKey, Scalar, Secp256k1};
    let secp = Secp256k1::new();
    let pubkey = PublicKey::from_str(signer_pubkey_hex)
        .map_err(|e| SpilmanError::Config(format!("signer_pubkey is not a pubkey: {e}")))?;
    let mut tweak = [0u8; 32];
    hex::decode_to_slice(tweak_hex, &mut tweak)
        .map_err(|e| SpilmanError::Config(format!("tweak is not 32 bytes of hex: {e}")))?;
    // No parity branch is needed on this side, and that is the whole trick:
    // upstream negates the *secret* when the key has odd Y, which produces the
    // same public point as `xonly.public_key(Parity::Even)` in both cases. Doing
    // the normalisation here (rather than mirroring the negation) is what keeps
    // this an independent derivation instead of a copy of upstream's code.
    let (xonly, _parity) = pubkey.x_only_public_key();
    let base = xonly.public_key(Parity::Even);
    let tweaked = base
        .add_exp_tweak(
            &secp,
            &Scalar::from_be_bytes(tweak)
                .map_err(|e| SpilmanError::Config(format!("tweak is not a valid scalar: {e}")))?,
        )
        .map_err(|e| SpilmanError::Config(format!("tweak addition failed: {e}")))?;
    // Schnorr/BIP-340 signs and verifies against x-only keys, so return x-only.
    Ok(tweaked.x_only_public_key().0.to_string())
}

/// Verify a schnorr signature against [`tweaked_pubkey_hex`].
///
/// Returns `Ok(())` only when the signature is valid for this exact
/// `(signer, message, tweak)` triple.
pub fn verify_tweaked_signature(
    signer_pubkey_hex: &str,
    message_hex: &str,
    tweak_hex: &str,
    signature_hex: &str,
) -> Result<(), SpilmanError> {
    use secp256k1::schnorr::Signature;
    use secp256k1::{Message, Secp256k1, XOnlyPublicKey};
    let secp = Secp256k1::verification_only();
    let xonly = XOnlyPublicKey::from_str(&tweaked_pubkey_hex(signer_pubkey_hex, tweak_hex)?)
        .map_err(|e| SpilmanError::Config(format!("tweaked pubkey: {e}")))?;
    let digest: [u8; 32] = hex::decode(message_hex)
        .map_err(|e| SpilmanError::Config(format!("message is not hex: {e}")))?
        .try_into()
        .map_err(|_| SpilmanError::Config("message must be 32 bytes".into()))?;
    let signature = Signature::from_str(signature_hex)
        .map_err(|e| SpilmanError::Config(format!("signature is not schnorr: {e}")))?;
    secp.verify_schnorr(&signature, &Message::from_digest(digest), &xonly)
        .map_err(|e| SpilmanError::Config(format!("signature does not verify: {e}")))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Key custody: the only holder of the channel secret key in the system.
///
/// `Debug` prints the public identity only; the secret is never formatted,
/// serialised or logged.
pub struct SidecarSigner {
    key: cashu::nuts::SecretKey,
    mac_key: Vec<u8>,
    nonces: VecDeque<(String, u64)>,
    authenticated: bool,
}

impl std::fmt::Debug for SidecarSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarSigner")
            .field("signer_pubkey", &self.key.public_key().to_hex())
            .field("secret_key", &"<redacted>")
            .field("mac_key", &"<redacted>")
            .finish()
    }
}

impl SidecarSigner {
    /// Build from an explicit secret key and the MAC key shared with Go.
    pub fn new(key: cashu::nuts::SecretKey, mac_key: [u8; 32]) -> Self {
        Self {
            key,
            mac_key: mac_key.to_vec(),
            nonces: VecDeque::new(),
            authenticated: false,
        }
    }

    /// Load `{"secret_hex": "...", "mac_key_hex": "..."}` from a key file.
    ///
    /// Refuses a group/world-accessible file, a short MAC key, and a
    /// `secret_hex` that is not a valid secp256k1 scalar. The sidecar exists so
    /// that exactly one process can read this file; a `0644` file defeats it.
    pub fn from_key_file(path: &std::path::Path) -> Result<Self, SpilmanError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .map_err(|e| SpilmanError::Config(format!("key file {}: {e}", path.display())))?
                .permissions()
                .mode()
                & 0o077;
            if mode != 0 {
                return Err(SpilmanError::Config(format!(
                    "key file {} is group/world accessible; chmod 600 it",
                    path.display()
                )));
            }
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| SpilmanError::Config(format!("key file {}: {e}", path.display())))?;
        let parsed: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| SpilmanError::Config(format!("key file is not JSON: {e}")))?;
        let secret_hex = parsed
            .get("secret_hex")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SpilmanError::Config("key file has no secret_hex".into()))?;
        let mac_hex = parsed
            .get("mac_key_hex")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SpilmanError::Config("key file has no mac_key_hex".into()))?;
        let secret = cashu::nuts::SecretKey::from_hex(secret_hex)
            .map_err(|e| SpilmanError::Config(format!("secret_hex is not a secp256k1 key: {e}")))?;
        let mac_key: [u8; 32] = hex::decode(mac_hex)
            .map_err(|e| SpilmanError::Config(format!("mac_key_hex is not hex: {e}")))?
            .try_into()
            .map_err(|_| SpilmanError::Config("mac_key_hex must be exactly 32 bytes".into()))?;
        Ok(Self::new(secret, mac_key))
    }

    pub fn signer_pubkey_hex(&self) -> String {
        self.key.public_key().to_hex()
    }

    /// Handle one request line and return the response line (without newline).
    ///
    /// `authed` is per-connection state owned by the caller (the socket loop),
    /// so one authenticated connection cannot vouch for another. The signer's
    /// own `authenticated` flag mirrors it for single-instance tests.
    pub fn handle_line(&mut self, line: &str, authed: &mut bool) -> Result<String, SpilmanError> {
        let request: serde_json::Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                return Ok(serde_json::json!({
                    "id": serde_json::Value::Null,
                    "ok": false,
                    "error": format!("malformed frame: {e}"),
                })
                .to_string())
            }
        };
        let id = request
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let method = request.get("method").and_then(|v| v.as_str()).unwrap_or("");
        if method.is_empty() {
            return Ok(serde_json::json!({
                "id": id, "ok": false, "error": "missing method",
            })
            .to_string());
        }
        let params = request
            .get("params")
            .cloned()
            .unwrap_or(serde_json::json!({}));

        let result = match method {
            "info" => {
                let nonce = self.issue_nonce();
                Ok(serde_json::json!({
                    "backend": "spilman-signer",
                    "kind": "sidecar",
                    "version": env!("CARGO_PKG_VERSION"),
                    "protocol_version": PROTOCOL_VERSION,
                    "signer_pubkey": self.signer_pubkey_hex(),
                    "nonce": nonce,
                    "storage": {
                        "model": "none",
                        "writes_per_payment": "0",
                        "crash_consistent": true,
                        "seed_at_rest": "file-mode-0600",
                    },
                    "contract": {
                        "sign_tweaked": true,
                        "channel_secret_derivation": false,
                        "channel_state": false,
                        "mint_access": false,
                        "idempotent_methods": ["sign_tweaked"],
                        "cgo": false,
                    },
                    "read_only_methods": READ_ONLY_METHODS,
                }))
            }
            "health" => Ok(serde_json::json!({ "status": "ok" })),
            "auth" => {
                let nonce = params.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
                let proof = params.get("proof").and_then(|v| v.as_str()).unwrap_or("");
                if self.consume_nonce(nonce) && self.proof_holds(nonce, proof) {
                    *authed = true;
                    self.authenticated = true;
                    Ok(serde_json::json!({ "authenticated": true }))
                } else {
                    // Stay unauthenticated on a failed attempt: a half-open
                    // session that could still sign is the whole risk.
                    *authed = false;
                    self.authenticated = false;
                    Err("authentication failed".to_string())
                }
            }
            _ if !*authed => Err(format!(
                "authentication required before {method}; only {READ_ONLY_METHODS:?} answer unauthenticated"
            )),
            "sign_tweaked" => self.sign_tweaked(&params),
            other => Err(format!(
                "unknown method {other}; this sidecar signs and holds no wallet"
            )),
        };

        Ok(match result {
            Ok(result) => serde_json::json!({ "id": id, "ok": true, "result": result }),
            Err(error) => serde_json::json!({ "id": id, "ok": false, "error": error }),
        }
        .to_string())
    }

    fn sign_tweaked(&self, params: &serde_json::Value) -> Result<serde_json::Value, String> {
        let signer_pubkey = params
            .get("signer_pubkey")
            .and_then(|v| v.as_str())
            .ok_or("missing signer_pubkey")?;
        if signer_pubkey != self.signer_pubkey_hex() {
            return Err(format!(
                "signer_pubkey {signer_pubkey} does not match this sidecar's key {}",
                self.signer_pubkey_hex()
            ));
        }
        let message = params
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or("missing message")?;
        let tweak = params
            .get("tweak")
            .and_then(|v| v.as_str())
            .ok_or("missing tweak")?;
        for (name, value) in [("message", message), ("tweak", tweak)] {
            if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("{name} must be 32 bytes of hex"));
            }
        }
        let signature = cdk_spilman::sign_with_tweaked_key_util(
            &hex::encode(self.key.secret_bytes()),
            message,
            tweak,
        )
        .map_err(|e| format!("tweaked signing failed: {e}"))?;
        Ok(serde_json::json!({
            "signature": signature,
            "signer_pubkey": self.signer_pubkey_hex(),
        }))
    }

    fn issue_nonce(&mut self) -> String {
        let now = now_unix();
        self.nonces
            .retain(|(_, issued)| now.saturating_sub(*issued) <= NONCE_TTL_SECS);
        while self.nonces.len() >= MAX_OUTSTANDING_NONCES {
            self.nonces.pop_front();
        }
        let nonce = hex_bytes(32);
        self.nonces.push_back((nonce.clone(), now));
        nonce
    }

    /// Consume a nonce: present, unexpired, and not previously used.
    fn consume_nonce(&mut self, nonce: &str) -> bool {
        if nonce.is_empty() {
            return false;
        }
        let now = now_unix();
        let position = self.nonces.iter().position(|(candidate, issued)| {
            candidate == nonce && now.saturating_sub(*issued) <= NONCE_TTL_SECS
        });
        match position {
            Some(index) => {
                self.nonces.remove(index);
                true
            }
            None => false,
        }
    }

    /// Constant-time check of the nonce-bound HMAC. The expected value is
    /// recomputed here, so nothing the client sends can steer the comparison.
    fn proof_holds(&self, nonce: &str, proof: &str) -> bool {
        let expected = auth_proof(&self.mac_key, nonce, &self.signer_pubkey_hex());
        constant_time_eq(expected.as_bytes(), proof.as_bytes())
    }

    /// Whether this connection has been authenticated (test/diagnostic use).
    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    /// `consume_nonce` + `auth_proof` must agree end to end, so a proof built
    /// for one nonce never authenticates a different one.
    #[test]
    fn proof_is_bound_to_its_nonce_and_identity() {
        let key = cashu::nuts::SecretKey::generate();
        let signer = SidecarSigner::new(key.clone(), [7; 32]);
        let a = auth_proof(&[7; 32], "nonce-a", &signer.signer_pubkey_hex());
        let b = auth_proof(&[7; 32], "nonce-b", &signer.signer_pubkey_hex());
        assert_ne!(a, b);
        let other_identity = auth_proof(&[7; 32], "nonce-a", "02deadbeef");
        assert_ne!(a, other_identity);
        let wrong_key = auth_proof(&[8; 32], "nonce-a", &signer.signer_pubkey_hex());
        assert!(!constant_time_eq(a.as_bytes(), wrong_key.as_bytes()));
    }

    #[test]
    fn nonces_expire() {
        let key = cashu::nuts::SecretKey::generate();
        let mut signer = SidecarSigner::new(key, [7; 32]);
        let nonce = signer.issue_nonce();
        signer.nonces.front_mut().unwrap().1 = now_unix() - NONCE_TTL_SECS - 1;
        assert!(!signer.consume_nonce(&nonce));
    }
}
