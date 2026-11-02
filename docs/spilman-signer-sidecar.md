# Spilman signer sidecar — local Go ⇄ Rust protocol and key-custody contract

Status: **vertical slice implemented and executed.** Not complete settlement.

## 1. What is proven, and what is not

Proven by real execution (see `e2e-run.log`, `green-signing.log`, `full-suite.log`):

- Go with `CGO_ENABLED=0` drives the real Rust binary over a real AF_UNIX socket.
- The socket refuses to sign before authentication.
- A forged MAC is refused.
- A returned signature **verifies** under the tweaked public key and **does not**
  verify under the untweaked key.
- A world-readable (0644) key file makes the sidecar refuse to start.

**Not proven — do not claim complete settlement:**

- Crash-safe close/recovery across a kill at each phase boundary.
- A real mint (only in-process/test-mint paths exist; no live mint e2e run here).
- The Go-side durable channel ledger integration (owned by another worker).

## 2. Why a sidecar at all

The Go module must stay `CGO_ENABLED=0` (static, mips/mipsel/arm/arm64, no
musl/glibc toolchain). Channel signing, however, must reuse upstream's parity +
tweak arithmetic — re-implementing it in Go would create a second, unaudited
source of truth for money.

So: the key lives in a small Rust process; Go owns every durable fact.

```text
Go (CGO_ENABLED=0)                        Rust sidecar
  channel ledger: SQLite, WAL, FULL        receiver secret key, from a 0600 file
  balances, CAS, payment_count             deterministic-ish tweaked signing
  close journal: prepared/uncertain/closed  NO channel state, NO ledger writes
  billing, serving decisions, recovery     NO network, NO mint access
```

**Ownership rule:** Go is the durable owner of channel state. The sidecar is
stateless. A sidecar crash cannot lose or double-spend money — it can only make
signing unavailable. Double-credit protection is Go's compare-and-swap, never the
sidecar's business.

## 3. Wire format

Frame shape is **mirrored from `src/tollwallet/sidecar.go`**, deliberately — a
second transport shape in one codebase is a drift source:

```text
-> {"id":1,"method":"info","params":{}}
<- {"id":1,"ok":true,"result":{...}}
<- {"id":1,"ok":false,"error":"..."}
```

One request per line, one response per line, one connection may carry many.
Frames are capped at 8 KiB; oversized frames close the connection.

### 3.1 Authentication (the second fence)

The socket is `0600` in a directory Go owns, so peer identity is already
uid-level. The handshake exists so a mis-set socket mode cannot turn the sidecar
into an open signing oracle:

```text
-> {"id":1,"method":"info"}      <- nonce (single-use, 60 s TTL, bounded cache)
-> {"id":2,"method":"auth","params":{"nonce":..,"proof":..}}
   proof = HMAC-SHA256(mac_key, "spilman-sidecar-v1/auth\0" || nonce || "\0" || signer_pubkey)
<- {"id":2,"ok":true,"result":{"authenticated":true}}
```

- The proof binds the nonce **and** the signer identity, so a proof harvested
  against one sidecar cannot authenticate against another.
- A failed auth leaves the connection unauthenticated (never half-open).
- `authed` is **per connection**, owned by the socket loop.
- The MAC key and the secret key are separate fields in the key file:
  compromising one does not yield the other.

### 3.2 Methods

- `info` — read-only. Capability manifest + a nonce.
- `health` — read-only.
- `auth` — nonce + proof.
- `sign_tweaked` — `{signer_pubkey, message, tweak}` → `{signature, signer_pubkey}`.

Everything else is refused: `unknown method ...; this sidecar signs and holds no
wallet`. Names from the wallet sidecar (`send`, `receive`, `melt`, `mint_tokens`,
`record_payment`) are refused explicitly and pinned in a test.

`channel_secret_derivation: false` is advertised honestly. The ECDH channel
secret is derived once at open and persisted in Go's funding record; deriving it
again would be a second source of truth for the value signatures are checked
against.

## 4. `sign_tweaked` semantics — read this before touching retry logic

Measured, not assumed (`investigate-determinism.log`): upstream's
`cdk_spilman::sign_with_tweaked_key_util` signs via
`Secp256k1::sign_schnorr`, which goes through `sign_schnorr_with_rng` with a
fresh thread-rng aux rand. **Two calls with identical `(key, message, tweak)`
return different signatures.** Three consecutive calls produced three different
signatures; all three verified under the tweaked key and none under the untweaked
key.

Consequences, stated plainly:

1. **Byte-equality is not a valid oracle.** The first version of the money test
   compared bytes and failed. That was the test being wrong, not the signer. It
   was replaced — never weakened — with a verification test.
2. **A retried sign yields a different but equally valid signature.** For Spilman
   close this is safe: a second valid signature over the *same* balance is not a
   second payment — the mint spends one proof set either way. What must never
   happen is a signature over a *different* balance being used twice, and that is
   prevented by Go's CAS on the ledger, not by signature bytes.
3. **The sidecar is stateless:** no counter, no signature journal. It answers
   only "here is a signature for these exact bytes".
4. **Determinism was deliberately not added.** It would require re-implementing
   upstream's parity/negate + tweak arithmetic here, because upstream exposes no
   `no_aux_rand` variant. That is a second money implementation for no protocol
   gain. Instead, tests verify against an *independently derived* tweaked key.

`ErrSidecarAmbiguous` still applies to any future money-moving method. For
`sign_tweaked` it is safe to retry precisely because of point 2.

## 5. Go client contract (for the Go-side owner)

Reference implementation: `govert/signersidecar/client.go` (CGO-free, builds with
`CGO_ENABLED=0`). Port it into the module as `src/spilman/signer_sidecar.go`.

Required behaviours:

- `NewClient(socket, macKey)` dials, calls `info`, builds the proof, calls
  `auth`, and returns `(*Client, *Manifest, error)`.
- Reject a MAC key that is not 32 bytes.
- On a dead connection: reconnect and retry only when the request provably never
  reached the wire. If it was written, return `ErrSidecarAmbiguous`.
- `SignTweaked` verifies the returned `signer_pubkey` matches what was requested —
  a sidecar signing as the wrong identity is a misrouted close, not a typo.
- Never compare signature strings for equality; never cache a signature as an
  idempotency key.

Mapping to the existing wallet-sidecar errors:

- `ErrSidecarNotConnected` — nothing written; safe to retry the whole call.
- `ErrSidecarAmbiguous` — written, no valid response; reconcile, never blind-retry.
- `ErrSidecarUnauthenticated` — handshake did not complete.

## 6. Key custody contract

- Key file: JSON `{"secret_hex": "...", "mac_key_hex": "..."}`.
- **Mode must be 0600.** The sidecar refuses to start otherwise (tested).
- One file, one identity. The sidecar signs for exactly one `signer_pubkey`;
  a request naming another key is refused before the key is touched.
- `Debug` prints the public identity only; secret and MAC key are `<redacted>`.
- `--print-pubkey` lets Go fence its ledger against the wrong key without a
  signing round trip.
- Test keys only in this slice. Generated per run from `/dev/urandom`, `chmod 600`,
  deleted on exit. No secret is ever echoed into a log.

## 7. Socket hardening

- Refuses to bind over any existing non-socket path (a symlink here would let
  another uid redirect the socket).
- Unlinks a stale socket left by a crashed predecessor.
- `0600` after bind.
- 10 s read/write timeouts so a hung peer cannot pin the loop.
- 8 KiB frame cap, so an unauthenticated peer cannot make the sidecar allocate.

## 8. Exact commands

```bash
# Rust: build + tests (RED baseline then GREEN)
cd /home/c08r4d0r/worktrees/spilman-sidecar-e2e
CARGO_TARGET_DIR=/home/c08r4d0r/.cache/spilman-sidecar-target \
  cargo test --locked --test spilman_sidecar

# Full Rust suite + lints
CARGO_TARGET_DIR=/home/c08r4d0r/.cache/spilman-sidecar-target cargo test --locked
CARGO_TARGET_DIR=/home/c08r4d0r/.cache/spilman-sidecar-target \
  cargo clippy --locked --all-targets -- -D warnings
CARGO_TARGET_DIR=/home/c08r4d0r/.cache/spilman-sidecar-target cargo fmt --all -- --check

# Go -> Rust end-to-end vertical slice (spawns the real binary)
/home/c08r4d0r/reports/spilman-tollgate/sidecar-e2e/run-e2e.sh

# Go build proof (CGO-free)
cd /home/c08r4d0r/reports/spilman-tollgate/sidecar-e2e/govert
CGO_ENABLED=0 go build ./...
```

## 9. Remaining work before "settlement complete" can be claimed

1. Go-side: durable close journal (`prepared` → `uncertain` → `closed`) with
   crash-safe recovery, using `spilman_close` in `src/spilman/ledger.rs`.
2. Kill-at-each-boundary tests: after prepare, during mint call, after mint
   response, before/after signature persist.
3. Real-mint validation on a test mint over the network (not the in-process one).
4. Sidecar lifecycle: systemd/init integration, restart-on-crash, socket
   ownership handoff, `--print-pubkey` fencing at startup.
5. Go integration tests that replace the test-support seam with a real sidecar
   signature end to end (`record_payment` path).

## 10. Evidence index

- `red.log` — RED baseline (module did not exist).
- `red-signing-arith.log` — RED: byte-equality oracle failed (7 passed, 1 failed).
- `red-missing-module.log` — RED: test module wiring missing.
- `investigate-determinism.log` — the probe proving upstream is randomized.
- `green-signing.log` — GREEN: 9/9 money tests.
- `full-suite.log` — full suite, exit 0.
- `clippy.log` — clippy `-D warnings`, exit 0.
- `fmt.log` — `cargo fmt --check`.
- `e2e-run.log` — Go (CGO_ENABLED=0) ⇄ Rust binary, all assertions, exit 0.
