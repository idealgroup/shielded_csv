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
python3 deploy/pr269-preview/prepare.py web /tmp/pr269-package /opt/glass-gift-preview/release-REVISION
```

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

Use a fresh output directory. On Linux, build the Lightning fixture from the same
checkout and install the test executable in the package (Bash and Python 3):

```sh
set -euo pipefail
fixture=$(cargo test --locked -p glass-cli --test lightning --no-run --message-format=json |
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
run `cargo test --locked -p glass-cli --test lightning -- --exact preview::preview_quotes_three_sats`.

Include the matching Linux `glass` binary alongside `preview-ln`. Install the rendered service units for services being upgraded, reload
systemd, and enable and restart `glass-pr269-courier.service` before activating the
packaged `gift-preview.caddy` site. A wallet-only deploy can leave the courier running
against its installed release. Keep that release until its services have been upgraded.

The public courier listens on port 17691 and opens the existing
`/var/lib/glass-pr269-courier` mailbox directory across releases. The wallet, faucet
and courier take their public courier URL from the same wallet configuration.
After deployment, create a fresh preview wallet and verify its 2,000-coin welcome balance.
