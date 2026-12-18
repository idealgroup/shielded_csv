# PR 269 VPS wallet preview

The manual gift-preview deploy uses this directory. Build everything from the
disposable release checkout itself, the wallet's WASM included: `web/client/pkg`
is not tracked, and a package built before a consensus or keyfile format change
still builds, bundles and passes the packager's `network.json` check, then
refuses the upgraded publisher. From the repository root on a Linux build
host matching the VPS (the WASM build's C
toolchain is in [the build script](../../scripts/build-wasm.sh)):

```sh
set -euo pipefail
# Set PREVIEW_VALIDATOR_SERVICE_KEY to the public key printed by the preview's glass node keygen.
python3 - <<'PYTHON'
import json, os
from pathlib import Path
network = json.loads(Path("deploy/pr269-preview/network.json").read_text())
network["validator"] = os.environ["PREVIEW_VALIDATOR_SERVICE_KEY"]
Path("web/client/network.json").write_text(json.dumps(network, indent=2) + "\n")
PYTHON
scripts/build-wasm.sh web/client/pkg
(cd web && npm ci && npm run build)
cargo build --release --locked -p glass-cli --features preview-ln --bin glass --bin preview-ln
release_bin="${CARGO_TARGET_DIR:-target}/release"
python3 deploy/pr269-preview/prepare.py --glass "$release_bin/glass" --preview-ln "$release_bin/preview-ln" \
  web /tmp/pr269-package /opt/glass-gift-preview/release-REVISION
```

The web build places the public MORPS directory at `dist/morps-keys.bin`.
The packager copies the release CLI after checking that it excludes the
test-only mint command. It checks the directory's family key against the wallet's `morps_key` and
renders the node and courier configs with the same pin. The faucet and
Lightning service read that file from the release and the browser fetches
it at `/morps-keys.bin`.

The packager writes the checkout's consensus version to `consensus-version` in
the package. Before activating the site, compare it on the VPS with the running
publisher's, and upgrade the node first if they differ. Each version is read
by its own checked command and must be a number, so a publisher that does not
answer or a package without the file fails the check instead of comparing two
empty values (Bash):

```sh
set -euo pipefail
packaged=$(cat /opt/glass-gift-preview/release-REVISION/consensus-version)
running=$(curl -fsS http://127.0.0.1:17680/status | python3 -c 'import json, sys; print(json.load(sys.stdin)["consensus_version"])')
[[ $packaged =~ ^[0-9]+$ && $running =~ ^[0-9]+$ && $packaged == "$running" ]]
```

Use a fresh output directory. The packaged `preview-ln` reads the rendered
`node.toml` and loads its pinned MORPS keys. It simulates the Signet
Lightning provider. Its `/examples` page issues fixed and amountless
invoices. These and `bob@pay.test` quote a 3-sat routing cap and simulate a
1-sat settled fee. The fixture records the invoices it issues in
`preview-invoices` in its state directory, so an unexpired one is still paid
after a restart, and forgets each an hour after it expires. It does not start on a record file it cannot read
or parse (move the file aside to start empty), and an invoice it cannot record is
not issued: `/examples` answers `503` until writing works again. To check the quote endpoint on isolated loopback services,
run `cargo test --locked -p glass-cli --test lightning -- --exact preview::preview_quotes_three_sats`.

The faucet no longer mints: the network's genesis deposit funds it
(`[genesis_deposit]` in `node.toml`), and block 1 pays the address of the
faucet's wallet. On the VPS, with the release unpacked and before its node
first starts, make the wallet as the faucet's unit would hold it and put its
address in the release's config (Bash):

```sh
set -euo pipefail
release=/opt/glass-gift-preview/release-REVISION
systemctl stop glass-pr269-faucet.service
address=$(systemd-run --quiet --wait --pipe -p DynamicUser=yes -p StateDirectory=glass-pr269-faucet \
  "$release/glass" faucet --config "$release/node.toml" address)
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
VPS, move `/var/lib/glass-pr269-node` and the faucet's state directory aside
and run the command above, which makes the new network's faucet wallet. A
release that keeps the network (the same nonce) moves nothing aside. These
steps have not been run on the VPS.

Install the rendered service units for services being upgraded, reload
systemd, and enable and restart `glass-pr269-courier.service` before activating the
packaged `gift-preview.caddy` site. A wallet-only deploy can leave the courier running
against its installed release. Keep that release until its services have been upgraded.

The public courier listens on port 17691 and opens the existing
`/var/lib/glass-pr269-courier` mailbox directory across releases. The wallet, faucet
and courier take their public courier URL from the same wallet configuration.
After deployment, create a fresh preview wallet and verify its 2,000-coin welcome balance.
