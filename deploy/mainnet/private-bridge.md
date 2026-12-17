# Private Bitcoin payout follower

Run the bridge as a separate process with access to synced mainnet Bitcoin
Core over loopback. Keep the public DA node's bridge disabled. Enable only a
local vRPC and the bridge in the follower. Set `[validator] service_key` to
the reviewed release's 49-byte leanXMSS public key in hex. Match the genesis,
consensus, marker, scan height and network ID to that release. Set a fresh,
unfunded scanner key in `GLASS_DA_SECRET` and distinct private keys in
`GLASS_BRIDGE_SECRET` and `GLASS_BRIDGE_PAYOUT_SECRET`. Keep the bridge and
ledger directories distinct and empty on first installation.

Set `network_id`, `budget_sats` and `opens_at` in `[bridge.provider]`. In
`[bridge]`, match `opens` and the optional `closes` to the payout policy. Set top-level
`morps_key` to the network's 32-byte family key in hex and `morps_keys` to
the path to the matching public key directory file. Both funded launch and
funded rehearsal require the running MORPS verifier to match the family key
and uniqueness window in ledger consensus. The same verifier checks new and
stored claims. See [provider requirements](README.md#payout-services).

An isolated rehearsal needs an independent network ID, a private HTTPS
origin and `rehearsal_target` set to the exact recipient scriptPubKey in
lowercase hex.
Use the same UTC date for opens and closes. Admission starts at 08:00 UTC.
Preserve the X gate issuer when reopening the rehearsal. Issued tokens are
bound to that issuer.
The hard rehearsal limit is 2,000 sats in total, including miner fees.
No funds or permissions are implied by the limit.

Confirm the dedicated watch-only import and address before any funding.
Fund only from a separately approved budget. New signatures use Core's
six-block estimate and mempool floor, with a 1 sat/vB minimum. Above
2 sat/vB or with unreturnable change the transaction waits. Fund with
appropriate outputs. A retry broadcasts identical bytes. Check the exact
fee and active-chain confirmation independently.

Every admitted withdrawal permanently reserves its face value, including
pending or expired claims. New admissions and token issuance pause when less
than the minimum remains. A coin made before then can still be refused at
claim time when two wallets race for the last of the budget. Keep
`provider-v1.json`, gate state, the full bridge store and the follower ledger
together. The policy file binds the network, keys and budget to the data
directory. If that file exists, startup requires the existing bridge log and
gate key. An interrupted first start that left only the policy file requires
inspection before retry. A full directory rollback also requires manual
reconciliation. Halt and reconcile signed payments against Core before
recovering incomplete or rolled-back state.
