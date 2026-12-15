# Load tests

[k6](https://k6.io) scripts that drive each HTTP service of a node, a script
that runs one against a fresh node while sampling its memory, and a seeded
generator for the requests k6 cannot make itself (signed sigils, signed
backup uploads and the courier's signed reads). Everything runs against a node on a memory DA, so no Bitcoin
network is involved. The services are unaudited demo software, so this tests
latency, limits and memory, not security.

**Proving is not measured.** The only prover in this repository is the
stub, the `Mock` `AccountProver` (see "Recursive PCD remains a stub" in
[status](../docs/status.md)); [MORPS](../docs/morps.md) describes the prover
that would replace it. No run generates or verifies a real proof, so the
faucet's welcome and redeem throughput, its CPU and RAM, and any host sizing
taken from these runs leave proving out. Repeat the runs once a MORPS prover
is integrated before using their numbers to size a host.

```sh
nix develop                           # k6 (1.6 to 2.4 work); nix-shell -p jq heaptrack for the extras
cargo build --release --locked -p glass-cli --bin glass --example load_data
load/profile.sh vrpc -e MODE=ramp     # a fresh node, the vRPC script, RSS and fds in samples.csv
load/table.sh load/runs/vrpc-*/summary.json
```

`profile.sh <script> [k6 args]` starts `glass node --config load/node.toml`
(every service on loopback `18080`-`18130`, `B=200`, `A=100`, fd limit 1024 as
systemd gives a service, the courier in `./courier` of the run directory),
seeds a chain for the read services (`seed.js`, 3,000 sigils), runs the script
with `--summary-export`, and prints the host, then the node's RSS, fd and
CPU peaks and its mean CPU. Results land
in `load/runs/<script>-<time>/`, or `<script>-<time>-02/` and on for runs
started in the same second (`summary.json`, `k6.log`, `samples.csv`:
`t,rss_kb,hwm_kb,fds,threads,courier_kb,cpu_pct` every second, `cpu_pct`
the node's CPU time over the second's wall time, 100 per busy core;
`node.log`). The
request data is made once by `load_data` into `load/runs/data` from a fixed
seed. The generator signs against the genesis root derived from the rendered node config. The profiler reuses complete fixture files when the genesis root, sigil count, CAS key and step counts, fill key count, and seed all match. It regenerates missing files and datasets with an older genesis-only stamp. The backup uploads are signed for the config's
`[courier] url`, which their signatures cover. The courier's reads, which
k6 cannot sign, are signed afresh on every run into `signed.json`, dated four
minutes ahead so they verify from a minute before to nine minutes after
`load_data` ran: `profile.sh` and `restart.sh` run it just before the node
starts, and a courier or backup run that goes on longer gets `401` on its
reads. Against a node already running, run `load_data --reuse --config
<its config>` right before k6. `load/runs` is not tracked.

## Scripts

Each takes `-e MODE=ramp` (default) or `-e MODE=steady`. **Ramp**: constant VUs
at each of `LEVELS` (default `1,4,16,64,128,256`) for `STEP_SECS` (10)
each, every level with its own thresholds: p95 under `P95_MS` (500) and failed
requests under `ERR_RATE` (1%); the highest level that holds is the number of
parallel requests the service takes. **Steady**: `RATE` iterations per second
for `DURATION` seconds; thresholds p95 under 500 ms, p99 under 2 s, no dropped
iterations. A VU has one request in flight, so a ramp level's VUs are its
parallel requests. Each ramp level has `GRACE_SECS` (default 30) to finish
in-flight iterations, followed by a two-second gap before the next level.
`table.sh` prints either as a table. Ramp rows show measured request counts;
older summaries without per-level counts show `n/a`. The final line reports
k6's measured overall request rate across the whole run, including gaps.

| Script | Requests | Needs |
|---|---|---|
| `courier.js` | 5% post a 200 KB proof, 45% a 1 KB announcement, each behind the mailbox's opening; 50% a signed list of a mailbox and a signed fetch of one of its two known entries, which setup posts and the fetch compares (500 mailboxes); `MODE=hot` 32 VUs on one mailbox, which must take exactly 64 posts, the readers listing it; `MODE=fill` proofs until the store answers `store full` | `load_data` |
| `backup.js` | `PUT`/`GET /backup/{key}`: VUs race on compare-and-swap chains of signed uploads (64 keys), the losers get `409` and read the winner back (signed) to continue from it; `MODE=fill` first uploads of 4 KiB to 1 MiB until the cap answers 507 | `load_data` |
| `vrpc.js`, `archive.js` | non-inclusion, inclusion, ranges from the oldest root, consistency, publications, status | seeded chain |
| `validator.js`, `explorer.js` | `/root/{root}`; `/status`, `/blocks`, `/pending`, `/bundle`, `/publication` | seeded chain |
| `publisher.js` | `POST /tx` of valid signed sigils (anchored at genesis, so a node takes them for 100 blocks: use a fresh node), `/status`, `/health`; a `429 backlogged` is the node's own bound and counted apart | `load_data` |
| `mixed.js` | courier load (`COURIER_VUS`), wallet-style proof requests and `POST /tx` at fixed rates, and a canary asking every service's `/health` 20 times a second; thresholds on the canary's p99 (250 ms) and each route's p95. Run with `COURIER_VUS=0` for the baseline | seeded chain, `load_data` |
| `web.js` | `/`, `/metrics`, `POST /create` of the web app server (`PORT=18300 node server.js` in `web/` after `npm run build`; not started by `profile.sh`) | |
| `faucet.js` | a new wallet's faucet traffic: `/status`, `POST /welcome` (a request of its own, `503` `full`/`empty` counted apart) and `/welcome-status` on the welcome listener; one in `SIGNIN_EVERY` (10) also signs in (`/login/github`, the mock provider, `/callback`, `POST /tokens`); `REDEEM_RATE` (30 a minute) first tokens spent on `POST /redeem`, a scenario of its own | `FAUCET=1` |
| `seed.js` | `profile.sh` runs it: the first `SEED_SIGILS` sigils, then waits for the blocks | `load_data` |

`restart.sh` kills the node (SIGKILL) under courier load, restarts it, and
checks that every file the courier held is still there and unchanged, none is
half written, and the courier serves again. Its results land in
`load/runs/restart-<time>/`, with the same `-02` and on suffix as
`profile.sh`'s for runs started in the same second, and `attacks.sh`'s in
`load/runs/attack-<scenario>-<time>/`, so runs beside each other on moved
ports never share a node's config, courier files or snapshots.

`SEQUENCING=validator` runs `load/node-validator.toml` in place of
`load/node.toml`: validator sequencing as the L2 launch runs it, a ledger
block every `block_time_ms` (2 s), batches to the memory DA, 64-byte
receipts, under the public demo validator key. `PORT_OFFSET` (default 0)
moves every port, Caddy's `18400` too, and the URLs the runners give k6 and
`flood`, so a run can sit beside a node that holds `18080`-`18130`
(`PORT_OFFSET=1000`: `19080`-`19130`). On moved ports the default dataset
is `load/runs/data-port<offset>`: its uploads and signed reads name the
courier's origin, and each run rewrites `signed.json`, so runs beside each
other keep their own. Before it makes any data, a run reserves its offset
until it exits (`load/runs/.reserved-port<offset>`, naming its pid and run
directory), so a second `profile.sh` or `restart.sh` on the same offset
refuses to start rather than rewrite the first's fixtures while it reads
them; a reservation whose pid is gone is taken over. It then refuses while
anything answers on a port it would bind. A `DATA` set by hand is not
reserved: runs on different offsets given the same one share it.
`profile.sh` and `restart.sh` run on
Linux and macOS: on Linux the sampler reads `/proc`; on macOS `ps` and
`lsof`, and `hwm_kb` is the running maximum of the RSS.

Other settings: `SEED` (the scripts' PRNG), `LOAD_BUNDLE`/`LOAD_INTERVAL`
(sigils per block, seconds between flushes; the node publishes one block per
scan poll, about 5 s; under validator sequencing there is no bundle and
`LOAD_INTERVAL` is the seconds between batch checks, default 5), `LOAD_STORE_MB`/`LOAD_BACKUP_MB` (courier caps),
`NOFILE` (the node's fd limit), `NOSEED=1`, `RUN_DIR`, `DATA`; to load a node
that is already running set `COURIER`, `VRPC`, `ARCHIVE`, `VALIDATOR`,
`EXPLORER`, `PUBLISHER` (URLs) and run `k6 run load/<script>.js` directly.
Compare two runs by running `table.sh` on both summaries.

`profile.sh` collects and prints profiling results even when k6 fails, then
returns a nonzero status for a failed load test. `restart.sh` fails if a
preparation or post-restart load test fails, a saved file is lost or changed,
or an interrupted write remains after reopening. Request failures during the
deliberate outage are expected and do not fail the restart check.
Both runners stop waiting for startup after `STARTUP_TIMEOUT` seconds
(default 30), or sooner if the node exits, and point to `node.log` on failure.

Courier and backup ramp/steady runs, publisher runs, and mixed runs fail on
failed content checks; courier/backup corruption counters must stay zero.
Mixed runs also require no dropped iterations. GET requests require 200
unless the route explicitly exercises a missing resource. Seeding waits for
both the queue and the in-flight bundle to clear before read workloads start.
Under validator sequencing it also waits for the last block holding seeded
sigils to land (`l1_confirmed`), since the explorer indexes a block's
transactions and publications only then, and the scripts ask only about
landed blocks.
Each write request has its own expected status codes, so composing scripts in
the mixed workload does not change which responses count as successful.

## Faucet

`FAUCET=1 load/profile.sh faucet` runs `glass faucet` beside the node as a
deployment does: `glass faucet address` makes its wallet, the rendered
config's `[genesis_deposit]` pays it, and the faucet credits block 1 when it
starts. Its public API is on `18140` and its welcome listener on `18141`.
The sign-in campaign starts today (UTC) for 14 days with no enrolment
limits. `[faucet.github]`'s endpoints point at `load/oauth-mock.mjs` on
`18150`: a stand-in for GitHub that signs in whichever user the authorize
URL names, checks PKCE S256, and reports accounts made in 2015. It needs
`node`. No faucet code path changes.

Faucet runs (the spike's too) take validator sequencing: with `SEQUENCING`
unset `profile.sh` sets `validator` and says so, and it refuses
`SEQUENCING=l1` before making any data. Under L1 sequencing block 1, which
pays the faucet, is the first DA block the node scans, and the memory DA
mines one only when a sigil is published; the faucet serves only once it
has credited block 1, so it would never start.

Once the faucet serves, the `faucet_data` example writes into the run
directory what k6 cannot make:

- `FAUCET_WELCOMES` (90,000) payment requests, each from a new offline
  wallet naming the node's courier;
- `FAUCET_SIGNINS` (9,000) wallets' blinded token requests under the day
  keys the faucet's `/status` publishes;
- `FAUCET_REDEEMS` (200) accounts it signs in itself, with their unblinded
  first tokens.

It prints its timings. On an M4 with 10 cores, 20,000 requests take about
6 s, and 300 sign-ins' requests about 1 s. Each row is used once. The
defaults fit the default ramp: six levels of `LEVEL_STRIDE` (15,000)
welcomes, one in `SIGNIN_EVERY` (10) signing in. A plan that needs more
rows than were made (levels × `LEVEL_STRIDE`, or `RATE` × `DURATION` + 1
steady, since a constant arrival rate may start one more at its end, with
the sign-in it may take, and one redeem more) stops before it starts,
naming the count to raise. A level that
takes more than its stride counts `data_exhausted`, which fails the run.

Every redeem must be paid (`redeems_ok`, a rate threshold of its own),
except `503 busy`: the faucet's bound on a claim waiting for the last
payout, counted apart as `redeems_busy`. Redeem latency has no bound.

`samples.csv` gains `faucet_rss_kb,faucet_cpu_pct`. k6 logs each row it
saw accepted, and each redeem paid, to `console.log` (`--console-output`; the records are read in any `--log-format`),
and `faucet_data` writes the courier mailbox each row is paid at
(`welcome-mailboxes.json`, `redeem-mailboxes.json`). After k6,
`profile.sh` waits up to `FAUCET_DRAIN` seconds (300) until every one of
those recipients has a proof at the courier. The faucet hands a coin over
only once the publisher holds its sigil, so a proof means the payout was
made and published. A recipient counts once however often it was
delivered to, so re-deliveries cannot hide a missing one. A drain that
does not finish fails the run. It then prints the batches from the
faucet's log, `welcomed N on one sigil` and `publishing N welcomes` (made,
then published by a later cycle), the rate made from the first batch to
the last, and the recipients delivered to and the re-deliveries. That rate
is the launch's real welcome throughput.

```sh
cargo build --release --locked -p glass-cli --bin glass --example load_data --example faucet_data
FAUCET=1 PROFILER=none load/profile.sh faucet -e MODE=steady -e RATE=50 -e DURATION=20
```

These results leave out proving ([see above](#load-tests)).

Measured on an M4 (10 cores, 24 GB, macOS), validator sequencing, with k6,
the node and the faucet on one host:

- 50 new wallets a second, with no redeems, kept up: 1,501 welcomes accepted
  and all paid. The faucet paid a batch of 100 every 2 s, one per ledger
  block, which caps welcomes at about 50 a second.
- Once 1,000 welcomes are queued, new ones get `503 full`. A refused
  welcome does not wake the payer, so it falls back to its 5 s poll, and
  throughput drops to 20 a second while the backlog is largest.
- Claims are paid one at a time, each after the last payout lands. While
  one waits, no welcome is paid. At 30 redeems a minute, no welcome was paid
  for as long as redeems ran (34 s in a 30 s run, 94 s in a ramp). Redeem p50
  was 60 ms, p95 9 s and max 30 s.
- The HTTP routes stayed fast. `welcome` p95 was 0.3 ms, `status` 23 ms and
  `callback` 16 ms. `tokens` took 35-48 ms: P-384 signing that reaches
  600% faucet CPU when 64 VUs sign in. In a ramp at 64 VUs, p95 was 209 ms
  across routes. The node stayed under 5% CPU and 21 MiB, and the faucet
  under 40 MiB.

## Floods

`crates/cli/examples/flood.rs` floods a node the way an attacker would and
measures what that does to a legitimate wallet. It is Rust rather than k6
because courier reads need fresh BIP340 signatures (a 300 s window) and the
connection attacks need raw sockets. No k6 is needed:

```sh
cargo build --release --locked -p glass-cli --bin glass --example load_data --example flood
PROFILER=none load/profile.sh flood baseline                 # the canary alone
PROFILER=none load/profile.sh flood idle --conns 1100 --duration 45
LOAD_STORE_MB=256 PROFILER=none load/profile.sh flood store-fill --conns 32
PROFILER=none load/profile.sh flood users --levels 10,50,100,250 --step-secs 30
```

`profile.sh flood <scenario>` starts a fresh node as above, seeds 3,000
sigils with `flood seed`, runs the scenario and writes `flood.log` and
`summary.json` (the table) beside `samples.csv`. Against a node already
running, call the binary (`target/release/examples/flood`) with
`--publisher`, `--vrpc`, `--archive`, `--courier` (its `[courier] url`,
which signatures cover), `--validator`, `--explorer` and `--data`, or
with `--base` for a proxy that serves them under `deploy/Caddyfile`'s
paths.

Attackers and `users` send from `--source-ips` addresses, 127.0.0.2 and
up (default one, at most 254), and the canary from 127.0.1.1 to
127.0.1.32. Directly
against the node these are all local and unlimited; through a proxy on this
host each is a client address of its own, as on the deployment, which is
how the per-address limits ([API.md](../API.md)) are tested.

While `--conns` attackers run for `--duration` seconds (default 64 and
30), a canary acts as legitimate wallets: each service's `/status` (archive `/tip`,
explorer `/blocks`) ten times a second, a vRPC range proof from the oldest
root ten times a second, a valid sigil submission twice a second, and five
times a second a 1 KiB delivery to its own mailbox followed by the signed
list, fetch and delete (which bounds `--duration` to 200 s: past that the
canary's posts spend the courier's daily budget for its mailbox). Attackers
start two seconds after the canary, so an attack needs `--conns` of at least 1
and `--duration` over 2 s. A run fails when no attack connection opened, the
canary recorded no samples, or an attack recorded no requests. A timeline line every five seconds shows the
attack's rate and each canary route's p99 and failures; the final table
gives every route's count, failures, p50/p95/p99/max and status codes. The
run exits 1 when a canary route fails more than `--canary-err` (1%) of its
requests or its p99 exceeds `--canary-p99-ms` (250), so an attack the node
withstands passes and one that harms wallets fails.

| Scenario | Attack |
|---|---|
| `baseline` | none: the canary alone, to compare with |
| `idle` | `--conns` sockets that send nothing, reopened when closed (`--url` for another service) |
| `slowloris` | request heads that send a header line every 5 s |
| `slow-body` | a complete head announcing a 512 KiB courier post, then 64 bytes a second |
| `mailbox-spam` | 1 KiB posts to the canary's own mailbox, as anyone holding its payment request can |
| `store-fill` | 512 KiB posts to fresh mailboxes, halved on each `store full` down to 1 byte, so the cap is filled to the last 4 KiB |
| `backup-fill` | 1 MiB first backups under fresh keys until the backup cap answers `507` |
| `list-amplify` | `POST /list` with 256 valid signed mailboxes per request |
| `auth-junk` | signed mailbox reads with the right opening and a wrong signature |
| `tx-junk` | `POST /tx` of random bytes, 1 KiB to 2 MiB |
| `tx-bad-sig` | `POST /tx` of well-formed sigils carrying another sigil's signature |
| `tx-queue` | `POST /tx` of valid sigils as fast as the publisher takes them |
| `proof-flood` | consistency proofs from the oldest root (vRPC, archive) and archive ranges from it |
| `explorer-flood` | `/blocks?limit=100` and `/pending` |
| `get` | GETs of `--url` (the web app, the faucet, Caddy) |
| `users` | capacity, below |

`users` ramps simulated users through `--levels` (default `10,50,100,250`),
each level for `--step-secs`. A user pays the next one in a ring: submits a
valid sigil, posts a 4 KiB pending coin to the payee's mailbox, polls the
vRPC's `/publication/{nullifier}` each second until the sigil has landed
(at most 120 s), posts a 32 KiB coin proof, picks up and deletes what was
delivered to its own mailbox, and waits `--think-ms` (1,000). The table
shows, per level, the latency of each step, `time to land` (submit to
indexed publication) and `payment` (the whole round, failed when the sigil
did not land). After each level it prints the payments completed and
their rate over the level's wall time, which includes the last payments
finishing after `--step-secs`. The sigils are anchored at genesis and stay admissible for
`A = 100` blocks, so keep the whole ramp within about 100 blocks of a fresh
node. The coin proofs are stub-sized: a real PCD proof would raise the
courier's bytes per payment.

Before the per-address limits, directly against the node (Desktop: Ryzen 5 3600 6c/12t, 15 GB, NVMe; flood and node on
one host; release; fd limit 1024; 20-45 s each; canary baseline p99 under
1 ms for every route but a courier post, 17 ms):

| Scenario | Attack load | Effect on the canary |
|---|---|---|
| `idle` | 1,100 sockets | none: sockets closed after 30 s, max 910 fds |
| `slowloris` | 1,100 sockets | courier list and post `500` for 90% of requests (fds exhausted, the store cannot open files); other services unaffected |
| `slow-body` | 1,100 sockets | the same `500`s, sockets held to the 60 s deadline rather than 30 s; RSS 222 MiB |
| `mailbox-spam` | 64 posters, one mailbox | 44% of deliveries to the victim `507 mailbox full` while it empties its mailbox five times a second |
| `store-fill` | 32 posters, 256 MiB cap | full in seconds; 90% of deliveries `507`; pickups p99 0.6 s |
| `backup-fill` | 16 uploaders, 64 MiB cap | cap reached; canary unaffected |
| `list-amplify` | 32 / 64 clients | every service's p50 0.2 ms → 75 / 180 ms, p99 to 0.5 s at 64: the node's CPU spent on 256 signature checks and sealed lists per request |
| `auth-junk` | 64 clients, 50,000 req/s | p50 about 1 ms everywhere |
| `tx-junk` | 32 clients, up to 2 MiB | every service's p50 about 22 ms |
| `tx-bad-sig` | 64 clients, 15,700 req/s | publisher `/status` and submit p50 0.2 → 3.6 ms (they wait behind the signature checks for the publisher); others unaffected |
| `tx-queue` | 64 clients, 1,170 valid sigils/s accepted | no `429` (the queue drained as fast); publisher, vRPC and archive p95 245-350 ms (block commits) |
| `proof-flood` | 64 clients | none measurable: the seeded chain is 3 blocks, so old-root proofs are short |
| `explorer-flood` | 64 clients | explorer only, p50 28 ms |

`users` (1 s think time): 50 users 10 payments/s, payment p50 4.0 s (the
block interval); 200 users 33/s, p95 6.6 s; 400 users 42/s, p95 10 s; 800
users p95 30 s. The courier sets the ceiling: its post p95 goes 0.3 s → 3 s
from 50 to 400 users while `submit` stays under 65 ms.

### The attack suite

`load/attacks.sh` is the red/green gate for the countermeasures: every attack
scenario against a fresh node with Caddy in front (`CADDY=1`: a Caddy
rendered from `deploy/Caddyfile`, so its timeouts are the deployment's, on
`http://127.0.0.1:18400`), one attacking address, a table of PASS/FAIL, exit 1
if any fails. `SOURCE_IPS=50` repeats it from 50 addresses: what per-address
limits cannot stop. Run it by hand before and after changing a limit; one run
takes about 18 minutes.

```sh
load/attacks.sh                        # every scenario, one attacking address
load/attacks.sh mailbox-spam list-amplify
SOURCE_IPS=50 load/attacks.sh
```

Results on Desktop, through Caddy, one attacking address. Red: before the
limits (`upstream/main` 412af296), measured with an earlier version of
`flood` whose connection attacks came from 1,100 addresses; green: with
`crates/node/src/limit.rs` and the Caddy timeouts. The canary fails a run
when a route's p99 exceeds 250 ms or more than 1% of its requests fail (a
stall past 250 ms also counts each tick it missed as failed); with about
150 courier samples a run, two slow posts are enough.

| Scenario | Red | Green | Green, 50 addresses |
|---|---|---|---|
| `idle`, `slowloris` (1,100 sockets) | pass (Caddy holds them) | pass | pass |
| `slow-body` (1,100 sockets) | **fail**: a courier post waits 10 s | pass | pass |
| `mailbox-spam` | **fail**: 55% of deliveries to the victim `507` | pass | **fail**: the victim's mailbox full (`507`), posts stall up to 0.55 s (14% failed with missed ticks) |
| `store-fill` | **fail**: 88% of deliveries `507` | borderline: 1-2 of ~148 posts miss a tick while the attacker's first 64 posts are written, so it fails about half the runs | **fail**: 83% `507 store full` (50 × 32 MiB fills the 256 MiB test cap) |
| `list-amplify` | **fail**: every service p50 0.2 → 370 ms | pass | pass |
| `tx-queue` | **fail**: publisher `/status` p99 265 ms | pass | pass |
| `auth-junk`, `explorer-flood` | pass | pass | marginal **fail**: 2 of ~150 courier posts 0.3-0.5 s (fsyncs under ~27,000 refusals/s on one machine) |
| `backup-fill`, `tx-junk`, `tx-bad-sig`, `proof-flood` | pass | pass | pass |

`proof-flood`'s pass says nothing about proof cost: the seeded chain is 3
blocks, so proofs from its oldest root are short.

Two things the first green runs found: a `429` sent without reading the
request body left Caddy reusing a connection the node then closed, so
legitimate requests got `502`; answering every refusal with `Connection:
close` instead made Caddy open a connection per refusal and run out of
loopback ports at 20,000 refusals a second. A refusal now reads and drops a
body up to 64 KiB, for at most 5 s, and closes the connection otherwise.

[red-team-prompt.md](red-team-prompt.md) is a brief for an agent playing the
attacker: the attack surface, the attacks to try and how to report them.

## Memory

`profile.sh` runs the node under heaptrack when it is on `PATH` (`PROFILER=none`
to skip) and prints the bytes live at the heap's peak by allocation site. For
line numbers build with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`. The
node aborts at exit under heaptrack, after the file is written; the profile is
complete. Ledger memory per windowed nullifier:

```sh
LOAD_BUNDLE=2000 load/profile.sh publisher -e MODE=steady -e RATE=200 -e DURATION=100
```

then (final RSS - RSS at start) / `accepted sigils`.

## Measured

Release build of `courier-stress`, memory DA, node limited to 1024 fds.
**ZeroSync**: Ryzen 7 3700X 8c/16t, 62 GB, NVMe RAID, k6 and node on one host.
**Desktop**: Ryzen 5 3600 6c/12t, 15 GB, NVMe. Ramp rows: the highest level
within the thresholds, then the next.
These historical ramp runs used the original schedule, whose grace periods
could overlap later levels under overload. Their per-level request rates
were inferred from VUs divided by mean HTTP duration, so they are estimates,
not measured throughput. Re-run with the current scripts for isolated levels
and measured counts.

| Service (host) | VUs within threshold | estimated req/s | p50 / p95 / p99 ms | next level |
|---|---|---|---|---|
| courier mixed (ZeroSync) | 64 | 329 | 164 / 379 / 616 | 128: p95 770 |
| backup PUT (ZeroSync) | 16 | 52 | 310 / 330 / 342 | 64: p95 1114 |
| vRPC (ZeroSync) | 512 | 1,591 | 395 / 432 / 442 | not reached |
| archive (ZeroSync) | 256 | 1,033 | 269 / 308 / 320 | 512: p95 605 |
| validator (ZeroSync) | 512 | 37,632 | 12 / 28 / 38 | not reached |
| explorer (ZeroSync) | 512 | 3,615 | 41 / 409 / 438 | not reached |
| publisher `POST /tx` (ZeroSync) | 256 | 831 | 329 / 407 / 599 | not reached |
| web server (Desktop) | 256 | 7,557 | 35 / 46 / 50 | not reached |

Courier writes (`POST`, `PUT /backup`) are about 50 to 100 durable writes per
second (four fsyncs under the store's one lock, which reads wait for too);
reads alone run at several thousand per second. Steady runs (ZeroSync, p95 / p99 ms,
none dropped): courier 80 iterations/s (119 req/s) writes 31 / 42; backup 40
PUT/s 21 / 29; vRPC 500/s 3.5 / 6; archive 100/s 3.6 / 300; validator 500/s
0.2 / 0.4; explorer 500/s 9.5 / 17; publisher 300 accepted sigils/s 16 / 217.
RSS: courier 28 MiB with its 1 GiB store full, 65 MiB with 256 MiB of backups;
publisher/ledger below.

| Ledger run (ZeroSync) | Sigils in window | RSS at end | HWM | Per sigil |
|---|---|---|---|---|
| `RATE=200 DURATION=100` | 20,001 | 1,383 MiB | 1,383 MiB | 70 KiB |
| `RATE=400 DURATION=150` | 59,638 | 2,775 MiB | 3,393 MiB | 47 KiB |

Allocation profile of the first run (heaptrack, Desktop): 94% of the heap's
2.1 GB peak is one table, `HashMap<BranchKey, BranchNode>` in
`sparse_merkle_tree`'s `DefaultStore`, filled by `SmtAccumulator::insert` from
`commit_block`. Each windowed nullifier writes a branch node per tree level
below the shared top, about 240 entries of 166 bytes (40 KB), and the table
doubles when it fills, so the cost steps between 40 and 90 KB per nullifier
and peaks at 1.5x the table while it rehashes. With `B=200` and full 2,000
sigil bundles the window holds 400,000 nullifiers, 15 to 35 GB.

## Limits these runs show

These limits leave out proving ([see above](#load-tests)).

- Courier: one lock around every operation, fsyncs included, so writes cap
  at 50 to 100 per second and a read waits behind them (p50 of a list grows
  with the write load). The courier does not slow the other services: in
  `mixed.js` their latencies are the same with and without 64 courier VUs.
- Ledger: every block commit holds the ledger lock for 100 to 300 ms (3,000
  nullifiers in the window), during which the vRPC, archive, validator and
  explorer wait (`mixed.js`, a block every 5 s). The archive also has 100 to
  300 ms p99 outliers with no block arriving (`archive.js` steady): some of
  its requests hold the same lock that long. Not attributed yet.
- A full courier store of expired entries is freed by the sweep at start (and
  hourly): with 262,144 entries (the 1 GiB cap at the 4 KiB floor) the node
  opens in 1 s, and the sweep, which holds the store lock, takes 5 s to delete
  them all.
- Every connection is a descriptor: with the unit's default of 1024 the node
  stops answering anywhere near 900 parallel connections (45% of requests
  failed at 900 VUs); `LimitNOFILE=65536` in the unit removes that.
