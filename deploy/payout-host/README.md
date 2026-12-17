# Self-hosted payout rehearsal and installation

This directory is operator tooling. No workflow deploys these files.
The software is unaudited. Demo issuance is unbacked. Keep the public
bridge disabled. Public provider startup refuses mock verification.
Before any real rehearsal, integrate and test the real verifier, review
the release and obtain explicit, separate approval for miner fees, channel
capital, channel fees, the Bitcoin withdrawal and the Lightning payment.
The example amounts are ceilings for tests, never funding instructions.

## One VPS and one Core

Use the existing mainnet VPS for the public services, isolated bridge
follower, Lightning provider and LND. Both rehearsal and launch use the
publisher's synced, pruned `bitcoind.service` on `127.0.0.1:8332`. There is
one chain download and no payout SSH forwarding. Keep the CI runner and
external monitor off this host.

| Listener | Launch | Rehearsal |
| --- | --- | --- |
| Bridge | 127.0.0.3:9560 | 127.0.0.4:9560 |
| Lightning provider | 127.0.0.3:9575 | 127.0.0.4:9575 |
| Discovery | 127.0.0.3:9561 | 127.0.0.4:9561 |
| Bridge follower vRPC | 127.0.0.3:9491 | 127.0.0.4:9491 |

[Public Caddy](../mainnet/site.caddy) uses the launch listeners directly.
The publisher's public vRPC upstream remains on 127.0.0.3:9490. Keep the
follower vRPC, raw provider ports, Core RPC and LND management private.
Use an operator-only HTTPS origin such as https://smoke.test with trusted
private TLS and its own access controls. Route its discovery and permitted
provider paths only to the rehearsal column. Never add the rehearsal origin
to public DNS or route it through the public wallet.

**Shared risk.** Host outages affect every role. A root compromise can
expose publisher, validator, bridge and Lightning funds and signing state.
Approve a ceiling on total funds at risk including channel capital and
miner fees. Application limits alone cannot contain host compromise.
The current public workflow can run as root. Treat its runner, SSH access
and installers as privileged. Review and restrict deployment access before
funding. Keep payout keys and LND credentials outside CI. Check capacity
under combined load, including the second ledger, Core, LND and proving.

1. Verify mainnet, current tip, end of initial download and retained history
   from the earliest required scan height. Check the tip independently.
   Keep the existing [Core settings](../mainnet-bitcoin.conf), wallet RPC
   compatibility and a matching `bitcoin-cli`. The bridge and readiness
   check use the local cookie via the bitcoin group. Limit this powerful
   access to trusted services. Keep private keys outside Core. The publisher
   and bridge have distinct watch-only wallets with fixed names. Check each
   imported descriptor and address on every run, including after rehearsal.
   Old public descriptors can remain visible to Core.
2. Prepare a dedicated mainnet [LND](https://docs.lightning.engineering/lightning-network-tools/lnd/run-lnd)
   under its own account with [local polling](lnd.conf.example), separate
   RPC authentication, TLS and retained payment history. Verify sync, route,
   outbound liquidity, recovery and static channel backups. Keep the seed
   protected offline. Never clone or roll back channel state.
3. Run rehearsals serially before launch. The provider pins LND REST to
   `https://127.0.0.1:8080`. Use a separate rehearsal LND wallet, directory,
   certificate and macaroon. Before changing which LND owns that endpoint,
   stop the providers, reconcile sends and ensure continued monitoring of
   every live channel. If necessary keep the old LND running on separate
   ports with its own state. Check that `lnd.service` is the intended
   backend before each run. Never promote the rehearsal wallet to launch.

## Derive the private configuration

Use the reviewed binary, installed SDK and rendered node TOML from the same
revision. Keep the operator plan offline. It contains public pins and limits
only. For a rehearsal use a fresh validator, DA key, nonce, genesis wallet,
positive retained scan height, distinct network ID and independent private
courier and wallet origins. Compare native and SDK network IDs offline.

For the actual launch, on the mainnet host run prepare-faucet.sh with
the reviewed binary path and rendered node TOML as its two arguments.
It creates only the offline faucet wallet under /var/lib/scsv-prepared.
Read the two public identifiers in pins privately. Set network_id and
genesis_recipient in the plan and in /etc/glasscoins/payouts-mainnet.json.
The helper never issues a ledger permit. The installer checks both providers
first, moves the prepared directory once, reopens the same wallet and verifies
the recipient before issuing the permit. Inspect a partial install manually.
Never regenerate the wallet to retry. The release network ID alone does not
pin the recipient, scan height or allocation. Check those separately.

For a rehearsal derive the recipient using the same offline faucet address
operation with a separate rehearsal data directory on the same host. Use a test
day whose 08:00 UTC opening is appropriate for the rehearsal. The two
additional target fields are the receiving wallet's native witness script
and a fresh fixed-amount BOLT11 invoice payment hash. Verify both independently.

```json
{
  "mode": "rehearsal",
  "network_id": "<64 lowercase hex>",
  "genesis_recipient": "<64 lowercase hex>",
  "opens": "2026-12-17",
  "opens_at": "2026-12-17T08:00:00Z",
  "closes": "2026-12-17",
  "bitcoin_budget_sats": 2000,
  "lightning_budget_sats": 110,
  "script": "<scriptPubKey hex>",
  "payment_hash": "<64 lowercase hex>"
}
```

For launch use mode launch, remove script and payment_hash and use the
[approved launch policy](../mainnet/README.md#payout-services), with the
opening fixed to 2026-12-25T08:00:00Z. Check closing policy with both operators.

```sh
python3 deploy/payout-host/render.py rendered.toml plan.json candidate
```

## Install the provider instance

Inspect the candidate files and verify the network ID independently.
Use the complete directory with its adjacent `../node_config.py`.
Determine the instance with `python3 deploy/payout-host/core_rpc.py instance candidate`.
Launch uses `launch`. Each rehearsal uses `smoke-` followed by the first ten
hex digits of its fresh network ID. The installer checks the full ID for
both providers, including on reinstall.

1. For instance `I`, create non-login accounts and matching private groups
   `scsv-bridge-I` and `scsv-lightning-I`. Substitute the actual instance
   throughout. Keep the publisher, validator, web, faucet, LND and provider
   signing material separate. The units use private 0700 state directories
   under `/var/lib/scsv-bridge-I` and `/var/lib/scsv-lightning-I`.
2. With the readiness and provider units stopped, run `install.sh` manually
   after approval with the verified binary, candidate directory and network
   ID as its three arguments. It checks identities before installing files.
   It never installs secrets, reloads systemd or starts services.
3. Supply these host-only files separately in `/etc/scsv-payout/I/`.
   - `bridge.env` (root, 0600) with independent `GLASS_DA_SECRET` (unfunded
     scanner), `GLASS_BRIDGE_SECRET` and `GLASS_BRIDGE_PAYOUT_SECRET`.
     Never supply the publisher or validator credentials.
   - `lightning.macaroon` and `lnd.cert` (root, 0640, group
     `scsv-lightning-I`). Use a restricted binary payment macaroon and
     verify the TLS certificate independently.
4. After separate start approval, reload systemd and verify the effective
   units. Start `scsv-core-ready@I.service` first and check the active LND.
   Start `scsv-bridge@I.service` and `scsv-lightning@I.service` manually.
   Confirm both health and status responses and the expected local listeners.
   Keep rehearsal units disabled at boot. Before public installation stop
   all rehearsal services, including the rehearsal status server on 9561.
   The public installer checks every address for occupied ports.
5. The readiness monitor checks authenticated RPC every five seconds for
   mainnet, sync, current tip (within two hours), headers and scan history.
   Test loss of Core or authenticated RPC on a disposable setup. Both
   providers must stop and stay stopped. Detection takes time and an
   in-flight send may settle. Restore the backend promptly, keep LND
   monitored and reconcile claims, broadcasts and LND history before
   restarting. Preserve signed state and verify no duplicate payout.

Confirm the follower sees the correct ledger, scan boundary and validator.
Pin the bridge address, gate and acknowledgement keys and the signed standing
Lightning recipient, mailbox and identity in the operator policy. Protect
the launch provider from contacting the old demo before DNS cutover.
A pre-genesis discovery response does not prove a payment can settle.
After first start check freshness, payment history and refunds again.

## Isolated smoke tests with real BTC

Keep the release workflow, public DNS, public schedule and production state
untouched. Use separate rehearsal instances, state and private routes on
the same VPS with the reviewed provider binaries. Do not expose any mock or signing endpoint.
Use the rehearsal policy above plus the public provider pins required by
the status adapter. From the isolated wallet bundle directory run Node on
rehearsal.mjs with that policy file as its argument. Only a private .test
origin and a one-day rehearsal schedule are accepted. The regular status
entry point always enforces the launch schedule.

1. Start with payouts off. Verify the watch-only publisher import before
   any separately approved funding. Submit a controlled transfer. Require
   the commit and witness reveal to be mined and the same batch to be
   confirmed by Shielded CSV. Compare fees with the approval.
2. For the bridge rehearsal, verify the private provider address and
   watch-only import, X verification, gate token and independent destination.
   After separate approval use a 2,000 sat claim including fees. Require the
   signed acknowledgement, exactly one confirmed payout to that script,
   the matching withdrawal commitment and independent wallet receipt.
3. For Lightning use a 100 sat invoice with at most 10 sats in routing
   fees. Verify success by payment hash, settlement proof and independent
   recipient receipt. Exercise an unpayable invoice and refund separately
   on a test chain. Test duplicate, early, over-budget and restart cases
   without additional real spending. Each exhausted provider closes new
   discovery for both routes. Use a second isolated rehearsal instance for
   the other route with its own state and authorizations. Never reset,
   increase a budget or reuse a signed store to force the second test.
4. Preserve each run's signed state, receipt evidence, release SHA, UTC
   time, network ID and operator sign-off separately. Review before launch.

On the mainnet host, use an authorized account with local Core cookie
access. The check-smoke.py helper reads a private LND payment object on stdin
and accepts a rehearsal plan and evidence JSON file as arguments. It makes
only read-only Bitcoin Core queries. Use the plan with the receiving script
and invoice hash for the approved tests. The evidence object holds release_sha,
network_id (the publication and bridge network), commit (txid), reveal and
payout (each an object with txid and height), withdrawal (64 hex) and
received_sats (net amount). It checks active-chain membership, witness
linkage, recipient, commitment and the Lightning preimage, amount and fees.
It cannot prove which release produced a transaction, verify Shielded CSV
finality, verify the second network's identity or attest the receiving
wallet. Check these independently. Never publish preimages, private logs,
signed payloads, payment secrets or wallet files.
