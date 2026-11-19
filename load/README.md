# Load tests

[k6](https://k6.io) scripts that drive each HTTP service of a node, a script
that runs one against a fresh node while sampling its memory, and a seeded
generator for the requests k6 cannot make itself (signed sigils and signed
backup uploads). Everything runs against a node on a memory DA, so no Bitcoin
network is involved. The services are unaudited demo software, so this tests
latency, limits and memory, not security.

```sh
nix-shell -p k6 jq heaptrack          # k6 1.6 and 2.2 both work; heaptrack is optional
cargo build --release --locked -p glass-cli --bin glass --example load_data
load/profile.sh vrpc -e MODE=ramp     # a fresh node, the vRPC script, RSS and fds in samples.csv
load/table.sh load/runs/vrpc-*/summary.json
```

`profile.sh <script> [k6 args]` starts `glass node --config load/node.toml`
(every service on loopback `18080`-`18130`, `B=200`, `A=100`, fd limit 1024 as
systemd gives a service, the courier in `./courier` of the run directory),
seeds a chain for the read services (`seed.js`, 3,000 sigils), runs the script
with `--summary-export`, and prints the node's RSS and fd peaks. Results land
in `load/runs/<script>-<time>/` (`summary.json`, `k6.log`, `samples.csv`:
`t,rss_kb,hwm_kb,fds,threads,courier_kb` every second, `node.log`). The
request data is made once by `load_data` into `load/runs/data` from a fixed
seed. The generator signs against the genesis root derived from the rendered node config. The profiler reuses complete fixture files when the genesis root, sigil count, CAS key and step counts, fill key count, and seed all match. It regenerates missing files and datasets with an older genesis-only stamp. `load/runs` is not tracked.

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
| `courier.js` | 5% post a 200 KB proof, 45% a 1 KB announcement, 50% list a mailbox and fetch an entry (500 addresses); `MODE=hot` 32 VUs on one mailbox, which must take exactly 64 posts; `MODE=fill` proofs until the store answers `store full` | |
| `backup.js` | `PUT`/`GET /backup/{key}`: VUs race on compare-and-swap chains of signed uploads (64 keys), the losers get `409` and continue from the winner; `MODE=fill` first uploads of 4 KiB to 1 MiB until the cap answers 507 | `load_data` |
| `vrpc.js`, `archive.js` | non-inclusion, inclusion, ranges from the oldest root, consistency, publications, status | seeded chain |
| `validator.js`, `explorer.js` | `/root/{root}`; `/status`, `/blocks`, `/pending`, `/bundle`, `/publication` | seeded chain |
| `publisher.js` | `POST /tx` of valid signed sigils (anchored at genesis, so a node takes them for 100 blocks: use a fresh node), `/status`, `/health`; a `429 backlogged` is the node's own bound and counted apart | `load_data` |
| `mixed.js` | courier load (`COURIER_VUS`), wallet-style proof requests and `POST /tx` at fixed rates, and a canary asking every service's `/health` 20 times a second; thresholds on the canary's p99 (250 ms) and each route's p95. Run with `COURIER_VUS=0` for the baseline | seeded chain |
| `web.js` | `/`, `/metrics`, `POST /create` of the web app server (`PORT=18300 node server.js` in `web/` after `npm run build`; not started by `profile.sh`) | |
| `seed.js` | `profile.sh` runs it: the first `SEED_SIGILS` sigils, then waits for the blocks | `load_data` |

`restart.sh` kills the node (SIGKILL) under courier load, restarts it, and
checks that every file the courier held is still there and unchanged, none is
half written, and the courier serves again.

Other settings: `SEED` (the scripts' PRNG), `LOAD_BUNDLE`/`LOAD_INTERVAL`
(sigils per block, seconds between flushes; the node publishes one block per
scan poll, about 5 s), `LOAD_STORE_MB`/`LOAD_BACKUP_MB` (courier caps),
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
Each write request has its own expected status codes, so composing scripts in
the mixed workload does not change which responses count as successful.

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
