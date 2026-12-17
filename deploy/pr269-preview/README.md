# PR 269 VPS wallet preview

The manual gift-preview deploy uses this directory. Build everything from the
disposable release checkout itself, the wallet's WASM included: `web/client/pkg`
is not tracked, and a package built before a consensus or keyfile format change
still builds, bundles and passes the packager's `network.json` check, then
refuses the upgraded publisher. From the repository root (the WASM build's C
toolchain is in [the build script](../../scripts/build-wasm.sh)):

```sh
set -euo pipefail
cp deploy/pr269-preview/network.json web/client/network.json
scripts/build-wasm.sh web/client/pkg
(cd web && npm ci && npm run build)
python3 deploy/pr269-preview/prepare.py web /tmp/pr269-package /opt/shielded-csv-gift-preview/release-REVISION
```

The packager writes the checkout's consensus version to `consensus-version` in
the package. Before activating the site, compare it on the VPS with the running
publisher's, and upgrade the node first if they differ. Each version is read
by its own checked command and must be a number, so a publisher that does not
answer or a package without the file fails the check instead of comparing two
empty values (Bash):

```sh
set -euo pipefail
packaged=$(cat /opt/shielded-csv-gift-preview/release-REVISION/consensus-version)
running=$(curl -fsS http://127.0.0.1:17680/status | python3 -c 'import json, sys; print(json.load(sys.stdin)["consensus_version"])')
[[ $packaged =~ ^[0-9]+$ && $running =~ ^[0-9]+$ && $packaged == "$running" ]]
```

Use a fresh output directory. On Linux, build the Lightning fixture from the same
checkout and install the test executable in the package (Bash and Python 3):

```sh
set -euo pipefail
fixture=$(cargo test --locked -p shielded-csv-cli --test lightning --no-run --message-format=json |
  python3 -c 'import json, sys
for event in map(json.loads, sys.stdin):
    if event["reason"] == "compiler-artifact" and event["target"]["name"] == "lightning" and event.get("executable"):
        print(event["executable"])')
install -m 0755 "$fixture" /tmp/pr269-package/preview-ln
```

The systemd unit selects the ignored, long-running `preview::local_fee_preview`
test from this executable. Its `/examples` page issues fixed and amountless
invoices. These and `bob@pay.test` quote a 3-sat routing cap and simulate a
1-sat settled fee. The fixture records the invoices it issues in
`preview-invoices` in its state directory, so an unexpired one is still paid
after a restart, and forgets each an hour after it expires. It does not start on a record file it cannot read
or parse (move the file aside to start empty), and an invoice it cannot record is
not issued: `/examples` answers `503` until writing works again. To check the quote endpoint on isolated loopback services,
run `cargo test --locked -p shielded-csv-cli --test lightning -- --exact preview::preview_quotes_three_sats`.

The faucet no longer mints: the network's genesis deposit funds it
(`[genesis_deposit]` in `node.toml`), and block 1 pays the address of the
faucet's wallet. On the VPS, with the release unpacked and before its node
first starts, make the wallet as the faucet's unit would hold it and put its
address in the release's config (Bash):

```sh
set -euo pipefail
release=/opt/shielded-csv-gift-preview/release-REVISION
systemctl stop shielded-csv-pr269-faucet.service
address=$(systemd-run --quiet --wait --pipe -p DynamicUser=yes -p StateDirectory=shielded-csv-pr269-faucet \
  "$release/shielded_csv" faucet --config "$release/node.toml" address)
[[ $address =~ ^[0-9a-f]{64}$ ]]
sed -i "s/^recipient = \"FAUCET_ADDRESS\"\$/recipient = \"$address\"/" "$release/node.toml"
```

The command prints the address of the wallet already in the faucet's state
directory, and makes one only if there is none, so a later release of the same
network is given the same recipient. A node whose data was written under
another genesis deposit, or before there was one, refuses it (exit 65).

Starting the preview network anew is a new network, and it needs a new nonce.
The deposit's recipient and block 1 are not part of the network identity a
wallet checks, so a ledger started over under the same `nonce` would be
accepted by the wallets of the one before while holding none of their coins.
Before building the release, draw a nonce (`openssl rand -hex 32`) and put it
in both `deploy/pr269-preview/node.toml` (`nonce`) and
`deploy/pr269-preview/network.json` (`"nonce"`); the packager refuses a
package whose two files differ, and the wallet must be rebuilt, since it
carries `network.json`. Never reuse a nonce the preview has run. Then, on the
VPS, move `/var/lib/shielded-csv-pr269-node` and the faucet's state directory aside
and run the command above, which makes the new network's faucet wallet. A
release that keeps the network (the same nonce) moves nothing aside. These
steps have not been run on the VPS.

Include the matching Linux `shielded_csv` binary alongside `preview-ln`. Install the rendered service units for services being upgraded, reload
systemd, and enable and restart `shielded-csv-pr269-courier.service` before activating the
packaged `gift-preview.caddy` site. A wallet-only deploy can leave the courier running
against its installed release. Keep that release until its services have been upgraded.

The public courier listens on port 17691 and opens the existing
`/var/lib/shielded-csv-pr269-courier` mailbox directory across releases. The wallet, faucet
and courier take their public courier URL from the same wallet configuration.
After deployment, create a fresh preview wallet and verify its 2,000-coin welcome balance.
