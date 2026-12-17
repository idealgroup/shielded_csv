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
Python 3.10 or later, standard library only. No host, URL or address is in the
script or the units: [`monitor.env.example`](monitor.env.example) lists every
setting.

## Checks

Each check has a stable key, which its messages name.

| Key | Fails when |
| --- | --- |
| `endpoint <url>` | a URL of `MONITOR_HEALTH_URLS` does not answer 2xx itself, its whole answer read, within `MONITOR_TIMEOUT_SECONDS` of wall-clock time (redirects are not followed, so a `302` to some page that answers `200` is a failure), or its answer is cut off (a reply shorter than its `Content-Length` counts as cut off). |
| `bitcoind` | the mainnet host's Bitcoin metrics (`MONITOR_METRICS_URL`) cannot be read (no 2xx answer of its own, redirects not followed, an answer cut off or not complete within `MONITOR_TIMEOUT_SECONDS`, JSON nested too deep to decode, or one in the wrong shape), or they show its bitcoind off mainnet (`chain` other than `main`), still in its initial block download, more than `MONITOR_MAX_SCAN_LAG_BLOCKS` behind the headers it knows, or with a tip older than `MONITOR_MAX_TIP_AGE_SECONDS` (default 7200; a two-hour gap between blocks comes about once in 160,000 blocks): a bitcoind that has lost its peers. bitcoind is the monitor's only view of Bitcoin, so this check stands in for an outside one. Without the metrics, from a bitcoind off mainnet, or while this check finds it not current (syncing, behind its headers or without new blocks), the `balance` and `scan lag` checks are not judged and keep their status: such metrics never report a low balance nor clear one. `unconfirmed` is judged from the explorer alone. |
| `balance` | the publisher can spend less than `MONITOR_MIN_BALANCE_SATS` at its address: the outputs of the node's DA watch-only wallet there, confirmed and unconfirmed (outputs a pending transaction spends are already left out), as the publisher itself lists them. An earlier DA key's address, whose descriptor the wallet keeps, does not count. Also when the balance is not served (`da_balance` null): the node has not loaded the wallet, or the node has not written its address ([where it is written](../mainnet/README.md#external-monitoring)). |
| `explorer` | the explorer service (`MONITOR_EXPLORER_URL`: `/status` and `/pending`) cannot be read, does not answer 2xx itself (redirects are not followed), an answer is cut off (a reply shorter than its `Content-Length` counts), or one is in the wrong shape: JSON nested too deep to decode, a `/pending` without a whole `queued_count` of 0 or more, or, under validator sequencing, a `/status` without a valid `publication` summary. The summary is `{ newest, open, oldest_open }` ([API.md](../../API.md#explorer)), which the node reads at once: it is valid when `newest` and `open` are whole numbers of 0 or more and `oldest_open` is `null` exactly when `open` is 0, else `{ ordinal, state }` with an `ordinal` from 1 to `newest`, a `state` of `sequenced` or `posted`, and `open` no more than the blocks from that ordinal to `newest`, and it agrees with `/status`'s `shielded_blocks`, read with it: 0 exactly when `newest` is 0, and otherwise `newest` or one fewer (the listed blocks start at the first signed ordinal, 1, or 2 with a genesis deposit), with `oldest_open` at or above that first listed ordinal. When `/status` cannot be read, the checks below are not judged; a `publication` in the wrong shape leaves the `validator` and `unconfirmed` checks unjudged, and a `/pending` that cannot be read or is in the wrong shape only the `validator` check: `unconfirmed` is judged from `/status` alone. |
| `scan lag` | the explorer's `scanned_height` is more than `MONITOR_MAX_SCAN_LAG_BLOCKS` behind bitcoind's tip: the node's scan has stalled. Judged whenever the metrics give the tip. The two are read a moment apart from the same bitcoind, so a tip below `scanned_height` (a block came between them) says nothing of the lag and leaves the check's status as it was. |
| `sequencing` | `/status` reports a sequencing mode other than `validator`, the mode mainnet runs and the next two checks assume. Under another mode the `validator` and `unconfirmed` checks are not judged. |
| `validator` | `/pending` reports sigils queued (`queued_count` above 0) and the newest ledger block has not changed for more than `MONITOR_STALL_SECONDS`, counted from the later of the block's arrival and the queue's becoming non-empty. The validator sequences only non-empty blocks, so an idle validator with nothing queued is not a stall. A `/pending` that cannot be read, or has no valid `queued_count`, is not an empty queue: it fails `explorer`, and `validator` keeps its status and its clock. |
| `unconfirmed` | the oldest ledger block not yet `l1_confirmed` (`/status.publication.oldest_open`, `sequenced` or `posted`) has waited more than `MONITOR_MAX_UNCONFIRMED_BLOCKS` Bitcoin blocks since it was sequenced. Heights are the node's own view of Bitcoin, its `scanned_height`, which the explorer gives with the summary, so one height both records and ages a block: a block is never overdue when first seen, and the check needs no other source. A node whose scan stalls stops the ages, and one that reports no `scanned_height` leaves the check unjudged; the `scan lag` check reports both. The node keeps no time a block was sequenced, so the monitor keeps a record of `[height, newest ordinal]` entries, one added by each run whose `newest` differs from the last entry's: block n was sequenced no later than the first entry whose newest is n or more, and its age is the height now minus that entry's height. While the alert stands the monitor keeps the highest height it failed at: a lower height (a reorg) cannot resolve it, however many runs it lasts, while the oldest open block would still be overdue at that height. The block landing, or the node's height reaching it, can. When that entry is the first kept (the block was already sequenced when the monitor started, or the entries before it were dropped), the age is a lower bound and the message says `at least`. The node reports the oldest open block whatever is newer: each batch lands on Bitcoin on its own, so a newer block can be `l1_confirmed` while an older one is still `posted`. The alert names the block, its state, its age and how many blocks await L1 confirmation (`open`). The record keeps its newest 2000 entries whether or not blocks are open, so a block a reorg reopens after it was confirmed is still aged from when it was sequenced; entries are added only when `newest` changes, at most one a run, so 2000 cover about a week of sequencing at one run in five minutes. A `newest` below the last entry's means the ledger started again (a new network): the record starts afresh, even on a run without a height. Otherwise, without the node's `scanned_height` the check is not judged and the record is left as it was; a saved record in the wrong shape is dropped when the state is loaded. |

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
50, reminders are dropped first, then the oldest `ALERT` with its `RESOLVED`
of a check that has more than one such episode queued, then the oldest
episode, then the oldest message. An `ALERT` is lost only when over 50 remain
with no reminder and no check holding two episodes, which takes at least 17
checks changing during one outage (the example configuration watches 12). A `MONITOR_WEBHOOK_URL` that is not an `http` or `https` URL with a
host, a bot token that is not one, or both sinks set is a configuration
error (exit 2), reported without the secret's value. The state file
(`/var/lib/glass-mainnet-monitor/state.json`) is replaced atomically; delete it
to start afresh.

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

A staging host that moves to another address needs
`MAINNET_MONITOR_SOURCE_IPS` changed and the mainnet network redeployed;
until then the `bitcoind` check fails with an HTTP 404. If the staging host
reaches the mainnet host over IPv6, list its IPv6 address too.

## Public wallet routes

Replace `MAINNET_HOST` in the example with the mainnet wallet hostname
(`MAINNET_WALLET_HOST`), without a scheme or path. Use the wallet's public
`explorer_api` URL (`https://<wallet>/explorer-api`) for `MONITOR_EXPLORER_URL`.
The monitor appends `/status` and `/pending` to that base.
`MONITOR_METRICS_URL` is `https://<wallet>/monitor/bitcoin`, which answers
only the staging host.

Run the checks from the staging host once the public routes are available.
Installing the monitor leaves the staging network and its release unchanged.

The `validator` and `unconfirmed` checks need a node whose `/status` carries
`publication` (added with this monitor). An older node answers the health
routes and `/pending` normally but has no `publication`: `explorer` then fails
on every run and the two checks are never judged. The `bitcoind`, `balance`
and `scan lag` checks need a mainnet release that serves the Bitcoin
metrics. Before enabling the timer, check both from the staging host, with
your wallet host for `MAINNET_HOST`:

```sh
curl -fsS https://MAINNET_HOST/explorer-api/status | python3 -c \
  'import json, sys; p = json.load(sys.stdin)["publication"]; assert p is not None, p; print(p)'
curl -fsS https://MAINNET_HOST/monitor/bitcoin
```

The first prints `{'newest': …, 'open': …, 'oldest_open': …}`. A `KeyError` or an
`AssertionError` means the node predates the summary: upgrade it first. The
second prints the metrics document; a 404 means the mainnet release predates
them, or this host's address is not in `MAINNET_MONITOR_SOURCE_IPS`.

## Install

On the staging host, from a checkout of this repository:

```sh
sudo install -d -m 0755 /opt/glass-mainnet-monitor
sudo install -m 0644 deploy/mainnet-monitor/mainnet-monitor.py /opt/glass-mainnet-monitor/
sudo install -d -m 0700 /etc/glass-mainnet-monitor
sudo install -m 0600 deploy/mainnet-monitor/monitor.env.example /etc/glass-mainnet-monitor/monitor.env
sudoedit /etc/glass-mainnet-monitor/monitor.env      # put in MAINNET_HOST
sudo install -m 0600 /dev/null /etc/glass-mainnet-monitor/webhook.env
sudoedit /etc/glass-mainnet-monitor/webhook.env      # one line: MONITOR_WEBHOOK_URL=https://...
sudo install -m 0644 deploy/mainnet-monitor/glass-mainnet-monitor.service \
  deploy/mainnet-monitor/glass-mainnet-monitor.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now glass-mainnet-monitor.timer
```

`webhook.env` is never in the repository: it holds only the line
`MONITOR_WEBHOOK_URL=<the incoming webhook's URL>`, which is a bearer secret.
Editing it with `sudoedit` keeps the URL out of the shell history and the
process list.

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
metrics service against a fake bitcoind.
