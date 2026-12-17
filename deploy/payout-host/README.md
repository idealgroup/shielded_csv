# Self-hosted payout rehearsal and installation

This directory is operator tooling. No workflow deploys these files.
The software is unaudited. Demo issuance is unbacked. Keep the public
bridge disabled. Public provider startup refuses mock verification.
Before any real rehearsal, integrate and test the real verifier, review
the release and obtain explicit, separate approval for miner fees, channel
capital, channel fees, the Bitcoin withdrawal and the Lightning payment.
The example amounts are ceilings for tests, never funding instructions.

## Prepare while the public node syncs

1. Use a separate private payout VPS. **Rehearsal** reuses the publisher's
   already-syncing pruned Core through [a dedicated tunnel](#shared-core-for-rehearsal).
   Install the verified `bitcoin-cli` client on the payout host. No second
   chain download is needed for the smoke test. **Launch** requires an
   independent synced Core on the payout VPS with [local cookie access](../mainnet-bitcoin.conf).
   Allow time for its initial sync before launch provider preflight, which
   runs before the first public ledger start. Retain history from the scan
   origin and match the publisher's Core compatibility settings.
2. Provision a dedicated mainnet LND following the [LND backend guide](https://docs.lightning.engineering/lightning-network-tools/lnd/run-lnd).
   Use RPC polling for rehearsal, local notifications or polling for launch, TLS on
   loopback and retained payment history. Validate the network, chain sync,
   outbound liquidity and route to the independent test recipient. Protect
   seed and current static channel backups offline. Reconcile payment records
   separately. Never clone or roll back active LND channel state.
3. Create separate non-login users and groups scsv-bridge and scsv-lightning.
   Install the verified release and private files below only after review.
   On the public host use a dedicated scsv-forward user. Map payout-private
   to the private host, verify its host key independently and provision
   /etc/scsv-forward/known_hosts and a restricted id_ed25519 readable only
   by the forwarder. On the private host restrict scsv-tunnel to local SSH
   forwarding to 127.0.0.1 ports 9560 and 9575 only. Disable shell, agent,
   X11 and other forwarding. Restrict ingress to approved hosts. The
   scsv-forward.service unit belongs on the public host only. Both forwarded
   sockets bind 127.0.0.3 as required by the [site](../mainnet/site.caddy).
4. Use separate hosts or isolated VMs and fresh storage for rehearsal and
   launch. Keep rehearsal DNS, Caddy, wallets and credentials private.
   Use an operator-only HTTPS origin such as https://smoke.test with trusted
   private TLS. Never route rehearsal traffic through the public wallet.

## Shared Core for rehearsal

The shared daemon sees rehearsal watch-only descriptors and supplies both
sides' view of Bitcoin. An outage or a false response can affect both routes.
Keep the caps, independently check confirmations and recipient receipts,
and leave signing keys on their respective hosts. Keep the rehearsal
publisher and its wallet state isolated from the launch instance. If it
runs off-host it also needs its own restricted loopback tunnel and RPC
identity. Never give the payout host a publisher credential.

1. Wait for the existing mainnet Core to finish initial download. Check the
   tip independently and confirm `pruneheight <= scan_start_height`. Keep
   wallet RPC enabled. Inspect the publisher and bridge watch-only wallets
   separately. The release uses fixed wallet names, so preserve rehearsal
   wallets offline and verify fresh launch imports before any funding.
2. Under separate change approval, create distinct temporary `rpcauth`
   users on Core for the bridge and LND. Review method restrictions on a
   disposable host first, including their effect on the existing publisher.
   Treat both RPC clients as trusted. User names alone do not isolate
   wallets. Leave RPC bound to 127.0.0.1 and never copy Core's rotating
   cookie. Follow [Core's RPC guidance](https://github.com/bitcoin/bitcoin/blob/master/doc/JSON-RPC-interface.md).
3. On the payout host create a non-login `scsv-core` user. Supply its own
   private key at `/etc/scsv-core/id_ed25519` (0600) and independently
   pinned `/etc/scsv-core/known_hosts`. Resolve `mainnet-private` to the
   publisher's private address. Restrict the publisher's `scsv-core-tunnel`
   SSH account to local forwarding to 127.0.0.1:8332 from the payout host.
   Deny shell sessions, remote forwards, agent and X11 forwarding. This
   connection runs in the opposite direction to the provider API forwarder.
4. Put the bridge RPC login in `/etc/scsv-payout/bridge.rpc` as a single
   `user:password` line (root:scsv-bridge, 0640). The bridge, readiness
   check and read-only evidence helper read it in cookie format. Merge
   [the polling settings](lnd-rehearsal.conf.example) into a private
   rehearsal LND config with its **own** RPC login. Both use
   `127.0.0.1:18334`. Do not forward ZMQ, LND administration or any
   non-loopback RPC socket.
5. After the reviewed install below, check the effective units. Start
   `scsv-core-ready.service` first. It brings up the tunnel and checks
   authenticated mainnet RPC, sync, tip age (within two hours), headers
   and retained history every five seconds. Start the dedicated LND, verify
   chain sync and payment readiness, then start both providers manually.
   Keep all rehearsal units disabled at boot.
6. On a disposable setup simulate tunnel loss and a failed authenticated
   check. Both providers must stop and stay stopped. Detection takes time
   and an in-flight send can still settle. Keep LND monitored, restore its
   backend promptly, reconcile claims, broadcasts and LND history before
   any restart, and verify no second payment. Never reset signed state.
   Before retiring the tunnel, arrange continued chain monitoring for any
   live channels. Revoke temporary access after the last dependent is off
   it. Do not reuse a rehearsal installation or LND wallet for launch.

## Derive the private configuration

Use the reviewed binary, installed SDK and rendered node TOML from the same
revision. Keep the operator plan offline. It contains public pins and limits
only. For a rehearsal use a fresh validator, DA key, nonce, genesis wallet,
positive retained scan height, distinct network ID and independent private
courier and wallet origins. Compare native and SDK network IDs offline.

For the actual launch, on the fresh public host run prepare-faucet.sh with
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
operation on the isolated host with a separate data directory. Use a test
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

Inspect the two candidate files. Transfer only reviewed public configuration
and the verified binary to the private host. With both services stopped,
install.sh takes the binary, candidate directory and independently verified
network ID. It checks both identities before copying and never starts units.
The operator supplies the following files in /etc/scsv-payout separately.

- bridge.env, root only, with independent GLASS_DA_SECRET (unfunded scanner),
  GLASS_BRIDGE_SECRET and GLASS_BRIDGE_PAYOUT_SECRET. No publisher credentials.
- lightning.macaroon and lnd.cert, readable by scsv-lightning only and
  root. Use the restricted binary macaroon and independently verified TLS
  certificate. Use a dedicated LND, separate from the bridge wallet.

The installer selects dependencies from both rendered configs. Install
the complete directory with its adjacent `../node_config.py`. The bare
provider unit templates omit backend dependencies until installation.
Verify `lnd.service` on both setups. For rehearsal follow the shared Core
startup order above. For launch verify local `bitcoind.service`, the
bridge's bitcoin group access and the local LND backend.
After installation approval reload systemd, start the appropriate backend,
private units and forwarder, and verify both private health and status responses. Confirm
the follower sees the right ledger, scan boundary and validator. Pin the
bridge address, gate and acknowledgement keys and the signed standing
Lightning recipient, mailbox and identity in the operator policy. Protect
the launch provider from contacting the old demo before DNS cutover.
A pre-genesis discovery response does not prove a payment can settle.
After first start check freshness, payment history and refunds again.

## Isolated smoke tests with real BTC

Keep the release workflow, public DNS, public schedule and production state
untouched. Use disposable independent rehearsal infrastructure with the
same reviewed provider binaries. Do not expose any mock or signing endpoint.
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

On the private rehearsal host with the tunnel active, the check-smoke.py helper reads a private LND payment object on stdin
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
