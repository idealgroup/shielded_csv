# Load tests

[k6](https://k6.io) scripts that drive each HTTP service of a node, a script
that runs one against a fresh node while sampling its memory, and a seeded
generator for the requests k6 cannot make itself (signed sigils, signed
backup uploads and the courier's signed reads). Everything runs against a node on a memory DA, so no Bitcoin
network is involved. The services are unaudited demo software, so this tests
latency, limits and memory, not security.

**Proving depends on the run.** The default remains Mock. For native
MORPS proofs, generate a public directory with `glass morps keygen` and
set `LOAD_MORPS_KEYS` to the resulting file. The faucet then proves real
test payments on the in-memory network. k6's simulated wallets do not
run browser proving. The older benchmark numbers below used Mock.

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
the node's CPU time over the second's wall time, 100 per busy core, then
`k6_rss_kb,k6_cpu_pct,k6_fds` for k6 on the same host; `node.log`). The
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
| `web.js` | `/`, `/metrics`, `POST /create` of the web app server (`PORT=18300 node server.js` in `web/` after `npm run build`, or `WEB=1`) | |
| `faucet.js` | a new wallet's faucet traffic: `/status`, `POST /welcome` (a request of its own, `503` `full`/`empty` counted apart) and `/welcome-status` on the welcome listener; one in `SIGNIN_EVERY` (10) also signs in (`/login/github`, the mock provider, `/callback`, `POST /tokens`); `REDEEM_RATE` (30 a minute) first tokens spent on `POST /redeem`, a scenario of its own | `FAUCET=1` |
| `spike.js` | the launch spike: new wallets a second at each of `LEVELS`, with the open tabs, pending-coin reads, `POST /tx` and a canary they bring; below | `FAUCET=1 WEB=1`, `load_data` |
| `tabs.js` | signed courier `POST /list` alone at `LEVELS` lists a second (1,000 to 16,000), one a second per visible wallet tab: the courier's tab capacity | `load_data` |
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
block every `block_time_ms` (2 s), batches to the memory DA, 1,637-byte
receipts. For either template, `profile.sh` fills the placeholder with
a fresh disposable signer generated in each run directory using OpenSSL
and `glass node keygen`. Allow time for one 65,536-leaf subtree. Keep
the directory private and never reuse a signer's key or records. When
running k6 independently pass `-e SEQUENCING=validator` for these receipts.
The default L1 receipt check still requires 64 bytes. `PORT_OFFSET` (default 0)
moves every port, Caddy's `18400` too, and the URLs the runners give k6 and
`flood`, so a run can sit beside a node that holds `18080`-`18130`
(`PORT_OFFSET=1000`: `19080`-`19130`). On moved ports the default datasets
are `load/runs/data-port<offset>` (and `data-spike-port<offset>`): their
uploads and signed reads name the courier's origin, and each run rewrites
`signed.json`, so runs beside each other keep their own. Before it makes
any data, a run reserves its offset until it exits
(`load/runs/.reserved-port<offset>`, naming its pid and run directory), so
a second `profile.sh` or `restart.sh` on the same offset refuses to start
rather than rewrite the first's fixtures while it reads them; a reservation
whose pid is gone is taken over. It then refuses while anything answers on
a port it would bind. A `DATA` set by hand is not reserved: runs on
different offsets given the same one share it.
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

`samples.csv` gains `faucet_rss_kb,faucet_cpu_pct,faucet_fds`. k6 logs each
row it saw accepted, and each redeem paid, to `console.log`
(`--console-output`; the records are read in any `--log-format`), and `faucet_data` writes the courier mailbox each row
is paid at (`welcome-mailboxes.json`, `redeem-mailboxes.json`). After k6,
`profile.sh` waits up to `FAUCET_DRAIN` seconds (300) until every one of
those recipients has a proof at the courier. The faucet hands a coin over
only once the publisher holds its sigil, so a proof means the payout was
made and published. A recipient counts once
however often it was delivered to, so re-deliveries cannot hide a missing
one, and stand-in proofs in `load_data`'s mailboxes are not looked at. A
drain that does not finish fails the run, as does a missing `summary.json`
(`--summary-mode disabled`), which leaves nothing to check. It then prints the batches from
the faucet's log, `welcomed N on one sigil` and `publishing N welcomes`
(made, then published by a later cycle), the rate made from the first
batch to the last, and the recipients delivered to and the re-deliveries.
That rate is the launch's real welcome throughput.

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

## Launch spike

`FAUCET=1 WEB=1 load/profile.sh spike` asks how many new wallets a second
the services take. `WEB=1` runs `web/server.js` (`npm ci` in `web/` first)
on `18300` with `TRUST_PROXY=loopback`, a fixed `CAPTCHA_HMAC_KEY` and
`FAUCET_WELCOME_URL` at the faucet's welcome listener. It serves a copy of
`WEB_DIST` (default `web/dist`, a built app) from the run directory.
Beside it runs `load/solver.mjs` on `18310` (`SOLVER_THREADS`, 4): it
solves the server's challenges for k6 with the browser's own code path
(altcha-lib's `solveChallenge` over `web/`'s Argon2id). `samples.csv` gains
`<name>_rss_kb,<name>_cpu_pct,<name>_fds` for the faucet, the web server,
the solver and k6, which share the host. The spike uses its own
dataset, `load/runs/data-spike`, with `LOAD_FILL_KEYS` (64,000) fill keys
for one backup upload a wallet and `LOAD_SIGILS` (100,000) sigils, and
20,000 welcome requests (`FAUCET_WELCOMES`; the default levels take
15,505). A plan that needs more welcome requests or stand-in proofs than
the dataset contains stops before it starts. The seeding step still needs
its own sigils.

Each new wallet is one iteration, made at `LEVELS` a second (25, 50, 100,
200, 400), each level for `STEP_SECS` (20), with its own thresholds. A
wallet does what the browser does on a first visit:

- `GET /` and the files `index.html` preloads, with `Accept-Encoding: br,
  gzip` and an empty cache (about 1.1 MB on the wire with this build);
- the vRPC's non-inclusion of a fresh nullifier, the faucet's `/status` and
  the server's `/welcome-retry`;
- `POST /create` of a welcome request of its own, from an address in a /24
  of its own (`X-Forwarded-For`), as `captcha.js` does it. A `challenge`
  is solved by the solver, then the wallet waits what a device would
  (`SOLVE_SECS`, default the server's estimate for one desktop core, 0.6 s
  × 2^(level − 1): 9.6 s at the surge's level 5), and sends the solution,
  up to 3 rounds. The server's `busy`, a `429` with `{ "error": "busy",
  "retry_after": <seconds> }` (its challenge queue full, or the client's
  challenge limiter), is waited out and asked again, up to `BUSY_TRIES`
  (10). Outcomes are counted apart: queued free, queued once solved, and
  the refusals for capacity: gave up busy, still challenged after 3 rounds,
  each challenge at a higher level than the one solved (unsolved), and
  `welcome: false` `full`. Anything else is an operational failure,
  `create_failed` by error: `welcome: false` `unavailable` or another
  error, an unexpected status or any other `429` (`http 429
  rate_limited`), a lost connection, `create malformed` (an answer that is
  not a JSON object with a `welcome` or a challenge with its level),
  `solver malformed` (no solution with an integer `counter` and a
  lowercase hex `derivedKey` of the challenge's key length and prefix), a
  challenge the solver could not solve, `solution rejected` (a solution
  answered with a challenge no higher than its own: the server checked it
  and refused it), or `exception`. Each wallet's own
  /24 stays far inside the challenge limiter (20 at once an address, 60 a
  /24), so a busy answer in this run is the server's queue;
- one 4 KiB first backup upload, while `fill.json`'s rows last. It must
  be stored (`204`). A `507` (the backup cap full) is counted apart as
  backups full and fails the level: a new wallet's first backup must be
  kept.

Each level also brings what those wallets leave behind. Open tabs (level ×
`SESSION_SECS`, 60, or `TABS`; at most `POLL_MAX`, unbounded by default)
each send one signed courier `POST /list` a second (four mailboxes each). Pending welcome coins make about
`PENDING_SECS` (5) × 2 vRPC proof reads a second for each new wallet, at a
fixed rate, since k6 cannot follow each wallet's timeline. There are also
`POST /tx` at `TX_RATE` (20) a second, each level on sigils of its own
(`TX_RATE` × `STEP_SECS` + 1 from `FIRST_SIGIL`), and a canary on every service's
`/health` (the web server's `/welcome-retry`) 20 times a second. With
`PROOFS=1`, each new wallet also brings a stand-in coin proof of
`PROOF_BYTES` (200 KiB, as `courier.js`), at most `PROOF_RATE` (50, what
the faucet pays) a second. It is posted to a mailbox, then fetched and
deleted with signatures `load_data` made (`--proofs`, `SPIKE_PROOFS`
8,000). Real proof sizes are unknown while PCD proofs are stubs, so this
stands in for them.

For a sustained spike, `profile.sh` starts the `load_data --serve-spike`
example on loopback port 18320 (plus `PORT_OFFSET`) and sets
`SPIKE_FIXTURES` for k6. It reads the same synthetic dataset and rendered
config as the seeder. Each polling VU fetches one four-mailbox list body
(`/lists/{VU}`, so the VUs spread over the mailboxes) and refreshes it
every two minutes. The helper re-signs the bodies on demand once they are
a minute old, so a body sent is at most three minutes old, within the
courier’s five-minute clock window. Stand-in proof fetches and deletes
receive fresh signatures for their fixture row.

Each publisher iteration uses its own row and signs its transaction at a
verified current vRPC window proof (cached for at most one second).
Pending reads refresh their explorer sample every 30 seconds, scheduling
the next refresh before trying this one. A recent sample with nothing
landed keeps the last good one (setup's at first). A refresh that throws
or returns a malformed sample (roots and nullifiers must be non-empty
lists of non-empty strings) fails the `pending chain sample well-formed`
check and also keeps the last good one, so the vRPC reads continue. A
sample past the node's retention then fails the vRPC reads through the
error thresholds. The spike requires HTTP 200 and the sequencing mode’s
receipt length for every fresh transaction: under `profile.sh spike` a
`429` or `409` on `POST /tx` fails the level's checks, including in a
`CADDY=1` shared-address run, where the node's per-caller limits can
answer it. The standalone `publisher.js`, and direct k6 runs without
`SPIKE_FIXTURES`, still count them apart. The helper verifies the
returned signature against the pinned publisher key, the exact fixture
sigil and its original anchor. `receipts_unverified` counts the
transactions submitted whose outcome is not settled: each is counted
before its `POST /tx` and taken back when the node refuses it (a non-200,
already a failed check) or the helper's verdict is `204`, so an accepted
transaction left unverified fails the level, including when `gracefulStop`
interrupts the iteration anywhere in between without recording a check.
The publisher's every-tenth `/status` and `/health` follow the verdict.
`fixtures_outstanding` counts fixture requests (helper inputs, receipt
verdicts, explorer refreshes) sent but not returned, and must also end
each level at 0. Each is bounded by `FIXTURE_TIMEOUT_SECS` (default 10),
which should stay below `GRACE_SECS`, so a stalled one fails as a
timed-out request rather than vanishing in an interrupted iteration.
Fixture requests carry `target:fixture`
and must all succeed. The service error threshold also runs on
`target:service`, so extra generator requests cannot dilute it. The
helper is stopped with the run. Direct k6 invocations without
`SPIKE_FIXTURES` use the static, time-limited dataset.

A level holds when the canary's p99 is under `CANARY_P99_MS` (250), every
route's p95 under `P95_MS` (500), the wasm under `P95_WASM_MS` (2,000),
`/create` under `P95_CREATE_MS` (2,500), fewer than `ERR_RATE` (1%) of
requests fail, and its correctness holds: every check passes, and no
`/create` fails operationally, no backup is refused full and no data runs
out (`checks`, `create_failed`, `backups_full`, `data_exhausted`, each
per level). `/create` waits behind the server's queue of challenges,
which it bounds at 150 (about 2 s of work) before answering busy. Dropped
iterations fail a level only in the canary, which has VUs to spare. A drop
there means k6 itself, or every service, fell behind. Elsewhere drops are
counted.

The faucet pays at most about 100 welcomes a block (50 a second at 2 s
blocks). From 50 wallets a second its backlog passes 100, the server's
surge starts, and most `/create`s answer challenges, which is expected.
Making a challenge costs the server one Argon2id key (16 MiB, about 27 ms;
17 ms on an M4) on a pool of 2 threads. It mints at most about 74
challenges a second (about 115 on an M4), and past 150 waiting it answers
`busy`. That bound, not the node, is why `/create` fails from 100 wallets a
second. The challenges keep the deployed memory, so making one costs what
it will at launch. `CAPTCHA_COUNTER` (1/32 here, deployed 15) makes their
counters 0 or 1, so the solver needs one or two keys per challenge.
Deployed, a level-5 counter is drawn from 240 to 480 (15 to 30 at level 1,
× 2^4), about 360 keys, 9.7 s of one desktop core: the solver on one host
would take the CPU it is measuring. After k6, `profile.sh` reports how many welcomes
were paid while the load ran and how many were still queued.
`load/table.sh` prints one column a level: each route's p95, the canary's
p99, failures, `/create` outcomes, checks failed, receipts unverified and
fixtures outstanding (`-` without fixtures), backups full, KB a wallet
and MB/s over the level's length (`step_secs`, which the run records). Its
`failed %` row counts `target:service` requests when the run has fixtures
(all of the level's requests otherwise, and in older summaries), and
`fixture failed %` the fixture helper's.

```sh
cargo build --release --locked -p glass-cli --bin glass --example load_data --example faucet_data
scripts/build-wasm.sh web/client/pkg  # then web/dist, as web/README.md builds it
(cd web && npm ci && npm run build)
NOFILE=65536 WEB_NOFILE=65536 FAUCET_NOFILE=65536 FAUCET=1 WEB=1 PROFILER=none load/profile.sh spike
load/table.sh load/runs/spike-*/summary.json
NOFILE=65536 SEQUENCING=validator PROFILER=none load/profile.sh tabs -e LEVELS=4000,6000,8000,10000,12000
```

On a target host, run `profile.sh` there with all processes on the one
host. k6 then competes with the services for CPU. To keep it off the host,
run k6 on a second machine and point `PUBLISHER`, `VRPC`, `ARCHIVE`,
`COURIER`, `VALIDATOR`, `EXPLORER`, `FAUCET_URL`, `WELCOME_URL`, `WEB`,
`CREATE_URL` and `SOLVER` at it. Use fixtures from the same rendered node
config. For a sustained external run, forward the helper’s loopback port
over the private test connection and set `SPIKE_FIXTURES` to the
forwarded URL on the generator. Static signed reads expire and
genesis-anchored transactions age out. Caddy keeps its own client address
in `X-Forwarded-For` unless the k6 host is in its `trusted_proxies`.
Without that, every wallet is one address, and `/create`'s per-address
limits answer instead.

With `CADDY=1`, k6 reaches the node's services, the faucet (`/faucet`) and
the web app (`/`) through Caddy (`deploy/Caddyfile`'s paths and timeouts).
Seeding and `POST /create` still go direct. On one host every request then
reaches the node as one address, `127.0.0.1`, and its per-caller limits
answer most requests `429`. That is what a shared address does, so the run
measures Caddy's cost for the static app and not capacity. A
`profile.sh spike` run fails its levels' checks on any `429` or `409` to
`POST /tx`, so there publisher throttling shows as failure. The
single-host faucet sends sealed payment uploads directly to the local
courier by default. Set
`FAUCET_LOCAL_DELIVERY=false` to measure delivery through the proxy
instead. macOS has only `127.0.0.1` on
loopback, so k6's `--local-ips` cannot spread the clients here. A capacity
run through Caddy needs a second machine, or Linux, where 127/8 is all
loopback, with many source addresses.

### Checking faucet delivery under shared-address load

Build the release CLI and browser app first. Supply an unused `RUN_DIR`
per invocation or let the script choose. The reduced fixture counts below
are for these short scenarios. Each run builds fresh wallet data.

```sh
mkdir -p target
target/release/glass morps keygen target/load-morps.bin >/dev/null
export LOAD_MORPS_KEYS="$PWD/target/load-morps.bin" FAUCET=1 CADDY=1 PROFILER=none
export LOAD_SIGILS=10000 LOAD_CAS_KEYS=16 LOAD_CAS_STEPS=40 LOAD_FILL_KEYS=4096
export FAUCET_WELCOMES=700 FAUCET_SIGNINS=90 FAUCET_REDEEMS=8 FAUCET_DRAIN=110
export NOFILE=65536 FAUCET_NOFILE=65536 WEB_NOFILE=65536
load/profile.sh faucet -e MODE=steady -e RATE=2 -e DURATION=15 -e REDEEM_RATE=0 -e SIGNIN_EVERY=10
load/profile.sh faucet -e MODE=steady -e RATE=10 -e DURATION=25 -e REDEEM_RATE=12 -e SIGNIN_EVERY=10
WEB=1 load/profile.sh spike -e LEVELS=10,25 -e STEP_SECS=12 -e GRACE_SECS=12 -e TABS=900 -e TX_RATE=10 -e WALLET_VUS=120
```

Compare `delivered` and `faucet courier HTTP 429 responses` independently
of `backups_rate_limited` and the publisher's `backlogged` count. The
spike checks every public backup and still fails on throttled uploads.
Under `profile.sh spike` a `429` or `409` on `POST /tx` also fails the
level's checks, so a `backlogged` count above zero there means the spike
failed; the standalone `publisher.js` counts them apart.
For a low-rate control use `LEVELS=1,2`, `TABS=20` and `TX_RATE=1`.
Keep the shared-address test as a pressure check. Confirm capacity with
independent client addresses and the intended Linux services before launch.

### Measured on this M4 Mac

These numbers leave out proving ([see above](#load-tests)), and
`PROOF_BYTES` only stands in for a proof's size. Repeat them once a MORPS
prover is integrated before sizing a host from them.

Measured on an M4 Mac (10 cores, 24 GB) with everything on one host,
validator sequencing, `NOFILE=65536 WEB_NOFILE=65536 FAUCET_NOFILE=65536`,
solving with `CAPTCHA_COUNTER` 1/32 and the default `SOLVE_SECS`. Times are
p95 in ms (the canary's worst p99):

| level (wallets/s) | 25 | 50 | 100 | 200 | 400 |
| --- | --- | --- | --- | --- | --- |
| web index / js / wasm | 0.6 / 0.9 / 2.6 | 4.7 / 4.1 / 13 | 510 / 201 / 694 | 1,599 / 1,586 / 867 | 1,196 / 1,565 / 746 |
| `POST /create` | 1.3 | 53 | 3,800 | 1,797 | 2,217 |
| admitted, s | 0 | 9.7 | 29 | 34 | 28 |
| courier list / backup | 14 / 21 | 23 / 25 | 239 / 397 | 1,074 / 5,184 | 1,443 / 3,142 |
| vRPC non-inclusion / range | 0.4 / 0.5 | 1.8 / 3.1 | 181 / 236 | 1,013 / 2,336 | 1,135 / 1,849 |
| canary worst p99 | 0.5 | 7.4 | 282 | 1,493 | 465 |
| failed | 0% | 0% | 6.0% | 25% | 38% |
| queued free / once solved | 501 / 0 | 273 / 727 | 0 / 1,571 | 0 / 1,734 | 0 / 818 |
| `busy` answers / gave up | 0 / 0 | 0 / 0 | 5,328 / 1 | 11,357 / 138 | 25,405 / 355 |
| dropped wallets / tab lists | 0 / 0 | 0 / 3 | 180 / 32,490 | 856 / 200,998 | 2,440 / 369,051 |
| wallets' MB/s | 29 | 57 | 63 | 38 | 45 |

Levels 25 and 50 held. At 50 the surge was on, and three in four wallets
solved a level-5 challenge and were admitted 9.7 s later (p95). The faucet
accepted 5,624 welcomes over the ramp and paid 5,617 while the load ran,
with 7 left at the end; each of the 5,624 recipients then had its proof
at the courier, none twice. Admissions outran its 50 a second only during
the levels from 100, and it caught up in the pauses between levels. From 100 the server
answered `busy`: challenges are minted on two threads, and admission (p95
29 s) caps new wallets near 80 a second. The host was also out of CPU. k6
used up to 8 cores and 10 GB, the node 3.5, and the web server and the
solver 2 to 3.5 each. k6 dropped iterations, and from 100 the canary did
too. Beyond 50 these numbers describe this machine, not the node.

Peaks: node 155 MiB, 349% CPU, 7,581 fds; faucet 135 MiB, 27% CPU, 4,456
fds; web server 485 MiB, 220% CPU, 4,219 fds. With the faucet at its
unit's 1,024 fds, a ramp failed at 100. The faucet could not write its
keyfile (`Too many open files`): one batch of 100 welcomes was signed and
not published, and went out on a later cycle; deliveries failed and were
retried. All 5,602 recipients got their proof, 2,640 of them first after
the load ended and 1,486 more than 5 s after the last batch, and 819
proofs were delivered again to recipients that had theirs. Its `/status` p95 reached 22 s. With
the node and the web server at 1,024 fds, the earlier ramp lost the
courier (`500 Too many open files`) and crashed the web server (`EMFILE`).
macOS's listen backlog (`kern.ipc.somaxconn` 128) resets some of k6's new
connections under load; Linux allows 4,096. `lsof` reports at most 10,000
fds.

With `PROOFS=1` (200 KiB proofs at up to 50 a second, levels 25, 50, 100),
25 a second held: proof post, fetch and delete p95 56 to 66 ms. At 50 a
second, 10 MB/s of proofs, the courier fell behind. Post, fetch, delete and
list p95 were 1.3 to 1.5 s, and vRPC range proofs on the same node took
7 s. Courier writes stop keeping up between 25 and 50 such proofs a second
alongside the rest.

Through Caddy (levels 25 and 50), the static app's p95 matched the direct
run (index 4.3 ms, wasm 13 ms at 50). 75% of all requests were the node's
`429`s for one address.

### The courier's tab capacity

`load/profile.sh tabs` sends signed `POST /list`s alone at `LEVELS` lists a
second; see the table above. A level holds while p95 stays under `P95_MS`
(500), fewer than `ERR_RATE` (1%) fail and k6 drops fewer than `DROP_RATE`
(1%) of its lists, so a level that served much less than its rate does not
pass. `load/table.sh` prints each level's lists served a second, latency,
failures and drops. On this Mac (`NOFILE=65536`, validator
sequencing), ramps from 4,000 and from 6,000 held up to 10,000 lists a
second, at p95 3.3 ms and 4.2 node cores. At 12,000 the host ran out of CPU
(node up to 7.5 cores, k6 5). k6 then grew to 4,000 connections, and only
8,200 lists a second were served without failing, at p95 660 ms. A ramp
from 1,000 broke earlier, at 8,000 (5,300 served, p95 970 ms), once a stall had k6 open
4,000 connections. The courier holds about 10,000 visible tabs while its
connections stay few, and less once they multiply.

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
