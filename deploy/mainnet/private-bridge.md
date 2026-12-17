# Private Bitcoin payout follower

For launch, use a separate process on the payout host with its own synced
mainnet Core. Only the capped, private [smoke test](../payout-host/README.md#shared-core-for-rehearsal)
uses the publisher's Core through a loopback tunnel.
Keep the public DA node's bridge disabled. The follower runs only a local
vRPC and the bridge, with publisher and validator disabled. Match the
validator pin, genesis, consensus, marker, scan height and network ID to
the reviewed release. Set a fresh, unfunded scanner key in GLASS_DA_SECRET.
Never copy the publisher key. Use separate private GLASS_BRIDGE_SECRET
and GLASS_BRIDGE_PAYOUT_SECRET values. Keep the bridge and ledger directories
distinct and empty on first installation.

Set [bridge.provider] network_id, budget_sats and opens_at, with the same
[bridge] opens and closes as the public policy. See [provider requirements](README.md#payout-services).
A public provider refuses the current mock verifier. When integrating
MORPS, bind the provider check to the actual verifier used to open the
claim store and test malformed proofs.

An isolated rehearsal needs an independent network ID, a private HTTPS
origin and rehearsal_target set to the exact recipient scriptPubKey hex.
Use the same UTC date for opens and closes. Admission starts at 08:00 UTC.
The hard rehearsal limit is 2,000 sats in total, including miner fees.
No funds or permissions are implied by the limit.

Confirm the dedicated watch-only import and address before any funding.
Fund only from a separately approved budget. New signatures use Core's
six-block estimate and mempool floor, with a 1 sat/vB minimum. Above
2 sat/vB or with unreturnable change the transaction waits. Fund with
appropriate outputs. A retry broadcasts identical bytes. Check the exact
fee and active-chain confirmation independently.

Every admitted withdrawal permanently reserves its face value, including
pending or expired claims. New admissions pause when less than the minimum
remains. Keep provider-v1.json, gate state, the entire bridge log, and
the follower ledger together. The local policy file binds the keys and
budget to the data directory. It cannot detect a rollback of the whole
directory. Never start a second writer or replace lost state with an empty
directory. Halt and reconcile signed payments against Core before recovery.
No consensus, withdrawal encoding or claim log format changes.
