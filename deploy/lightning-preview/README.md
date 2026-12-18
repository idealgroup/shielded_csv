# Lightning withdrawal preview

This preview runs the Lightning withdrawal design that has since been
replaced by the Lightning payout service (`shielded_csv lightning`, [API.md](../../API.md#lightning-payout-service)).
It keeps running from its own pinned build; current code no longer has
that bridge path.

On dev-wallet staging, `deploy/staging/shielded_csv.toml` runs the payout
service (`[lightning]`, `shielded-csv-faucet-test-lightning.service`) on the funded Mutinynet
LND service, and keeps the X-post gate for on-chain withdrawals. The staging
account needs a readable restricted macaroon and CA certificate under
`/etc/shielded-csv-faucet-test/lightning/`. The workflow checks these before
installing and verifies that the deployed payout service pays on Signet.

This staging generation uses a fresh network marker, ledger, courier, and
bridge store. It retains the previous generation's directories for rollback.
Use a fresh staging wallet and unlock withdrawals with the new gate epoch.

The isolated pre-merge preview runs on chat-demo at
`https://lightning-preview.2-29-129-43.sslip.io/`. Its native binary and browser
wallet were built from commit `3af68a9fbe7a70f82b2383ae9a3863003106d289`.
It is installed separately from the chat-demo and dev-wallet applications;
the regular deployment workflows do not update it.

Create a fresh wallet for this network. Older wallet/keyfile formats are not
compatible. Its welcome faucet grants 2,000 demo sats per admitted wallet,
with a persistent total budget of 10,000 sats. This is unbacked test issuance,
and recursive proofs remain stubs.

The preview is for Lightning payouts: paste a fresh amountless Mutinynet
BOLT11 invoice, choose 800–2,000 sats, and slide to withdraw. Use an invoice
with ample expiry (at least ten minutes must remain). The bridge waits for
one DA confirmation and sponsors routing fees up to 10 sats. The preview
does not have a funded on-chain payout wallet; its on-chain payouts are
record-only. A receiving Lightning wallet must also use Mutinynet.

## Deployment layout

- Services: `shielded-csv-lightning-preview-node`,
  `shielded-csv-lightning-preview-faucet`, and
  `shielded-csv-lightning-preview-app`, enabled at boot.
- Binary and app: `/opt/shielded-csv-lightning-preview/`.
- Configuration: `/etc/shielded-csv-lightning-preview/`; the root-only
  `node.env` contains independent DA, publisher, and validator keys.
- Persistent node/bridge state: `/var/lib/shielded-csv-lightning-preview/`.
- Persistent faucet wallet and admission state:
  `/var/lib/shielded-csv-lightning-preview-faucet/`. Preserve these across
  restarts.
- Network: Mutinynet, validator sequencing, marker `d3b5`, first scan height
  `3599538`. Do not reuse another network's state or raise this height.
- Loopback ports: publisher 9580, vRPC 9581, archive 9582, validator 9583,
  courier 9584, explorer 9585, bridge 9586, faucet 9588, private welcome
  listener 9589, browser server 9590.
- Caddy site: `/etc/caddy/conf.d/lightning-preview.caddy`. The browser,
  publisher, and bridge require preview HTTP Basic authentication. Public
  proof, courier, explorer, and faucet routes support normal wallet delivery.
  Login credentials are in the root-only
  `/etc/shielded-csv-lightning-preview/preview-access.json`.

The bridge uses the existing `shielded-csv-lnd` Mutinynet node on loopback 8081,
with its restricted payment macaroon. Retain that node's identity, payment
history, channel state, and the preview's bridge claim log. TLS verification
uses a private CA and a `CA:FALSE` server certificate, as described in
[API.md](../../API.md#lightning-payout-service). The server certificate expires after
two years; the root-only issuance material is under
`/var/lib/shielded-csv-lnd-recovery/tls-pki/` on the VPS. Renew before expiration
without replacing the wallet or channel data.

To stop this preview, stop its three services and remove only its Caddy site
under `/run/lock/shieldedcsv-caddy.lock`, validating before reloading Caddy.
Preserve persistent state and leave the shared LND and Mutinynet services
running. Do not merge or deploy to the existing sites as part of preview
maintenance.

## Lightning receiving node

`shielded-csv-lnd-receiver.service` runs a separate Mutinynet LND v0.21.8 wallet
on the same VPS, sharing only the Bitcoin backend. Its data is under
`/var/lib/shielded-csv-lnd-receiver`, and its private configuration is under
`/etc/shielded-csv-lnd-receiver`. Peer, gRPC, and REST listeners bind to
loopback ports 9736, 10019, and 8082 respectively. It starts at boot and unlocks
using its own systemd credential. Never copy the paying node's wallet or channel
database into this directory.

Tor forwards the receiver's onion port 8082 to its loopback REST listener.
The onion hostname is in `/var/lib/tor/shielded-csv-lnd-receiver/hostname`;
`tor.service` starts the default Tor instance at boot. The receiver uses its
own private CA and server certificate, valid for localhost and its onion
hostname. Its TLS issuance material is kept in the root-only receiver
recovery directory. The certificate expires after two years.

The `lndconnect` QR in the root-only
`/var/lib/shielded-csv-lnd-receiver-recovery/` directory contains the onion
endpoint, CA certificate, and a dedicated macaroon. Copy it privately and scan
it with an app that supports LND REST over Tor. The macaroon can read node,
peer, balance, channel, and invoice data and create invoices and receiving
addresses. The connection uses its own credential, separate from the preview
website login. To revoke it, run
`shielded-csv-receiver-lncli deletemacaroonid 42` on the VPS and generate a
replacement credential/QR. Do not put the QR or URI in logs or tracked files.

`shielded-csv-receiver-lncli` always targets this receiver. After it is synced
and connected to the Mutinynet faucet peer, use its `getinfo` public key to ask
the faucet for a 100,000-sat channel with zero push. Wait for `listchannels`
to report an active channel and sufficient remote balance before testing
receipt. Use any receiving wallet on Mutinynet that can create an amountless
BOLT11 invoice. Give the invoice at least ten minutes of remaining lifetime
when testing. On the VPS receiver, create a one-hour invoice with
`shielded-csv-receiver-lncli addinvoice --amt=0 --expiry=3600 --private`.

Recovery words and the wallet password are stored privately in
`/var/lib/shielded-csv-lnd-receiver-recovery/wallet-bootstrap.json`. LND
automatically updates `data/chain/bitcoin/signet/channel.backup` under its data
directory. Run `shielded-csv-receiver-backup` as root to create a private
`receiver-recovery.tar.gz` in the recovery directory, containing the seed/password
record, the latest static channel backup, and recovery instructions. Keep an
encrypted copy off the VPS and refresh it after channel changes. A static channel
backup recovers funds by closing channels with peers; it is not a snapshot for
resuming live channels. Never restore a stale channel database over a live node.
