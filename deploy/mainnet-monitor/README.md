# Mainnet node monitor

`mainnet-monitor.py` watches the shielded CSV mainnet node from outside and
sends alerts to a Telegram group through a bot ([setup](#alerts-in-a-telegram-group)),
or posts them to an incoming webhook (Slack- or Mattermost-style,
`{"text": "..."}`). It runs on the staging host, which also runs a CI runner,
so it holds no key: it reads only the node's public endpoints and the mainnet
host's read-only Bitcoin metrics, which that host serves to the staging host's
address alone ([Bitcoin metrics](#bitcoin-metrics)). A systemd timer runs it every 5 minutes
(`glass-mainnet-monitor.timer`), each run a one-shot under a fresh dynamic user
that can write only its state directory (`glass-mainnet-monitor.service`).
Each run also records what it read in a history, from which it draws a
[metrics page](#metrics-page) the staging site serves at `/mainnet-metrics/`.
Python 3.10 or later, standard library only. No host, URL or address is in the
script or the units: [`monitor.env.example`](monitor.env.example) lists every
setting.

## Checks

Each check has a stable key, which its messages name.

| Key | Fails when |
| --- | --- |
| `endpoint <url>` | a URL of `MONITOR_HEALTH_URLS` does not answer 2xx itself, its whole answer read, within `MONITOR_TIMEOUT_SECONDS` of wall-clock time (redirects are not followed, so a `302` to some page that answers `200` is a failure), or its answer is cut off (a reply shorter than its `Content-Length` counts as cut off). |
| `bitcoind` | the mainnet host's Bitcoin metrics (`MONITOR_METRICS_URL`) cannot be read (no 2xx answer of its own, redirects not followed, an answer cut off or not complete within `MONITOR_TIMEOUT_SECONDS`, JSON nested too deep to decode, or one in the wrong shape), or they show its bitcoind off mainnet (`chain` other than `main`), still in its initial block download, more than `MONITOR_MAX_SCAN_LAG_BLOCKS` behind the headers it knows, or with a tip older than `MONITOR_MAX_TIP_AGE_SECONDS` (default 7200; a two-hour gap between blocks comes about once in 160,000 blocks): a bitcoind that has lost its peers. bitcoind is the monitor's only view of Bitcoin, so this check stands in for an outside one. Without the metrics, from a bitcoind off mainnet, or while this check finds it not current (syncing, behind its headers or without new blocks), the `balance` and `scan lag` checks are not judged and keep their status: such metrics never report a low balance nor clear one. `unconfirmed` is judged from the explorer alone. A 503 from the metrics service (its bitcoind unreadable) still carries the host's facts, and `disk` and `units` are judged from it, as from a bitcoind off mainnet or not current, since the host's own facts do not depend on it; metrics that cannot be read otherwise (no answer of the service's own, or one cut off or not JSON) or a 2xx in the wrong shape leave them unjudged. |
| `balance` | the publisher can spend less than `MONITOR_MIN_BALANCE_SATS` at its address: the outputs of the node's DA watch-only wallet there, confirmed and unconfirmed (outputs a pending transaction spends are already left out), as the publisher itself lists them. An earlier DA key's address, whose descriptor the wallet keeps, does not count. Also when the balance is not served (`da_balance` null): the node has not loaded the wallet, or the node has not written its address ([where it is written](../mainnet/README.md#external-monitoring)). |
| `disk` | the mainnet host's root filesystem, as its metrics report it (`disk`: free and total bytes, free being what an unprivileged writer can still use, `df`'s Avail), has less than `MONITOR_MIN_DISK_FREE_PERCENT` (default 15) percent of its size free. A full root filesystem stops the services that write to it, often before any health URL says why. Also when the host could not measure it (`disk` null, `disk_error` saying why: the alert says the space is unknown) or reports it in the wrong shape. 0 turns the check off. |
| `units` | systemd on the mainnet host holds a unit of the mainnet network as `failed` (the metrics' `failed_units`): any `glass-mainnet-*` unit or `glasscoins-node-mainnet.service`. That covers the units no health URL answers for: the ip-intel timer and its service, payouts and the ingress rollback unit. A oneshot that is merely inactive (the ip-intel service between its timer's runs, the ingress rollback unit after boot) is not failed and never alerts; a failed one stays failed until it runs again successfully or `systemctl reset-failed` clears it. Also when the host could not list its units (`failed_units` null, `units_error` saying why, with systemctl's own message when it failed: the alert says it is unknown) or lists them in the wrong shape. The alert names the units; their journals say why. |
| `explorer` | the explorer service (`MONITOR_EXPLORER_URL`: `/status` and `/pending`) cannot be read, does not answer 2xx itself (redirects are not followed), an answer is cut off (a reply shorter than its `Content-Length` counts), or one is in the wrong shape: JSON nested too deep to decode, a `/pending` without a whole `queued_count` of 0 or more, or, under validator sequencing, a `/status` without a valid `publication` summary. The summary is `{ newest, open, oldest_open }` ([API.md](../../API.md#explorer)), which the node reads at once: it is valid when `newest` and `open` are whole numbers of 0 or more and `oldest_open` is `null` exactly when `open` is 0, else `{ ordinal, state }` with an `ordinal` from 1 to `newest`, a `state` of `sequenced` or `posted`, and `open` no more than the blocks from that ordinal to `newest`, and it agrees with `/status`'s `shielded_blocks`, read with it: 0 exactly when `newest` is 0, and otherwise `newest` or one fewer (the listed blocks start at the first signed ordinal, 1, or 2 with a genesis deposit), with `oldest_open` at or above that first listed ordinal. When `/status` cannot be read, the checks below are not judged; a `publication` in the wrong shape leaves the `validator` and `unconfirmed` checks unjudged, and a `/pending` that cannot be read or is in the wrong shape only the `validator` check: `unconfirmed` is judged from `/status` alone. |
| `scan lag` | the explorer's `scanned_height` is more than `MONITOR_MAX_SCAN_LAG_BLOCKS` behind bitcoind's tip: the node's scan has stalled. Judged whenever the metrics give the tip. The two are read a moment apart from the same bitcoind, so a tip below `scanned_height` (a block came between them) says nothing of the lag and leaves the check's status as it was. |
| `sequencing` | `/status` reports a sequencing mode other than `validator`, the mode mainnet runs and the next two checks assume. Under another mode the `validator` and `unconfirmed` checks are not judged. |
| `validator` | `/pending` reports sigils queued (`queued_count` above 0) and the newest ledger block has not changed for more than `MONITOR_STALL_SECONDS`, counted from the later of the block's arrival and the queue's becoming non-empty. The validator sequences only non-empty blocks, so an idle validator with nothing queued is not a stall. A `/pending` that cannot be read, or has no valid `queued_count`, is not an empty queue: it fails `explorer`, and `validator` keeps its status and its clock. |
| `sign-in <provider>` | sign-ins at one of the faucet's login providers (`github`, `x`) keep failing: over the last `MONITOR_SIGN_IN_WINDOW_SECONDS` (default 3600), at least `MONITOR_SIGN_IN_MIN_FAILURES` (default 3) sign-ins failed and more failed than were verified. That catches a provider down (failures and no successes) and one failing most users, while one user's broken or abandoned sign-in never alerts. The alert reads `X sign-in failing: 5 failed, 1 verified in the last 60 min`. The counts are the faucet's `/status` `sign_ins` ([API.md](../../API.md#faucet)), which the monitor reads every run (`MONITOR_FAUCET_URL`) and keeps as readings in its state: `verified` (the provider gave the account, whatever the campaign answered), `failed` (exchanging the code or reading the provider's user info failed, or a campaign sign-in's user info lacked a count an activity minimum needs) and `denied` (the user cancelled at the provider), which never counts. The faucet's `inactive` (campaign sign-ins turned away for too little activity, each also `verified`) is kept with them for the digest and never counts either. Its `young` (campaign sign-ins turned away as made on or after the cutoff) is not read. A window counts the intervals between consecutive readings whose earlier reading falls within it. Once failing, the check resolves only on a window with at least one verified sign-in in which the rule no longer holds: failures with none verified keep it failing, and a window with no sign-ins at all, as at night, leaves it as it was. The faucet keeps its counters in memory and starts them at zero on every start, which its `since` dates: when `since` changes and is no earlier than the last reading, every count of the new process came after that reading and is counted; a `since` earlier than that, or a counter that goes down with the same `since`, leaves that interval out, so a restart can hide sign-ins but never invent failures. A faucet that cannot be read, one released before `sign_ins`, or one giving them in the wrong shape (a count that is not a whole number of 0 or more, or a provider name that is not a short lower-case word) leaves every sign-in check unjudged; a provider the faucet no longer offers resolves. `MONITOR_SIGN_IN_WINDOW_SECONDS=0`, or no `MONITOR_FAUCET_URL`, turns the check off and drops its record without a message. To find the cause, read the faucet's journal on the mainnet host: each failed sign-in logs `faucet: <provider> login failed: <cause>` (or `names: …` for the names service's sign-in), such as an HTTP 403 from the provider's user info. |
| `enrolment <provider>` | accounts enrol through one of the faucet's login providers (`github`, `x`) faster than its limits, as a burst of farmed (bought or aged) accounts would. `MONITOR_ENROLMENT_RATE_GITHUB` (default `600:5 1800:10 3600:15`) and `MONITOR_ENROLMENT_RATE_X` (default `600:6 1800:15 3600:20`) each hold space-separated `WINDOW_SECONDS:LIMIT` pairs (windows of 1 s to a day); the check fails when, over any of its windows, its estimate reaches the limit. The faucet's `/status` (`MONITOR_FAUCET_URL`) says how many accounts enrolled (`enrolled`) and how many sign-ins each provider verified (`sign_ins`), but not which provider an enrolment came through, so the estimate is the lesser of how much `enrolled` and the provider's `verified` grew: every enrolment through a provider is one of its verified sign-ins, while a verified sign-in by an account already enrolled (or turned away) raises neither `enrolled` nor the estimate, so logins alone never alert; enrolments through the other provider can raise it only as far as this provider's verified sign-ins grew. Each run keeps a reading (`enrolments` in the state file: time, `since`, the campaign's `start`, `enrolled` and each provider's `verified`), and a window counts from the oldest reading within it, or up to 60 seconds older (runs start five minutes after the last began, up to 30 s late, so a reading from one window ago is usually a few seconds too old): picked by time, not by count, so missed runs shorten the span a window is judged over and never stretch it, and a window with no reading but this run's counts nothing. The readings are kept for the longest window and 60 seconds, and only since the counts last started: a faucet restart (a new `since`: its sign-in counters start at zero), a new campaign window (a new `start`, or `enrolled` gone down: it counts each window from zero) a provider added or gone, or any count gone down starts them again from that reading, and the check is not judged until it has two. `places` is not read: it jumps at each day's reset. The alert reads `X sign-ins enrolled accounts fast: up to 7 in the last 10 min (alert at 6). They may be farmed accounts. …`, naming each window over its limit, and repeats every `MONITOR_REPEAT_SECONDS` while it lasts; it resolves once every window is under its limit. Alert only: the monitor changes nothing on the faucet; pausing a provider is the operator's call. With no campaign window open (`enrolled` null) nobody can enrol and it passes. A faucet that cannot be read, or gives no `enrolled` or `sign_ins` or gives them in the wrong shape, leaves it unjudged; a provider the faucet no longer offers passes. An empty or `0` setting, or no `MONITOR_FAUCET_URL`, turns that provider's check off and drops its record without a message. |
| `unconfirmed` | the oldest ledger block not yet `l1_confirmed` (`/status.publication.oldest_open`, `sequenced` or `posted`) has waited more than `MONITOR_MAX_UNCONFIRMED_BLOCKS` Bitcoin blocks since it was sequenced. Heights are the node's own view of Bitcoin, its `scanned_height`, which the explorer gives with the summary, so one height both records and ages a block: a block is never overdue when first seen, and the check needs no other source. A node whose scan stalls stops the ages, and one that reports no `scanned_height` leaves the check unjudged; the `scan lag` check reports both. The node keeps no time a block was sequenced, so the monitor keeps a record of `[height, newest ordinal]` entries, one added by each run whose `newest` differs from the last entry's: block n was sequenced no later than the first entry whose newest is n or more, and its age is the height now minus that entry's height. While the alert stands the monitor keeps the highest height it failed at: a lower height (a reorg) cannot resolve it, however many runs it lasts, while the oldest open block would still be overdue at that height. The block landing, or the node's height reaching it, can. When that entry is the first kept (the block was already sequenced when the monitor started, or the entries before it were dropped), the age is a lower bound and the message says `at least`. The node reports the oldest open block whatever is newer: each batch lands on Bitcoin on its own, so a newer block can be `l1_confirmed` while an older one is still `posted`. The alert names the block, its state, its age and how many blocks await L1 confirmation (`open`). The record keeps its newest 2000 entries whether or not blocks are open, so a block a reorg reopens after it was confirmed is still aged from when it was sequenced; entries are added only when `newest` changes, at most one a run, so 2000 cover about a week of sequencing at one run in five minutes. A `newest` below the last entry's means the ledger started again (a new network): the record starts afresh, even on a run without a height. Otherwise, without the node's `scanned_height` the check is not judged and the record is left as it was; a saved record in the wrong shape is dropped when the state is loaded. |
| `admission` | the wallet server's hourly admission counts (`MONITOR_ADMISSION_URL`, its [`GET /metrics/admission`](../../web/README.md#metrics)) cannot be read (no 2xx answer of its own, redirects not followed, cut off, not complete within `MONITOR_TIMEOUT_SECONDS`, not JSON) or are in the wrong shape: `hour` the start of a whole hour, and `current` and `previous` each with a `since` time, whole `requests`, `welcomed`, `refused` and `challenged` of 0 or more and a `top_network_share` from 0 to 1, the previous hour's `since` not before its start. While it fails, `welcome caps` and `welcome network` are not judged and keep their status. A wallet server released before the counts answers 404 and fails this check. |
| `welcome caps` | in the last whole clock hour (the answer's `previous`), the wallet server refused `MONITOR_WELCOME_REFUSED_MAX` (default 20) or more welcome requests at their per-client caps: some address, network or hosting operator keeps asking past its caps. |
| `welcome network` | in the last whole clock hour, one network (an IPv4 /24 or IPv6 /48) made `MONITOR_WELCOME_NETWORK_SHARE_PERCENT` (default 50) percent or more of the welcome requests, and there were at least `MONITOR_WELCOME_NETWORK_MIN_REQUESTS` (default 30): one network is farming welcomes. Fewer requests never fail it. |
| `welcome rate` | the faucet paid `MONITOR_WELCOMES_PER_HOUR_MAX` (default 60) or more new welcomes within the last hour: its `/status` `welcomed` over `welcome_amount` (`MONITOR_FAUCET_URL`), grown since the oldest of the monitor's readings within the hour (one reading a run, kept two hours in the state file as `welcomes`), so the alert never counts a welcome older than an hour, and up to a run's interval of the hour goes unseen. A farm spread over many addresses stays under every client's caps and shows here alone; it needs only the faucet. Not judged until the readings reach back past the hour (the first hour, or after the monitor stopped for a while), nor while the faucet cannot be read or gives no `welcomed` or `welcome_amount`; a `welcomed` that goes down (a new network) starts the readings again. |

The welcome checks say what was seen and over which period, never who: the
wallet server counts by keyed hash and answers aggregates only, and the
faucet's `/status` has totals. Per-client caps and the faucet's welcome sigil
budget already limit what a farm is paid; the alerts tell the operator it is
happening, to decide whether to pause welcomes. The wallet server's counts
are in memory and start at zero when it starts, so an hour it did not count
whole (its `previous.since` later than the hour's start) judges neither
`welcome caps` nor `welcome network`, and their status stands; the next
whole hour judges them. A threshold of 0 turns its check off, and without
`MONITOR_ADMISSION_URL` (or `MONITOR_FAUCET_URL`, for `welcome rate`) the
checks do not run: turning a check off drops its record without a message.

A run ends within `MONITOR_RUN_SECONDS` (default 180, at most 235: 5
seconds below the unit's `TimeoutStartSec` of 4 minutes, after which
systemd stops the run) of wall-clock time. Each request is cut at
`MONITOR_TIMEOUT_SECONDS` of wall-clock time, however slowly its answer
arrives, and the checks stop `MONITOR_TIMEOUT_SECONDS` + 5 seconds before
the run's end, keeping that time to save the state and make the POST. A
check the checks' share did not reach is not judged that run (`skip` in the
output): it keeps its earlier status.

Alerts follow changes: a check that starts failing is reported at once
(`ALERT`), again every `MONITOR_REPEAT_SECONDS` while it keeps failing
(`STILL FAILING`), and once when it recovers (`RESOLVED`). One run sends at
most one webhook POST, with all its messages, each line starting with
`[MONITOR_NAME]`. To Telegram it sends as few messages as fit Telegram's
limit of 4,096 characters, and each one Telegram takes leaves the queue at
once, so a later one failing repeats none; Telegram must also answer `ok`.
In a forum supergroup, the alerts go to the topic `MONITOR_TELEGRAM_TOPIC_ID`
names, or to General without one; while Telegram will not take messages in
that topic (closed or deleted), they go to General with a note saying why,
and each later send tries the topic again; a reminder or recovery of an
outage first reported in General says so. The test alert, and so a deploy,
needs the topic itself: General taking it is a failure.
A group that becomes a supergroup gets a new id from Telegram, which names
it when it refuses a message: the monitor sends there from then on, and
says so in its output. When the alerts go somewhere new (another group,
bot or webhook), the first run there sends, ahead of everything else
queued, an `ALERT` for each check failing until then whose `ALERT` is not
still queued, so the new recipient never meets an ongoing outage first as
a reminder or a bare `RESOLVED`. A reminder or recovery still queued from
an outage whose `ALERT` the old recipient took ends in
`[first reported before alerts came here]`. Only a 2xx answer to the POST itself counts as delivery:
the monitor does not follow redirects, since a followed `302` can turn the
POST into a GET whose `200` would hide the loss. The messages are saved
in the state file before the POST and cleared after its 2xx, so a run stopped
during the POST leaves them queued: delivery is at least once, and a run
stopped after the webhook took them but before clearing them sends them again.
If a send fails, the messages not yet taken stay queued and go out with the
next run's, the failure is logged (never the URL or the token), and the run exits 1, so the unit shows
as failed. The one exception to at-least-once delivery is the queue's cap of
50 messages: a check keeps only its newest queued `STILL FAILING`, and past
50, reminders are dropped first, then digests, then the oldest `ALERT` with its `RESOLVED`
of a check that has more than one such episode queued, then the oldest
episode, then the oldest message. An `ALERT` is lost only when over 50 remain
with no reminder and no check holding two episodes, which takes at least 17
checks changing during one outage (the example configuration watches 22). A `MONITOR_WEBHOOK_URL` that is not an `http` or `https` URL with a
host, a bot token that is not one, or both sinks set is a configuration
error (exit 2), reported without the secret's value. The state file
(`/var/lib/glass-mainnet-monitor/state.json`) is replaced atomically; delete it
to start afresh. The same directory holds the [metrics page](#metrics-page)'s
history (`history.jsonl`) and the page itself (`page/`), which the state file
neither holds nor depends on.

## Digest

Every `MONITOR_DIGEST_SECONDS` (default 3600; 0 turns it off) the monitor
also sends one `DIGEST` message through the same queue, whatever the checks
found:

    [shielded CSV mainnet] DIGEST past 60 min: 4 new wallets (88 in all); 2 enrolled by GitHub/X sign-in (41 this campaign); GitHub sign-ins: 3 verified, 0 failed, 0 cancelled; X sign-ins: 20 verified, 5 failed, 1 cancelled; 23 ledger blocks (1,321 in all); publisher spent 14,200 sats (210,000 spent since 2026-12-18 20:40 UTC); balance 790,000 sats, about 2.3 days at the rate of the last 24 h

- Wallets come from the faucet's `/status` (`MONITOR_FAUCET_URL`): its
  `welcomed`, what welcomes have paid in all, over `welcome_amount`.
  Enrolments are its `enrolled`, the accounts enrolled in the campaign window
  under way; a new window starts that count again. A faucet that cannot be
  read, or one released before these fields, makes the line say so.
- Each provider's sign-ins are the `sign-in <provider>` check's readings of
  the faucet's `sign_ins` over the digest's period, counted as that check
  counts them: how many the provider verified (whether or not the account
  then enrolled), how many failed and how many the user cancelled, then,
  where the faucet gives `inactive`, how many the campaign turned away for
  too little activity (`X sign-ins: 20 verified, 5 failed, 2 cancelled, 3
  turned away for low activity`); a faucet released before `inactive`, or a
  period none of whose readings give it, leaves that part out. A partial
  failure the check leaves alone (fewer failures than verified sign-ins)
  shows here. A provider without two readings in the period, or a faucet
  released before `sign_ins`, is left out.
- Ledger blocks are the explorer's `shielded_blocks`.
- Spend is read off the `balance` check's DA balance, confirmed plus
  unconfirmed: each run's drop from the last reading is spent (fees). A rise
  of 50,000 sats or more is funding (`received`); a smaller one is spend
  given back and comes off what was spent (a reveal's output seen a run
  after its commit, or pending transactions bitcoind dropped, which pay
  their fees again when sent again). It counts from the first run that keeps a
  digest, not from the network's start, and only from readings of a current
  bitcoind. The days left divide the balance by the spend of up to the last
  24 hours.

## Metrics page

After each run (not `--dry-run`, `--test-alert` or `--find-telegram-chat`),
the monitor appends one line to `history.jsonl` in its state directory
(`/var/lib/glass-mainnet-monitor`, mode 0700): one JSON object with what the
run read, as read. Counters are kept as the services give them, not as
differences, so every rate is derived when the page is drawn. A row has
whichever of these the run could read and found valid:

| Field | From |
| --- | --- |
| `t` | the run's time (Unix seconds) |
| `balance`, `tip` | the Bitcoin metrics: the DA balance, confirmed plus unconfirmed, while bitcoind is current; the tip height |
| `shielded_blocks`, `scanned_height`, `newest`, `open`, `queued` | the explorer's `/status`, its `publication` summary and `/pending`'s `queued_count` |
| `welcomed`, `welcome_amount`, `enrolled`, `places`, `campaign` | the faucet's `/status` (`campaign` is the campaign's `start`) |
| `sign_ins` | the faucet's `sign_ins`: `{since, providers: {name: [verified, failed, denied, inactive]}}`, `inactive` left out where the faucet gives none |
| `admission` | the wallet server's last whole hour (`/metrics/admission`'s `previous`): `since`, `requests`, `welcomed`, `refused`, `challenged`, `top_network_share`, and the answer's `hour` (both in Unix seconds) |
| `wallets` | the wallet server's onboarding counts per UTC day (`MONITOR_WALLET_METRICS_URL`, [`GET /metrics`](../../web/README.md#metrics)): every day on the first row of a UTC day and on the first after a row without them, else the newest two days; the page takes each day's counts from the newest row that has them |
| `checks` | every check's result this run: `ok`, `skip`, or the failure's text, without the alert threshold a welcome check's text names (`alert at …`): the page is public, and the thresholds say how many welcomes go unnoticed |
| `backfilled`, `digest`, `faucet` | only on [back-filled](#back-fill) rows |

Reading the wallet counts is not a check: a failed read prints a line and
leaves `wallets` out. The history never holds the webhook's URL, the bot's
token, the group's id, the queued messages or any client's address, and the
failure texts hold no secret either. A row is appended in a single write
(`O_APPEND`, mode 0600), after the run's sends, so it never delays an alert;
a failure to append is printed and changes nothing else. A torn line (a run
stopped midway) is skipped when read, and the next row starts on a line of
its own.

The run then reads the whole history and writes `page/index.html` and
`page/metrics.csv`, each through a temporary file renamed into place, within
the run's budget: with less than 20 seconds of it left after the sends the
page is not rendered that run (a line says so), and rendering stops 2
seconds before the budget's end. A rendering failure is printed and never
changes the run's exit status.

- `index.html` is one self-contained file (no script, style, font or image
  from anywhere else, and no request of any kind) titled *Shielded CSV
  mainnet metrics*, marked `noindex`, in light and dark, readable on a
  phone. Its header gives the newest readings and the last run's time, with
  a note when that run is more than 15 minutes old. A range selector (24 h,
  7 d, 30 d, all) sets every chart: the publisher's balance; sats spent per
  hour (the [digest](#digest)'s rule: a drop is spent, a rise of 50,000 sats
  or more is funding, a smaller rise comes off the hour's spend); ledger
  blocks in all and per hour; blocks awaiting L1 confirmation and sigils
  queued; enrolments and places left today; welcomes paid in all and per
  hour, and welcome sigils per hour (known only from a back-filled
  [faucet journal](#back-fill), blank elsewhere); each provider's sign-ins
  per hour
  (verified, failed, cancelled, turned away for low activity, counted
  between readings as the `sign-in` check counts them, so a faucet restart
  hides sign-ins but never invents any); the wallet server's admission
  counts per whole hour and its busiest network's share; wallets per UTC
  day (created, first coin received, first payment sent, backup restored);
  and a health strip, a row a check and a cell a run, ok, failed or not
  judged, the failure's text on hover (a cell stands for several runs when
  the range is long: failed if any failed). Times are US Central Time. The
  thresholds the checks alert at are not shown. The page draws every run of
  the newest 7 days and one point an hour before that (each series' last
  reading, each hour's worst check result), and the rates are hourly sums,
  so a year of history makes a page of about 1.5 MB.
- `metrics.csv` has a line a run, in this order: `time` (ISO 8601 UTC), `t`
  (Unix seconds), `backfilled`, `balance`, `tip`, `shielded_blocks`,
  `scanned_height`, `newest`, `open`, `queued`, `welcomed`,
  `welcome_amount`, `welcomes` (welcomes paid in all), `enrolled`, `places`,
  `campaign`, `sign_ins_since` (ISO 8601), then `verified`, `failed`,
  `denied` and `inactive` for `github` and for `x` (`github_verified` …
  `x_inactive`), `other_sign_ins` (any other provider,
  `name:verified/failed/denied/inactive` joined by `;`), `admission_hour`,
  `admission_since` (ISO 8601), `admission_requests`, `admission_welcomed`,
  `admission_refused`, `admission_challenged`,
  `admission_top_network_share`, `digest_seconds`, `digest_spent`,
  `digest_funded`, `digest_sign_ins` (back-filled digests),
  `faucet_welcomes`, `faucet_welcome_sigils`, `faucet_github_failed`,
  `faucet_x_failed` and `faucet_other_failed` (any other provider,
  `name:failed` joined by `;`) (a back-filled faucet journal's hour, the one
  ending at `time`), `wallet_day`
  (the run's UTC day) and that day's `wallet_created`,
  `first_coin_received`, `first_payment_sent` and `backup_restored` as known
  by then, and `failing`, how many checks failed, and `failing_checks`,
  their keys joined by `;`. A blank field is a reading the row does not
  have. The page links it as a download.

Everything on the page is already public or on chain: the node's public
endpoints, the faucet's and the wallet server's public counts, and the
publisher's balance, which anyone can read off its address. The cost is one
more GET a run (the wallet counts) and the history's size: a row is about
1.2 KB (5 health endpoints, every key, the newest two days of wallet
counts), so about 125 MB a year at one run in 5 minutes; `metrics.csv` grows
about 22 MB a year. Reading a year of it to render takes about 11 seconds
on a laptop.

The state directory is private, so the unit's `ExecStopPost` copies the
page out after every run, whatever its exit status:
[`publish-page.py`](publish-page.py), run as root, copies `index.html` and
`metrics.csv` from `/var/lib/private/glass-mainnet-monitor/page` (the state
directory's real path under `DynamicUser`) to
`/var/lib/glass-mainnet-metrics-page` (mode 0755, the files 0644, root's),
each through a temporary file renamed into place. The source is writable by
the unprivileged run, so it follows no link (neither the directory nor a
file may be one), copies only regular files of at most 32 MiB, and refuses
anything else. Its exit status is ignored (`-`): a failed copy neither marks
a run failed nor hides a failed one, and it runs after the run's alerts are
sent. The staging site ([`site.caddy`](../staging/site.caddy)) serves that
directory on the wallet host at `/mainnet-metrics/` (`/mainnet-metrics`
redirects there) with `Cache-Control: no-cache`, so a reload shows the
newest run, and `X-Robots-Tag: noindex`, as for every route of that host.

To start afresh, delete `history.jsonl` (and `page/`, or wait for the next
run to draw the empty history).

### Back-fill

`mainnet-monitor.py --backfill` writes history rows for the time before
recording began, from files given on the command line alone (it reads no
setting and asks no service), as JSON lines on stdout, each with
`backfilled` naming its source. Rows of one time from several sources become
one. Each source is optional:

- `--journal FILE`: `journalctl -u glass-mainnet-monitor -o json > FILE`.
  One row a run (lines grouped by the unit's invocation), at its first
  line's time, with `checks` rebuilt from its `ok`, `FAIL` and `skip`
  lines. The journal holds the check results and nothing else: no reading.
- `--state FILE --heights FILE`: a copy of `state.json`, whose `unconfirmed`
  record is `[Bitcoin height, newest ordinal]` entries, and the times of
  those heights (a JSON object `{"height": unix_time}` or lines of `height
  unix_time`, for example from `bitcoin-cli getblockheader`), which make
  rows `{t, newest, scanned_height}` for each height they date. Without
  `--heights` the state is skipped; its digest record holds only totals,
  from which nothing is back-filled.
- `--digests FILE`: a Telegram Desktop export of the alert group
  (`result.json`), or lines of `<time> <message>`, the time in Unix seconds
  or ISO 8601 UTC (`2026-12-19T10:00:00Z`); a line without a time is
  refused. Each `DIGEST` makes a row at its time with the totals it gives
  (`welcomes` in all, `enrolled`, `shielded_blocks`, `balance`) and its
  period's own figures under `digest` (`seconds`, `spent`, `funded`, and
  `sign_ins` per provider), which the page counts for that period in place
  of differences.
- `--faucet-journal FILE`:
  `journalctl -u glass-mainnet-faucet -o json > FILE`. One row a whole UTC
  clock hour, at the hour's end, for every hour from the journal's first
  line's to its last's (an hour without a matching line is zeros: the
  journal shows nothing happened in it; nothing outside that span is
  given), with that hour's figures under `faucet`: `seconds` (3600),
  `welcomes`, the payees of the welcome batches the faucet paid (the N of
  each `faucet: welcomed N on one sigil` line it prints once a batch is
  paid; a claim paid on the same sigil is not counted), `sigils`, how many
  such lines, and `failed`, the failed sign-ins per provider (`github` and
  `x` always, any other the journal names). `failed` counts the same
  sign-ins as the faucet's `/status` `failed` counter: a campaign sign-in
  whose user info could not be read (`faucet: <provider> login failed`) or
  lacks a count the activity minimums need (`faucet: the <provider> user
  info has no follower count|post count`), and a names-service sign-in
  whose user info could not be read (`names: <provider> login failed`),
  which shares that counter. Only the provider and the count are kept:
  no cause or other text from a line reaches a row. The journal gives
  welcomes paid and failed sign-ins only: welcome requests, refusals at
  the caps and challenges, and verified, cancelled or turned-away
  sign-ins, are not in it, and nothing can back-fill them. Its counts are
  its own and need not match the faucet's `/status` totals: those are
  units paid over the current welcome amount, settled batches only, and a
  batch whose coins were made but whose publication then failed is in them
  under another line. So the page never adds the journal's counts to those
  totals or takes one from the other: welcomes in all comes from the totals
  alone. The journal keeps what its retention
  allows; the first and last hours count only the part of them it holds.

Each hour of a per-hour chart takes its figures from one source, so no
stretch of time is counted twice:

- Welcomes per hour: recorded runs, then the faucet journal, then digests.
  What grew between two recorded runs always counts. A journal hour counts
  unless a stretch between two recorded runs touches it. Growth between two
  readings of which one is back-filled (a digest's total) counts, in the
  hour of the later reading as before, unless its stretch touches a journal
  hour. The journal goes before digests because it dates each batch to the
  second, where a digest's growth lands whole in one hour.
- Welcome sigils per hour come from the faucet journal alone.
- Failed sign-ins per hour: a provider's journal count fills an hour that
  no stretch between two recorded readings and no digest period with that
  provider's counts touches; its verified, cancelled and turned-away counts
  stay unknown there (gaps, not zeros).

The wallet server's admission counts cannot be back-filled: it keeps two
hours of them. Its wallet counts need none: the first row holds every day.
The faucet's welcome requests, refusals and challenges cannot be either: no
log line says them.

To merge, stop the timer so no run appends meanwhile, and give the history:

```sh
sudo systemctl stop glass-mainnet-monitor.timer
sudo journalctl -u glass-mainnet-monitor -o json > /root/journal.json
# The faucet runs on the mainnet host: export its journal there and copy it here.
#   sudo journalctl -u glass-mainnet-faucet -o json > /root/faucet-journal.json
sudo python3 /opt/glass-mainnet-monitor/mainnet-monitor.py --backfill \
  --journal /root/journal.json --digests /root/result.json \
  --faucet-journal /root/faucet-journal.json \
  --merge /var/lib/private/glass-mainnet-monitor/history.jsonl
sudo systemctl start glass-mainnet-monitor.timer
```

`--merge` rewrites the history through a temporary file with the original's
owner and mode 0600: rows in time order, back-filled rows only before the
first recorded one and never at a time already there, so recorded rows win
and merging twice adds nothing. Lines that are not valid rows are dropped.
The next run draws them.

## Limitations

- The explorer is the operator's own node, and its answers are taken as
  they are: the monitor does not guard against a stale or lying explorer.
  A `newest` that goes down, as a stale answer would give, starts the
  `unconfirmed` record afresh (and that check's ages then say `at least`).
- A block a reorg returns to `posted` is aged from when it was sequenced,
  not from when it reopened, so an old block reorged out alerts at once.
  That is acceptable: its data is then no longer on Bitcoin.
- A block's age is counted in the node's scanned heights of the runs, so it
  is a lower bound by up to a run's interval. A state file of an earlier
  format is discarded and the record starts afresh.
- Sign-in readings are kept for twice the longer of the sign-in window and
  the digest's period, at most 1000 of them; a state file without them, or
  with them in the wrong shape, starts with none. The monitor's own clock
  times the readings and the faucet's dates `since`, so a restart within
  a clock skew of the last reading leaves that interval out.

## Bitcoin metrics

The staging host has no Bitcoin node, and the mainnet host's bitcoind keeps
its JSON-RPC on that host's loopback. So the mainnet host runs a small
read-only service, [`bitcoin-metrics.py`](../mainnet/bitcoin-metrics.py)
(`glass-mainnet-metrics.service`), that asks its bitcoind a fixed set of
questions with the RPC cookie and serves the answers as one JSON document:
the chain, the tip height and time, the headers it knows, whether it is
still syncing, and the DA balance: what the node's watch wallet holds at
the publisher's current address, which the node writes at each start
(`/run/glasscoins-node-mainnet/publisher-address`, the address alone; the
service never reads the key). No request
chooses a method, parameter or wallet, answers are cached for 10 seconds,
and the service listens only on `127.0.0.3:9580`, reaching nothing but the
loopback. Caddy forwards `GET /monitor/bitcoin` to it from the addresses
in the mainnet deploy's `MAINNET_MONITOR_SOURCE_IPS` alone, the staging
host's, and answers 404 to everyone else; the mainnet deploy checks that
its own runner gets the 404. Nothing it serves is secret (the tip is public
and the DA address's balance is on chain), so the address check keeps
strangers from making bitcoind answer, not data from them.

The same document carries the host checks' facts, read on that host
whether or not bitcoind answers: `disk`, the root filesystem's free and
total bytes, and `failed_units`, the names of the mainnet network's units
systemd holds as failed (`systemctl list-units --state=failed` for
`glass-mainnet-*` and `glasscoins-node-mainnet.service`), so a nearly
full disk or a failed unit
behind no health URL shows here without SSH. From a listing only unit names
matching those patterns are passed on, and one in any other form is
reported as unreadable; no other path is measured. When systemctl fails,
`units_error` carries its exit status and at most 160 characters of its
error message, and nothing else of systemd's text is served. Either fact the host cannot read is null with a
`disk_error` or `units_error`, and the Bitcoin answers are unchanged. A
bitcoind that cannot be read makes the answer a 503 whose body is `error`
and the host's facts alone: the `bitcoind` check reports the 503, and the
host checks are judged from its facts. The service runs under an account of
its own, `glass-mainnet-host-metrics`, which the mainnet installer creates,
with the root filesystem read-only, which leaves `statvfs` the real counts.
To list units, systemctl asks systemd over the D-Bus system socket, a
listing any user with an account may make, so the unit allows Unix sockets
besides its loopback IP. The account is not a dynamic user because
dbus-daemon refuses a caller whose uid it cannot look up, and it cannot look
up dynamic users.

A staging host that moves to another address needs
`MAINNET_MONITOR_SOURCE_IPS` changed and the mainnet network redeployed;
until then the `bitcoind` check fails with an HTTP 404. If the staging host
reaches the mainnet host over IPv6, list its IPv6 address too.

## Public wallet routes

The deploy puts the mainnet wallet's host (the repository variable
`MAINNET_WALLET_HOST`) in place of `MAINNET_HOST` in the example. The
example uses the wallet's public
`explorer_api` URL (`https://<wallet>/explorer-api`) for `MONITOR_EXPLORER_URL`.
The monitor appends `/status` and `/pending` to that base.
`MONITOR_METRICS_URL` is `https://<wallet>/monitor/bitcoin`, which answers
only the staging host. `MONITOR_FAUCET_URL` is the faucet's public base,
`https://<wallet>/faucet`, whose `/status` the sign-in and enrolment checks, the
`welcome rate` check and the digest read. `MONITOR_ADMISSION_URL` is the wallet server's own
`https://<wallet>/metrics/admission`, public like its `/metrics`, which
`MONITOR_WALLET_METRICS_URL` (`https://<wallet>/metrics`) reads for the
[metrics page](#metrics-page).

The `validator` and `unconfirmed` checks need a node whose `/status` carries
`publication` (added with this monitor). The monitor timer can run before that
node release. An older node reports an `explorer` failure due to the missing
summary, and those two checks stay unjudged. The health checks and the
`bitcoind`, `balance` and `scan lag` checks run from their own sources; the
last three need a mainnet release that serves the Bitcoin metrics. The
`disk` and `units` checks need a mainnet release whose metrics report the
host's facts: against an older one they are not judged (`skip disk: … does
not report its disk yet`) and alert nothing, and an older monitor ignores
the added keys, so either side can be deployed first. Deploy the mainnet
release first to have the checks judged from the monitor's first run. Verify
both from the staging host after the mainnet release, using your wallet host
for `MAINNET_HOST`.

```sh
curl -fsS https://MAINNET_HOST/explorer-api/status | python3 -c \
  'import json, sys; p = json.load(sys.stdin)["publication"]; assert p is not None, p; print(p)'
curl -fsS https://MAINNET_HOST/monitor/bitcoin
```

The first prints `{'newest': …, 'open': …, 'oldest_open': …}`: a `KeyError`
means the node predates the summary, and a null summary can also occur on a
follower. The second prints the metrics document: a 404 means the mainnet
release predates them, or this host's address is not in
`MAINNET_MONITOR_SOURCE_IPS`. Without `disk` and `failed_units` in it, the
mainnet release predates the host checks. `failed_units` is a list, empty
when nothing failed: null with a `units_error` means the host could not list
its units, and the error says why (`Transport endpoint is not connected`, for
one, from a release whose metrics unit runs as a dynamic user).

## Deploy on merge

Changes to this directory or the [monitor workflow](../../.github/workflows/deploy-mainnet-monitor.yml)
deploy the monitor to the staging host on push to `main`. The job uses the
existing `staging` Environment and its pinned SSH settings. It installs the
Python script, the metrics page's publish step (`publish-page.py`) and the
monitor service and timer, then enables and starts the timer. Wallet and node releases have their own workflows. Dispatch **Deploy
the mainnet monitor** on `main` to retry a deployment.

Each deploy writes `/etc/glass-mainnet-monitor/monitor.env` from
[`monitor.env.example`](monitor.env.example) on the wallet's host: change a
threshold there, in a pull request, not on the host. `/usr/bin/python3` on
staging must be Python 3.10 or later.

### Alerts in a Telegram group

1. In Telegram, ask [@BotFather](https://t.me/BotFather) for a new bot
   (`/newbot`) and copy the token it gives.
2. Add the bot to the group the alerts should go to.
3. In the repository's settings, under Environments, `staging`, add the
   secret `MAINNET_MONITOR_TELEGRAM_BOT_TOKEN` with the token.
4. Within a day of step 2, merge a change to this directory, or dispatch
   **Deploy the mainnet monitor** on `main`.

For a topic of a forum supergroup other than General: send
`/start@<the bot's username>` in that topic and run
`mainnet-monitor.py --find-telegram-chat` with the token in
`MONITOR_TELEGRAM_BOT_TOKEN`; besides the group's id it names the topic of
the newest message it saw (with `MONITOR_TELEGRAM_CHAT_ID` set, it looks at
that group alone, found by its id, an id it had before becoming a
supergroup, or its `@username` (whose current holder it asks Telegram), and fails if the updates do not show it;
with the bot in several groups and none chosen, it lists each group's). It
names a topic only when it has every recent update: with more than a page
of them, take the id from the topic's link (`t.me/c/<group>/<topic>`). Set the `staging` variable
`MAINNET_MONITOR_TELEGRAM_TOPIC_ID` to it.

The deploy then finds the group in the bot's recent updates (Telegram keeps
them for 24 hours; reading them changes nothing), sends a test message
there, and installs only once the message is through. Later deploys keep
the group, and send a test message only when the alert settings change, as
when the token is replaced. To name the group yourself, as for a bot added
over a day ago, one in several groups, or one with more than 100 recent
updates (Telegram answers one page of them, the oldest first, so a newer
group could be missing: the deploy then refuses to guess), set the
`staging` variable
`MAINNET_MONITOR_TELEGRAM_CHAT_ID` to its id (a group's is negative); the
deploy's error lists the groups it saw. With privacy mode on (the default),
a bot in a group sees only commands, so to make the group show up again,
send `/start@<the bot's username>` there.

### Alerts to a webhook

Without the token in the Environment, the deploy keeps the host's own
`webhook.env`, which must exist: a root-owned file with mode 0600 holding
the line `MONITOR_WEBHOOK_URL=<the incoming webhook's URL>`, a bearer secret.
Editing it with `sudoedit` keeps the URL out of the shell history and the
process list.

```sh
sudo install -d -m 0700 /etc/glass-mainnet-monitor
sudo test -e /etc/glass-mainnet-monitor/webhook.env || \
  sudo install -m 0600 /dev/null /etc/glass-mainnet-monitor/webhook.env
sudoedit /etc/glass-mainnet-monitor/webhook.env
```

### What a deploy checks and changes

Deploy checks the settings it is about to install, and any it keeps from
the host (which must be root-owned, mode 0400 or 0600), before replacing
anything. Every file it replaces must be a regular file or absent: a link
or a pipe there stops the deploy before it reads or changes anything.
Each check's settings must be present: `MONITOR_HEALTH_URLS` (the endpoint
checks) and `MONITOR_METRICS_URL` (the `bitcoind`, `balance` and `scan lag`
checks). To run without one, name it in `MONITOR_OPTIONAL_CHECKS` in
the example (`endpoints`, `metrics`), so a missing line cannot turn a
check off unnoticed. Every health, explorer, metrics, faucet, admission and wallet metrics URL must be http or
https with a host and a numeric port, the explorer's and faucet's with no query or
fragment, and the run's budget must fit the unit's timeout: the check
refuses any value the running service could not use.

A release is the script, the publish step (`publish-page.py`), both units,
the settings the deploy sends, and whether the timer is enabled and running. Deploy records the previous release whole (a copy of each
installed file and the timer's two states) before it changes anything,
stops the timer while it swaps the files (a timer that will not stop, or a
deploy cancelled while stopping it, ends the deploy before any file changes
and starts the timer again), and, when the alert settings change, stops a
run still going too, so it cannot deliver to the old destination what the
new one should hear (its unsent messages stay queued for the next run, as
each send is saved for first), and once the timer is enabled and
active again the release is in place. If any step fails, or deploy is
interrupted (a signal), it puts the previous release back whole: its files,
and the timer enabled or disabled and running or stopped as it was. The
timer comes back only once every file is back and systemd has reloaded
them; if any of that fails, the files may be a mix of two releases, so the
timer is left stopped and disabled. Nor does the restore replace any file
under a timer it cannot stop, unless systemd does not know the timer at all
(a first install that failed before loading it). Deploy deletes its copies of the
previous files only once the new release or the restored one is in place; a
restore that fails keeps them and prints where they are. One deploy runs at
a time: each holds a lock (`/run/lock/glass-mainnet-monitor-install.lock`)
from its first look at the host to its activation or rollback, and another
waits up to 5 minutes for it, then gives up without changing anything.
Deploy keeps the saved state, and `webhook.env` when it sends none. When the
timer first starts, it can immediately run the checks and deliver ordinary
alerts.

`webhook.env` is never in the repository. It holds the sink's secrets: the
bot's token and its group's id, which the deploy writes, or the webhook's
URL, written by hand. The token and the URL are bearer secrets: the monitor
never prints them, and the deploy passes the token in a file, never on a
command line.

A run's output is in `journalctl -u glass-mainnet-monitor`: one line per
check, `ok` or `FAIL`, then what was sent.

## Test the sink and the checks

Under the unit's own settings, without waiting for the timer:

```sh
# One test message to the Telegram group or the webhook; touches no state.
sudo systemd-run --wait --pipe --collect -p DynamicUser=yes \
  -p EnvironmentFile=/etc/glass-mainnet-monitor/monitor.env \
  -p EnvironmentFile=/etc/glass-mainnet-monitor/webhook.env \
  /usr/bin/python3 /opt/glass-mainnet-monitor/mainnet-monitor.py --test-alert

# Every check, and the messages a real run would send now. Nothing is sent
# and the state file is left as it was: the run works on a copy in memory.
sudo systemd-run --wait --pipe --collect -p DynamicUser=yes \
  -p StateDirectory=glass-mainnet-monitor \
  -p EnvironmentFile=/etc/glass-mainnet-monitor/monitor.env \
  /usr/bin/python3 /opt/glass-mainnet-monitor/mainnet-monitor.py --dry-run
```

The [monitor tests](../tests/test_mainnet_monitor.py) exercise the script
against local fakes of the Bitcoin metrics, the explorer, the health endpoints,
the webhook and Telegram's Bot API; the [metrics tests](../tests/test_bitcoin_metrics.py) run the
metrics service against a fake bitcoind and a stand-in systemctl.
