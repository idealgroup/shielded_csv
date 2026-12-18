# Private Lightning payout service

Use a separate wallet directory, a dedicated synced mainnet LND and
a restricted payment macaroon. Keep TLS trust and credentials on the
payout host only. Set the REST endpoint to https://127.0.0.1:8080.
Preserve the complete payment history, active channel state and backups.
The service refuses to skip LND history. A wallet from another network
or an older format requires manual reconciliation.

Use the selected network's consensus settings, `[validator] service_key`,
archive, vRPC, validator, publisher and courier. Bind the service to
loopback. Launch and rehearsal both require a top-level `morps_key`
(32-byte family key in hex) and `morps_keys` (the readable local key-directory
file for that family). The same prover creates and reopens the wallet, and
verifies its stored and incoming proofs. Supply
[lightning.provider] network_id, budget_sats and opens_at alongside the
[bridge] withdrawal window. The [launch policy](README.md#payout-services)
is checked against the parsed service configuration. Without an explicit
provider section, a mainnet network name is refused.

For an isolated rehearsal, pin rehearsal_target to the 32-byte BOLT11
payment hash in lowercase hex. The provider accepts at most 110 sats
over its lifetime, including any approved routing fee. Use an invoice
to an independent operator wallet for 100 sats and allow up to 10 sats
in routing fees. Check invoice expiry and outbound liquidity before
using this one-shot configuration. Do not reuse the production origin,
wallet, LND, credentials or data directory.

A scheduled, empty provider with reconciled LND history can serve its
standing request for private discovery before genesis. A missing wallet
freshness proof still blocks every send and refund. Once open, discovery
also requires the proof. Recheck before accepting withdrawals.

Each admission reserves the coin including its fee allowance. Before
submission a mainnet coin must be credited and meet the budget and
destination checks again. Wallet credit is not a Bitcoin confirmation.
Keep the recovery log with the wallet, provider-v1.json, and LND history.
Reconcile unresolved attempts by payment hash. Never restore an older
snapshot to undo a payment. The existing log and wallet formats are unchanged.
