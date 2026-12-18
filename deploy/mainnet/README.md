# Public Bitcoin mainnet launch

The [mainnet workflow](../../.github/workflows/deploy-mainnet.yml) installs
one validator network, its wallet and SDK, courier and encrypted backups,
faucet with GitHub and X sign-in, X names and tips, and withdrawal discovery.
Discovery can stay closed until two independent payout services are ready.
The DA node publishes witness batches
through Bitcoin Core. This template pins MORPS recursive proofs.
**Demo issuance has no
BTC backing. This software is unaudited and for test funds only.** A network
check or a post on X cannot secure a real payout pool against unbacked
issuance. Operators must accept and bound that risk independently.

## One cutover

1. Land the Bitcoin Core backend and launch services on `main`. Complete any
   in-place staging rehearsal on a compatible build before landing the
   version-1 reset. The reset changes network identity even with the same
   staging configuration. Start mainnet with fresh wallets and data directories.
   Before any SSH step, the workflow checks consensus, wallet/backup,
   ledger sidecar, publisher index, bridge store and Lightning log versions.
   A future format bump needs explicit compatibility review and an updated
   release check. A matching number alone cannot identify a network.
2. Mainnet takes over `wallet.shieldedcsv.com` and `faucet.shieldedcsv.com`,
   which today name the Mutinynet wallet's host, 89.167.40.38. Its `Deploy`
   job runs only by hand, so no merge redeploys it, and it is not
   dispatched once the names move. Leave `DEPLOY_HOST` and
   `DEPLOY_HOST_KEY` as they are: a stray dispatch would reach the mainnet
   host by name, but ssh refuses its key, which is not the pinned
   `DEPLOY_HOST_KEY`, and the job's first remote step stops at the mainnet
   files. **Skip both `Deploy/reset_network` and `Deploy
   staging/reset_staging_network`.** Neither starts the Bitcoin network. No
   push runs the mainnet job.
3. Prepare the host, its validator key and the [payout policy](#payout-services).
   To start without providers, select [deferred withdrawals](#deferred-withdrawals)
   for both first start and cutover. Otherwise prepare both services.
   Verify the public values from the exact release offline. Separately
   approve the runner, launch, operator budgets and funding. Lower both names' DNS TTL a day ahead.
4. After launch approval, dispatch **Deploy the Bitcoin mainnet network**
   from `main` with `first_start=true` once, while the names still point at
   the Mutinynet host. Review and authorize the exact artifact on the host
   as described below, then approve the environment. The installer starts and checks every service on
   loopback, then the job's last step, which checks the public origins by
   name over HTTPS, fails: they still answer from the Mutinynet host, and
   Caddy cannot get the new host's certificates before DNS points at it.
   Confirm the installer reached `Public services checked`. Users still
   see the Mutinynet wallet.
5. Point both names' A/AAAA records at the new host. Until cached records
   expire some visitors still reach the Mutinynet wallet; the new host's
   first requests wait for certificates. Then dispatch again with
   `first_start=false` (routine upgrades always do): its public checks must
   pass. For a deferred launch, confirm the log reports withdrawals
   deliberately deferred. For a provider launch before Dec 25 at
   08:00 UTC, confirm the log reports both
   providers ready and withdrawals scheduled. A provider outage during
   a routine upgrade produces a warning and needs investigation. Once
   the window opens, verify both withdrawal routes. No job resets data.
6. The Mutinynet demo networks shut down after launch. Their coins are
   unbacked test coins and do not carry over: no Mutinynet balance appears
   in the mainnet wallet. Announce the shutdown before step 5's DNS change.
   Browser storage stays with the origin, the mainnet app cannot read a
   Mutinynet keyfile, and a wallet created there can replace the stored
   copy, so ask anyone who wants to keep their test wallet to save its file
   first (Hold to backup, then Save wallet file). Do not promise that the
   file or the words restore it at another origin: that needs the
   Mutinynet network still running, its encrypted backups and a compatible
   build. Stop the Mutinynet wallet's services on 89.167.40.38 after the
   DNS change. The staging rehearsal (`dev-wallet.shieldedcsv.com` and
   `dev-faucet.shieldedcsv.com`, on its own host) is not part of this
   shutdown and keeps running; upgrade it with a `Deploy staging` dispatch
   alone.
7. Check the current invocation of `glasscoins-node-mainnet` on the host.
   Confirm the publisher address against the independently controlled DA
   key. The watch-only wallet imports it without a rescan. Only payments
   arriving after import are seen. DA fee funding requires its own approval.
   Confirm publication and subsequent confirmations separately. HTTPS and
   readiness checks establish neither publication nor payment.

The launch uses marker `5c08`, its own fixed nonce, validator sequencing
and 2-second blocks. Witness carriage, the 2–20 sat/vB fee range, target
of three blocks and bump after three blocks are deliberate. Check the
[fee and pruning assumptions](../../docs/architecture.md) before launch.
The validator is also the publisher identity. Wallets derive their identity
from the same [rendered TOML](../glass_coins_mainnet.toml) as the backend
and pin its validator. The workflow checks the native and WASM identities
and the main-chain request family (`scsv1…`) before packaging.

## Campaign and wallet

The campaign launches **December 18, 2026 at 00:00 PT (08:00 UTC)**.
Claims, enrolment capacity and the daily welcome allowance reset at
midnight Pacific each day. The seventh day ends **December 25 at 00:00 PT
(08:00 UTC)**, when Bitcoin and Lightning withdrawals may open.
Pacific time is PST (UTC−8) throughout this one-time window.
The faucet uses `campaign_start_hour_utc = 8`. Check the host and provider
clocks against UTC before launch. First start is a separate manual action.

The campaign does not repeat. The cutoff for account creation is February 1,
2026. The first token pays 800 demo units and subsequent days pay 230.
The inherited enrolment limits allow 300 places on day one and 100 more
each day, so at most 900 of the 1,000 places open in seven days.
The 2-unit welcomes have a 210,000-unit budget. Unused welcome budget
remains available after this one-time campaign. The genesis allocation
of 2,390,000 is a conservative ceiling of 1,000 full weeks plus welcomes.
Late enrolment reduces actual issuance. This allocation sets no BTC budget.

Wallets sign courier requests for the exact HTTPS `/courier` origin and path.
For the single-host launch, keep `[faucet] local_delivery = true` and verify
that `[courier] addr` is a loopback listener reachable from the faucet.
Only the faucet's sealed payment uploads go directly there. Confirm a
welcome and a redemption reach their distinct mailboxes through the public
wallet. If the courier moves off-host, disable local delivery and retest
the proxy path before cutover.
The courier keeps 64-entry mailboxes for seven days in a 1,024 MiB store.
Encrypted backups have a separate 256 MiB cap and a 365-day TTL from upload.
Users need the backup as well as the words. The faucet origin serves
`/faucet`, its two provider callbacks, `/faucet/names`, and the faucet page.
The wallet keeps its own browser origin. The app alone calls the loopback
welcome listener. The faucet holds escrowed X tips in custody.
If the wallet has a different domain from the SDK default, clients must
select the deployed `https://<wallet>/sdk/` source explicitly.

## Environment and host

Restrict the `bitcoin-mainnet` GitHub Environment to reviewed deployments
from `main`. The current self-hosted `zerosync` runner needs Linux, Nix,
Node.js 22, Python 3.9+, Rust and the WASM toolchain. The build uses
public repository variables for the two public names, validator service
key, scan height and OAuth client IDs. Move these out of environment scope.
Only the protected job on a fresh GitHub-hosted runner needs the deployment
host, its host key and a constrained SSH credential. Confirm it can reach
the SSH endpoint and require an independent reviewer before release.
Supply independent values for every role. Never reuse staging, demo or
public test credentials.

| Setting | Meaning |
| --- | --- |
| `MAINNET_DEPLOY_HOST`, `MAINNET_DEPLOY_HOST_KEY` | SSH host and its independently verified known-hosts line |
| `MAINNET_WALLET_HOST`, `MAINNET_FAUCET_HOST` | `wallet.shieldedcsv.com` and `faucet.shieldedcsv.com`, both pointed at the public host at cutover. Staging keeps its own names. |
| Repository variable `MAINNET_WITHDRAWALS` | `providers` (default) or `deferred`. The reviewed release and host policy must agree. The public check reads the mode from the approved archive. |
| `MAINNET_VALIDATOR_SERVICE_KEY` | The validator's public service key (98 hex digits), which `glass node keygen` printed on the host (below) |
| `MAINNET_SCAN_START_HEIGHT` | Positive retained height at or before the first batch, fixed forever after start |
| `MAINNET_GITHUB_CLIENT_ID`, `MAINNET_X_CLIENT_ID` | Dedicated OAuth apps with callbacks at `https://<faucet>/faucet/callback/github` and `https://<faucet>/faucet/callback/x` respectively |
| `MAINNET_MONITOR_SOURCE_IPS` | The [external monitor](#external-monitoring)'s addresses, the staging host's (space-separated IPv4 or IPv6 addresses or networks, never everyone): the only ones Caddy serves the read-only Bitcoin metrics to |
| Environment secret `MAINNET_DEPLOY_SSH_KEY` | Dedicated key for the forced command below |

### Provision the publisher credential on the host

Keep `/etc/glasscoins` root-owned with no group or other write permission.
Create `node-mainnet.env` privately there, root-owned mode 0600, containing
only `GLASS_DA_SECRET=` followed by the publisher's 64 hex digits on one
line. Preserve the exact existing file on an upgrade. Verify the expected
publisher address separately, back up the file encrypted offline, then
create its local integrity pin once as root.

```sh
cd /etc/glasscoins
umask 077
set -C
sha256sum < node-mainnet.env | cut -d' ' -f1 > node-mainnet.env.sha256
```

Both files must be regular, private and single-link. Missing or changed
credentials block installation and node restart. Investigate any mismatch
against the approved backup before recovery. Remove `GLASS_MAINNET_DA_SECRET`
from GitHub and revoke old root deploy access. Treat any previously uploaded
key as exposed and resolve rotation and funds custody before launch.
The validator key stays in its separate host directory.

### Restrict the release account

As a host administrator, install reviewed copies of `ssh-entry.sh` as
`/usr/local/libexec/scsv-ssh-entry` and `receive-release.py` as
`/usr/local/sbin/scsv-mainnet-release`, root-owned mode 0755 under
root-controlled directories. Use Python 3.9+ and executable `/var/tmp`.
Use a dedicated `scsv-deploy` account with a locked password, `/bin/sh`,
a root-owned home and root-managed authorized keys. Prefix its only public
key with `restrict,command="/usr/local/libexec/scsv-ssh-entry"`. Disable
user environment overrides. Apply these sshd settings at the end of the
configuration and validate with `sshd -t` before reloading from a separate
admin session.

```text
Match User scsv-deploy
    AuthenticationMethods publickey
    DisableForwarding yes
    PermitTTY no
    PermitUserRC no
    ForceCommand /usr/local/libexec/scsv-ssh-entry
```

Grant only this no-argument command with `visudo`. Keep the account out of
other privileged groups. Leave sudo environment filtering enabled.

```text
Defaults:scsv-deploy !use_pty
scsv-deploy ALL=(root) NOPASSWD: /usr/local/sbin/scsv-mainnet-release ""
```

Check denial of shell, SCP/SFTP, forwarding, arbitrary commands and
unapproved releases on a disposable host. Keep operator login separate.

The receiver accepts exactly the files it lists, so a release that adds or
drops a file needs the reviewed receiver from that release installed first,
the same way. The release that adds the Bitcoin metrics
(`bitcoin-metrics.py`, `glass-mainnet-metrics.service`) is one: an older
receiver refuses it before installing anything.

### Authorize each build once

Before approving `bitcoin-mainnet`, independently inspect the build
artifact offline as an unprivileged user. Verify the exact main commit,
`release.id`, rendered identity, app, binaries, scripts, site and units
against trusted release inputs. The approved installer runs as root and
the node reads the publisher key. A compromised approved release can
access funds. If provenance or contents cannot be verified, stop.

For a Linux x86-64 launch host with PCLMULQDQ and SSE4.1, select
`accelerated_x86` when dispatching the build. This enables the pinned MORPS
implementation’s carry-less multiplication kernels, which also use SSE4.1,
in the native binary. Both the build host and the destination must
advertise both features on every CPU, along with SSSE3 and SSE3, which the
compiler enables with SSE4.1.
The accelerated artifact’s installer starts with the hardware check from
`require-pclmulqdq.sh`. Review that preamble with the rest of the bundle.
The check runs only when a release is installed. The services do not repeat
it when they start, and an accelerated binary stops with an illegal
instruction on a CPU without all of them. Install a portable release
before resizing, migrating or restoring the host onto different CPUs.
Afterwards is too late: an upgrade runs the installed binary to confirm
the installed network before replacing it, so once that binary cannot run,
a portable release is refused as well. Return the host to CPUs with these
features, then install the portable release.
Leaving the input off builds the portable binary.

Calculate SHA-256 of the raw `release.tar` locally after inspection.
The artifact ZIP hash and a digest copied from CI alone are insufficient.
As root, atomically place a new root-only 0600 `/etc/glasscoins/release.allow`
containing one line with the full lowercase commit, `true` for the first
start or `false` for a redeploy, and the lowercase tar SHA-256, separated
by spaces. Approve the matching environment job. SSH accepts only `install`
with this archive on stdin. The receiver checks the digest before parsing,
then the exact file set and identity, and consumes the authorization before
running the installer. On success it prints `install=first`,
`install=activation` or `install=routine`, the result the installer wrote
to the private stage; the job fails without one and checks the public
origins strictly unless the install was routine. Remove unused approvals if a run is cancelled or
rejected. Inspect `/var/log/scsv-mainnet-install.log` privately on failure.
Every retry needs review and a new authorization. Never repeat first
start if the ledger has already been created.

Use a dedicated Linux host. Install and sync Bitcoin Core 28+ as
`bitcoind.service` using [mainnet-bitcoin.conf](../mainnet-bitcoin.conf).
Check the chain, end of initial sync, pruned height and cookie access for
group `bitcoin`. Retain every block from the scan start for the network's
lifetime. Install systemd, Python 3.9+, Bash, iproute2, curl, Node.js 22 at
`/usr/bin/node`, and Caddy on PATH. Its active `/etc/caddy/Caddyfile` must
import `/etc/caddy/conf.d/*.caddy`. Provide the directory and open the
public HTTPS sites. Keep Core RPC and service listeners private. Check that
`systemctl show caddy -p LimitNOFILE` is at least 65536, as the node, app,
faucet and payout status units set: at 1024, bursts of new wallets ran out.

Provision system users with matching private groups and no interactive
login for `glass-mainnet-node`, `glass-mainnet-faucet`, `glass-mainnet-app`
and `glass-mainnet-status`. Keep `/etc/glasscoins` root-owned and traversable.
Install these host-only files there before the first dispatch.

- `faucet-mainnet.env` (root, 0600) contains nonempty
  `GLASS_FAUCET_GITHUB_SECRET` and `GLASS_FAUCET_X_SECRET` assignments.
  Use one assignment per line. Both providers must be available.
- Optional `app-mainnet.env` (root, 0600) holds dedicated [reporting
  credentials](../../web/README.md#report-an-issue). Without these, reports
  are off. The captcha and its IP list timer are independent.
- `payouts-mainnet.json` (root, 0644) holds public pins and either a
  deferral or provider limits. Verify the pins independently as described below.
  No payout key, LND credential or OAuth secret belongs in Git or this file.
- The validator's key file `/var/lib/glasscoins/mainnet-validator-key/validator.key`
  (`glass-mainnet-node`, 0600, in a directory of its own that the node may
  write) and, beside it on this host, its leaf stores in
  `/var/lib/glasscoins/validator-mainnet` (`glass-mainnet-node`, 0700), as
  `[validator]` in [the config](../glass_coins_mainnet.toml) names them.

The validator signs roots, blocks and receipts with one stateful XMSS
service key ([The validator key](../../docs/consensus.md#the-validator-key)).
Generate it once, on this host, before the first dispatch, with a `glass`
built from the release for this host's system (as for the identity below)
and copied there for the purpose. Keygen builds the eighty subtrees one
after another on one thread, about 100 minutes, and prints the key last, so
run it where a dropped connection does not end it (tmux):

```sh
install -d -m 700 -o glass-mainnet-node -g glass-mainnet-node \
  /var/lib/glasscoins/mainnet-validator-key
GLASS_SERVICE_SEED=$(openssl rand -hex 32) ./glass node keygen \
  --out /var/lib/glasscoins/mainnet-validator-key/validator.key --leaves 0 5242880 \
  --data-dir /var/lib/glasscoins/validator-mainnet
chown -R glass-mainnet-node:glass-mainnet-node \
  /var/lib/glasscoins/mainnet-validator-key /var/lib/glasscoins/validator-mainnet
chmod 700 /var/lib/glasscoins/validator-mainnet
```

It prints `service_key = "<98 hex digits>"` last. Set
`MAINNET_VALIDATOR_SERVICE_KEY` to the digits alone, then delete the copied
binary, and delete the `GLASS_MAINNET_VALIDATOR_SECRET` repository secret if
one was ever set: nothing reads it. The seed exists only in that command's
environment: keep it nowhere. If keygen is interrupted after it wrote the key
file and before it printed the key, that key has signed nothing: delete the
key file and the data directory's `subtree-*` files and run it again.

**Leaf budget.** `--leaves` must be `service_leaves` in the config, and the
network's identity names the key, so its range is the network's lifetime.
The range is whole bottom subtrees of 2^16 leaves, and the duties split it:
roots sign in the first quarter, blocks in the second, receipts in the
second half. One subtree gives blocks 16,384 leaves, about 9.1 hours of
continuous 2-second blocks (a block is made only when sigils are queued).
`service_leaves = [0, 5242880]`, eighty subtrees, gives 1,310,720 blocks,
about 30 days of continuous blocks (the seven-day campaign is 302,400),
1,310,720 attested roots and 2,621,440 receipts. Keygen over forty subtrees
took 50.7 minutes on an Apple M1 Max (release build, one thread, load
average 40 falling to 2), with 90 MiB peak resident memory and three 2.0 MB
subtree caches; eighty are not measured and should take twice as long. The
range may be
changed until the key is generated, `service_leaves` and `--leaves`
together; afterwards a new range is a new key and a new network. When a
duty's quarter or half is used up, that duty stops for good (no more
blocks, roots or receipts).

**The used marker.** Before it first opens the leaf stores the node writes
`validator.key.used` beside the key file; from then on it refuses to start
if any of `roots.leaves`, `blocks.leaves` and `receipts.leaves` is missing,
rather than create a store that would sign used leaves again. The marker
holds nothing secret and belongs with the key file: never move one without
the other. A refusal means the stores must be put back as they were (a
directory moved back, a disk remounted); never delete the marker to get
past it, unless the key is being retired. It does not catch a
leaf store rolled back to an older snapshot, which has all three files:
never restore one.

**The block check.** After it has caught up with Bitcoin at startup and
before it sequences, the node refuses to start if `blocks.leaves` has no
record of the last block the ledger holds: the store is behind the chain,
lost or restored from an older copy, and signing from it would reuse
leaves. Put back the store that signed; never work around it. It does not
catch blocks signed but not yet published when a copy was taken, the root
and receipt stores, or the key file running on two hosts.

Before every install, and before every start of the node (its unit's
`ExecStartPre`, a plain restart included), the key file is checked against
the config's service key, its owner and mode, and the leaf stores, all
three once the marker exists (deploy/check-validator-key.py); nothing is
changed or started otherwise. No deploy makes, copies or replaces either.
Never copy the key file, alone or with its leaf stores, to another machine,
never back it up to restore elsewhere, and never put the seed, the key file
or a leaf store in Git, a GitHub secret or `node-mainnet.env`: two signers
of one key, or a leaf store older than the last signature, let anyone forge
under it. The staging rehearsal has its own placeholder key, key file and
leaf stores on its own host; never reuse them here.

To derive the identity offline, set the public rendering variables in a
clean build of the combined release. Use a temporary copy of the wallet
settings. Compare the resulting ID privately with both operators.

```sh
python3 deploy/mainnet/check-baseline.py
cargo build --release --locked -p glass-cli
stage=$(mktemp -d)
cp web/client/network.json "$stage/network.json"
python3 deploy/mainnet/render.py "$stage" "$stage/network.json" "$(git rev-parse --short HEAD)"
python3 deploy/morps-release.py build target/release/glass "$stage/glass_coins_mainnet.toml" "$stage" > "$stage/network-id"
```

The release helper generates the public MORPS directory locally and checks
its family against the node and wallet pins. The host installs the same
public file from the app archive at `/etc/glasscoins/morps-keys.bin`.
Update the root-owned release receiver to accept `morps-release.py` before
dispatch. The wallet, SDK, faucet, bridge follower and Lightning wallet
must all use the pinned family. Check both providers with real proofs and
verify rejection of malformed proofs before approving payouts. Changing the
family changes the network ID. An installed directory mismatch stops a
deploy and requires investigation.

## Payout services

The DA node keeps `[bridge] enable = false`. It refuses a funded
`payout_secret`, and recording-only mode could consume a coin without
paying BTC. The bundled `glass lightning` refuses mainnet too. **This
release includes no mainnet payout signer.** The default `providers` mode
requires both services before ledger creation. A staging binary or recording
bridge cannot satisfy the checks. A failed provider check never selects
deferred mode automatically.

### Deferred withdrawals

1. Set the repository variable `MAINNET_WITHDRAWALS=deferred` before building
   and keep it through cutover. Pin the independently verified release network
   in `/etc/glasscoins/payouts-mainnet.json` with exactly these two fields.

   ```json
   {"network_id":"<native network ID>","withdrawals":"deferred"}
   ```

2. Verify the reviewed archive's `site.caddy` begins with
   `# withdrawals=deferred`. The wallet keeps its original `/bridge` URL.
   Caddy returns uncached HTTP 200 with `{"withdrawals":"deferred"}` for
   `/bridge/status` and 503 for all other bridge and Lightning routes.
   There are no public provider proxies, even during a service restart.
   Check both statuses after cutover. The clock alone cannot enable payouts.
3. Keep the original scan range available in Core for the future follower.
   Retain the installed network record, faucet wallet, ledger, courier,
   campaign and names state, and validator key and leaf stores in place.
   Verify the release can reopen a launch wallet and restore its encrypted
   backup. Keep the wallet and faucet origins, network identity, MORPS family,
   validator, keyfile and backup formats fixed.
4. Before activation, reconcile the follower against the original ledger
   from the pinned scan height. Verify the recorded genesis amount and
   recipient. Rehearse both providers and recovery in isolation. Review
   combined host capacity and obtain distinct funding and activation approvals.
   Use the full policy below **plus** `genesis_recipient` from the third line
   of `/etc/glasscoins/network-mainnet`. Never prepare another faucet wallet.
5. Build with `MAINNET_WITHDRAWALS=providers` and `first_start=false`.
   Review the new archive, then install the matching host policy and authorize
   the upgrade. Activation checks both providers before stopping services.
   The [receiver](#restrict-the-release-account) reports the install as an
   activation, and the job's public check is then as strict as a first
   start's. The job fails without that report: install the reviewed receiver
   from this release before any dispatch of it. The original network resumes
   without a new permit. Verify discovery on
   both sides of the time gate with a simulated clock and recheck an existing
   browser wallet. The earliest opening remains Dec 25 at 08:00 UTC.
   Activation after that instant can open payouts immediately.

Keep the installed app's `withdrawals` file with its release. The status
service checks it against the host policy on every start. The installer
writes root record `/etc/glasscoins/payouts-mainnet-mode` at first start
and after each Caddy reload, and reads the installed mode from its first
line. Until it says `providers`, a provider release is checked as an
activation, and a deferred release may repair a failed activation while the
installed site is still deferred. A completed activation adds its release
commit as a second line, so re-dispatching that release, for example after
its public check failed, repeats the strict checks; any other provider
release is routine and drops the line. The installer replaces the site
whole and syncs it before reloading Caddy. A deferred release needs the
installed site to be absent or to begin `# withdrawals=deferred`. Any other
site may have exposed provider routes: inspect it before any deferred
release. A site from a release before the mode line, without
the record, counts as activated if it proxies both providers; the installer
records that before replacing it. After
activation, pause new payouts at the providers while retaining claim and
refund routes. The installer refuses to switch back to deferred mode.

### Provider checks

Operators must independently supply both compatible services, including
dedicated funds, persistent state and recovery.

Expose only the following private HTTP listeners on the launch host, via
authenticated private forwarding if operators run elsewhere. Each must
support `GET /health` returning `200 OK` with body `OK` and `GET /status`
before activation, including before the withdrawal window. Provision the
standing request offline against the agreed network. Health before opening
means ready for the agreed schedule. Providers must enforce dates, limits,
independent admission and available funds themselves, including when a
caller bypasses the wallet or reuses a previous status.

- **Bitcoin bridge, `127.0.0.3:9560`.** Implement the [bridge
  API](../../API.md#bridge) including signed acknowledgements, claim
  recovery, post tokens and broadcast payouts. Verify against this ledger
  and its validator, including the carrier's Bitcoin confirmations. Its
  `/status` must report the validator's service key as `receipt_key` (98
  hex digits); a bridge built for a 32-byte validator key is refused. Keep
  claims, issuance records and the gate signing key together across restarts.
  The launch policy uses depth 1, native P2WPKH/P2WSH/P2TR, positive fees
  and 800–20,000 sats. Check posts directly at
  `https://publish.x.com/oembed`, requiring the wallet code and
  `@ShieldedCSV`. Issue eight tokens per qualifying post under the
  `mainnet-1` epoch and `https://<wallet>/bridge` issuer. No stand-in is
  deployed. In addition to the normal status fields require
  `network_id`, `budget_sats`, `payouts = "broadcast"`, the pinned
  mainnet funding `address`, `gate.oembed` and the public
  `https://<wallet>/lightning` URL.
- **Lightning service, `127.0.0.3:9575`.** Implement the [Lightning
  API](../../API.md#lightning-payout-service) with a separate payout wallet,
  log, refunds and dedicated synced mainnet LND. Verify outbound liquidity,
  retained payment history, restricted macaroon and TLS trust on its host.
  The service accepts 100–20,000 sats, with a routing cap of 10 sats and
  a 600-second retry window. Require `network = "bitcoin"`,
  `daily_sats = 500000` and `budget_sats` in its status. Check the
  amountless, signed, identity-bearing `scsv1…` request against this
  network and its public courier. Pin its address, mailbox and signed
  account `identity` from `GlassWallet.parse_request`: a payout coin pays
  an address derived from that identity and the payment's note, so a
  request re-signed under another identity is refused. The service may
  re-sign the same request.
  Lightning uses an ordinary Glass payment and no post token. Operator
  policy must account for preconfirmation risk.

Both providers must report `opens = "2026-12-25"` for date-based clients
and `opens_at = "2026-12-25T08:00:00Z"` for the exact first instant.
Set the same values in `/etc/glasscoins/payouts-mainnet.json`. Activation
rejects missing or mismatched times. Verify that each provider independently
rejects new withdrawals before that instant, including direct requests.
Before opening, healthy providers give a public bridge response with
only `bridge`, `gate` and `opens_at`, and Lightning returns HTTP 503.
This allows claim recovery while withholding new withdrawal terms.
Only a healthy pair advertises the scheduled opening. If either provider
fails its checks, the schedule disappears and activation fails.
Test both sides of the boundary with a simulated clock before activation.

Use the following shape for the host policy. Replace every placeholder,
including the two positive integer **total** budgets in sats. Do not infer
them from the faucet. The optional `closes` is an inclusive UTC day and
must match both services. Omitting it leaves no scheduled end. The operator
must decide how to close admission and finish outstanding claims and refunds
when funds run low.

```json
{
  "network_id": "<native network ID>",
  "bridge": "<x-only acknowledgement public key>",
  "gate_key": "<compressed P-384 X post gate public key>",
  "address": "<dedicated bc1 payout funding address>",
  "lightning_recipient": "<standing request address>",
  "lightning_mailbox": "<standing request mailbox>",
  "lightning_identity": "<standing request identity>",
  "bitcoin_budget_sats": 0,
  "lightning_budget_sats": 0,
  "opens": "2026-12-25",
  "opens_at": "2026-12-25T08:00:00Z",
  "epoch": "mainnet-1"
}
```

The zero placeholders are refused. IDs and key pins are lowercase hex.
The [status service](payouts.mjs) checks the installed SDK, both providers
and their reported policies before activation and on each discovery.
Activation requires both providers. A routine upgrade checks the SDK and
policy, and proceeds while a provider is down or paused: discovery then
answers Lightning with 503 and the bridge with `{}`, or with only its key
and post gate while those still match the pins, so a spent coin can
recover its gate tokens. The public site routes only the wallet API paths.
A bad provider closes both routes to new spending. Existing claim, token
and payout lookups stay routed independently. Health and status are operator assertions. They
cannot prove reserves, gate enforcement, signing or settlement.

## External monitoring

The [Caddy site](site.caddy) exposes the public health checks and explorer
API over HTTPS while the node listens on loopback. bitcoind's RPC stays on
the loopback too: the external monitor reads Bitcoin through
`glass-mainnet-metrics.service` ([bitcoin-metrics.py](bitcoin-metrics.py)),
which asks bitcoind a fixed set of read-only questions with its cookie on
`127.0.0.3:9580`. Caddy forwards `/monitor/bitcoin` to it from the
addresses in `MAINNET_MONITOR_SOURCE_IPS` only, answering 404 to every
other. The deploy checks that its runner gets that 404. See
[Bitcoin metrics](../mainnet-monitor/README.md#bitcoin-metrics). Changes to the monitor
on `main` deploy its timer to the staging host after the one-time setup in
the [monitor deployment guide][monitor-guide]. The node release adds
`publication` to the explorer's `/status`, which enables the validator and
unconfirmed-block checks.

The metrics count the DA balance at the publisher's address, which the
node writes at each start to `/run/glasscoins-node-mainnet/publisher-address`
(`[publisher] address_file`; the address alone, which is public). The node
unit keeps that runtime directory across restarts, so the address stays
readable while the node is down. If a start cannot write it, its journal
says so and the node runs on. The metrics then keep using the address an
earlier start wrote, which is still the publisher's: the key is pinned.
The monitor's `balance` check reports the address as missing only when no
earlier start left one (a reboot clears the directory, for one), until a
start writes it.

When the monitor is present, the [wallet build tests](../tests/test_mainnet_wallet.py)
check its example settings against the rendered wallet and Caddy routes.

[monitor-guide]: ../mainnet-monitor/README.md#deploy-on-merge

## Recovery and verification

The node lives under `/var/lib/glasscoins/node-mainnet`, including its
signed publisher log, ledger and courier. The faucet and names data live
under `/var/lib/glass-mainnet-faucet`. Keep the wallet, ledger, queues,
backups, and each names registry's `names.json`, `used.bin` and `escrow/`
together. Retain the installed configuration, node credentials and root
record `/etc/glasscoins/network-mainnet` of the network ID, genesis amount
and faucet address, and `/etc/glasscoins/payouts-mainnet-mode`. The validator's key file, its used marker and its
leaf stores stay on this host as they are: a lost leaf store cannot be restored from a backup,
since an older one would sign its used leaves again; lost, this network's
validator signs no more. Block 1 binds that address to its issuance. Keep the
faucet wallet directory's `welcomed.json` and, until the campaign ends,
its `tokens.key`, `issued.json` and `spent.json` with the wallet: an empty
spent or issuance record would pay redeemed tokens or enrol accounts
again. The faucet writes `welcomed.json` at its first start and the
window's records, then `tokens.key`, when the window opens. The faucet
itself refuses only records holding entries without `tokens.key`; it makes
any other missing file afresh, as the shared faucet must for earlier
staging layouts. So the faucet's unit runs
[check-faucet-records.py](check-faucet-records.py) as root before every
start, a plain restart included, and the installer runs it before an
upgrade. Until the campaign ends it refuses `tokens.key` without both
records, `spent.json` without `issued.json`, and, once the root marker
`/etc/glasscoins/faucet-mainnet-campaign` exists, any of the three missing
or a missing `welcomed.json`. The check writes that marker when it first
sees all three. It outlives a restore of the faucet's directory, so a
restore that lost all three is refused too. A window that opened at the
campaign's start day while the faucet ran, before any later start or
install saw its records, has no marker yet: after a restore, check that all
three are there before starting the faucet. The node
consumes its one-use permit when its first checkpoint is durable. An
upgrade verifies the original wallet,
identity, directories, deposit, scan origin and keys before replacement.
The faucet's campaign schedule (`campaign_start`, `campaign_start_hour_utc`,
`campaign_days`, `campaign_repeat`) is fixed once installed: the faucet deletes records that
are not for the window the schedule gives, so an upgrade that changes it is
refused.
A partial install or exit 65, 66, 77 or 78 needs operator inspection.
Preserve pending signed state. Never reissue a permit, start with an empty
directory, or roll back a signed log. If an upgrade fails after activation,
inspect the installed release and journal before retrying. The job restores
a rejected Caddy file but does not automatically roll back service state.

Test the release locally with `python3 -m unittest discover -s deploy/tests`,
`scripts/build-wasm.sh web/client/pkg` and
`node --test deploy/mainnet/payouts.test.mjs`. After separately authorized
deployment, verify both public origins, the names login return, a fresh
wallet, welcome, backup and restore, confirmation and expected discovery
mode. Verify the gate and payout/refund reconciliation with the operators
when activating providers. Live spending needs separate approval.
