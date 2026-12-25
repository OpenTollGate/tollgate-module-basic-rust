# ADR-0008: Opt-in mining tariff and ehash settlement

**Status:** accepted (2026-12-25). **Contract owner for shared shape:**
`OpenTollGate/tollgate-module-basic-go` (`docs/MINING-ROADMAP.md`).

## Decision

Mirror the Go `mining` configuration block field-for-field in `Config`
(`src/config/schema.rs`) so the same `/etc/tollgate/config.json` drives either
implementation:

```json
{
  "mining": {
    "enabled": false,
    "backend": "stratum_v1",
    "listen_port": 3333,
    "upstream_pool": "",
    "pool_worker": "",
    "pool_password": "",
    "stratum_v1": {
      "credit_bytes_per_difficulty": 0,
      "credit_millis_per_difficulty": 0,
      "min_share_difficulty": 1.0,
      "max_session_credit_bytes": 0,
      "max_session_credit_millis": 0,
      "allow_preauth_stratum": false,
      "validate_shares": true
    },
    "stratum_v2": {
      "ehash_mint_url": "",
      "mint_keyset_id": "",
      "unit": "ehash",
      "pool_noise_pubkey": "",
      "cdk_socket": "/var/run/cdk-walletd.sock",
      "sidecar_socket": "/var/run/tollgate-sv2-sidecar.sock"
    }
  }
}
```

Mining stays disabled by default and independent of the base TollGate path.
`mining.pool_password` and mint secrets are never sent in the SV2 handshake or
logged; site secrets stay in the trust root / OpenBao.

### Backends

- `stratum_v1` (`src/mining/stratum_v1.rs`): pure-Rust Stratum V1 proxy. It
  tracks subscribe extranonces, `mining.set_difficulty` and `mining.notify`
  jobs; validates the reconstructed 80-byte header against the share difficulty
  (`validate_shares`), rejects duplicate/unknown/low-difficulty submits, and
  credits pool-accepted shares as local bytes/milliseconds through the same
  `SessionManager::grant_additive` + `metering::open_gate` path paid sessions
  use. Upstream can be plain TCP, TLS, or a **native Stratum V2 pool**
  (`stratum2+tcp://host:port/<authority-key>` / `sv2://...`): the upstream leg
  uses the SRI Noise/SV2 transport (`hashu-proxy`'s translator), so downstream
  miners still speak SV1 to the router while the router's upstream connection
  is native SV2 (Noise NX + SetupConnection + extended mining channel +
  SubmitSharesExtended). No mint is required for this path; ehash is optional.
- **Native in-process Cashu BDHKE ehash engine** (`src/mining/ehash.rs`):
  `EhashKeyset`/`EhashIssuer`/`EhashWallet`/`NativeEhashEngine` use the Cashu
  BDHKE primitives (`cashu::dhke::{blind_message, sign_message,
  unblind_message, verify_message}`) to sign blinded messages, unblind promises
  into standard Cashu proofs, serialise a Cashu V4 token in the configured
  custom unit (for example `ehash` or an epoch unit), parse/inspect the token,
  and verify/burn proofs on redemption (with replay and double-spend refusal).
  Selecting `stratum_v2.sidecar_socket: "native"` while running the SV1 proxy
  mints these tokens in-process for each accepted share and forwards the token
  to `TokenSink`; no sidecar process or network round trip is needed. The
  in-process issuer is a self-contained ehash minter; a multi-router site can
  point the wallet at an external ehash mint's keyset public key, and any
  pool-specific ehash extension messages remain an adapter boundary rather than
  being hardcoded here.
- `stratum_v2` sidecar bridge (`src/mining/stratum_v2.rs`): kept for the Go
  interoperability contract — AF_UNIX protocol v1 (one config line without
  secrets, then newline-delimited `share` events). External SV2/ehash pools
  that emit sidecar events can be consumed without a Rust-native transport.

`CreditSink` / `TokenSink` are traits; `main()` bridges credits through a
channel to the durable session manager and opens the gate, so disabled mining
or a missing sidecar never affects TollGate startup.
