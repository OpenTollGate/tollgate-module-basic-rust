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
  use. No mint, no bearer token, no custom unit.
- `stratum_v2` (`src/mining/stratum_v2.rs`): sidecar bridge over AF_UNIX using
  the Go sidecar protocol v1 (one config line without secrets, then
  newline-delimited `share` events). The sidecar owns Noise/SV2 and ehash
  minting into the CDK wallet; successful ehash tokens are observed through an
  optional `TokenSink`. Native in-process SV2/Cashu BDHKE minting can be added
  behind this same seam without changing the config contract.

`CreditSink` / `TokenSink` are traits; `main()` bridges credits through a
channel to the durable session manager and opens the gate, so disabled mining
or a missing sidecar never affects TollGate startup.
