# Public Bitcoin mainnet launch

Build and deploy are separate manual dispatches on a frozen `main` in the
original repository (ID `1179041667`, `idealgroup/shielded_csv`), which
has been public since launch. The workflows identify it by that numeric
ID, never by name or visibility. The build publishes an
artifact for offline review. Installation requires a second dispatch and
a one-use host approval for the exact reviewed bytes. **Launch is on hold
pending operator authorization and infrastructure verification.**

The release includes one validator network, its wallet and SDK, courier
and encrypted backups, faucet with GitHub and X sign-in, X names and tips,
and withdrawal discovery. The DA node publishes witness batches through
Bitcoin Core. This template pins MORPS recursive proofs.

**Demo issuance has no
BTC backing. This software is unaudited and for test funds only.** A network
check or a post on X cannot secure a real payout pool against unbacked
issuance. Operators must accept and bound that risk independently.

## Launch sequence

1. Land the coordinated version-1 format reset before freezing the reviewed
   full commit on protected `main`. Both workflows enforce the consensus,
   wallet keyfile, ledger sidecar, publisher index, bridge and Lightning
   format baseline before proceeding. The repository is public, so
   [each run's logs and artifact are readable outside the team](#what-a-public-repository-exposes);
   who may release is unchanged. Confirm the release builder and
   Environment settings below,
   host receiver version, validator state, budgets and independent host
   admin access. These are operator decisions. A passing build grants no
   authority to install, sign, spend or publish.
2. DNS for both public names already points to the new VPS. Confirm the
   existing HTTPS maintenance service on **both** names and the dedicated
   [Caddy include](#maintenance-ingress) with its owner. Preserve that
   service throughout private first start. Keep the legacy demo and
   staging dispatches separate. Neither reset workflow starts this network.
3. Set `MAINNET_WITHDRAWALS=deferred` and the matching host policy.
   [Build, review, approve and install](#authorize-each-build-once) with
   `first_start=true`. This authorizes first ledger creation once. Require
   local readiness, the receiver's first-start result, and HTTP 503 at both
   public roots before and after installation. A failed check leaves the
   launch on hold. Inspect partial creation privately before any retry.
4. Keep the same frozen SHA, configuration, build profile and deferred
   withdrawal setting. With `first_start=false`, **build a new artifact**.
   Repeat the offline review, host approval and deploy dispatch for that
   artifact. Cutover makes the candidate available for external acceptance.
   Require both origins, wallet/network identity, public services, closed
   withdrawal discovery and the outsider metrics 404 to pass. A failed
   cutover restores maintenance. Inspect the installed ledger and ingress
   state before a new cutover review. Keep DNS pointed at the VPS.
5. Shut down the old Mutinynet demo separately. Give users time to save any
   test wallets before using their browser wallets at the same origin
   (Hold to backup, then Save wallet file). Mutinynet balances do not
   transfer. Recovery at another origin depends on the old network, its
   encrypted backups and a compatible build. The rehearsal at
   `dev-wallet.shieldedcsv.com` and `dev-faucet.shieldedcsv.com` stays
   independent.
6. Confirm the node's current publisher address against the independently
   controlled DA key. Its watch-only import skips a rescan. Fund it only
   after import and separate budget approval. Verify publication and
   confirmations independently. Withdrawals require a later
   [provider activation](#deferred-withdrawals).

The launch uses marker `5c08`, its own fixed nonce, validator sequencing
and 2-second blocks. Witness carriage, the 1–20 sat/vB fee range, target
of three blocks and bump after three blocks are deliberate, as is the
300-second flush interval: batches are posted at most every five minutes,
since each pays a fixed commit-and-reveal overhead and Bitcoin blocks are
about ten minutes apart. Check the
[fee and pruning assumptions](../../docs/architecture.md) before launch.
The validator is also the publisher identity. Wallets derive their identity
from the same [rendered TOML](../glass_coins_mainnet.toml) as the backend
and pin its validator. The workflow checks the native and WASM identities
and the main-chain request family (`scsv1…`) before packaging.

## Campaign and wallet

The configured campaign window starts **December 18, 2026 at 00:00 PT (08:00 UTC)**.
Claims, enrolment capacity and the daily welcome allowance reset at
midnight Pacific each day. The seventh day ends **December 25 at 00:00 PT
(08:00 UTC)**, when Bitcoin and Lightning withdrawals may open.
Pacific time is PST (UTC−8) throughout this one-time window.
The faucet uses `campaign_start_hour_utc = 8`. Check the host and provider
clocks against UTC before launch. First start is a separate manual action.

The campaign does not repeat. The cutoff for account creation is February 1,
2026. The first token pays 800 demo units. Daily claims are off
(`daily_claims = false`): the 230 a day's token would pay is not paid, and
day tokens are refused unspent
([pausing daily claims](../../docs/wallet.md#faucet)).
The inherited enrolment limits allow 300 places on day one and 100 more
each day, so at most 900 of the 1,000 places open in seven days.
The 2-unit welcomes had a 210,000-unit budget during the campaign and end
with it: `welcome_budget = 0`, so that no coins are handed out while coins
can be withdrawn. The genesis allocation of 2,390,000 is a conservative
ceiling of 1,000 full weeks plus that welcome budget.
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

Use the original repository's numeric ID and the solo operator's
numeric GitHub user ID. The build and deploy jobs check the repository, dispatch actor,
`refs/heads/main` and first attempt before requesting a runner. Protect
`main`, release workflow code and repository settings against unauthorized
changes. In the `bitcoin-mainnet` Environment choose **Selected branches
and tags**, allow the branch `main` only, and add no tag pattern. Store
the SSH credential only in that Environment. Finish the offline review before issuing the deploy dispatch. [Environment protection rules](https://docs.github.com/en/actions/reference/workflows-and-actions/deployments-and-environments)

The build runs on a fresh standard GitHub-hosted `ubuntu-24.04` x64 VM.
Before checkout it checks the hosting environment, OS and architecture.
Build and rehearsal use the same tool setup. It installs
Rust from `rust-toolchain.toml` with its WASM target, Nix 2.35.6 and
Node 22.23.5. Both start without an Actions dependency cache.
[Hosted build tool setup](../../.github/actions/mainnet-build-tools/action.yml)

GitHub allocates that label 4 vCPUs, 16 GB RAM and 14 GB SSD in a public
repository, and does not bill standard hosted runners there. The
repository was private, with 2 vCPUs and 8 GB RAM, when the launch builds
and the capacity rehearsal ran, so their measurements come from the smaller
runner and have not been repeated on the larger one. Keep the organization's
**$0 spending cap** in force. If the standard runner lacks capacity, keep
the release on hold. [Standard hosted runner
specifications](https://docs.github.com/en/actions/reference/runners/github-hosted-runners#standard-github-hosted-runners-for-public-repositories)

Before accepting a production build, require a successful
[build-only capacity rehearsal](../../.github/workflows/mainnet-build-fit.yml)
on the reviewed main revision, with the same `accelerated_x86` setting.
Run it after the rehearsal workflow is on the default branch. Only the
configured operator may dispatch it from main in the original
repository. The rehearsal uses synthetic public values and the
release toolchain to
compile the native CLI and both WASM modules, build the wallet and SDK,
package the tar, and check the receiver's file list and public sidecars.
The synthetic archive stays on the runner. Only the production workflow
can supply an artifact to the manual deploy. The rehearsal can exercise
packaging before the version-1 reset lands.

Review the run's image and architecture, elapsed time, peak observed RAM
use, minimum available RAM and free disk on each measured filesystem.
The job has a 60-minute ceiling including setup. Account for the cold
toolchain and dependency downloads, and allow time and storage for the
artifact upload in the production build. A timed-out,
cancelled or failed run, or missing measurements, leaves hosted fit
unverified. Repeat the rehearsal when a toolchain, runner image or build
profile change calls the previous measurement into question.

Run the read-only settings check as the solo operator before a release and
after any repository rename. It compares the repository ID, your
authenticated user ID and the configured `MAINNET_OPERATOR_ID`, and checks
the Environment's main-only branch policy. It needs read access to
repository metadata, Actions variables and the Environment. Keep this
operator access outside both workflows. The production build has no deploy
Environment. Installation runs in a separate fresh hosted VM.

```sh
python3 deploy/mainnet/check-release-settings.py idealgroup/shielded_csv
```

| Setting | Meaning |
| --- | --- |
| Repository variable `MAINNET_OPERATOR_ID` | Trusted dispatcher's numeric GitHub user ID. A missing or different ID prevents both jobs from starting. |
| Repository variable `MAINNET_WITHDRAWALS` | Set explicitly to `deferred` through private start and cutover. Use `providers` only for separately approved activation and subsequent provider releases. |
| Repository variables `MAINNET_WALLET_HOST`, `MAINNET_FAUCET_HOST` | `wallet.shieldedcsv.com` and `faucet.shieldedcsv.com`, already on the HTTPS maintenance VPS. |
| Repository variable `MAINNET_MONITOR_SOURCE_IPS` | Space-separated IPv4 or IPv6 addresses or networks for the independent monitor. Restrict these to its verified source addresses. |
| Repository variable `MAINNET_VALIDATOR_SERVICE_KEY` | The validator's public service key (98 hex digits) from independent verification on the host. |
| Repository variable `MAINNET_SCAN_START_HEIGHT` | Positive retained height at or before the first batch, fixed for the lifetime of this network. |
| Repository variables `MAINNET_GITHUB_CLIENT_ID`, `MAINNET_X_CLIENT_ID` | Dedicated OAuth apps with callbacks at `https://<faucet>/faucet/callback/github` and `https://<faucet>/faucet/callback/x`. |
| Environment variables `MAINNET_DEPLOY_HOST`, `MAINNET_DEPLOY_HOST_KEY` | SSH host and its independently verified known-hosts line. |
| Environment secret `MAINNET_DEPLOY_SSH_KEY` | Dedicated release account key for the forced command below. |

Keep operator administration separate from Actions. Supply independent
credentials for mainnet, staging and demo.

### What a public repository exposes

Anyone can read the logs and summary of every build, rehearsal and deploy
run, and anyone signed in to GitHub can download the build artifact during
its one day of retention.
The workflows are written for that:

- The build and the rehearsal use no secret. The artifact holds the native
  binary, the web app and SDK, the rendered node configuration and Caddy
  site, service units and install scripts, all built from this repository
  and from repository variables.
- Repository and Environment variables appear in logs and in the release:
  the wallet, faucet and SSH host names, the pinned SSH host key, the
  OAuth client IDs, the validator's public service key and
  `MAINNET_MONITOR_SOURCE_IPS`. None is a credential. Never put a secret in
  a variable.
- The only secret is `MAINNET_DEPLOY_SSH_KEY`, in the `bitcoin-mainnet`
  Environment. The deploy job writes it to a mode-0700 directory and never
  prints it. The key reaches a forced command that installs only a release
  the host has approved.

Reading a run grants no way to start one. All three workflows run on
`workflow_dispatch` alone, which needs write access to this repository. A
pull request from a fork cannot dispatch them, and a workflow in a fork
has another repository ID, no `MAINNET_OPERATOR_ID` and no access to this
Environment or its secret. A branch here other than `main` fails the job
condition. Someone with write access could dispatch a branch whose copy
of a workflow drops that condition, which is why the secret sits behind
the Environment's branch policy and the deploy accepts only a build run
from `main`: such a run reaches no credential and installs nothing.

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
root-controlled directories. Use Python 3.10+ and executable `/var/tmp`.
Use a dedicated `scsv-deploy` account with a locked password, `/bin/sh`,
a root-owned home and root-managed authorized keys. Prefix its only public
key with `restrict,command="/usr/local/libexec/scsv-ssh-entry"`. Disable
user environment overrides. Keep the dedicated public key in
`/etc/ssh/scsv-deploy.authorized_keys`, root-owned and readable by the
account. Verify the SSH host key through a trusted admin connection and
compare it with a previously verified pin. Append these settings to the end
of the SSH server configuration. Validate with `sshd -t` before reloading
and verify a fresh admin login from a separate session.

```text
Match User scsv-deploy
    AuthenticationMethods publickey
    AuthorizedKeysFile /etc/ssh/scsv-deploy.authorized_keys
    PasswordAuthentication no
    KbdInteractiveAuthentication no
    DisableForwarding yes
    PermitTunnel no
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

### Authorize each build once

1. Dispatch [Build the Bitcoin mainnet release](../../.github/workflows/build-mainnet.yml)
   from the frozen main tip with the intended `first_start` value, and
   `web_only` on only for a [web-only release](#web-only-releases). The
   build refuses both together. Leave
   `accelerated_x86` off for portable builds. Enable it only if **every**
   builder and target CPU supports PCLMULQDQ, SSE4.1, SSSE3 and SSE3.
   Build and install check CPU support. Install a portable release before
   moving to different CPUs. An upgrade executes the old binary to verify
   the installed network.
2. Wait for a successful first attempt. Record the full commit, mode
   (`true`, `false` or `web`),
   build run ID, artifact ID and raw `release.tar` SHA-256 from its
   summary. Verify that the successful first-attempt build used the
   standard GitHub-hosted `ubuntu-24.04` x64 runner. Download the exact
   artifact by ID. It expires after one day.
   On a trusted machine, as an unprivileged user, inspect the release
   offline against trusted source and public configuration. Verify
   `release.id`, native and wallet network IDs, MORPS family and wallet
   sidecars, binaries, scripts, Caddy policy, metrics and systemd units.
   Check the CPU guard in accelerated packages. The installer runs as root.
   Calculate `shasum -a 256 release.tar` locally and compare with the
   summary. The outer artifact ZIP has a different digest.
3. After explicit approval for that release, use the independent admin
   session to create root-owned mode 0600 `/etc/glasscoins/release.allow`
   atomically without overwriting any existing approval. Its single line
   contains the full lowercase commit, the literal mode (`true` for a
   first start, `false` for a full upgrade, `web` for a web-only release),
   and the locally computed lowercase raw tar SHA-256, separated by spaces. Only
   the host admin may write it.
4. Manually dispatch [Deploy the Bitcoin mainnet network](../../.github/workflows/deploy-mainnet.yml)
   at the same frozen tip with `build_run_id`, `artifact_id`, the locally
   computed `release_sha256` and matching `first_start` and `web_only`. The deploy checks
   the completed build and artifact by ID, both repository IDs, actor,
   workflow, event, branch, attempt, SHA, artifact ownership and expiry.
   It verifies the raw bytes, release identity, network and sidecars and
   withdrawal policy. It rechecks the live main tip immediately before
   opening the pinned SSH connection. There is no rebuild during install.

The forced SSH command accepts only the reviewed receiver's framed
`install` request. The receiver checks the digest before parsing the tar,
verifies the exact file set and release identity, and consumes approval
before installation. Approvals name the mode `true`, `false` or `web`.
For first start and cutover it waits for external
acceptance within the same session. Keep the reviewed receiver in sync
with the build
(including `ingress.sh`, the Bitcoin metrics service and the two
[flood protection](#flood-protection) files): a receiver refuses a release
that holds a file it does not list, so install the new one first.

If a release expires, changes, is cancelled, fails, or is retried, cancel
any pending deploy and inspect the host privately. As host admin remove
any **matching unused** `release.allow` before creating another approval.
A consumed approval cannot be replayed. Require a fresh build, offline
review and one-use approval. Never repeat first start on an initialized
ledger. Check `/var/log/scsv-mainnet-install.log` for the installation
result before choosing a recovery action.

### Web-only releases

Use a web-only release when the change since the installed release touches
only the browser wallet's static files, the ones the build writes to
`dist` (pages, scripts, styles and the wallet and SDK WebAssembly).
Build and deploy with `web_only` on and `first_start` off, and approve the
mode `web`. The archive is the same complete release as any other.

The installer replaces `/opt/glass-mainnet/app/dist` alone and stops,
restarts or reloads no service, Caddy included: the app reads `dist` from
disk on each request, and its working directory stays in place. Before
changing anything it requires an installed network whose ingress record
is `public` (or, on a host from before the record, the legacy public
site), the staged network ID equal to the installed record's and to the
installed binary's, and the app's MORPS key file equal to the installed
one, checked by the installed binary. It then refuses, with "This release
changes more than web files. Install it as a routine release.", any
difference outside `dist`: the Caddy site, its global options and unit
drop-in ([Flood protection](#flood-protection)), the config (with the installed
faucet recipient filled in), each service and timer unit, the scripts in
`/usr/local/lib/glass-mainnet`, `payouts.mjs`, the app's `withdrawals` mode, and
everything else the app archive holds (server, handlers, `node_modules`,
package files). `node_modules` is compared byte for byte: the app's three
production packages are plain JavaScript with no install scripts or
platform builds, so two builds from one lockfile agree, and a build whose
npm writes them differently is refused like any other difference. A
config change, such as a faucet setting, therefore needs a routine release
first. Earlier SDK builds are kept as in any release, and the new SDK
module must pass `payouts.mjs --check upgrade`, as in a routine release.
The new `dist` is flushed to disk and takes the old one's place in one
atomic directory exchange. If the app does not then serve the new
`network.json` within ten seconds, the directories are exchanged back and
the install fails with the previous files in service. `network.json`
carries the build's short commit, so the check tells the new files from
the old ones; for a rebuild of the installed commit it shows only that the
app answers. An installer stopped between the exchange and the check
leaves the new, approved `dist` in service without its SDK build recorded:
approve and install the same release again.
The receiver reports `install=web`, and the deploy runs the routine public
check, which compares the served `network.json`, MORPS keys and SDK
manifest with the build's.

The native binary is not compared as a gate, since the build is not
guaranteed to be bit-reproducible, and it is never installed: the install
log notes whether it matched the installed one. The reviewer is
responsible for the Rust side being unchanged; the WebAssembly in `dist`
is a web file. `glass-mainnet-payouts` loads the SDK module named by
`dist/sdk/manifest.json` when it starts and keeps it until its next
restart, so it moves to the new module, already checked, only then. Pages open before the
release may still ask for the previous build's hashed assets, exactly as
after a routine release. The host's receiver must know the `web` mode,
which an older receiver refuses: install the reviewed receiver from a
release that has it before the first `web` approval.

### Maintenance ingress

Before first start the host administrator and Caddy owner must verify that
the existing maintenance vhost is the sole owner of both names. Under
`/etc/caddy/Caddyfile` use one standalone
`import /etc/caddy/conf.d/*.caddy`. Caddy loads its configuration one
way only: its systemd unit reading these files on disk, at start or on
`systemctl reload caddy`. The installer never loads a configuration itself.
Disable startup with `--resume`, which can restore an autosaved
configuration instead. Verify that `systemd-run` can arm a transient timer.
Use the dedicated, root-owned regular
file `/etc/caddy/conf.d/glass-mainnet.caddy` with one link and no
group or other write permission. Its reviewed private contents for these
origins follow. Indent the response line by one tab.

```caddyfile
wallet.shieldedcsv.com, faucet.shieldedcsv.com {
	respond "Maintenance" 503
}
```

The installer adds one more file there,
`00-glass-mainnet-global.caddy`, with Caddy's global options
([Flood protection](#flood-protection)). Caddy accepts global options only
as the first block it reads, so its name sorts before every site, and
neither the Caddyfile nor another file in the directory may hold a global
block of its own. It is independent of maintenance: a first start installs
it before its last maintenance check, the cutover and its rollback leave it
alone, and a routine release replaces it together with the site. If Caddy
refuses either, both previous files are restored.

Reconcile any other or differently named maintenance vhost **with its
owner** before release. Confirm both public HTTPS roots still return 503.
Keep other sites intact.

The first installer reloads Caddy and checks both roots return 503 before
starting the listeners, and leaves the include in place. Its ingress record
at `/etc/glasscoins/ingress-mainnet` holds the state, commit and the
SHA-256 of the staged Caddy site, rendered config and installer script
(which differs between the portable and accelerated build profiles). A
cutover requires all of them to match. The record's states are `starting`
(first start under way), `private` (maintenance, ready for cutover),
`trial` (public site on disk, not yet accepted) and `public`.

The cutover trial is the real site. After independent approval the
installer checks that the installed rollback tool
(`/usr/local/lib/glass-mainnet/ingress-state.py`) and the enabled boot unit
`glass-mainnet-ingress-rollback.service` match the release. It reloads Caddy
and checks both roots return 503, keeps a copy of the maintenance include in
`/etc/glasscoins`, and writes `trial`. It then arms the rollback timer
`glass-mainnet-cutover` for 240 s, replaces the include with the public site
and reloads Caddy. After external acceptance and HTTP 200 at both roots, the
commit writes `public` and drops the copy. Nothing Caddy reads changes
after acceptance, and no reload follows it.

Until that commit, one rollback restores maintenance: the copy goes back in
place, Caddy reloads unless it is stopped, and only then is the record
`private` again. Three things run it: the installer when the cutover fails,
the timer if the installer is killed, and the boot unit, which runs before
Caddy starts, so a reboot mid-trial comes back in maintenance. Commit and
rollback each decide from the record under one lock: a timer that fires
before the commit wins and the commit is refused, and one that fires after
it does nothing. A later installer that finds `trial` clears the old timer
and rolls back first.

If a rollback cannot confirm 503 at both roots, the installer reports
"Verify the running Caddy configuration and restore maintenance on the
host" and leaves the timer armed; the record is still `trial` if the
rollback itself failed. As host admin,
inspect the include, the copy and the record. Run
`/usr/bin/python3 -I /usr/local/lib/glass-mainnet/ingress-state.py rollback
/etc/glasscoins /etc/caddy/conf.d/glass-mainnet.caddy` once Caddy can
reload, and confirm both roots return 503 before any new cutover. If the
final SSH response was lost after the commit, the site is public even though
Actions reports failure. Read the record before retrying.

### Host prerequisites

Use a dedicated Linux host. Install and sync Bitcoin Core 28+ as
`bitcoind.service` using [mainnet-bitcoin.conf](../mainnet-bitcoin.conf).
Check the chain, end of initial sync, pruned height and cookie access for
group `bitcoin`. Retain every block from the scan start for the network's
lifetime. Install systemd (including systemd-run), Python 3.10+, Bash, iproute2, curl, Node.js 22 at
`/usr/bin/node`, and Caddy on PATH. Its active `/etc/caddy/Caddyfile` must
import `/etc/caddy/conf.d/*.caddy`. Provide the directory and confirm the public HTTPS
maintenance sites. Keep Core RPC and service listeners private. Check that
`systemctl show caddy -p LimitNOFILE` is at least 65536, as the node, app,
faucet and payout status units set: at 1024, bursts of new wallets ran out.
The installer adds a drop-in to the packaged `caddy.service` and Caddy's
global options; apply the firewall limits by hand
([Flood protection](#flood-protection)).

Provision system users with matching private groups and no interactive
login for `glass-mainnet-node`, `glass-mainnet-faucet`, `glass-mainnet-app`
and `glass-mainnet-status`. The installer creates one more itself when it is
missing: `glass-mainnet-host-metrics`, a system user with a private group, no
login and no home, which owns no file and holds no secret.

Keep `/etc/glasscoins` root-owned and traversable.
Install these host-only files there before the first dispatch.

- `faucet-mainnet.env` (root, 0600) contains nonempty
  `GLASS_FAUCET_GITHUB_SECRET` and `GLASS_FAUCET_X_SECRET` assignments.
  Use one assignment per line. Both providers must be available.
- Optional `app-mainnet.env` (root, 0600) holds dedicated [reporting
  credentials](../../web/README.md#report-an-issue). Without these, reports
  are off. The captcha and its IP list timer are independent.
- `payouts-mainnet.json` (root, 0644) holds public pins and limits only.
  Establish them independently with each operator as described below, or use the two-field deferred policy for launch.
  No payout key, LND credential or OAuth secret belongs in Git or this file.
- The validator's key file `/var/lib/glasscoins/mainnet-validator-key/validator.key`
  (`glass-mainnet-node`, 0600, in a directory of its own that the node may
  write) and, beside it on this host, its leaf stores in
  `/var/lib/glasscoins/validator-mainnet` (`glass-mainnet-node`, 0700), as
  `[validator]` in [the config](../glass_coins_mainnet.toml) names them.

The validator signs roots, blocks and receipts with one stateful XMSS
service key ([The validator key](../../docs/consensus.md#the-validator-key)).
If generation has started, preserve that single job and its state.
Before setting the public pin, check the existing signer against the
reviewed release, including its range, storage format, paths and caches.
Stop on mismatch. Use separate signers and stores for all rehearsals.

For a fresh host with no key or signing state, generate the key once with a `glass`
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
environment: keep it nowhere. If generation is interrupted, preserve the files and
verify the state before any recovery decision. Never rerun generation over
an existing signer.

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
settings. Pin the independently derived ID in the host policy for
deferred launch. At provider activation, compare it privately with both
provider operators.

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
release includes no mainnet payout signer.** Launch requires `deferred`. Later activation of
`providers` requires both services. A staging binary or recording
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
   activation. The public check requires both providers. Install the
   reviewed receiver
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
release is routine and drops the line. The installer syncs the site before
reloading Caddy. An installed site that begins `# withdrawals=providers`
without that record may have exposed provider routes: inspect it before
any deferred release. A site from a release before the mode line, without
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
  A Lightning payout is an ordinary Glass payment whose instructions must
  carry a withdrawal token of the bridge's gate, or the gate does not bound
  Lightning withdrawals. The service spends it at the bridge's internal
  `POST /tokens/spend` ([post gate](../../API.md#post-gate)), with a spend
  key the two share (`GLASS_BRIDGE_SPEND_KEY`), and reports
  `token_required: true`. That route stays private: it is not in
  `payout-routes.caddy`, and must not be added. Operator policy must account
  for preconfirmation risk.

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
other. Through Cloudflare the monitor is recognised by the address
Cloudflare names ([Behind Cloudflare](#behind-cloudflare)). The deploy
checks that its runner gets that 404. See
[Bitcoin metrics](../mainnet-monitor/README.md#bitcoin-metrics).

The same service reports this host's own health, which no public health
URL shows, also while bitcoind cannot be read (its 503 carries it): the
root filesystem's free and total bytes, and the names of the network's
units systemd holds as failed (any `glass-mainnet-*` unit and
`glasscoins-node-mainnet.service`, so the ip-intel timer and service,
payouts and the ingress rollback unit too). The monitor alerts on a disk
below `MONITOR_MIN_DISK_FREE_PERCENT` free (`disk`) and on any failed unit
(`units`), and on either fact the host could not read, so the
`systemctl --failed` and `df -h` checks before an upgrade can be read
from the monitor instead of over SSH. An inactive oneshot (ip-intel between
runs, the ingress rollback after boot) is not failed. To list units the
metrics unit may open Unix sockets (systemctl asks systemd over D-Bus); its
IP rules still keep it on the loopback. It runs under the provisioned
account `glass-mainnet-host-metrics`, because dbus-daemon refuses a caller
whose uid it cannot look up, which rules out a dynamic user. The account is
not named after the unit: while a unit with `DynamicUser` runs, systemd lends
it a user of the unit's own name, which would hide a missing account from the
installer and block its creation. To confirm the listing after a release, run
`curl -fsS https://MAINNET_HOST/monitor/bitcoin` on the staging host: it shows
`"failed_units": []` (a list, not null; it names any failed unit) and no
`units_error`. When systemctl fails, `units_error` carries its own message.

Changes to the monitor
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

## Flood protection

On 2026-12-24, from about 8:45 to 8:50 AM US Central, an HTTP/2 flood took
Caddy to 56.8 GB. The kernel killed it at 8:50:15, and it stayed down until
it was started by hand at about 9:00. 986 connections from 783 addresses each
held up to 250 requests for `/` in flight. Each request in flight to a
service costs Caddy about 150–180 KB, so a connection cost it up to about
46 MB. Three layers now bound that.

**The unit drop-in.** The installer installs
[caddy-guard.conf](caddy-guard.conf) as
`/etc/systemd/system/caddy.service.d/10-flood-guard.conf`, replacing any
earlier hand-made override of that name. Caddy is killed at 8 GB, so a
flood takes down neither the node nor bitcoind, and starts again two
seconds later, however often that happens. This bounds the damage and does
not stop a flood. The installer never restarts Caddy for it: its
`daemon-reload` applies `Restart`, `MemoryMax` and `MemorySwapMax`, while
`GOMEMLIMIT` and `OOMScoreAdjust` apply when Caddy next starts.

**Caddy's own limits.** [global.caddy](global.caddy) serves HTTP/1.1 only,
one request at a time per connection, which removes the factor of 250. It
also caps request headers at 16 KB and drops connections that are idle or
stalled, including one that takes over two minutes to send its request
(a 1 MiB courier backup, the largest upload, still fits at 9 KB/s).
Every proxy in [the site](site.caddy) allows its service 300 requests in
flight, counted over all routes to it. Past that Caddy answers with the
["Back in a minute" `503`](#restarts). The cost is no multiplexing and no
HTTP/3; the wallet holds no long-lived streams. Neither limit tells a
flood from real users: while a service is at its cap, both get that answer.

**Firewall limits.** The host administrator applies these by hand; the
installer does not touch the firewall. They limit new connections to ports
80 and 443, per IPv4 address and per IPv6 /64, to 40 open at once and 20 new
ones a second after a burst of 60. In `/etc/ufw/before.rules`, inside
`*filter` and before `COMMIT`:

```text
-A ufw-before-input -p tcp --syn -m multiport --dports 80,443 -m connlimit --connlimit-above 40 --connlimit-mask 32 -j REJECT --reject-with tcp-reset
-A ufw-before-input -p tcp --syn -m multiport --dports 80,443 -m hashlimit --hashlimit-name web4 --hashlimit-mode srcip --hashlimit-above 20/second --hashlimit-burst 60 -j DROP
```

In `/etc/ufw/before6.rules`, at the same place:

```text
-A ufw6-before-input -p tcp --syn -m multiport --dports 80,443 -m connlimit --connlimit-above 40 --connlimit-mask 64 -j REJECT --reject-with tcp-reset
-A ufw6-before-input -p tcp --syn -m multiport --dports 80,443 -m hashlimit --hashlimit-name web6 --hashlimit-mode srcip --hashlimit-srcmask 64 --hashlimit-above 20/second --hashlimit-burst 60 -j DROP
```

Then run `ufw reload`. Alone these would have done nothing against that
flood, which opened about 1.3 connections per address. With HTTP/1.1 only
they bound it: 783 addresses × 40 connections × about 150 KB is about
4.7 GB, under the 8 GB limit.

**What remains.** A botnet of several thousand addresses can still exceed
8 GB. The site then restarts repeatedly rather than staying down. During a
flood real users see the self-reloading "Back in a minute" page, or no
answer while Caddy restarts. Stock Caddy has no setting for the HTTP/2
stream limit and no rate limiter, and a limit on requests per address would
not have stopped this flood: the busiest address sent under 1% of them. A
proxy in front, such as Cloudflare, would absorb it, at the cost of a third
party that terminates TLS and sees every user's address
([Behind Cloudflare](#behind-cloudflare)). The firewall limits above must
exempt Cloudflare's ranges before the names are proxied
([Operator checklist](#operator-checklist)).

Check the installed state on the host:

```sh
systemctl show caddy -p Restart -p MemoryMax -p NRestarts
systemctl cat caddy
```

## Sign-in records

The faucet logs one `faucet: sign-in record` line for each campaign sign-in
its gate answered: the outcome, the day the account was made, the counts its
provider gives, and where the sign-in came from
([every key](../../docs/wallet.md#faucet)). **It holds client addresses
and each account's numeric id at its provider** (no handle or display name):
they stay on this host, in journald, for as long as the
journal keeps them. Treat an export of the journal accordingly.

[The site](site.caddy) proxies `/faucet/*` on both hosts to the faucet on
loopback, so the login and the callback both arrive with Caddy's
`X-Forwarded-For`. [global.caddy](global.caddy) sets no `trusted_proxies`, so
Caddy discards a value the client sent and writes the address it accepted the
connection from. Neither file turns on an access log, so these records are
the only trace of where a sign-in came from. Behind Cloudflare's proxy the
site hands the faucet the visitor's address instead of the edge's, on
connections authenticated as this zone's
([Behind Cloudflare](#behind-cloudflare)).

With `[faucet.withdrawals]` on, each withdrawal sign-in is logged too, as
`faucet: withdrawal sign-in record`, with its outcome, whether an earlier
campaign enrolled the account, its points, the rules that hit and whether the
account is flagged, now or since an earlier sign-in
([every key](../../docs/wallet.md#faucet)). It holds the same client addresses
and account ids. The service also keeps
`/var/lib/glass-mainnet-faucet/faucet/withdrawals/`, which stays when a
campaign ends: `account.key`; `first-seen.json`, keyed hashes of the accounts
that waited and when each was first seen; and `flagged.json`, those of the
accounts the rules flagged, since when and by which rules. Back the three up
together: a faucet that finds either record without the key refuses to start,
but one that lost only `flagged.json` starts with no account flagged. The last
hour's sign-ins (account hashes, networks and browser fingerprints), which the
rules compare with, are in memory only and forgotten at a restart. An
operator-kept copy of an ended campaign's `issued.json` and `tokens.key`
(`prior_records`) says who enrolled in it to anyone who reads both: keep it
readable by `glass-mainnet-faucet` alone, and delete it once withdrawals are
over.

The commands below count both kinds of record; use `'faucet: sign-in record'`
or `'withdrawal sign-in record'` for one of them. Sign-ins of the last six
hours by network, then by browser fingerprint:

```sh
journalctl -u glass-mainnet-faucet --since "-6h" -o cat | grep -F 'sign-in record' | grep -o ' net=[^ ]*' | sort | uniq -c | sort -rn | head
journalctl -u glass-mainnet-faucet --since "-6h" -o cat | grep -F 'sign-in record' | grep -o ' agent=[^ ]* lang=[^ ]*' | sort | uniq -c | sort -rn | head
```

Add `grep -F 'new=true'` to count only the sign-ins that enrolled an account.
`net` is a range a firewall rule takes as it is; many real users can share
one (a mobile carrier, a VPN), so look at its records before blocking it.

`agent` is the first 8 hex digits of the SHA-256 of `agent:` and the
`User-Agent`, and `lang` that of `lang:` and the `Accept-Language`. For a
candidate header:

```sh
printf 'agent:%s' "$USER_AGENT" | sha256sum | cut -c1-8
printf 'lang:%s' "$ACCEPT_LANGUAGE" | sha256sum | cut -c1-8
```

## Behind Cloudflare

The wallet and faucet hosts may be put behind Cloudflare's proxy. Every
upstream (the web app, the node's services, the faucet and the payout
services) takes a client to be the last `X-Forwarded-For` element a
loopback peer sends, and hangs its per-address rate limits, request
budgets and proof-of-work levels on it. Through the proxy the TCP peer is a
Cloudflare edge and the visitor is in the `CF-Connecting-IP` header, so
the [site](site.caddy) hands that address on instead, but only on a
connection that this zone's proxy made.

[cloudflare_site.py](../cloudflare_site.py), which [render.py](render.py)
applies to this site and the staging workflow to
[the staging site](../staging/site.caddy), turns each loopback proxy,
the payout routes' included, into a pair with the same options. The first,
for the matcher `@glass_cloudflare`, sets `X-Forwarded-For` to
`CF-Connecting-IP`; Caddy applies `header_up` after writing its own
`X-Forwarded-For`, so the header holds that one address. The matcher holds
when the peer is inside Cloudflare's published ranges, the connection
presented this zone's client certificate, and `CF-Connecting-IP` is made of
address characters. Every other request takes the second, the proxy as written,
where Caddy sets `X-Forwarded-For` to the TCP peer and discards any
forwarding header the client sent. A client connecting to the origin
directly therefore cannot choose its address with either header. Both site
blocks carry the matcher. Caddy counts requests in flight by upstream
address, so the pair shares its service's one cap of 300.

Two simpler designs do not fit. For a trusted peer, Caddy's
`trusted_proxies`, whether the server option or the proxy's own, keeps the
incoming `X-Forwarded-For` and appends the peer, so the upstreams would
read the Cloudflare edge as the last element. The server option also
belongs in the global options, and the staging site, which shares this
mechanism, has none of its own. The peer is matched by a regular expression
on its address, which cloudflare_site.py builds from the ranges and the
deploy tests check against them, because the site evaluates the matcher on
every request and Caddy's `remote_ip` matcher answers 425 to an HTTP/3
early-data request before its handshake completes. That matters where
HTTP/3 is served, which staging does not rule out; this host serves
HTTP/1.1 only, and one mechanism serves both sites.

`/monitor/bitcoin` answers the addresses in `MAINNET_MONITOR_SOURCE_IPS`
when they connect directly, and through Cloudflare when this zone's proxy
names one of them in `CF-Connecting-IP`. That second rule
compares exact addresses, so it lists each address, and every address of a
listed network of at most 256; a wider network is answered on direct
connections only. The render refuses monitor addresses inside Cloudflare's
ranges, and a list with nothing for the second rule.

The ranges alone prove nothing about a request. All of Cloudflare's
customers share them, and
[its documentation](https://developers.cloudflare.com/fundamentals/reference/http-headers/)
warns that a connection from them need not have passed through this zone: a
Worker on another account can connect to an origin directly and write any
`CF-Connecting-IP` it likes. The site therefore believes the header only on
a connection that is authenticated as this zone's. With zone-level
Authenticated Origin Pulls, Cloudflare presents a client certificate that
the operator uploaded for the zone. Caddy verifies it against one CA, which
signs that certificate and nothing else
([The origin-pull certificate](#the-origin-pull-certificate)). Both
matchers, `@glass_cloudflare` and the monitor's, need the verified
certificate as well as a peer in the ranges. They read the certificate
itself, which is empty when the client presented none. The fingerprint
would not do: Caddy then gives the hash of nothing, which is not empty.

What each client gets:

| Connection | Address the upstreams see |
| --- | --- |
| Through this zone's proxy | the visitor's, from `CF-Connecting-IP` |
| From Cloudflare's ranges with no certificate, such as another customer's Worker | the connecting address, like a direct visitor |
| Direct, from anywhere else | the connecting address |
| With a certificate this CA did not sign, or an expired one | none: the TLS handshake fails |

Plain HTTP carries no certificate, and Caddy only redirects it to HTTPS. What
remains is trust in Cloudflare itself, in whoever can change this zone's
settings and Workers there, and in anyone holding the client certificate's
private key or the CA's.

Asking for a client certificate has three effects on other clients. A
browser holding no certificate from this CA sends none and is served as
usual. Caddy issues no TLS session tickets for the two names, so each new
connection makes a full handshake. And Caddy refuses with 421 any
request, for any site on the same port, whose `Host` differs from the
name its TLS connection asked for.

### Refreshing Cloudflare's ranges

The ranges live in [cloudflare-ips.txt](cloudflare-ips.txt), one network
per line, with their sources and the date they were fetched. To refresh,
fetch <https://www.cloudflare.com/ips-v4> and
<https://www.cloudflare.com/ips-v6>, replace the networks in the file with
both lists, update the date, run
`python3 -m unittest discover -s deploy/tests`, and deploy a new release.
The staging site is built from the same file, so its next deploy carries
the refresh too. The build of either site refuses a range that is not public, IPv4 or IPv6 missing, or an IPv6
range whose leading groups contain a zero (its address could be written
compressed); the tests check the pattern against every range's first and
last addresses and their neighbours. A missing range only costs its
visitors their own address (they share the edge's); an extra one admits
nobody without this zone's client certificate.

### The origin-pull certificate

The CA's public certificate is [cloudflare-origin-ca.pem](cloudflare-origin-ca.pem),
the only copy the builds read: cloudflare_site.py writes it into both sites
and refuses a file that is missing or holds anything but unexpired CA
certificates. One zone holds the mainnet and staging names, so one CA serves
both. The operator keeps the CA's key and the client certificate's key
offline. Neither belongs in the repository or on a host; Cloudflare holds a
copy of the client key.

| Certificate | Expires |
| --- | --- |
| CA, `shieldedcsv.com Cloudflare origin pulls CA` | 2036-12-21 |
| Client, `shieldedcsv.com` | 2028-12-23 |

To make a CA (ten years) and a client certificate it signs (730 days), in a
directory outside the repository:

```sh
openssl genrsa -aes256 -out zone-ca.key 4096
openssl req -x509 -new -key zone-ca.key -sha256 -days 3650 \
  -subj "/CN=shieldedcsv.com Cloudflare origin pulls CA" -out zone-ca.crt
openssl req -new -newkey rsa:4096 -nodes -keyout client.key \
  -subj "/CN=shieldedcsv.com" -out client.csr
printf '%s\n' basicConstraints=CA:FALSE keyUsage=digitalSignature \
  extendedKeyUsage=clientAuth > client.ext
openssl x509 -req -in client.csr -CA zone-ca.crt -CAkey zone-ca.key \
  -CAcreateserial -sha256 -days 730 -extfile client.ext -out client.crt
```

**Renewing the client certificate** needs no deploy. Make a new one from the
same CA with the last three commands and upload it as in the checklist below.
Cloudflare uses the most recently deployed certificate; once the new one is
active, delete the old one. Cloudflare can notify 30 and 14 days before the
client certificate expires: enable that alert under Notifications. **An
expired client certificate takes both names down through Cloudflare.** Caddy
refuses the handshake of a client whose certificate does not verify, rather
than serving it as if it had presented none. If it happens, upload a new
certificate, or switch the Zone-level toggle off: the site then answers
again, with every visitor counted by the edge's address.

**Replacing the CA** needs both trusted for a while. The file may hold
several certificates. Append the new CA's, deploy mainnet and staging, upload
a client certificate from the new CA, and once it is active delete the old
client certificate, remove the old CA from the file and deploy again. The
deploy tests fail when a CA in use has less than a year left.

### Operator checklist

Before proxying either name, in this order:

- Set SSL/TLS encryption to **Full (strict)**. Authenticated Origin Pulls
  need Cloudflare to connect over TLS, so they do nothing under Off or
  Flexible. Caddy keeps serving its publicly trusted certificate for both
  names. Neither the site nor [global.caddy](global.caddy) configures server
  certificates, so Caddy obtains and renews them with its defaults; behind the
  proxy an ACME TLS-ALPN-01 challenge cannot reach it. After proxying, confirm
  the next renewal in `journalctl -u caddy`, or move the host to a DNS-01
  challenge.
- Deploy this release to the host. A host without it sees every
  visitor as a Cloudflare address once the name is proxied. To check, this
  prints the CA's name:

  ```sh
  openssl s_client -connect ORIGIN_ADDRESS:443 -servername WALLET_HOST </dev/null 2>/dev/null |
    grep -A1 'Acceptable client certificate CA names'
  ```

- In the Cloudflare dashboard open SSL/TLS, Origin Server, then the
  Authenticated Origin Pulls tab. Under **Zone-level**, choose Upload
  certificate and paste the client certificate and its private key (not the
  CA's). Then switch the Zone-level toggle **On**. The Global toggle is a
  different setting and not a substitute: it presents a certificate
  that all of Cloudflare's customers share, which this CA did not sign, so
  with it alone Caddy refuses every connection from the proxy.

Also before proxying:

- Add the monitor's IPv6 address to `MAINNET_MONITOR_SOURCE_IPS` beside its
  IPv4 one, and deploy. Cloudflare answers for a proxied name over IPv6 too,
  so a monitor host with IPv6 reaches it that way and Cloudflare names that
  address, which `/monitor/bitcoin` must list exactly.
- Exempt Cloudflare's ranges from the firewall limits of
  [Flood protection](#flood-protection). Every visitor's connection then
  arrives from a small number of Cloudflare addresses, so 40 open
  connections and 20 new ones a second per address would throttle Cloudflare
  itself. In `/etc/ufw/before.rules`, ahead of the two limit rules, add one
  rule for each IPv4 range in [cloudflare-ips.txt](cloudflare-ips.txt):

  ```text
  -A ufw-before-input -s 173.245.48.0/20 -p tcp --syn -m multiport --dports 80,443 -j ACCEPT
  ```

  and in `/etc/ufw/before6.rules`, at the same place, one for each IPv6 range:

  ```text
  -A ufw6-before-input -s 2400:cb00::/32 -p tcp --syn -m multiport --dports 80,443 -j ACCEPT
  ```

  Then run `ufw reload`. The target is `ACCEPT`, not `RETURN`, which would
  skip the rules that `ufw allow` adds. Caddy's cap of 300 requests in flight
  per service and HTTP/1.1 at the origin stay in force behind Cloudflare.
- Turn off Bot Fight Mode, Rocket Loader and Email Address Obfuscation:
  they rewrite or challenge the wallet's pages and script requests.
- Leave Pseudo IPv4 off (or Add Header only): in Overwrite mode
  `CF-Connecting-IP` carries a made-up IPv4 address for IPv6 visitors.
- Put no Cloudflare challenge, and no "Cache Everything" rule, on the
  wallet's API paths. The page asks `/create`, `/welcome-retry` and the
  node's routes with `fetch()` from an already loaded page (the app
  registers no service worker), so a challenge there cannot be solved.
  The pages, fonts, images and `sdk/manifest.json` are sent
  `Cache-Control: no-cache` and hashed files `immutable`, which Cloudflare's
  default cache honours.
- Expect a 524 from Cloudflare for a request the origin holds past
  Cloudflare's proxy read timeout (125 seconds in Cloudflare's current
  documentation; it cannot be raised below Enterprise). `POST
  /faucet/redeem` may wait up to 180 seconds for a payout and a names claim
  up to 120; the faucet goes on paying and a retry finds the claim. The
  node's other routes answer 503 at 60 seconds, and the web app gives up
  on each request it makes to another service within 10.

After proxying a name, check both directions:

- Through Cloudflare the services see the visitor. From an address in
  `MAINNET_MONITOR_SOURCE_IPS`, `https://WALLET_HOST/monitor/bitcoin` answers
  the metrics. A 404 there means that the certificate, the ranges or the
  header did not match, and every visitor is being counted by the edge's
  address.
- A direct request cannot name an address. From any address that is
  neither the monitor's nor Cloudflare's, this answers 404:

  ```sh
  curl --resolve WALLET_HOST:443:ORIGIN_ADDRESS -H 'CF-Connecting-IP: MONITOR_ADDRESS' \
    https://WALLET_HOST/monitor/bitcoin
  ```

Once both names are proxied, accept TCP 80 and 443 only from Cloudflare's
ranges: the origin's address stays public in DNS history. First admit each
range in [cloudflare-ips.txt](cloudflare-ips.txt) that the host can be
reached from (the IPv4 ones, on a host with no public IPv6 web listener):

```sh
ufw allow proto tcp from 173.245.48.0/20 to ORIGIN_ADDRESS port 80,443
```

Check the site through Cloudflare, and only then delete the `ufw allow`
rule that opens the two ports to everyone. Deleting it first, or with a
range missing, closes the site. The exemptions for the firewall limits
above are no substitute: they exist only where those limits were applied.
With the general rule gone the two limit rules have nothing left to limit
and may go too. The origin serves no HTTP/3, so UDP 443 stays closed. Leave
SSH as it is. Update the firewall whenever the ranges file changes.

## Recovery and verification

The node lives under `/var/lib/glasscoins/node-mainnet`, including its
signed publisher log, ledger and courier. The faucet and names data live
under `/var/lib/glass-mainnet-faucet`. Keep the wallet, ledger, queues,
backups, and each names registry's `names.json`, `used.bin` and `escrow/`
together. Retain the installed configuration, node credentials and root
record `/etc/glasscoins/network-mainnet` of the network ID, genesis amount
and faucet address, plus `/etc/glasscoins/payouts-mainnet-mode` and the
ingress record. The validator's key file, its used marker and its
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
rejected Caddy files but does not automatically roll back service state.

Test the release locally with `python3 -m unittest discover -s deploy/tests`,
`scripts/build-wasm.sh web/client/pkg` and
`node --test deploy/mainnet/payouts.test.mjs`. After separately authorized
deployment, verify both public origins, the names login return, a fresh
wallet (it gets no welcome now that `welcome_budget = 0`), backup and
restore, confirmation and deferred discovery.
Verify provider gates and payout/refund reconciliation when activating
providers. Live spending needs separate approval.

### Restarts

An upgrade stops the node, faucet, app and payout status services while
Caddy keeps serving both origins. Each site block of the public site (and
of staging's, so the rehearsal shows the same) imports one `handle_errors`
snippet that answers Caddy's own 502, 503 or 504, a service not listening
or not answering, or on mainnet at its cap of 300 requests in flight
([Flood protection](#flood-protection)), with `503`, `Retry-After: 60`, `Cache-Control: no-store`
and the marker `X-Maintenance: restart`, readable from any origin: a short
self-reloading "Back in a minute" page for a navigation, JSON for anything
else ([HTTP API: Restarts](../../API.md#restarts)). The wallet and faucet
page show that in place of a failed payment or claim
([web app: Restarts](../../web/README.md#restarts)). Only errors Caddy
raises reach the snippet: the deferred payout routes' `503`, a service's
own `503` and the `404`s keep their answers and carry no marker, and the
site's first line still names its withdrawal mode. The answer names no
host, port or service. The site never contains the word the maintenance
include answers with, which the installer's tests tell the two apart by.
The monitor and `check-public.sh` read any non-`200` from a health route
as down, this answer included.
