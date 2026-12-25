//! Native in-process Cashu BDHKE ehash engine.
//!
//! This is the native path behind the `mining` seam: a keyset signs blinded
//! messages per accepted share, the wallet unblinds the returned promises into
//! standard Cashu proofs and serialises a V4 token in an operator-declared
//! custom unit (for example `ehash` or an epoch unit), and the issuer verifies
//! and marks proofs spent on redemption. No sidecar process is required.
//!
//! Boundary: the in-process issuer here is a self-contained ehash minter for
//! native operation/tests. In a multi-router deployment the issuer can be an
//! external ehash pool/mint; its keyset public key is what the wallet needs to
//! unblind. Keys never leave memory and are not serialised or logged.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Mutex;

use cashu::dhke::{blind_message, sign_message, unblind_message, verify_message};
use cashu::mint_url::MintUrl;
use cashu::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, Id, Proof, PublicKey, SecretKey, Token,
};
use cashu::secret::Secret;
use cashu::Amount;

/// One ehash keyset: a single mint key signs blinded messages in `unit`.
#[derive(Debug, Clone)]
pub struct EhashKeyset {
    pub id: Id,
    pub unit: String,
    pub mint_url: String,
    mint_secret: SecretKey,
    mint_pubkey: PublicKey,
}

impl EhashKeyset {
    pub fn new(
        mint_url: &str,
        unit: &str,
        keyset_id: &str,
        mint_secret: Option<SecretKey>,
    ) -> Result<Self, String> {
        let id = Id::from_str(keyset_id)
            .map_err(|e| format!("invalid ehash keyset id {keyset_id:?}: {e}"))?;
        let mint_secret = mint_secret.unwrap_or_else(SecretKey::generate);
        let mint_pubkey = mint_secret.public_key();
        Ok(EhashKeyset {
            id,
            unit: unit.trim().to_string(),
            mint_url: mint_url.to_string(),
            mint_secret,
            mint_pubkey,
        })
    }

    pub fn public_key(&self) -> PublicKey {
        self.mint_pubkey
    }
}

/// Issuer state: signs blinded messages and rejects replayed blinded points /
/// double-spent proofs. In production this role is the ehash mint/pool; the
/// in-process implementation keeps the same BDHKE contract testable offline.
pub struct EhashIssuer {
    keyset: EhashKeyset,
    seen_blinded: Mutex<HashSet<Vec<u8>>>,
    spent_secrets: Mutex<HashSet<Vec<u8>>>,
}

impl EhashIssuer {
    pub fn new(keyset: EhashKeyset) -> Self {
        EhashIssuer {
            keyset,
            seen_blinded: Mutex::new(HashSet::new()),
            spent_secrets: Mutex::new(HashSet::new()),
        }
    }

    pub fn keyset(&self) -> &EhashKeyset {
        &self.keyset
    }

    /// Sign each blinded message with the keyset key. The amount is one unit
    /// per proof; replaying a blinded point is refused.
    pub fn mint(&self, blinded: &[BlindedMessage]) -> Result<Vec<BlindSignature>, String> {
        let mut seen = self.seen_blinded.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(blinded.len());
        for bm in blinded {
            if bm.keyset_id != self.keyset.id {
                return Err(format!(
                    "blinded message keyset {:?} does not match active keyset {:?}",
                    bm.keyset_id, self.keyset.id
                ));
            }
            let key = bm.blinded_secret.serialize().to_vec();
            if !seen.insert(key) {
                return Err("blinded message replay rejected".to_string());
            }
            let c = sign_message(&self.keyset.mint_secret, &bm.blinded_secret)
                .map_err(|e| format!("sign blinded message: {e}"))?;
            out.push(BlindSignature {
                amount: bm.amount,
                keyset_id: self.keyset.id,
                c,
                dleq: None,
            });
        }
        Ok(out)
    }

    /// Verify each proof against the keyset and mark its secret spent. Returns
    /// the total amount (unit count) redeemed.
    pub fn verify_and_redeem(&self, proofs: &[Proof]) -> Result<u64, String> {
        let mut spent = self.spent_secrets.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = 0u64;
        for proof in proofs {
            if proof.keyset_id != self.keyset.id {
                return Err("proof keyset does not match active keyset".to_string());
            }
            verify_message(&self.keyset.mint_secret, proof.c, proof.secret.as_bytes())
                .map_err(|e| format!("proof verification failed: {e}"))?;
            if !spent.insert(proof.secret.as_bytes().to_vec()) {
                return Err("double-spend: proof secret already redeemed".to_string());
            }
            total = total
                .checked_add(u64::from(proof.amount))
                .ok_or_else(|| "redeem amount overflow".to_string())?;
        }
        Ok(total)
    }
}

struct PendingBlind {
    secret: Secret,
    blinding: SecretKey,
    amount: Amount,
}

/// Wallet side of the native BDHKE flow: creates blinded messages and unblinds
/// returned promises into standard Cashu proofs/tokens.
pub struct EhashWallet {
    pub unit: String,
    pub mint_url: MintUrl,
    pending: Mutex<Vec<PendingBlind>>,
}

impl EhashWallet {
    pub fn new(mint_url: &str, unit: &str) -> Result<Self, String> {
        let mint_url = MintUrl::from_str(mint_url)
            .map_err(|e| format!("invalid ehash mint URL {mint_url:?}: {e}"))?;
        Ok(EhashWallet {
            unit: unit.trim().to_string(),
            mint_url,
            pending: Mutex::new(Vec::new()),
        })
    }

    /// Create `count` blinded messages, each for one unit, remembering the
    /// secrets/blinding factors until their signatures are redeemed.
    pub fn blind(&self, keyset_id: Id, count: u64) -> Result<Vec<BlindedMessage>, String> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let secret = Secret::generate();
            let (b, r) = blind_message(secret.as_bytes(), None)
                .map_err(|e| format!("blind ehash secret: {e}"))?;
            let amount = Amount::from(1u64);
            pending.push(PendingBlind {
                secret,
                blinding: r,
                amount,
            });
            out.push(BlindedMessage::new(amount, keyset_id, b));
        }
        Ok(out)
    }

    /// Unblind `signatures` with the stored pending secrets into proofs and a
    /// serialised standard Cashu V4 token in this wallet's unit.
    pub fn redeem(
        &self,
        signatures: Vec<BlindSignature>,
        mint_pubkey: &PublicKey,
    ) -> Result<(Vec<Proof>, String), String> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if signatures.len() > pending.len() {
            return Err("more signatures than pending blinded messages".to_string());
        }
        let mut proofs = Vec::with_capacity(signatures.len());
        // Pair in issue order; drain the matched prefix.
        let matched: Vec<PendingBlind> = pending.drain(..signatures.len()).collect();
        for (sig, p) in signatures.into_iter().zip(matched.into_iter()) {
            let c = unblind_message(&sig.c, &p.blinding, mint_pubkey)
                .map_err(|e| format!("unblind ehash signature: {e}"))?;
            proofs.push(Proof::new(p.amount, sig.keyset_id, p.secret, c));
        }
        let amount_total = proofs.iter().fold(Amount::ZERO, |acc, p| acc + p.amount);
        let _ = amount_total;
        let token = Token::new(
            self.mint_url.clone(),
            proofs.clone(),
            None,
            CurrencyUnit::custom(&self.unit),
        );
        Ok((proofs, token.to_string()))
    }
}

/// Result of minting ehash tokens for accepted work.
#[derive(Debug, Clone)]
pub struct MintedEhash {
    pub token: String,
    pub proofs: Vec<Proof>,
}

/// Combined native in-process issuer + wallet. Tests and native operation can
/// mint ehash tokens for accepted shares and verify/redemption them without a
/// sidecar or network round trip.
pub struct NativeEhashEngine {
    pub issuer: EhashIssuer,
    pub wallet: EhashWallet,
}

impl NativeEhashEngine {
    pub fn new(mint_url: &str, unit: &str, keyset_id: &str) -> Result<Self, String> {
        let keyset = EhashKeyset::new(mint_url, unit, keyset_id, None)?;
        let wallet = EhashWallet::new(mint_url, unit)?;
        Ok(NativeEhashEngine {
            issuer: EhashIssuer::new(keyset),
            wallet,
        })
    }

    pub fn unit(&self) -> &str {
        &self.wallet.unit
    }

    /// Mint `count` one-unit ehash proofs/tokens and return both the token
    /// string and proofs (the proofs let a caller verify/redemption them).
    pub fn mint_for_work(&self, count: u64) -> Result<MintedEhash, String> {
        if count == 0 {
            return Err("ehash work count must be > 0".to_string());
        }
        let keyset_id = self.issuer.keyset().id;
        let blinded = self.wallet.blind(keyset_id, count)?;
        let signatures = self.issuer.mint(&blinded)?;
        let (proofs, token) = self
            .wallet
            .redeem(signatures, &self.issuer.keyset().public_key())?;
        Ok(MintedEhash { token, proofs })
    }

    /// Verify and redeem proofs back through the issuer (burning their
    /// secrets). Returns the total unit amount redeemed.
    pub fn redeem_proofs(&self, proofs: &[Proof]) -> Result<u64, String> {
        self.issuer.verify_and_redeem(proofs)
    }

    /// Parse a serialised token and confirm its unit and amount.
    pub fn inspect_token(&self, token_str: &str) -> Result<u64, String> {
        let token = Token::from_str(token_str).map_err(|e| format!("parse token: {e}"))?;
        let unit = token
            .unit()
            .ok_or_else(|| "token has no unit".to_string())?;
        if unit != CurrencyUnit::custom(&self.wallet.unit) {
            return Err(format!(
                "token unit {:?} does not match wallet unit {:?}",
                unit, self.wallet.unit
            ));
        }
        token
            .value()
            .map(u64::from)
            .map_err(|e| format!("token value: {e}"))
    }
}
