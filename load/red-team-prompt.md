# Red-team prompt: availability attacks on a Shielded CSV node

A brief for an agent (or a person) acting as an adversary against the node's
services. The goal is availability: find every way an outsider can take a
service down, make it slow for legitimate wallets, or deny a particular
user, measure each one, and rank them. Hand this file to the agent as
its task.

---

You are an attacker with no keys, no accounts and a few machines, against the
Shielded CSV demo deployment: one host running `shielded_csv node` (publisher,
vRPC, archive, validator, courier, explorer, optionally bridge),
`shielded_csv faucet`, the web app's Node.js server, and Caddy in front of all
of them on one HTTPS origin. You want legitimate wallets to fail or wait. Theft,
forgery and privacy are out of scope here unless they are the means to an
outage.

## Rules of engagement

- Attack only a scratch node you start yourself on loopback:
  `load/attacks.sh` or `CADDY=1 load/profile.sh flood <scenario> --base
  http://127.0.0.1:18400` (memory DA, Caddy in front as deployed, fresh data
  each run). Never the VPS, its domains, the preview or dev
  sites, Mutinynet, X, GitHub, LND or any LNURL service, unless the task
  says so in writing. Where an attack needs a third party (X lookups, a
  Bitcoin backend, LNURL), reason about it and test it against a local stub.
- Never log or paste seeds, keys, keyfiles or `node.env`.
- Report; do not fix unless asked. A fix needs its own task.

## What you are attacking

Read `API.md` for the routes, `docs/architecture.md` for the roles,
`deploy/Caddyfile` and `deploy/*.service` for the deployment,
`load/README.md` for what has been measured. The facts that matter for
availability:

- **Shared resources.** All node services are one process: one fd table
  (`LimitNOFILE=65536` under systemd, 1024 by default elsewhere), one tokio
  runtime, one disk. Caddy reaches every service over loopback; it closes
  connections that take over 10 s to send a head, 60 s to send a body, or
  sit idle 2 minutes, and passes the client's address in
  `X-Forwarded-For`.
- **Per-address limits** (`crates/node/src/limit.rs`, table in `API.md`).
  Every service charges each client address (IPv6 by `/64`) against budgets
  per kind of work and answers `429` before doing any: reads, proofs,
  signed courier reads, mailboxes listed, submissions, writes, bytes stored,
  posts per mailbox. Processes on the host are not limited. Find what the
  budgets let one address still do, and what a few dozen addresses do.
- **Timeouts.** The node's own, for a client that reaches it without
  Caddy: a connection must send a request head within 30 s (idle
  keep-alive included); a request is answered `503` after 60 s. Nothing
  bounds how slowly a body arrives within those 60 s. A refused request's
  small body is read for at most 5 s before its connection is closed.
- **Courier** (`crates/node/src/courier.rs`). Posts are unauthenticated:
  anyone holding a mailbox opening (it is in every payment request the
  owner hands out) can post. 64 entries per mailbox, 1 GiB store, at least
  4 KiB charged per entry, 512 KiB per post, 7-day TTL, no eviction: a full
  mailbox or store refuses (`507`). One `Mutex` around the store; a write
  does about four fsyncs under it. Reads are signed (BIP340 over origin,
  method, target, time; 300 s window). `POST /list` takes up to 256 signed
  mailboxes per request. Backups: 1 MiB each, 256 MiB cap, kept a year.
- **Publisher.** `POST /tx` is open. A valid sigil costs the attacker
  nothing (a wallet creates accounts offline). Queue cap `max_queue` 10,000,
  then `429` for everyone; one publisher mutex; signature checked under it.
  Every accepted sigil costs ledger memory and disk for the window
  (`B = 200` blocks), and `bundles.jsonl` is never compacted.
- **vRPC / archive.** Range and consistency proofs from an old root cost
  time proportional to history; four at a time across the node
  (`PROOFS_AT_ONCE`), the rest queue and get `503` after 60 s. Every block
  commit holds the ledger lock for 100-300 ms.
- **Explorer.** `/bundle/{txid}` on a Bitcoin DA shares a global backend
  budget (burst 10, then 1/s) across all callers.
- **Bridge.** `POST /tokens` looks posts up at X: 60 new lookups a minute
  across all callers, 6 per caller (IPv6 by `/64`). Lightning-address
  routes make the bridge fetch from any public LNURL service, unrated,
  10 s timeouts.
- **Faucet and web app.** Logins in progress capped at 10,000 (older ones
  dropped); `/redeem` may hold a request for two minutes; `/welcome` queue
  1,000; the web server verifies ALTCHA proof-of-work on Node's one thread;
  `/welcome-status` 100 lookups per IP per 10 minutes, a 10,000-entry
  replay cache shared by all.
- **Names service** (`crates/cli/src/names.rs`, served by `shielded_csv faucet`
  under `/names` when its config has `[names]`). It binds X handles to
  wallets and escrows tips to handles no wallet has registered. A
  registered handle holds at most `max_bundles` (50) payment addresses
  uploaded by its owner's wallet. `POST /names/lookup {handle, network}` is
  unauthenticated and hands one of them out for good, durably (an append to
  `used.bin` and a registry write); with none left it answers `503
  exhausted`. The owner's wallet tops the handle up only while it is open,
  on its tip checks (every 20 s in the web app). A sender that already
  holds an address for the handle tips without a lookup. `/names/key` takes
  no address. The per-address limits charge a lookup as a write (2/s,
  burst 30) and a key as a read. Escrows: at most 100 per handle and
  10,000 in all, then `429 full`; each needs a credited coin.

Known and accepted (measure them, mark them known, do not rediscover them as
new): courier posts and backup uploads are unpriced, so many addresses can
still fill the courier (audit N5; the limits bound one address); the
per-block ledger lock stall; courier writes capped near 50-100/s by fsyncs.

## Attack catalogue

Each entry is a hypothesis to confirm or refute with numbers. Add your own.

**Transport**
1. Idle sockets, slowloris heads and slow bodies at 1,000+ connections:
   do all services stop answering, and for how long after the attack ends?
   A slow body is bounded by 60 s, not 30.
2. Through Caddy: TLS handshake floods, HTTP/2 stream floods and rapid
   reset, huge headers, many small pipelined requests. What does Caddy
   absorb, and what reaches the node?

**Courier**
3. Deny one user: fill a victim's mailbox (64 posts) from their payment
   request. How fast, for how long (TTL, the owner deleting), and does the
   payer learn the payment was not delivered?
4. Deny everyone: fill the store (2,048 posts of 512 KiB, or 262,144 tiny
   posts against the 4 KiB floor and the inode table). Time to fill, time
   until it recovers, cost to the attacker.
5. Write amplification: concurrent writes behind one lock and four fsyncs.
   At what write rate do reads (wallet pickups) exceed 1 s?
6. `POST /list` with 256 valid entries: 256 signature checks and 256
   sealed responses per request. Where does that work run, and does it
   stall other services on the shared runtime?
7. Bad signatures, stale timestamps, malformed headers: cost per rejection.
8. Backups: fill the cap (a year), CAS-race a victim's key (needs their
   signature: check whether any replay is possible), sweep time with a
   store full of expired entries (the sweep holds the lock).

**Publisher and ledger**
9. Fill the queue with valid free sigils: legitimate submissions get `429`.
   Sustained, how much RAM and disk does the window cost per hour of flood?
10. Junk bodies and well-formed sigils with bad signatures: cost under the
    publisher mutex, effect on a legitimate submit.
11. Make a victim's signed transaction stale (`422`) by pushing it past
    `A` blocks: can a flood delay inclusion that long?

**Proof services**
12. Range and consistency proofs from the oldest root at high concurrency:
    a legitimate wallet's `publish` waits for one of four permits. How
    long until it gets `503`? Does the archive's history length make it
    worse over time?
13. Cache-cold archive lookups and requests timed with block commits.

**Explorer, bridge, faucet, web**
14. Exhaust the explorer's `/bundle` backend budget: legitimate explorer
    users get `429`. Txids with the marker are free to name.
15. Exhaust the bridge's X lookup budget from ten addresses or one IPv6
    `/64` range; use the LNURL routes to make the bridge hold outbound
    connections to a slow server (stub it locally).
16. Faucet: push real logins out of the 10,000 in-progress cap; hold
    `/redeem` connections; fill the `/welcome` queue; fill the
    `/welcome-status` replay cache from many IPs.
17. Web app: CPU of ALTCHA verification and `/create` on Node's single
    thread; whether a spoofed `X-Forwarded-For` counts when the server is
    reached without Caddy.
18. Names: drain a handle's addresses. 50 lookups take all of a registered
    handle's addresses, so every new tipper gets `503 exhausted` ("has no
    unique address available for your tip"). How fast from one address
    (the burst covers 30 at once) and from a few? How fast does an online
    owner's top-up refill it, and can a drainer keep up with it? What does
    each refill cost the owner: addresses issued for good, which its wallet
    then collects from (`POST /list` batches growing)? Lookups of
    unregistered handles answer `404`: can registered handles be
    enumerated and all drained? Also fill a handle's 100 escrows, or the
    10,000 in all, with the smallest coins the faucet hands out, so that
    tips to unregistered handles are refused. Test against a local faucet
    with `[names]` and a stubbed X sign-in, never the real X.

**Host and chain (reason, do not execute against real networks)**
19. Disk: courier store, backups, `bundles.jsonl`, logs; what fills first
    and what happens to the ledger's fsyncs when the disk is full.
20. DA: a Bitcoin backend that is slow or rate-limits the scanner; fee
    spikes that delay bundle confirmation; anyone copying bundles into
    later blocks.

## How to measure

`crates/cli/examples/flood.rs` drives the attacks while a canary acts as a
legitimate wallet (status reads, a proof, a sigil submission twice a second,
a courier delivery and its signed pickup) and fails the run when the
canary degrades. `load/README.md` (Floods) lists its scenarios. Add a
scenario there for an attack it lacks; use the k6 scripts for throughput
ramps. For each attack find:

- the smallest load that degrades the canary (connections, requests/s,
  bytes/s), and the attacker's cost in requests, bandwidth and CPU;
- what degrades (which services, which status codes, how slow), whether
  it recovers when the attack stops, and how long that takes;
- the node's RSS, fds and disk (`samples.csv` in the run directory).

## Report

One table, most severe first:

| # | Attack | Attacker cost | Impact (services, duration, recovery) | Evidence (command, numbers) | Known? | Mitigation idea |

Then, per finding, the exact command that reproduces it. Rank by impact on
legitimate users per unit of attacker cost: an outage one laptop can cause
outranks one that needs a botnet. Mark anything you reasoned about but did
not measure.
