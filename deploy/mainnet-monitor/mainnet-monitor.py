#!/usr/bin/env python3
"""Watch a shielded CSV mainnet node from outside and send alerts to a Telegram
group or a webhook.

One run checks the node once and exits; a systemd timer runs it every few
minutes (glass-mainnet-monitor.timer). It holds no key: it reads the node's
public endpoints and the mainnet host's read-only Bitcoin metrics (what its
own bitcoind reports, with the host's free disk and failed units), and
sends alerts through a Telegram bot or to an incoming webhook. It also
watches for welcome coins being farmed, from the wallet server's hourly
admission counts and the faucet's /status (see check_admission() and
check_welcome_rate()), and for campaign sign-ins being farmed, from how
fast accounts enrol (see check_enrolments()). Every
MONITOR_DIGEST_SECONDS it also sends a DIGEST: new wallets, enrolments and
how sign-ins ended at each provider (from the faucet's /status), ledger
blocks, and what the publisher spent (see track()). Every host, URL and
address comes from the environment (monitor.env.example lists them;
README.md says what each check means). Python 3.10+, stdlib only.

    mainnet-monitor.py              check, alert on changes, save state
    mainnet-monitor.py --dry-run    check and print what would be sent;
                                    nothing is sent and the state file is
                                    left as it was (the run works on a copy)
    mainnet-monitor.py --test-alert send one test message, touch no state
    mainnet-monitor.py --find-telegram-chat
                                    print the id of the one group the
                                    Telegram bot's recent updates show it in
    mainnet-monitor.py --backfill [--journal F] [--state F --heights F]
                       [--digests F] [--faucet-journal F] [--merge HISTORY]
                                    history rows for the time before
                                    recording began, from those files alone

After each real run it appends one row of what it read to history.jsonl in
its state directory and renders page/index.html, a self-contained page of
charts, and page/metrics.csv from the whole history (see record_run()).

Exit status: 0 when every message due was delivered (checks may still be
failing), 1 when the sink did not take them (they stay queued in the
state file and are sent with the next run's), 2 on a configuration error.
A webhook gets one POST a run with every message; Telegram gets as few
messages as fit its length limit, and each one taken leaves the queue.
The queue is saved before each send, so delivery is at least once: a run
stopped after the sink took messages but before it saved them as sent
sends them again, except past the queue's cap (MAX_OUTBOX messages): a
check keeps only its newest queued reminder, and past the cap reminders go
first, then the oldest episodes (an ALERT with its RESOLVED) of a check with
several queued, then the oldest messages (see queue()).

A run ends within MONITOR_RUN_SECONDS of wall-clock time: the checks stop
early enough to leave time for saving the state and one send, and
checks the budget did not reach are not judged that run.

MONITOR_WEBHOOK_URL is a bearer URL and MONITOR_TELEGRAM_BOT_TOKEN a bearer
token: neither is ever printed, logged or put in an error message.
"""
from __future__ import annotations

import argparse
import calendar
import contextlib
import csv
import functools
import hashlib
import http.client
import json
import os
import re
import signal
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

STATE_FILE = "state.json"
STATE_VERSION = 6
USER_AGENT = "shielded-csv-mainnet-monitor/1"
MAX_BODY = 4 * 1024 * 1024
# The most of an HTTP 503's body read (fetch()'s `keep_503`): the metrics
# service's own 503 is a short JSON object.
MAX_503_BODY = 64 * 1024
# Bodies are read this much at a time, the run's deadline checked between.
CHUNK = 16 * 1024
# Undelivered messages kept for the next run (see the module docstring).
MAX_OUTBOX = 50
# The longest text Telegram's sendMessage takes, in UTF-16 code units, and
# what a batch leaves of it for a note added when the topic is unavailable.
TELEGRAM_LIMIT = 4096
TELEGRAM_NOTE_ROOM = 160
# The most updates one getUpdates answer holds.
TELEGRAM_UPDATES_PAGE = 100
TELEGRAM_API = "https://api.telegram.org"
TELEGRAM_TOKEN = re.compile(r"[0-9]+:[A-Za-z0-9_-]+")
# A group's id (negative), or a public channel's @name.
TELEGRAM_CHAT = re.compile(r"-?[0-9]+|@[A-Za-z][A-Za-z0-9_]{4,31}")
# Seconds kept back from the checks, beyond the webhook POST's own timeout,
# for saving the state.
RESERVE_SECONDS = 5
# The unit's TimeoutStartSec, in seconds: systemd stops a run after it.
UNIT_TIMEOUT_SECONDS = 240
SATS_PER_BTC = 100_000_000
# No balance can exceed all the bitcoin there will ever be.
MAX_SATS = 21_000_000 * SATS_PER_BTC
OPEN_STATES = ("sequenced", "posted")
# The most [height, newest] entries the unconfirmed check keeps (see
# check_unconfirmed()); past it the oldest go.
MAX_HISTORY = 2000
# The highest ordinal /blocks can list first: the ledger's first signed
# ordinal (first_signed_ordinal() in crates/core/src/ledger) is 2 under
# validator sequencing with a genesis deposit, whose block 1 is the
# ledger's own, and 1 otherwise.
MAX_FIRST_LISTED = 2
# A sign-in provider's name as the faucet's /status gives it, and how the
# messages write the ones it offers.
PROVIDER_NAME = re.compile(r"[a-z0-9_-]{1,32}")
PROVIDER_LABELS = {"github": "GitHub", "x": "X"}
# The most readings of the faucet's sign-in counters kept (see
# check_sign_ins()); past it the oldest go.
MAX_SIGN_IN_SAMPLES = 1000
# The enrolment rate check's limits for each provider it watches when its
# setting (MONITOR_ENROLMENT_RATE_<PROVIDER>) is unset: space-separated
# WINDOW_SECONDS:LIMIT pairs (see check_enrolments()).
ENROLMENT_RATE_DEFAULTS = {"github": "600:5 1800:10 3600:15", "x": "600:6 1800:15 3600:20"}
# The longest window a limit may have, which bounds the readings kept.
MAX_ENROLMENT_WINDOW = 86400
# A failed unit's name as the mainnet host's metrics give it (UNIT in
# deploy/mainnet/bitcoin-metrics.py), and the most a listing holds.
HOST_UNIT = re.compile(r"(glass-mainnet-[a-z0-9@_.-]{1,80}|glasscoins-node-mainnet)\.[a-z]{1,16}")
MAX_FAILED_UNITS = 100
GIB = 1024 ** 3


class ConfigError(Exception):
    pass


class FetchError(Exception):
    """A failed request. `body` is an HTTP 503's body when fetch() was asked
    to keep it and could read it whole (see fetch()), else None."""

    body = None


class BudgetSpent(FetchError):
    """The run's time budget ran out before or during a request: the check
    asking is not judged, rather than failed."""

    def __init__(self):
        super().__init__("the run's time budget ran out")


class Skipped(str):
    """A check's result when it was not judged this run, with the reason. It
    keeps its earlier status; the run prints it."""


def env_int(name, default):
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        value = int(raw)
    except ValueError:
        raise ConfigError(f"{name} must be a whole number") from None
    if value < 0:
        raise ConfigError(f"{name} must not be negative")
    return value


def env_list(name):
    return os.environ.get(name, "").split()


def env_rate_limits(name, default):
    """The [(window seconds, limit)] pairs of setting `name`, shortest
    window first: `default` when it is unset, none (no check) when it is
    empty or 0."""
    raw = os.environ.get(name)
    raw = default if raw is None else raw.strip()
    if raw in ("", "0"):
        return []
    limits = {}
    for pair in raw.split():
        match = re.fullmatch(r"([0-9]{1,9}):([0-9]{1,9})", pair)
        window, limit = (int(match[1]), int(match[2])) if match else (0, 0)
        if not 0 < window <= MAX_ENROLMENT_WINDOW or limit == 0 or window in limits:
            raise ConfigError(f"{name} must be space-separated WINDOW_SECONDS:LIMIT pairs, each window "
                              f"once and from 1 to {MAX_ENROLMENT_WINDOW} seconds, each limit above 0 "
                              "(empty or 0: no check)")
        limits[window] = limit
    return sorted(limits.items())


def url_valid(url, base=False):
    """Whether `url` is http or https with a host, and a port, if it names
    one, that is a number the HTTP client accepts (reading `port` raises on
    any other). A `base`, which the monitor appends paths to, has no query
    or fragment either: `/status` after one would land in it, not in the
    path. Never raises, so no exception can carry the URL into a
    traceback."""
    try:
        parts = urllib.parse.urlsplit(url)
        parts.port  # noqa: B018 -- raises ValueError on a port that is no number
        if base and ("?" in url or "#" in url):
            return False
        return parts.scheme in ("http", "https") and bool(parts.hostname)
    except Exception:  # noqa: BLE001 -- the text could quote the URL
        return False


def load_config(need_sink):
    config = {
        "name": os.environ.get("MONITOR_NAME", "").strip() or "shielded CSV mainnet",
        "health_urls": env_list("MONITOR_HEALTH_URLS"),
        "explorer": os.environ.get("MONITOR_EXPLORER_URL", "").strip().rstrip("/"),
        "metrics": os.environ.get("MONITOR_METRICS_URL", "").strip(),
        # The faucet's base URL, whose /status gives the digest its counts.
        "faucet": os.environ.get("MONITOR_FAUCET_URL", "").strip().rstrip("/"),
        # The wallet server's hourly admission counts (/metrics/admission)
        # and the thresholds of the welcome checks (see check_admission()
        # and check_welcome_rate()); a threshold of 0 turns its check off.
        "admission": os.environ.get("MONITOR_ADMISSION_URL", "").strip(),
        # The wallet server's onboarding counts per UTC day (GET /metrics),
        # kept in the history for the metrics page only: no check reads it.
        "wallet_metrics": os.environ.get("MONITOR_WALLET_METRICS_URL", "").strip(),
        "welcome_refused_max": env_int("MONITOR_WELCOME_REFUSED_MAX", 20),
        "welcome_share_percent": env_int("MONITOR_WELCOME_NETWORK_SHARE_PERCENT", 50),
        "welcome_min_requests": env_int("MONITOR_WELCOME_NETWORK_MIN_REQUESTS", 30),
        "welcomes_per_hour_max": env_int("MONITOR_WELCOMES_PER_HOUR_MAX", 60),
        # How often the digest is sent; 0: never.
        "digest_seconds": env_int("MONITOR_DIGEST_SECONDS", 3600),
        "min_balance": env_int("MONITOR_MIN_BALANCE_SATS", 1_000_000),
        "max_tip_age": env_int("MONITOR_MAX_TIP_AGE_SECONDS", 7200),
        "max_unconfirmed": env_int("MONITOR_MAX_UNCONFIRMED_BLOCKS", 6),
        "stall_seconds": env_int("MONITOR_STALL_SECONDS", 600),
        "max_scan_lag": env_int("MONITOR_MAX_SCAN_LAG_BLOCKS", 6),
        # The `disk` check's threshold, a percentage of the root
        # filesystem's size (see check_host()); 0 turns it off.
        "min_disk_free_percent": env_int("MONITOR_MIN_DISK_FREE_PERCENT", 15),
        "repeat_seconds": env_int("MONITOR_REPEAT_SECONDS", 3600),
        # The sign-in check's window (0: no check) and the failures in it
        # that can fail it (see check_sign_ins()).
        "sign_in_window": env_int("MONITOR_SIGN_IN_WINDOW_SECONDS", 3600),
        "sign_in_min_failures": env_int("MONITOR_SIGN_IN_MIN_FAILURES", 3),
        # Each provider's enrolment rate limits, [(window, limit)]; none:
        # no check for it (see check_enrolments()).
        "enrolment_rate": {
            "github": env_rate_limits("MONITOR_ENROLMENT_RATE_GITHUB", ENROLMENT_RATE_DEFAULTS["github"]),
            "x": env_rate_limits("MONITOR_ENROLMENT_RATE_X", ENROLMENT_RATE_DEFAULTS["x"]),
        },
        "timeout": env_int("MONITOR_TIMEOUT_SECONDS", 15) or 15,
        "run_seconds": env_int("MONITOR_RUN_SECONDS", 180),
        "webhook": os.environ.get("MONITOR_WEBHOOK_URL", "").strip(),
        "telegram_token": os.environ.get("MONITOR_TELEGRAM_BOT_TOKEN", "").strip(),
        "telegram_chat": os.environ.get("MONITOR_TELEGRAM_CHAT_ID", "").strip(),
        # A forum supergroup's topic for the alerts; unset: the General topic.
        "telegram_topic": os.environ.get("MONITOR_TELEGRAM_TOPIC_ID", "").strip(),
        # Only tests point this elsewhere.
        "telegram_api": os.environ.get("MONITOR_TELEGRAM_API", "").strip().rstrip("/") or TELEGRAM_API,
    }
    if config["webhook"] and config["telegram_token"]:
        raise ConfigError("set either MONITOR_WEBHOOK_URL or MONITOR_TELEGRAM_BOT_TOKEN "
                          "(webhook.env), not both")
    if need_sink and not config["webhook"] and not (config["telegram_token"] and config["telegram_chat"]):
        raise ConfigError("no alert sink: set MONITOR_TELEGRAM_BOT_TOKEN and MONITOR_TELEGRAM_CHAT_ID, "
                          "or MONITOR_WEBHOOK_URL (webhook.env)")
    if config["webhook"] and not url_valid(config["webhook"]):
        raise ConfigError("MONITOR_WEBHOOK_URL must be an http or https URL with a host "
                          "(webhook.env; its value is not shown)")
    if config["telegram_token"] and not TELEGRAM_TOKEN.fullmatch(config["telegram_token"]):
        raise ConfigError("MONITOR_TELEGRAM_BOT_TOKEN is not a bot token as @BotFather gives it "
                          "(webhook.env; its value is not shown)")
    if config["telegram_chat"] and not TELEGRAM_CHAT.fullmatch(config["telegram_chat"]):
        raise ConfigError(f"MONITOR_TELEGRAM_CHAT_ID: {config['telegram_chat']!r} is not a chat id "
                          "(a group's is a negative number) or a channel's @name")
    if config["telegram_topic"] and (not config["telegram_token"]
                                     or not re.fullmatch(r"[1-9][0-9]{0,9}", config["telegram_topic"])):
        raise ConfigError(f"MONITOR_TELEGRAM_TOPIC_ID: {config['telegram_topic']!r} is not a topic id "
                          "(a positive number) for the Telegram bot's group")
    if not url_valid(config["telegram_api"], base=True):
        raise ConfigError("MONITOR_TELEGRAM_API is not an http or https URL with a host")
    # Every URL must be one the HTTP client requests: a check of any other
    # (data:, file:) could pass without asking the network anything.
    for setting, urls, base in [
            ("MONITOR_HEALTH_URLS", config["health_urls"], False),
            ("MONITOR_EXPLORER_URL", [config["explorer"]] if config["explorer"] else [], True),
            ("MONITOR_FAUCET_URL", [config["faucet"]] if config["faucet"] else [], True),
            ("MONITOR_METRICS_URL", [config["metrics"]] if config["metrics"] else [], False),
            ("MONITOR_ADMISSION_URL", [config["admission"]] if config["admission"] else [], False),
            ("MONITOR_WALLET_METRICS_URL", [config["wallet_metrics"]] if config["wallet_metrics"] else [],
             False)]:
        for url in urls:
            if not url_valid(url, base):
                raise ConfigError(f"{setting}: {url!r} is not an http or https URL with a host "
                                  "and a numeric port" + (", and no query or fragment" if base else ""))
    if config["min_disk_free_percent"] > 100:
        raise ConfigError("MONITOR_MIN_DISK_FREE_PERCENT must be at most 100")
    if config["run_seconds"] <= config["timeout"] + RESERVE_SECONDS:
        raise ConfigError(f"MONITOR_RUN_SECONDS must be more than MONITOR_TIMEOUT_SECONDS "
                          f"+ {RESERVE_SECONDS}: the run keeps that long for saving and the POST")
    if config["run_seconds"] + RESERVE_SECONDS > UNIT_TIMEOUT_SECONDS:
        raise ConfigError(f"MONITOR_RUN_SECONDS must be at most {UNIT_TIMEOUT_SECONDS - RESERVE_SECONDS}: "
                          f"systemd stops a run after TimeoutStartSec ({UNIT_TIMEOUT_SECONDS} s), "
                          "and the run must save its state and send its alerts before then")
    state_dir = (os.environ.get("STATE_DIRECTORY", "").split(":")[0]
                 or os.environ.get("MONITOR_STATE_DIR", ""))
    config["state_dir"] = Path(state_dir) if state_dir else None
    # Wall-clock deadlines (time.monotonic()): the run's, and the checks',
    # which leave the POST's timeout and RESERVE_SECONDS before it.
    start = time.monotonic()
    config["run_end"] = start + config["run_seconds"]
    config["checks_end"] = config["run_end"] - config["timeout"] - RESERVE_SECONDS
    return config


# --- HTTP -------------------------------------------------------------------


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """Refuse every redirect, so the 3xx raises HTTPError. A followed redirect
    could turn a webhook POST into a GET whose 2xx would count as delivery, or
    let a health route's redirect to some generic page count as healthy."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class _Cut(Exception):
    """Raised by the alarm when a request outlives its wall-clock limit."""


def _on_alarm(signum, frame):
    raise _Cut()


@contextlib.contextmanager
def wall_clock_limit(seconds):
    """Interrupt the block with _Cut after `seconds`. Socket timeouts bound
    each read, not the whole exchange: a server sending a byte at a time,
    headers included, could otherwise hold a request without end."""
    if not hasattr(signal, "setitimer"):
        yield
        return
    previous = signal.signal(signal.SIGALRM, _on_alarm)
    signal.setitimer(signal.ITIMER_REAL, max(seconds, 0.001))
    try:
        yield
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def exchange(opener, request, timeout, budget_end, *, check_length):
    """Send `request` and return the answer's body, all within `timeout`
    seconds of wall-clock time and before `budget_end`. Running out of the
    first raises FetchError, of the second BudgetSpent. Other errors
    (HTTPError for a non-2xx answer included) pass through. With
    `check_length`, a body shorter than its Content-Length is a FetchError:
    a chunked body cut off raises IncompleteRead, but one with a length
    reads short without raising."""
    start = time.monotonic()
    end = min(start + timeout, budget_end)
    budget_first = budget_end < start + timeout

    def cut():
        return BudgetSpent() if budget_first else FetchError(
            f"no complete answer within {timeout} s")

    if end <= start:
        raise BudgetSpent()
    try:
        with wall_clock_limit(end - start), opener.open(request, timeout=end - start) as response:
            chunks, size = [], 0
            while size <= MAX_BODY:
                if time.monotonic() >= end:
                    raise cut()
                chunk = response.read1(min(CHUNK, MAX_BODY + 1 - size))
                if not chunk:
                    break
                chunks.append(chunk)
                size += len(chunk)
            body = b"".join(chunks)
            if len(body) > MAX_BODY:
                raise FetchError(f"the answer is larger than {MAX_BODY} bytes")
            declared = response.headers.get("Content-Length")
            if check_length and declared is not None and not getattr(response, "chunked", False):
                try:
                    expected = int(declared.strip())
                except ValueError:
                    expected = None
                if expected is not None and len(body) != expected:
                    raise FetchError(f"the answer was cut off: {len(body)} of {expected} bytes")
            return body
    except _Cut:
        raise cut() from None
    except (FetchError, urllib.error.HTTPError):
        raise
    except Exception:
        # A socket timeout at the limit is the limit too.
        if time.monotonic() >= end - 0.01:
            raise cut() from None
        raise


def error_body(error, deadline):
    """Up to MAX_503_BODY bytes of `error`'s body, read before `deadline`
    (time.monotonic()), or None: on any trouble reading it, a larger body,
    or one shorter than its Content-Length."""
    try:
        with error:
            left = deadline - time.monotonic()
            if left <= 0:
                return None
            with wall_clock_limit(left):
                body = error.read(MAX_503_BODY + 1)
            if len(body) > MAX_503_BODY:
                return None
            declared = error.headers.get("Content-Length")
            if declared is not None and int(declared.strip()) != len(body):
                return None
            return body
    except Exception:  # noqa: BLE001 -- any trouble reading it: no body
        return None


def fetch(url, config, *, follow_redirects, keep_503=False):
    """GET `url` and return its body; FetchError on anything but a 2xx,
    including a malformed URL, a body larger than MAX_BODY, a response cut
    off mid-body and one not complete within MONITOR_TIMEOUT_SECONDS;
    BudgetSpent when the checks' share of the run's time runs out first.
    Without `follow_redirects` a 3xx is a failure: the node's own routes must
    answer 2xx themselves, not send the reader to some other page. With
    `keep_503`, an HTTP 503's FetchError carries the 503's body (`body`),
    read within the same deadline; None when it could not be read whole."""
    # One deadline for the whole request: a 503's body is read within it too.
    deadline = min(time.monotonic() + config["timeout"], config["checks_end"])
    try:
        request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
        opener = (urllib.request.build_opener() if follow_redirects
                  else urllib.request.build_opener(NoRedirect))
        return exchange(opener, request, config["timeout"], config["checks_end"], check_length=True)
    except FetchError:
        raise
    except urllib.error.HTTPError as error:
        if 300 <= error.code < 400:
            raise FetchError(f"HTTP {error.code} (redirects are not followed)") from None
        failure = FetchError(f"HTTP {error.code}")
        if keep_503 and error.code == 503:
            failure.body = error_body(error, deadline)
        raise failure from None
    except urllib.error.URLError as error:
        raise FetchError(str(error.reason)) from None
    except http.client.HTTPException as error:
        raise FetchError(type(error).__name__) from None
    except (OSError, ValueError) as error:
        raise FetchError(type(error).__name__ + (f": {error}" if str(error) else "")) from None


def fetch_json(url, config, *, keep_503=False):
    """A JSON answer from the mainnet host (its explorer or its Bitcoin
    metrics), which must answer directly. `keep_503` as for fetch()."""
    body = fetch(url, config, follow_redirects=False, keep_503=keep_503)
    try:
        return json.loads(body)
    # Nesting past the decoder's limit raises RecursionError: not JSON either.
    except (ValueError, RecursionError):
        raise FetchError("the answer is not JSON") from None


def post_webhook(url, text, timeout, run_end):
    """POST {"text": text}. Returns None when the POST itself answered 2xx,
    else a reason that never contains the URL."""
    body = json.dumps({"text": text}).encode()
    try:
        request = urllib.request.Request(url, data=body, method="POST", headers={
            "Content-Type": "application/json", "User-Agent": USER_AGENT})
        opener = urllib.request.build_opener(NoRedirect)
        exchange(opener, request, timeout, run_end, check_length=False)
        return None
    except urllib.error.HTTPError as error:
        if 300 <= error.code < 400:
            return f"the webhook answered HTTP {error.code} (redirects are not followed)"
        return f"the webhook answered HTTP {error.code}"
    except BudgetSpent:
        return "the run's time budget ran out during the POST"
    except FetchError:
        return f"the webhook gave no complete answer within {timeout} s"
    except Exception as error:  # noqa: BLE001 -- report the kind, never the text
        return f"the webhook could not be reached ({type(error).__name__})"


class TelegramError(Exception):
    """The Bot API refused a call. `reason` never holds the token."""

    def __init__(self, reason, parameters=None, description=""):
        super().__init__(reason)
        self.reason = reason
        self.parameters = parameters if isinstance(parameters, dict) else {}
        self.description = description


def telegram_call(config, method, payload):
    """Call a Bot API method and return its `result`; TelegramError on any
    failure. The token is in the URL, so no error text is built from it or
    from an exception that could quote it."""
    token = config["telegram_token"]

    def clean(text):
        # Redacted before it is cut, so no cut can leave part of the token.
        text = str(text)
        for secret in (token, token.partition(":")[2]):
            if secret:
                text = text.replace(secret, "...")
        return text[:300]

    # One deadline for the whole call: a refusal's body is read within it too.
    deadline = min(time.monotonic() + config["timeout"], config["run_end"])
    try:
        request = urllib.request.Request(
            f"{config['telegram_api']}/bot{token}/{method}", data=json.dumps(payload).encode(),
            method="POST", headers={"Content-Type": "application/json", "User-Agent": USER_AGENT})
        opener = urllib.request.build_opener(NoRedirect)
        body = exchange(opener, request, config["timeout"], config["run_end"], check_length=True)
    except urllib.error.HTTPError as error:
        # The Bot API explains a refusal in a small JSON body.
        try:
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError()
            with wall_clock_limit(left):
                answer = json.loads(error.read(64 * 1024))
            description, parameters = answer.get("description"), answer.get("parameters")
        except Exception:  # noqa: BLE001 -- any trouble reading it: the status alone
            description, parameters = None, None
        reason = f"Telegram answered HTTP {error.code}"
        if 300 <= error.code < 400:
            reason += " (redirects are not followed)"
        if isinstance(description, str):
            reason += f": {clean(description)}"
        raise TelegramError(reason, parameters,
                            clean(description) if isinstance(description, str) else "") from None
    except BudgetSpent:
        raise TelegramError("the run's time budget ran out during the call to Telegram") from None
    except FetchError:
        raise TelegramError(f"Telegram gave no complete answer within {config['timeout']} s") from None
    except Exception as error:  # noqa: BLE001 -- report the kind, never the text
        raise TelegramError(f"Telegram could not be reached ({type(error).__name__})") from None
    try:
        answer = json.loads(body)
    except (ValueError, RecursionError):
        raise TelegramError("Telegram's answer is not JSON") from None
    if not isinstance(answer, dict) or answer.get("ok") is not True:
        raise TelegramError("Telegram did not accept the call")
    return answer.get("result")


def send_telegram(config, state, text, *, fallback=True, where=None):
    """Send one message to the group, in its alert topic if one is set.
    Returns None once Telegram took it, else a reason. A group that became a
    supergroup has a new id, which Telegram names in its refusal: the message
    goes there, and so does every later one (state's telegram_moved), so
    alerts keep arriving without a change of settings. A topic Telegram will
    not take (deleted or closed) costs no alert: the message goes to the
    General topic with a note why, and the next send tries the topic again.
    Without `fallback` (the test alert, which must prove the topic) that is
    a failure. `where`, a dict, is told whether the message went to General
    in place of the topic."""
    configured = config["telegram_chat"]
    moved = state.setdefault("telegram_moved", {})
    chat = moved.get(configured, configured)
    topic = config["telegram_topic"]
    for _ in range(3):
        message = {"chat_id": chat, "text": text, "disable_web_page_preview": True}
        if topic:
            message["message_thread_id"] = int(topic)
        try:
            telegram_call(config, "sendMessage", message)
            return None
        except TelegramError as error:
            new = error.parameters.get("migrate_to_chat_id")
            if isinstance(new, int) and not isinstance(new, bool) and str(new) != str(chat):
                print(f"the Telegram group {chat} is now the supergroup {new}: sending there "
                      "from now on (MONITOR_TELEGRAM_CHAT_ID can be set to it)", file=sys.stderr)
                moved[configured] = chat = new
                continue
            unavailable = error.description.lower()
            if fallback and topic and ("thread" in unavailable or "topic" in unavailable):
                print(f"the Telegram topic {topic} took no message ({error.reason}): "
                      "sending to the General topic", file=sys.stderr)
                text += f"\n(sent to General: alert topic {topic} is unavailable: {error.description[:100]})"
                topic = None
                if where is not None:
                    where["general"] = True
                continue
            return error.reason
    return "Telegram refused the message three times"


def find_telegram_chat(config):
    """The groups the bot's recent updates (Telegram keeps them for 24
    hours) show it in, as {id: (title, topic)}, where topic is the forum
    topic of the newest message the bot saw there (None: the General topic,
    or no message), whether those updates are all there are, and the ids
    groups had before a move to a supergroup ({old id: current id}):
    the groups it was added to or saw a message in, less those it has left,
    each under its id after any move to a supergroup. getUpdates
    without an offset confirms none of them, so this changes nothing on the
    bot; but it answers at most a page, the oldest first, so a full page may
    leave out a newer group."""
    updates = telegram_call(config, "getUpdates", {"timeout": 0, "limit": TELEGRAM_UPDATES_PAGE})
    if not isinstance(updates, list):
        raise TelegramError("Telegram's updates are not a list")
    events, moves = [], {}
    for update in updates:
        if not isinstance(update, dict):
            continue
        for kind in ("message", "edited_message", "my_chat_member"):
            item = update.get(kind)
            chat = item.get("chat") if isinstance(item, dict) else None
            if not isinstance(chat, dict) or chat.get("type") not in ("group", "supergroup"):
                continue
            ident = chat.get("id")
            if not isinstance(ident, int) or isinstance(ident, bool):
                continue
            # A move to a supergroup shows in the old group (migrate_to) and
            # in the new one (migrate_from): either names both ids.
            new, old = item.get("migrate_to_chat_id"), item.get("migrate_from_chat_id")
            if isinstance(new, int) and not isinstance(new, bool):
                moves[ident] = new
            if isinstance(old, int) and not isinstance(old, bool) and old != ident:
                moves[old] = ident
            member = item.get("new_chat_member") if kind == "my_chat_member" else None
            status = member.get("status") if isinstance(member, dict) else None
            thread = item.get("message_thread_id")
            topic = (thread if kind != "my_chat_member" and item.get("is_topic_message") is True
                     and isinstance(thread, int) and not isinstance(thread, bool) else None)
            events.append((ident, str(chat.get("title", "")), status in ("left", "kicked"),
                           kind != "my_chat_member", topic))

    def current(ident):
        seen = set()
        while ident in moves and ident not in seen:
            seen.add(ident)
            ident = moves[ident]
        return ident

    # Every event under the group's id after its moves, so leaving the
    # supergroup counts against the group it came from too.
    found = {}
    for ident, title, left, is_message, topic in events:
        ident = current(ident)
        if left:
            found.pop(ident, None)
        elif is_message or ident not in found:
            found[ident] = (title, topic if is_message else None)
        else:
            found[ident] = (title, found[ident][1])
    aliases = {str(old): current(old) for old in moves}
    return found, len(updates) < TELEGRAM_UPDATES_PAGE, aliases


def text_length(text):
    """Length as Telegram counts it: UTF-16 code units."""
    return len(text.encode("utf-16-le")) // 2


def batches(config, messages):
    """The texts to send, in order, each with how many queued messages it
    carries: for a webhook one text with them all; for Telegram as few as
    fit its limit, each with whole messages (one too long alone is cut)."""
    lines = [f"[{config['name']}] {message['text']}" for message in messages]
    if not config["telegram_token"]:
        return [(len(lines), "\n".join(lines))] if lines else []
    limit = TELEGRAM_LIMIT - TELEGRAM_NOTE_ROOM
    result, current, size = [], [], 0
    for line in lines:
        if text_length(line) > limit:
            line = line.encode("utf-16-le")[:2 * (limit - 1)].decode("utf-16-le", "ignore") + "\u2026"
        if current and size + 1 + text_length(line) > limit:
            result.append((len(current), "\n".join(current)))
            current, size = [], 0
        size += text_length(line) + (1 if current else 0)
        current.append(line)
    if current:
        result.append((len(current), "\n".join(current)))
    return result


def deliver(config, state, text, *, fallback=True, where=None):
    """Send one text to the configured sink: None once it took it, else a
    reason that holds neither the webhook's URL nor the bot's token."""
    if config["telegram_token"]:
        return send_telegram(config, state, text, fallback=fallback, where=where)
    return post_webhook(config["webhook"], text, config["timeout"], config["run_end"])


# --- State ------------------------------------------------------------------


def empty_state():
    return {"version": STATE_VERSION, "checks": {}, "outbox": [], "history": [],
            "hold": {"height": None}, "newest": None, "queued_since": None,
            # A Telegram group that became a supergroup: configured id -> new id.
            "telegram_moved": {},
            # Who the alerts went to (sink_identity()): a new one is told of
            # every check still failing.
            "sink": None,
            # Checks whose opening ALERT went to General while the alert
            # topic took no messages: what follows in the topic says so.
            "telegram_general": [],
            # What the digest counts from (see track()); null until the
            # first run that keeps one.
            "digest": None,
            # Readings of the faucet's sign-in counters, oldest first (see
            # check_sign_ins()).
            "sign_ins": [],
            # Readings of the faucet's `welcomed`, [time, welcomed], oldest
            # first (see check_welcome_rate()).
            "welcomes": [],
            # Readings of the faucet's enrolments and verified sign-ins
            # since its counters last started, oldest first (see
            # check_enrolments()).
            "enrolments": []}


DIGEST_COUNTS = ("since", "started", "spent", "funded", "spent_total", "funded_total")
DIGEST_MARKS = ("balance", "blocks", "welcomed", "enrolled", "campaign")


def valid_digest(digest):
    return (isinstance(digest, dict)
            and all(is_count(digest.get(key)) for key in DIGEST_COUNTS)
            and all(digest.get(key) is None or is_count(digest.get(key)) for key in DIGEST_MARKS)
            and isinstance(digest.get("recent"), list)
            and all(isinstance(entry, list) and len(entry) == 2 and all(map(is_count, entry))
                    for entry in digest["recent"]))


def valid_sign_in_counts(counts):
    """Whether `counts` is {provider: [verified, failed, denied]} or
    {provider: [verified, failed, denied, inactive]}, as a reading of the
    faucet's sign-in counters is kept (see faucet_sign_ins())."""
    return isinstance(counts, dict) and all(
        isinstance(name, str) and PROVIDER_NAME.fullmatch(name) and isinstance(entry, list)
        and len(entry) in (3, 4) and all(map(is_count, entry))
        for name, entry in counts.items())


def valid_sign_in_samples(samples):
    """Whether `samples` is a list of [time, since, counts] readings: the
    monitor's time, the faucet's `since`, and valid_sign_in_counts()."""
    return isinstance(samples, list) and all(
        isinstance(entry, list) and len(entry) == 3 and is_count(entry[0]) and is_count(entry[1])
        and valid_sign_in_counts(entry[2])
        for entry in samples)


def valid_history(history):
    return isinstance(history, list) and all(
        isinstance(entry, list) and len(entry) == 2 and all(map(is_count, entry))
        for entry in history)


def valid_enrolment_readings(readings):
    """Whether `readings` is a list of [time, since, campaign, enrolled,
    {provider: verified}] (see check_enrolments()), campaign a count or
    null."""
    return isinstance(readings, list) and all(
        isinstance(entry, list) and len(entry) == 5 and is_count(entry[0]) and is_count(entry[1])
        and (entry[2] is None or is_count(entry[2])) and is_count(entry[3])
        and isinstance(entry[4], dict)
        and all(isinstance(name, str) and PROVIDER_NAME.fullmatch(name) and is_count(verified)
                for name, verified in entry[4].items())
        for entry in readings)


def load_state(path):
    if path is None or not path.exists():
        return empty_state()
    try:
        state = json.loads(path.read_text(encoding="utf-8"))
        if state.get("version") != STATE_VERSION:
            raise ValueError("another version")
    except (OSError, ValueError, AttributeError) as error:
        print(f"state file unreadable ({type(error).__name__}), starting afresh", file=sys.stderr)
        return empty_state()
    for key, value in empty_state().items():
        state.setdefault(key, value)
    if not isinstance(state["sink"], str):
        state["sink"] = None
    general = state["telegram_general"]
    state["telegram_general"] = ([key for key in general if isinstance(key, str)]
                                 if isinstance(general, list) else [])
    moved = state["telegram_moved"]
    state["telegram_moved"] = ({key: value for key, value in moved.items()
                                if isinstance(value, int) and not isinstance(value, bool)}
                               if isinstance(moved, dict) else {})
    if not valid_history(state["history"]):
        state["history"] = []
    if not valid_digest(state["digest"]):
        state["digest"] = None
    if not valid_sign_in_samples(state["sign_ins"]):
        state["sign_ins"] = []
    # Kept as the unconfirmed record is: pairs of counts.
    if not valid_history(state["welcomes"]):
        state["welcomes"] = []
    if not valid_enrolment_readings(state["enrolments"]):
        state["enrolments"] = []
    hold = state["hold"]
    state["hold"] = {key: hold[key] if isinstance(hold, dict) and is_count(hold.get(key)) else None
                     for key in ("height",)}
    return state


def save_state(path, state):
    """Write the state atomically: a temporary file in the same directory,
    synced, then renamed over the old one."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=".state.", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as file:
            json.dump(state, file, indent=1, sort_keys=True)
            file.write("\n")
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, path)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise


# --- Checks -----------------------------------------------------------------
# Each check reports (key, failing message or None). A check that cannot be
# judged this run (its source is down, which another check reports) reports
# nothing, or Skipped with the reason, and its earlier status stands.


def btc(sats):
    """Integer arithmetic, so any whole number formats (a float cannot
    hold every one)."""
    whole, fraction = divmod(abs(sats), SATS_PER_BTC)
    return f"{'-' if sats < 0 else ''}{whole}.{fraction:08d} BTC ({sats} sats)"


def skip(results, keys, reason):
    for key in keys:
        results.setdefault(key, Skipped(reason))


def check_endpoints(config, results):
    for url in config["health_urls"]:
        try:
            fetch(url, config, follow_redirects=False)
            results[f"endpoint {url}"] = None
        except BudgetSpent as error:
            results[f"endpoint {url}"] = Skipped(str(error))
        except FetchError as error:
            results[f"endpoint {url}"] = (
                f"{url} did not answer 2xx within {config['timeout']} s: {error}")


def valid_metrics(metrics):
    """Whether `metrics`, the mainnet host's read-only Bitcoin metrics
    (deploy/mainnet/bitcoin-metrics.py), is in the shape it gives them:
    `chain`, `blocks` (the tip height), `headers`, `initial_block_download`
    and `tip_time` (Unix seconds) from bitcoind, and `da_balance`, the DA
    watch wallet's unspent outputs as {confirmed, pending} sats, or null
    with a `da_error` when bitcoind could not give them."""
    if not isinstance(metrics, dict):
        return False
    balance = metrics.get("da_balance")
    return (isinstance(metrics.get("chain"), str)
            and all(is_count(metrics.get(key)) for key in ("blocks", "headers", "tip_time"))
            and isinstance(metrics.get("initial_block_download"), bool)
            and (balance is None and isinstance(metrics.get("da_error"), str)
                 or isinstance(balance, dict) and all(
                     is_count(balance.get(key)) and balance[key] <= MAX_SATS
                     for key in ("confirmed", "pending"))))


def check_bitcoind(config, now, results, observed):
    """The mainnet host's bitcoind, through its read-only metrics: whether it
    is on mainnet, synced and current, and the DA balance. Returns its tip
    height, or None when the metrics could not be read. The monitor has no
    other view of Bitcoin: a bitcoind that stops receiving blocks shows as
    a tip older than MONITOR_MAX_TIP_AGE_SECONDS (a gap of two hours comes
    about once in 160,000 blocks), or one behind the headers it knows.
    Metrics that can be read and are in shape also judge the host checks
    (check_host()), as does a 503 from the metrics service whose body is a
    JSON object: the service answers 503 when bitcoind cannot be read, with
    the host's facts still in it. Other metrics leave them unjudged."""
    if not config["metrics"]:
        return None
    url = config["metrics"]
    try:
        metrics = fetch_json(url, config, keep_503=True)
    except BudgetSpent as error:
        skip(results, ["bitcoind", "balance", *host_keys(config)], str(error))
        return None
    except FetchError as error:
        results["bitcoind"] = f"bitcoin metrics {url} unreachable: {error}"
        facts = None
        if error.body is not None:
            try:
                facts = json.loads(error.body)
            # Nesting past the decoder's limit raises RecursionError.
            except (ValueError, RecursionError):
                pass
        if isinstance(facts, dict):
            # An older host's 503 has `error` alone: both checks skip.
            check_host(config, facts, results)
        return None
    if not valid_metrics(metrics):
        results["bitcoind"] = f"bitcoin metrics {url} answered in the wrong shape"
        return None
    check_host(config, metrics, results)
    blocks, headers = metrics["blocks"], metrics["headers"]
    if metrics["chain"] != "main":
        # Not mainnet's chain: its balance and tip say nothing of mainnet's,
        # so they judge neither check, failing or recovered.
        results["bitcoind"] = f"bitcoind reports chain {metrics['chain']!r}, not 'main'"
        skip(results, ["balance", "scan lag"], "bitcoind is not on mainnet")
        return None
    # For the history: mainnet's tip as bitcoind reports it, current or not.
    observed["tip"] = blocks
    problems = []
    if metrics["initial_block_download"]:
        problems.append("is still in its initial block download")
    if headers - blocks > config["max_scan_lag"]:
        problems.append(f"has validated to height {blocks}, {headers - blocks} blocks behind "
                        f"the headers it knows (more than {config['max_scan_lag']})")
    age = int(now) - metrics["tip_time"]
    if age > config["max_tip_age"]:
        problems.append(f"has had no new block for {age // 60} minutes (its tip, {blocks}, is "
                        f"older than {config['max_tip_age']} s): it may have lost its peers")
    results["bitcoind"] = "bitcoind " + "; ".join(problems) if problems else None
    if problems:
        # A bitcoind that is syncing, behind the headers it knows, or without
        # new blocks has neither the current wallet view nor the chain's tip:
        # its balance and tip judge neither check, failing or recovered,
        # until it is current again.
        skip(results, ["balance", "scan lag"], "bitcoind is not current")
        return None
    balance = metrics["da_balance"]
    if balance is None:
        results["balance"] = f"bitcoind gives no DA balance: {metrics['da_error'][:200]}"
    else:
        total = balance["confirmed"] + balance["pending"]
        # For the digest's spend: read only from a current bitcoind.
        observed["balance"] = total
        results["balance"] = None if total >= config["min_balance"] else (
            f"DA balance {btc(total)} is below {btc(config['min_balance'])} "
            f"({balance['confirmed']} sats confirmed, {balance['pending']} sats unconfirmed)")
    return blocks


def disk_on(config):
    """Whether the `disk` check runs: it needs the metrics and a threshold."""
    return bool(config["metrics"]) and config["min_disk_free_percent"] > 0


def host_keys(config):
    """The host checks that run (see check_host())."""
    return [key for key, on in [("disk", disk_on(config)), ("units", bool(config["metrics"]))] if on]


def check_host(config, metrics, results):
    """The mainnet host's own health, from its metrics (`metrics`: a JSON
    object, valid_metrics() or the metrics service's 503 when bitcoind cannot
    be read), for what no public health URL shows. `disk` fails when
    the root filesystem has less than MONITOR_MIN_DISK_FREE_PERCENT of its
    size free (`disk`: free and total bytes, free as an unprivileged writer
    sees it); `units` when systemd holds a unit of the mainnet network as
    failed (`failed_units`, by name), a service or timer behind no health
    URL included. Inactive units (a oneshot between its timer's runs) are
    not failed. Each fails too, saying it is unknown, when the host could
    not read it (null, with `disk_error` or `units_error`) or reports it in
    the wrong shape. A host released before it reports neither key: the
    check is not judged and keeps its status. Without MONITOR_METRICS_URL
    neither runs, nor `disk` with the threshold 0 (see watched())."""
    url = config["metrics"]
    if disk_on(config):
        disk = metrics.get("disk")
        percent = config["min_disk_free_percent"]
        if "disk" not in metrics:
            results["disk"] = Skipped("the mainnet host does not report its disk yet "
                                      "(a release before the host checks)")
        elif disk is None and isinstance(metrics.get("disk_error"), str):
            results["disk"] = ("the mainnet host's root filesystem space is unknown: the host could "
                               f"not read it ({metrics['disk_error'][:200]})")
        elif not (isinstance(disk, dict) and is_count(disk.get("free")) and is_count(disk.get("total"))
                  and 0 < disk["total"] and disk["free"] <= disk["total"]):
            results["disk"] = f"bitcoin metrics {url} give the disk in the wrong shape"
        else:
            free, total = disk["free"], disk["total"]
            results["disk"] = None if free * 100 >= percent * total else (
                f"the mainnet host's root filesystem has {free / GIB:.1f} GiB free of "
                f"{total / GIB:.1f} GiB ({free * 100 // total}%; alert at {percent}%): a full root "
                "filesystem stops the services that write to it. Free space before it runs out "
                "(df -h, journalctl --disk-usage).")
    if config["metrics"]:
        units = metrics.get("failed_units")
        if "failed_units" not in metrics:
            results["units"] = Skipped("the mainnet host does not report its failed units yet "
                                       "(a release before the host checks)")
        elif units is None and isinstance(metrics.get("units_error"), str):
            results["units"] = ("whether a unit of the mainnet network failed is unknown: the host "
                                f"could not list them ({metrics['units_error'][:200]})")
        elif not (isinstance(units, list) and len(units) <= MAX_FAILED_UNITS
                  and all(isinstance(name, str) and HOST_UNIT.fullmatch(name) for name in units)):
            results["units"] = f"bitcoin metrics {url} give the failed units in the wrong shape"
        else:
            results["units"] = None if not units else (
                f"systemd on the mainnet host holds {len(units)} unit{'s' if len(units) > 1 else ''} "
                f"of the network as failed: {', '.join(sorted(units))}. Each one's journal says why "
                "(journalctl -u NAME); systemctl reset-failed clears the state once fixed.")


def explorer_get(config, path):
    """A JSON answer from the explorer; FetchError naming the explorer,
    BudgetSpent as it is."""
    base = config["explorer"]
    try:
        return fetch_json(base + path, config)
    except BudgetSpent:
        raise
    except FetchError as error:
        raise FetchError(f"explorer {base} unreachable: {error}") from None


def is_count(value):
    """A whole number not below 0 (JSON true and false are not counts)."""
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def valid_publication(publication, listed):
    """Whether `publication`, /status's summary of where the validator's
    blocks stand, is in the shape the node gives it and agrees with
    `listed`, /status's `shielded_blocks`, read under the same lock: `newest`,
    the newest ordinal /blocks lists (0 when none); `open`, how many listed
    blocks are not l1_confirmed; and `oldest_open`, the lowest-ordinal of
    those as {ordinal, state}, null exactly when none is open. The listed
    blocks run from the first signed ordinal, 1 or MAX_FIRST_LISTED, to
    `newest`, so `listed` is 0 exactly when `newest` is, and otherwise
    `newest` or one fewer; the first listed is `newest` - `listed` + 1.
    Every open block is listed, from `oldest_open` to `newest`, so
    `oldest_open` is at or above the first listed, and `open` at most the
    blocks from it to `newest`."""
    if not (isinstance(publication, dict) and "oldest_open" in publication):
        return False
    newest, count, oldest = (publication.get(key) for key in ("newest", "open", "oldest_open"))
    if not (is_count(newest) and is_count(count) and is_count(listed)):
        return False
    if newest == 0 or listed == 0:
        return newest == listed and count == 0 and oldest is None
    first = newest - listed + 1
    if not 1 <= first <= MAX_FIRST_LISTED:
        return False
    if oldest is None:
        return count == 0
    return (isinstance(oldest, dict) and is_count(oldest.get("ordinal"))
            and first <= oldest["ordinal"] <= newest and oldest.get("state") in OPEN_STATES
            and 1 <= count <= newest - oldest["ordinal"] + 1)


def check_explorer(config, state, tip, now, results, observed):
    base = config["explorer"]
    if not base:
        return
    unexpected = f"explorer {base} answered in an unexpected shape"
    dependent = ["explorer", "sequencing", "validator", "unconfirmed"] + (
        ["scan lag"] if tip is not None else [])
    try:
        status = explorer_get(config, "/status")
    except BudgetSpent as error:
        skip(results, dependent, str(error))
        return
    except FetchError as error:
        results["explorer"] = str(error)
        return
    if not isinstance(status, dict):
        results["explorer"] = unexpected
        return
    if is_count(status.get("shielded_blocks")):
        observed["blocks"] = status["shielded_blocks"]
    if is_count(status.get("scanned_height")):
        observed["scanned"] = status["scanned_height"]

    # 5. Scan lag: how far the node's scan is behind its bitcoind's tip.
    if tip is not None:
        scanned = status.get("scanned_height")
        if not is_count(scanned):
            results["scan lag"] = "the node reports no scanned height yet"
        elif tip < scanned:
            # Read a moment apart from the same bitcoind: a block came, or
            # a reorg went, between them. It says nothing of the lag.
            results["scan lag"] = Skipped(
                f"bitcoind's tip {tip} is below the node's scanned height {scanned}")
        else:
            lag = tip - scanned
            results["scan lag"] = None if lag <= config["max_scan_lag"] else (
                f"the node has scanned to height {scanned}, {lag} blocks behind its bitcoind's "
                f"tip {tip} (more than {config['max_scan_lag']})")

    if status.get("sequencing") != "validator":
        results["explorer"] = None
        results["sequencing"] = (f"the explorer reports sequencing {status.get('sequencing')!r}, "
                                 "not 'validator': the monitor's block checks do not apply")
        return
    results["sequencing"] = None
    publication = status.get("publication")
    if not valid_publication(publication, status.get("shielded_blocks")):
        results["explorer"] = unexpected
        skip(results, ["validator", "unconfirmed"], "/status has no valid publication summary")
        return
    newest = publication["newest"]
    observed["publication"] = {"newest": newest, "open": publication["open"]}
    # The node's newest ordinal going down means its ledger started again
    # (a new network): the record of when blocks appeared is another
    # ledger's. The explorer is the operator's own node, so its answers are
    # taken as they are.
    history = state["history"]
    if history and newest < history[-1][1]:
        history.clear()
        state["hold"]["height"] = None

    # 3. Blocks not yet L1-confirmed: /status alone, whatever /pending gives.
    check_unconfirmed(config, state, publication, status.get("scanned_height"), results)

    # 4. The validator sequences only non-empty blocks: an idle validator is
    # not a stall. The clock runs from the later of the newest block's
    # arrival and the queue's first being non-empty. A /pending answer that
    # fails, or has no valid count, fails the explorer and leaves the
    # validator unjudged, its queue clock as it was: it is not an empty queue.
    if not state["newest"] or state["newest"]["ordinal"] != newest:
        state["newest"] = {"ordinal": newest, "since": now}
    try:
        pending = explorer_get(config, "/pending")
    except BudgetSpent as error:
        skip(results, ["explorer", "validator"], str(error))
        return
    except FetchError as error:
        results["explorer"] = str(error)
        return
    queued = pending.get("queued_count") if isinstance(pending, dict) else None
    if is_count(queued):
        observed["queued"] = queued
    if not is_count(queued):
        results["explorer"] = unexpected
    elif queued > 0:
        if state["queued_since"] is None:
            state["queued_since"] = now
        waited = now - max(state["newest"]["since"], state["queued_since"])
        results["validator"] = None if waited <= config["stall_seconds"] else (
            f"{queued} sigils are queued but the newest ledger block is still {newest} "
            f"after {int(waited)} s (more than {config['stall_seconds']} s)")
    else:
        state["queued_since"] = None
        results["validator"] = None
    results.setdefault("explorer", None)


def check_unconfirmed(config, state, publication, scanned, results):
    """Whether the oldest block not yet l1_confirmed has waited more than
    MONITOR_MAX_UNCONFIRMED_BLOCKS Bitcoin blocks since it was sequenced.

    Heights are the node's own view of Bitcoin, its `scanned` height, which
    the explorer gives with the summary: one height both records and ages a
    block, so a block is never overdue on its first sighting, and the check
    needs no other source. A node whose scan stalls stops the ages, and one
    that reports no height leaves the check unjudged; the scan lag check
    reports both.

    The node keeps no time a block was sequenced, so the monitor keeps
    `history`, [height, newest ordinal] pairs, one added by each run whose
    newest ordinal differs from the last entry's. Block n was sequenced no
    later than the first entry whose newest is n or more, and after the
    entry before it: its age is the height now minus that entry's height,
    counted from the run that first saw it. When that entry is the
    first kept (the block predates the monitor's record, or the entries
    before it were dropped), the block may be older still, and the message
    says `at least`. Each batch lands on its own, so a newer block can be
    l1_confirmed while an older one is still posted; the node reports the oldest open block whatever is newer. A
    block a reorg reopens is aged from when it was sequenced, not from when
    it reopened, so an old block reorged out alerts at once: its data is no
    longer on Bitcoin.

    The newest MAX_HISTORY entries are kept whether blocks are open or not,
    so a block a reorg reopens after it was confirmed is still aged from
    when it was sequenced. Entries are added only when the newest ordinal
    changes, at most one a run: at one run in five minutes, about a week of
    sequencing.

    While the check fails, `hold` keeps the highest height it failed at,
    and a recovery must hold at that height too: a height that goes back (a
    reorg) cannot resolve the alert while the oldest open block would still
    be overdue at the held height, however many runs it stays back."""
    history, hold = state["history"], state["hold"]
    if not is_count(scanned):
        results["unconfirmed"] = Skipped("the node reports no scanned height")
        return
    height = scanned
    newest, count, oldest = publication["newest"], publication["open"], publication["oldest_open"]
    if not history or history[-1][1] != newest:
        history.append([height, newest])
    del history[:-MAX_HISTORY]
    if oldest is None:
        hold["height"], results["unconfirmed"] = None, None
        return
    ordinal = oldest["ordinal"]
    found = next(i for i, (_, listed) in enumerate(history) if listed >= ordinal)
    first = history[found][0]
    age, bound = height - first, config["max_unconfirmed"]
    if age <= bound:
        if hold["height"] is not None and hold["height"] - first > bound:
            results["unconfirmed"] = Skipped(
                f"the node's height {height} is below the height {hold['height']} the check "
                f"failed at, where block {ordinal} would still be overdue")
        else:
            hold["height"], results["unconfirmed"] = None, None
        return
    hold["height"] = max(height, hold["height"] or 0)
    since = (f"for at least {age} Bitcoin blocks: it was already sequenced at height {first}, "
             "where the monitor's record of it begins" if found == 0 else
             f"for {age} Bitcoin blocks since the monitor first saw it sequenced at height {first}")
    results["unconfirmed"] = (
        f"ledger block {ordinal} ({oldest['state']}) has not been L1-confirmed {since} "
        f"(height {height}, more than {bound}); {count} blocks await L1 confirmation")


def fetch_faucet(config):
    """The faucet's /status, read once a run for the sign-in check and the
    digest: the answer, {"error"} when it could not be read, or None with no
    faucet configured."""
    if not config["faucet"]:
        return None
    try:
        status = fetch_json(config["faucet"] + "/status", config)
    except FetchError as error:
        return {"error": str(error)}
    if not isinstance(status, dict):
        return {"error": "the answer is not an object"}
    return status


def faucet_sign_ins(status):
    """The sign-in counters in the faucet's /status `status`: (since,
    {provider: [verified, failed, denied, inactive]}), inactive (campaign
    sign-ins turned away for too little activity) left out where a faucet
    released before it gives none; None when it gives no counters at all (a
    faucet released before them), or False when they are in the wrong shape:
    `since` and each count a whole number of 0 or more, `last_verified` one
    or null, and each provider's name a short lower-case word."""
    if "sign_ins" not in status:
        return None
    sign_ins = status["sign_ins"]
    if not isinstance(sign_ins, dict) or not is_count(sign_ins.get("since")):
        return False
    providers = sign_ins.get("providers")
    if not isinstance(providers, dict):
        return False
    counts = {}
    for name, entry in providers.items():
        if not (isinstance(name, str) and PROVIDER_NAME.fullmatch(name) and isinstance(entry, dict)
                and all(is_count(entry.get(key)) for key in ("verified", "failed", "denied"))
                and ("inactive" not in entry or is_count(entry["inactive"]))
                and (entry.get("last_verified") is None or is_count(entry.get("last_verified")))):
            return False
        counts[name] = [entry["verified"], entry["failed"], entry["denied"]]
        if "inactive" in entry:
            counts[name].append(entry["inactive"])
    return sign_ins["since"], counts


def sign_in_totals(samples, start):
    """Per provider, the [verified, failed, denied, inactive] sign-ins
    between consecutive readings in `samples`, counting only the intervals
    whose earlier reading was taken at `start` or later, and the providers
    at least one such interval covers. inactive adds only the intervals
    whose readings give it (both, within one process; the later, across a
    restart), and is None when none does, as with a faucet released before
    it. Within one faucet process (the same
    `since`) an interval adds what each counter grew; a counter that went
    down there says nothing, and the interval is left out. A later `since`
    is a faucet restart: when it is no earlier than the earlier reading,
    every count of the new process came after that reading, and all are
    added; otherwise the interval is left out. Leaving one out can only
    hide sign-ins, never add any."""
    totals, covered = {}, set()
    for (taken, since, before), (_, since_now, after) in zip(samples, samples[1:]):
        if taken < start:
            continue
        for name, counts in after.items():
            if since_now == since:
                earlier = before.get(name)
                if earlier is None or any(c < e for c, e in zip(counts, earlier)):
                    continue
                grew = [c - e for c, e in zip(counts, earlier)]
            elif since_now >= taken:
                grew = counts
            else:
                continue
            total = totals.setdefault(name, [0, 0, 0, None])
            for i, value in enumerate(grew[:3]):
                total[i] += value
            if len(grew) > 3:
                total[3] = (total[3] or 0) + grew[3]
            covered.add(name)
    return totals, covered


def label(provider):
    return PROVIDER_LABELS.get(provider, provider)


def span(seconds):
    return f"{seconds // 60} min" if seconds % 60 == 0 else f"{seconds} s"


def sign_ins_on(config):
    """Whether the sign-in check runs: it needs the faucet and a window."""
    return bool(config["faucet"]) and config["sign_in_window"] > 0


def check_sign_ins(config, state, faucet, now, results):
    """Whether sign-ins at each provider the faucet offers keep failing.
    Every run keeps a reading of the faucet's counters (`sign_ins` in its
    /status); over the intervals of the last MONITOR_SIGN_IN_WINDOW_SECONDS
    (sign_in_totals()), a provider fails when at least
    MONITOR_SIGN_IN_MIN_FAILURES sign-ins failed and more failed than were
    verified: a provider down, or failing most users. A cancelled sign-in
    (denied) is the user's choice and never counts. Once failing, the check
    resolves only on a window with a verified sign-in in which the rule no
    longer holds: failures with none verified keep it failing, and a window
    with no sign-ins at all (night) leaves it as it was. A faucet that
    cannot be read, or that gives no counters (a release before them) or
    gives them in the wrong shape, leaves every sign-in check unjudged."""
    keys = sorted(key for key in state["checks"] if key.startswith("sign-in "))
    if not sign_ins_on(config):
        state["sign_ins"] = []
        return
    if faucet is None or "error" in faucet:
        skip(results, keys, f"the faucet's /status could not be read: {(faucet or {}).get('error', '')[:120]}")
        return
    reading = faucet_sign_ins(faucet)
    if reading is None:
        skip(results, keys, "the faucet does not report its sign-ins")
        return
    if reading is False:
        skip(results, keys, "the faucet's sign_ins is in the wrong shape")
        return
    since, counts = reading
    samples = state["sign_ins"]
    samples.append([now, since, counts])
    keep = 2 * max(config["sign_in_window"], config["digest_seconds"])
    samples[:] = [sample for sample in samples if sample[0] >= now - keep][-MAX_SIGN_IN_SAMPLES:]
    window = config["sign_in_window"]
    totals, covered = sign_in_totals(samples, now - window)
    for provider in sorted(counts):
        key = f"sign-in {provider}"
        verified, failed = totals.get(provider, [0, 0])[:2]
        failing = (f"{label(provider)} sign-in failing: {failed} failed, {verified} verified "
                   f"in the last {span(window)}")
        if key in state["checks"]:
            if verified:
                results[key] = (failing if failed >= config["sign_in_min_failures"]
                                and failed > verified else None)
            elif failed:
                results[key] = failing
            else:
                results[key] = Skipped(f"no {label(provider)} sign-in in the last {span(window)}; "
                                       "a verified one resolves the alert")
        elif provider not in covered:
            results[key] = Skipped("no two readings of its counters yet")
        else:
            results[key] = (failing if failed >= config["sign_in_min_failures"]
                            and failed > verified else None)
    # A provider the faucet no longer offers is no longer failing.
    for key in keys:
        results.setdefault(key, None)


# --- Welcomes ---------------------------------------------------------------
# Whether welcome coins are being farmed. The wallet server counts, per
# whole clock hour, the welcome requests it took, refused at a client's caps
# and welcomed, and how much of them its busiest network made
# (/metrics/admission, web/README.md#metrics); the faucet's /status says how
# much it has paid in welcomes. Neither names an address: the alerts say
# what was seen, not who.

# The welcome rate check's window, in seconds.
WELCOME_WINDOW = 3600
ADMISSION_KEYS = ("admission", "welcome caps", "welcome network")
ADMISSION_COUNTS = ("requests", "welcomed", "refused", "challenged")
ISO_TIME = re.compile(r"(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)(\.\d{1,3})?Z")


def iso_seconds(text):
    """Unix seconds of an ISO 8601 UTC time as JavaScript's toISOString()
    writes it, or None for anything else."""
    match = ISO_TIME.fullmatch(text) if isinstance(text, str) else None
    if not match:
        return None
    parts = [int(part) for part in match.groups()[:6]]
    try:
        whole = calendar.timegm(time.struct_time((*parts, 0, 0, 0)))
        # Only a real date and time: timegm would carry a 61st minute on.
        if time.gmtime(whole)[:6] != tuple(parts):
            return None
    except (OverflowError, ValueError):
        return None
    return whole + float(match.group(7) or 0)


def valid_hour_counts(counts):
    share = counts.get("top_network_share") if isinstance(counts, dict) else None
    return (isinstance(counts, dict) and iso_seconds(counts.get("since")) is not None
            and all(is_count(counts.get(key)) for key in ADMISSION_COUNTS)
            and isinstance(share, (int, float)) and not isinstance(share, bool) and 0 <= share <= 1)


def valid_admission(answer):
    """Whether `answer` is /metrics/admission's: `hour`, the start of a
    whole hour, and `current` and `previous`, each with its `since`, its
    four counts and `top_network_share` (0 to 1), the previous hour's
    `since` not before that hour's start."""
    if not isinstance(answer, dict):
        return False
    hour = iso_seconds(answer.get("hour"))
    return (hour is not None and hour % 3600 == 0
            and valid_hour_counts(answer.get("current")) and valid_hour_counts(answer.get("previous"))
            and iso_seconds(answer["previous"]["since"]) >= hour - 3600)


def admission_on(config, key):
    """Whether the admission check `key` runs: each needs
    MONITOR_ADMISSION_URL, and `welcome caps` and `welcome network` their
    threshold too."""
    threshold = {"welcome caps": "welcome_refused_max",
                 "welcome network": "welcome_share_percent"}.get(key)
    return bool(config["admission"]) and (threshold is None or config[threshold] > 0)


def welcome_rate_on(config):
    """Whether the welcome rate check runs: it needs the faucet and a
    threshold."""
    return bool(config["faucet"]) and config["welcomes_per_hour_max"] > 0


def check_admission(config, results, observed):
    """The last whole hour's admission counts (the answer's `previous`):
    `welcome caps` fails with MONITOR_WELCOME_REFUSED_MAX or more requests
    refused at their per-client caps; `welcome network` fails when the
    busiest network made MONITOR_WELCOME_NETWORK_SHARE_PERCENT or more of
    at least MONITOR_WELCOME_NETWORK_MIN_REQUESTS requests. An hour the
    server did not count whole (it started within it) judges neither. An
    answer that cannot be read, or is in the wrong shape, fails `admission`
    and judges neither. Without MONITOR_ADMISSION_URL none of them runs, and
    with a threshold of 0 its check does not (see watched()). A valid answer
    goes to `observed["admission"]` for the history."""
    url = config["admission"]
    if not url:
        return
    try:
        answer = fetch_json(url, config)
    except BudgetSpent as error:
        skip(results, ADMISSION_KEYS, str(error))
        return
    except FetchError as error:
        results["admission"] = f"wallet server admission counts {url} unreachable: {error}"
        return
    if not valid_admission(answer):
        results["admission"] = f"wallet server admission counts {url} answered in the wrong shape"
        return
    results["admission"] = None
    observed["admission"] = answer
    hour = iso_seconds(answer["hour"])
    previous = answer["previous"]
    start = hour - 3600
    if iso_seconds(previous["since"]) != start:
        skip(results, ["welcome caps", "welcome network"],
             "the wallet server started within the last hour, which it did not count whole")
        return
    period = time.strftime("%H:%M", time.gmtime(start)) + "-" + time.strftime("%H:%M UTC", time.gmtime(hour))
    requests, refused = previous["requests"], previous["refused"]
    limit = config["welcome_refused_max"]
    if admission_on(config, "welcome caps"):
        results["welcome caps"] = None if refused < limit else (
            f"the wallet server refused {refused} welcome requests at their per-client caps in the "
            f"hour {period} ({requests} requests, {previous['welcomed']} new welcomes; alert at {limit}): "
            "some address, network or hosting operator keeps asking past its caps. The caps and the "
            "faucet's welcome sigil budget already limit what it is paid; the server keeps no address "
            "to name it by.")
    share = round(previous["top_network_share"] * 100)
    percent, least = config["welcome_share_percent"], config["welcome_min_requests"]
    if admission_on(config, "welcome network"):
        results["welcome network"] = None if requests < least or share < percent else (
            f"{share}% of the {requests} welcome requests in the hour {period} came from one network "
            f"(an IPv4 /24 or IPv6 /48; alert at {percent}% of {least} or more), with "
            f"{previous['welcomed']} new welcomes and {refused} refused at the caps: one network is "
            "farming welcomes. Its per-network caps and the faucet's welcome sigil budget already limit "
            "what it is paid; the server keeps no address to name it by.")


def check_welcome_rate(config, state, faucet, now, results):
    """`welcome rate` fails when the faucet paid MONITOR_WELCOMES_PER_HOUR_MAX
    or more new welcomes within the last hour: `welcomed` over
    `welcome_amount` in this run's /status (`faucet`, fetch_faucet()), grown
    since the oldest reading within the hour (`welcomes` in the state, one
    reading a run, kept two hours), so up to a run's interval of the hour is
    not seen and nothing older is counted. A farm spread over many addresses
    stays under every client's caps; this sees it. While the readings do not
    reach back past the hour (the first hour, or after a gap), or the faucet
    cannot be read or does not give the counts, it is not judged; a
    `welcomed` that went down (a new network) starts the readings again.
    Without MONITOR_FAUCET_URL, or with the threshold 0, it does not run
    (see watched())."""
    key = "welcome rate"
    limit = config["welcomes_per_hour_max"]
    if not welcome_rate_on(config):
        state["welcomes"] = []
        return
    counts = faucet_counts(faucet)
    if counts is None or "error" in counts:
        results[key] = Skipped(f"the faucet's /status could not be read: {(counts or {}).get('error', '')[:120]}")
        return
    welcomed, amount = counts["welcomed"], counts["welcome_amount"]
    if welcomed is None or not amount:
        results[key] = Skipped("the faucet does not report its welcomes")
        return
    readings = state["welcomes"]
    if readings and welcomed < readings[-1][1]:
        readings.clear()
    readings.append([now, welcomed])
    readings[:] = [reading for reading in readings if reading[0] >= now - 2 * WELCOME_WINDOW]
    # Counted from the oldest reading within the hour, once the readings
    # reach back past it: the welcomes paid since are all within the hour.
    if readings[0][0] >= now - WELCOME_WINDOW:
        results[key] = Skipped("no reading of the faucet's welcomes from an hour ago yet")
        return
    base = next(reading for reading in readings if reading[0] >= now - WELCOME_WINDOW)
    paid, seconds = (welcomed - base[1]) // amount, now - base[0]
    results[key] = None if paid < limit else (
        f"the faucet paid {paid} new welcomes in the last {seconds // 60} min (alert at {limit} "
        "in an hour): more than usual, as from a farm spread over many addresses, which "
        "per-client caps do not see. The faucet's welcome sigil budget already bounds the sigils "
        "welcomes publish; the wallet server's admission counts show whether the caps are "
        "refusing it too.")


# --- Enrolments -------------------------------------------------------------
# Whether campaign sign-ins are being farmed: a burst of aged GitHub or X
# accounts enrolling, each paid its tokens. The faucet's /status gives
# `enrolled` (accounts enrolled in the campaign window under way) and each
# provider's `verified` sign-ins, but not which provider an enrolment came
# through, so the check estimates it.

# A reading up to this much older than a window's start still counts as
# within it: runs start 5 minutes after the last one began, up to 30 s
# later (the timer's AccuracySec), so a reading from one window ago is
# usually a few seconds too old to fall inside it.
ENROLMENT_GRACE_SECONDS = 60
# The most enrolment readings kept; MAX_ENROLMENT_WINDOW at one run in five
# minutes needs 289.
MAX_ENROLMENT_READINGS = 400


def enrolment_on(config, provider):
    """Whether the enrolment rate check runs for `provider`: it needs the
    faucet and at least one limit."""
    return bool(config["faucet"]) and bool(config["enrolment_rate"].get(provider))


def enrolments_continue(before, after):
    """Whether reading `after` continues the counts of reading `before`: the
    same faucet process (`since`), the same campaign window, the same
    providers, and no count gone down. A faucet restart starts its sign-in
    counters at zero, and a new window starts `enrolled` at zero; across
    either, a difference says nothing, and a provider one reading lacks has
    no count to grow from."""
    return (after[1] == before[1] and after[2] == before[2] and after[3] >= before[3]
            and after[4].keys() == before[4].keys()
            and all(after[4][name] >= verified for name, verified in before[4].items()))


def check_enrolments(config, state, faucet, now, results):
    """`enrolment <provider>` fails when new accounts enrol through one
    provider faster than its limits (MONITOR_ENROLMENT_RATE_GITHUB,
    MONITOR_ENROLMENT_RATE_X): WINDOW_SECONDS:LIMIT pairs, failing when the
    estimate over any window reaches its limit. The estimate is the lesser
    of how much `enrolled` and the provider's `verified` grew between this
    run's reading and the oldest kept reading within the window (or up to
    ENROLMENT_GRACE_SECONDS older): every enrolment through the provider is
    one of its verified sign-ins and one more enrolled, while a verified
    sign-in by an account already enrolled raises neither `enrolled` nor the
    estimate. Readings are picked by their time, so missed runs shorten the
    span a window is judged over (with none older than this run's, it
    counts nothing) and never stretch it past the window. Readings are kept
    only since the counters last started: a faucet restart (`since`
    changed), a new campaign window, or a count gone down starts them again
    from that reading, and the check is not judged until it has two. With
    no campaign window open (`enrolled` null) nobody can enrol, and it
    passes. A faucet that cannot be read, or gives no `enrolled` or sign-in
    counters, or gives them in the wrong shape, leaves it unjudged. Alert
    only: the monitor changes nothing on the faucet."""
    providers = [provider for provider in config["enrolment_rate"] if enrolment_on(config, provider)]
    keys = sorted(key for key in state["checks"] if key.startswith("enrolment "))
    if not providers:
        state["enrolments"] = []
        return
    if faucet is None or "error" in faucet:
        skip(results, keys, f"the faucet's /status could not be read: {(faucet or {}).get('error', '')[:120]}")
        return
    sign_ins, enrolled = faucet_sign_ins(faucet), faucet.get("enrolled", False)
    if not sign_ins or not (enrolled is None or is_count(enrolled)):
        skip(results, keys, "the faucet does not report its enrolments and sign-ins in the expected shape")
        return
    readings = state["enrolments"]
    if enrolled is None:
        readings.clear()
        for provider in providers:
            results[f"enrolment {provider}"] = None
        return
    campaign = faucet.get("campaign")
    campaign = campaign.get("start") if isinstance(campaign, dict) and is_count(campaign.get("start")) else None
    since, counts = sign_ins
    reading = [now, since, campaign, enrolled, {name: entry[0] for name, entry in counts.items()}]
    if readings and not enrolments_continue(readings[-1], reading):
        readings.clear()
    readings.append(reading)
    longest = max(window for provider in providers for window, _ in config["enrolment_rate"][provider])
    readings[:] = [entry for entry in readings
                   if entry[0] >= now - longest - ENROLMENT_GRACE_SECONDS][-MAX_ENROLMENT_READINGS:]
    for provider in providers:
        key = f"enrolment {provider}"
        if provider not in counts:
            # A provider the faucet no longer offers enrols nobody.
            results[key] = None
            continue
        if len(readings) < 2:
            results[key] = Skipped("no two readings of the faucet's enrolments since its counters started")
            continue
        over = []
        for window, limit in config["enrolment_rate"][provider]:
            base = next(entry for entry in readings if entry[0] >= now - window - ENROLMENT_GRACE_SECONDS)
            estimate = min(enrolled - base[3], counts[provider][0] - base[4][provider])
            if estimate >= limit:
                over.append(f"up to {estimate} in the last {span(window)} (alert at {limit})")
        results[key] = None if not over else (
            f"{label(provider)} sign-ins enrolled accounts fast: " + ", ".join(over) + ". They may be "
            f"farmed accounts. Each count is the lesser of new enrolments and verified {label(provider)} "
            "sign-ins in the faucet's /status; the monitor changes nothing on the faucet.")


def run_checks(config, state, now):
    """The checks' results, and what the digest and the history read from
    the same answers: `balance`, the DA balance (confirmed and unconfirmed)
    when bitcoind is current, `blocks`, the ledger blocks /status lists, and
    `faucet`, the faucet's /status (fetch_faucet()); for the history alone,
    `tip`, `scanned`, `publication`, `queued` and `admission` when read and
    valid, and `wallets`, the wallet server's onboarding counts
    (fetch_wallet_metrics())."""
    results, observed = {}, {}
    check_endpoints(config, results)
    tip = check_bitcoind(config, now, results, observed)
    check_explorer(config, state, tip, now, results, observed)
    observed["faucet"] = fetch_faucet(config)
    check_sign_ins(config, state, observed["faucet"], now, results)
    check_enrolments(config, state, observed["faucet"], now, results)
    check_admission(config, results, observed)
    check_welcome_rate(config, state, observed["faucet"], now, results)
    observed["wallets"] = fetch_wallet_metrics(config)
    return results, observed


# --- Digest -----------------------------------------------------------------
# Every MONITOR_DIGEST_SECONDS one DIGEST message: the wallets welcomed, the
# accounts enrolled by GitHub/X sign-in and how sign-ins ended at each
# provider (from the faucet's /status), the ledger blocks, and
# what the publisher spent (from its DA balance). Spend is read off the
# balance: each run's drop from the last reading is spent (fees: a commit's
# change and a reveal's output go back to the same address). A rise of
# FUNDING_MIN_SATS or more is funding. A smaller one is spend given back,
# and comes off what was spent: a reveal's output seen a run after its
# commit, or pending transactions bitcoind dropped, whose fees are paid
# again when they are sent again. It counts from the first run that keeps a
# digest, not from the network's start.

# The smallest rise in the balance taken for funding (0.0005 BTC): well
# above the fees of every transaction the publisher can have pending, well
# below any top-up worth sending.
FUNDING_MIN_SATS = 50_000

# How far back the days-left figure averages the spend.
RATE_SECONDS = 24 * 3600


def faucet_counts(status):
    """The faucet's counts in this run's /status (fetch_faucet()):
    {"welcomed", "welcome_amount", "enrolled", "campaign"}, each a count or
    None when it gives none, or {"error"}. None with no faucet configured."""
    if status is None or "error" in status:
        return status
    campaign = status.get("campaign")

    def count(value):
        return value if is_count(value) else None

    return {"welcomed": count(status.get("welcomed")),
            "welcome_amount": count(status.get("welcome_amount")),
            "enrolled": count(status.get("enrolled")),
            "campaign": count(campaign.get("start")) if isinstance(campaign, dict) else None}


def open_window(digest, now, observed, faucet):
    """Start the next window at `now`, from the counts as they are."""
    faucet = faucet if faucet and "error" not in faucet else {}
    digest.update({"since": now, "spent": 0, "funded": 0, "blocks": observed.get("blocks"),
                   "welcomed": faucet.get("welcomed"), "enrolled": faucet.get("enrolled"),
                   "campaign": faucet.get("campaign")})


def track(config, state, observed, now):
    """Count this run's spend and return the digest message when one is due."""
    if not config["digest_seconds"]:
        return []
    digest, balance = state["digest"], observed.get("balance")
    if digest is None:
        digest = state["digest"] = {"started": now, "spent_total": 0, "funded_total": 0,
                                    "balance": balance, "recent": []}
        open_window(digest, now, observed, faucet_counts(observed.get("faucet")))
        return []
    if balance is not None:
        if digest["balance"] is not None:
            change = balance - digest["balance"]
            if change >= FUNDING_MIN_SATS:
                digest["funded"] += change
                digest["funded_total"] += change
            else:
                # A small rise gives back no more than is counted as spent.
                digest["spent"] = max(digest["spent"] - change, 0)
                digest["spent_total"] = max(digest["spent_total"] - change, 0)
        digest["balance"] = balance
    if now - digest["since"] < config["digest_seconds"]:
        return []
    faucet = faucet_counts(observed.get("faucet"))
    sign_ins = sign_in_totals(state["sign_ins"], digest["since"]) if sign_ins_on(config) else ({}, set())
    text = digest_text(digest, observed, faucet, now, sign_ins)
    digest["recent"].append([now - digest["since"], digest["spent"]])
    while sum(seconds for seconds, _ in digest["recent"][1:]) >= RATE_SECONDS:
        del digest["recent"][0]
    open_window(digest, now, observed, faucet)
    return [{"kind": "DIGEST", "key": "digest", "text": text}]


def grown(start, now):
    """`now` less `start`, two counts, when both are known and `now` is not
    the lower."""
    return now - start if start is not None and now is not None and now >= start else None


def digest_text(digest, observed, faucet, now, sign_ins=({}, set())):
    parts = []
    if faucet is not None and "error" in faucet:
        parts.append(f"faucet counts unknown ({faucet['error'][:120]})")
    elif faucet is not None:
        welcomed, amount = faucet["welcomed"], faucet["welcome_amount"]
        if welcomed is None or not amount:
            parts.append("the faucet does not report its welcomes")
        else:
            new = grown(digest["welcomed"], welcomed)
            total = f"{welcomed // amount:,} in all"
            parts.append(f"{new // amount:,} new wallets ({total})" if new is not None
                         else f"wallets: {total}")
        enrolled = faucet["enrolled"]
        if enrolled is not None:
            same = digest["campaign"] == faucet["campaign"]
            new = grown(digest["enrolled"], enrolled) if same else None
            parts.append(f"{new:,} enrolled by GitHub/X sign-in ({enrolled:,} this campaign)"
                         if new is not None else f"enrolled by GitHub/X sign-in: {enrolled:,} this campaign")
    # How sign-ins ended at each provider over the digest's window, whether
    # or not they enrolled anyone: a partial failure the sign-in check
    # leaves alone shows here.
    totals, covered = sign_ins
    for provider in sorted(covered):
        verified, failed, denied, inactive = totals[provider]
        line = (f"{label(provider)} sign-ins: {verified:,} verified, {failed:,} failed, "
                f"{denied:,} cancelled")
        if inactive is not None:
            line += f", {inactive:,} turned away for low activity"
        parts.append(line)
    blocks = observed.get("blocks")
    new = grown(digest["blocks"], blocks)
    if new is not None:
        parts.append(f"{new:,} ledger blocks ({blocks:,} in all)")
    elif blocks is not None:
        parts.append(f"ledger blocks: {blocks:,} in all")
    started = time.strftime("%Y-%m-%d %H:%M UTC", time.gmtime(digest["started"]))
    spend = f"publisher spent {digest['spent']:,} sats"
    if digest["funded"]:
        spend += f" and received {digest['funded']:,}"
    spend += f" ({digest['spent_total']:,} spent since {started})"
    balance = digest["balance"]
    if balance is None:
        spend += "; its balance is unknown"
    else:
        spend += f"; balance {balance:,} sats"
        seconds = sum(s for s, _ in digest["recent"]) + now - digest["since"]
        spent = sum(sats for _, sats in digest["recent"]) + digest["spent"]
        if spent and seconds:
            days = balance * seconds / spent / 86400
            spend += f", about {days:,.1f} days at the rate of the last {max(round(seconds / 3600), 1)} h"
    parts.append(spend)
    minutes = round((now - digest["since"]) / 60)
    return f"DIGEST past {minutes} min: " + "; ".join(parts)


# --- History and metrics page -------------------------------------------------
# After each real run the monitor appends one row to history.jsonl in its
# state directory: what it read, as read (counters, not their differences,
# so every rate is derived when the page is drawn), and each check's result.
# From the whole history it then renders page/index.html, one self-contained
# page of charts, and page/metrics.csv, one line a run. The unit's
# ExecStopPost copies both where the web server can read them
# (publish-page.py). Neither the history nor the page holds a secret: no sink
# setting, no queued message and no client address, only readings of public
# endpoints and of balances on chain, and failure texts, which never hold a
# secret either.

HISTORY_FILE = "history.jsonl"
PAGE_DIR = "page"
# A run renders the page only with this much of its budget left after the
# sends, and stops rendering RENDER_RESERVE_SECONDS before the budget's end.
RENDER_MIN_SECONDS = 20
RENDER_RESERVE_SECONDS = 2
# The page draws every run of the newest week and one point an hour before
# it, so a year of history (about 105,000 rows) stays a page of about 2 MB.
FINE_SECONDS = 7 * 86400
HOUR = 3600
# The page says so when the newest run is older than this.
STALE_SECONDS = 15 * 60
# How much of the history's end is read to find its last row.
TAIL_BYTES = 1024 * 1024
# The hourly series span at most this far back from the newest row.
MAX_HOURLY_SECONDS = 5 * 366 * 86400
# The wallet server's onboarding milestones (web/README.md, Metrics).
WALLET_MILESTONES = ("wallet_created", "first_coin_received", "first_payment_sent", "backup_restored")
MAX_WALLET_DAYS = 20_000
DAY = re.compile(r"\d{4}-\d\d-\d\d")
# The level series the page draws, read off each row.
LEVELS = ("balance", "tip", "shielded_blocks", "scanned_height", "newest", "open", "queued",
          "welcomes", "enrolled", "places")
ROW_COUNTS = ("balance", "tip", "shielded_blocks", "scanned_height", "newest", "open", "queued",
              "enrolled", "places")
SIGN_IN_FIELDS = ("verified", "failed", "denied", "inactive")
# The providers metrics.csv gives columns of their own; others share one.
CSV_PROVIDERS = ("github", "x")
CSV_COLUMNS = (
    "time", "t", "backfilled", "balance", "tip", "shielded_blocks", "scanned_height", "newest", "open",
    "queued", "welcomed", "welcome_amount", "welcomes", "enrolled", "places", "campaign", "sign_ins_since",
    *[f"{provider}_{field}" for provider in CSV_PROVIDERS for field in SIGN_IN_FIELDS], "other_sign_ins",
    "admission_hour", "admission_since", *[f"admission_{key}" for key in ADMISSION_COUNTS],
    "admission_top_network_share", "digest_seconds", "digest_spent", "digest_funded", "digest_sign_ins",
    "faucet_welcomes", "faucet_welcome_sigils", *[f"faucet_{provider}_failed" for provider in CSV_PROVIDERS],
    "faucet_other_failed", "wallet_day", *WALLET_MILESTONES, "failing", "failing_checks")
# How a check's result shows in the health strip, and which wins when one
# cell stands for several runs: a failure, then a judgement, then a skip.
CODE_RANK = {"s": 0, "o": 1, "f": 2}


def utc_day(seconds):
    return time.strftime("%Y-%m-%d", time.gmtime(seconds))


def iso_utc(seconds):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(seconds))


@functools.lru_cache(maxsize=4096)
def valid_day(text):
    if not (isinstance(text, str) and DAY.fullmatch(text)):
        return False
    try:
        time.strptime(text, "%Y-%m-%d")
    except ValueError:
        return False
    return True


def valid_wallet_counts(counts):
    return isinstance(counts, dict) and all(
        name in WALLET_MILESTONES and is_count(value) for name, value in counts.items())


def valid_wallet_metrics(answer):
    """Whether `answer` is the wallet server's GET /metrics: {"YYYY-MM-DD":
    {milestone: count}}, UTC days, the four milestones only."""
    return (isinstance(answer, dict) and len(answer) <= MAX_WALLET_DAYS
            and all(valid_day(day) and valid_wallet_counts(counts) for day, counts in answer.items()))


def fetch_wallet_metrics(config):
    """The wallet server's onboarding counts per UTC day, read once a run for
    the history, or None: not configured, not read, or in the wrong shape.
    No check depends on them, so a failed read alerts nothing."""
    if not config["wallet_metrics"]:
        return None
    try:
        answer = fetch_json(config["wallet_metrics"], config)
    except FetchError as error:
        print(f"wallet metrics not recorded: {error}", file=sys.stderr)
        return None
    if not valid_wallet_metrics(answer):
        print("wallet metrics not recorded: the answer is in the wrong shape", file=sys.stderr)
        return None
    return answer


def reading(row, key):
    value = row.get(key)
    return value if is_count(value) else None


def valid_row(row):
    return isinstance(row, dict) and is_count(row.get("t"))


def row_welcomes(row):
    """The welcomes a row says were paid in all: `welcomed` over
    `welcome_amount` as the faucet gives them, or a back-filled count."""
    welcomed, amount = reading(row, "welcomed"), reading(row, "welcome_amount")
    if welcomed is not None and amount:
        return welcomed // amount
    return reading(row, "welcomes")


def valid_admission_entry(entry):
    share = entry.get("top_network_share") if isinstance(entry, dict) else None
    return (isinstance(entry, dict) and is_count(entry.get("since"))
            and all(is_count(entry.get(key)) for key in ADMISSION_COUNTS)
            and isinstance(share, (int, float)) and not isinstance(share, bool) and 0 <= share <= 1)


def valid_digest_entry(entry):
    """A back-filled digest's figures for its period: {seconds, spent,
    funded?, sign_ins?}."""
    return (isinstance(entry, dict) and is_count(entry.get("seconds")) and is_count(entry.get("spent"))
            and ("funded" not in entry or is_count(entry["funded"]))
            and ("sign_ins" not in entry or valid_sign_in_counts(entry["sign_ins"])))


def valid_faucet_entry(entry):
    """A faucet-journal row's figures for its hour (faucet_journal_rows()):
    {seconds, welcomes, sigils, failed: {provider: count}}."""
    failed = entry.get("failed") if isinstance(entry, dict) else None
    return (isinstance(entry, dict) and all(is_count(entry.get(key)) for key in ("seconds", "welcomes", "sigils"))
            and isinstance(failed, dict) and all(
                isinstance(name, str) and PROVIDER_NAME.fullmatch(name) and is_count(count)
                for name, count in failed.items()))


def row_sign_ins(row):
    """A row's sign-in reading as check_sign_ins() keeps one, [t, since,
    counts], or None."""
    sign_ins = row.get("sign_ins")
    if (isinstance(sign_ins, dict) and is_count(sign_ins.get("since"))
            and valid_sign_in_counts(sign_ins.get("providers"))):
        return [row["t"], sign_ins["since"], sign_ins["providers"]]
    return None


def without_threshold(failure):
    """A failure's text without the threshold its check alerts at (the
    welcome checks name theirs, as `alert at N`): the page is public, and
    whoever farms welcomes should not read there how many go unnoticed.
    Alerts keep the whole text."""
    failure = re.sub(r" \(alert at [^()]*\)", "", failure)
    return re.sub(r"; alert at [^()]*(?=\))", "", failure)


def history_row(now, results, observed, last=None):
    """This run's history row: what it read, as read, and each check's
    result ("ok", "skip", or the failure's text, less any alert threshold
    it names: without_threshold()). Wallet counts are the
    whole map on the first row of a UTC day and on the first after a row
    without them, else its newest two days: the page takes each day's count
    from the newest row that has it. `last` is the history's last row."""
    row = {"t": now}
    for key, value in [("balance", observed.get("balance")), ("tip", observed.get("tip")),
                       ("shielded_blocks", observed.get("blocks")),
                       ("scanned_height", observed.get("scanned")), ("queued", observed.get("queued"))]:
        if is_count(value):
            row[key] = value
    publication = observed.get("publication")
    if publication:
        row["newest"], row["open"] = publication["newest"], publication["open"]
    faucet = observed.get("faucet")
    if isinstance(faucet, dict) and "error" not in faucet:
        for key, value in faucet_counts(faucet).items():
            if value is not None:
                row[key] = value
        if is_count(faucet.get("places")):
            row["places"] = faucet["places"]
        sign_ins = faucet_sign_ins(faucet)
        if sign_ins:
            row["sign_ins"] = {"since": sign_ins[0], "providers": sign_ins[1]}
    admission = observed.get("admission")
    if admission is not None:
        previous = admission["previous"]
        row["admission"] = {"hour": int(iso_seconds(admission["hour"])),
                            "since": int(iso_seconds(previous["since"])),
                            **{key: previous[key] for key in ADMISSION_COUNTS},
                            "top_network_share": previous["top_network_share"]}
    wallets = observed.get("wallets")
    if wallets:
        days = sorted(wallets)
        whole = (last is None or not isinstance(last.get("wallets"), dict)
                 or utc_day(last["t"]) != utc_day(now))
        row["wallets"] = {day: wallets[day] for day in (days if whole else days[-2:])}
    row["checks"] = {key: "skip" if isinstance(failure, Skipped)
                     else without_threshold(failure) if failure else "ok"
                     for key, failure in sorted(results.items())}
    return row


def append_history(path, row):
    """Append `row` as one line, in a single write with O_APPEND, so a run
    stopped midway leaves at most one torn line, which readers skip. A torn
    line left by an earlier run gets a line break first, so it cannot run
    into this row."""
    line = (json.dumps(row, separators=(",", ":"), sort_keys=True) + "\n").encode()
    fd = os.open(path, os.O_RDWR | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        size = os.fstat(fd).st_size
        if size and os.pread(fd, 1, size - 1) != b"\n":
            line = b"\n" + line
        if os.write(fd, line) != len(line):
            raise OSError("the row was written in part")
    finally:
        os.close(fd)


def parse_row(line):
    try:
        row = json.loads(line)
    except (ValueError, RecursionError):
        return None
    return row if valid_row(row) else None


def history_rows(path, deadline=None):
    """The history's rows in file order; a torn or invalid line is skipped.
    TimeoutError once `deadline` (time.monotonic()) has passed."""
    try:
        file = open(path, "rb")
    except FileNotFoundError:
        return
    with file:
        for number, line in enumerate(file):
            if deadline is not None and number % 512 == 0 and time.monotonic() > deadline:
                raise TimeoutError("the run's time budget ran out")
            row = parse_row(line)
            if row is not None:
                yield row


def read_last_row(path):
    """The history's last valid row, or None."""
    try:
        with open(path, "rb") as file:
            size = file.seek(0, os.SEEK_END)
            file.seek(max(0, size - TAIL_BYTES))
            tail = file.read()
    except FileNotFoundError:
        return None
    for line in reversed(tail.split(b"\n")):
        row = parse_row(line)
        if row is not None:
            return row
    return None


class PageData:
    """The page's data, built from the history's rows, oldest first, in one
    pass that keeps only compact series: a level point per run from
    `fine_from` on, one an hour (each series' last reading in it) before;
    hourly sums of what was spent, funded, sequenced, welcomed and signed
    in; the admission counts of each whole hour; and the wallet counts of
    each UTC day.

    Spend follows track(): a drop in the balance is spent, a rise of
    FUNDING_MIN_SATS or more is funding, and a smaller rise comes off the
    spend (the hour's, and the running total's, never below 0). Sign-ins
    are counted between consecutive readings by sign_in_totals(), so a
    faucet restart is handled as the sign-in check handles it. Blocks and
    welcomes are what grew between readings; one that went down (a new
    network) adds nothing. A back-filled digest gives its period's spend and
    sign-ins itself, and the balance difference across it is not counted
    again. A row earlier than the one before it is left out.

    The faucet journal's hours (faucet_journal_rows()) count only where
    nothing better does, so no stretch of time is counted twice:

    - Welcomes per hour: recorded runs first, then the faucet journal, then
      digests. What grew between two recorded runs always counts; a journal
      hour counts unless such a stretch between two recorded runs touches
      it; growth between readings of which one is back-filled (a digest's
      total) counts unless its stretch touches a journal hour. The journal
      dates each batch to the second, where a digest's growth lands whole in
      the hour of the digest that ends it, so the journal goes first.
    - Welcome sigils per hour come from the journal alone.
    - Failed sign-ins per hour: a provider's journal count fills an hour
      that no stretch between two recorded readings or digest period of
      that provider touches; its other outcomes stay unknown there.

    The journal's counts are never added to or compared with the faucet's
    /status totals, so the two never make a false jump in welcomes in all,
    which comes from the totals alone."""

    def __init__(self, fine_from):
        self.fine_from = fine_from
        self.points = []        # [t, {level: value}, {check: code}, {check: failure}]
        self.hours = {}         # hour start -> {spent, funded, blocks, welcomes, sign_ins}
        self.admission = {}     # the hour's since -> [requests, welcomed, refused, challenged, share]
        self.wallets = {}       # UTC day -> {milestone: count}
        self.current = {}       # level -> [value, t] of its newest reading
        self.last = None
        self.rows = 0
        self.balance = self.blocks = self.welcomes = self.sample = None
        self.welcomes_recorded = False   # whether the newest welcome total was a recorded run's
        self.recorded_welcomes = set()   # hours a stretch between two recorded welcome totals touches
        self.welcome_spans = []          # [from, to, grown] between totals of which one is back-filled
        self.sign_in_cover = set()       # (hour, provider) a recorded or digest sign-in count touches
        self.faucet = {}                 # hour start -> a faucet-journal row's figures

    def hour(self, t):
        return self.hours.setdefault(t - t % HOUR, {})

    @staticmethod
    def touched(start, end):
        """The starts of the hours from `start`'s to `end`'s, both included:
        every hour the stretch (start, end] touches, and the one a count
        across it lands in."""
        start = max(start, end - MAX_HOURLY_SECONDS)
        return range(start - start % HOUR, end - end % HOUR + HOUR, HOUR)

    def add_sign_ins(self, bucket, name, counts):
        entry = bucket.setdefault("sign_ins", {}).setdefault(name, [0, 0, 0, None])
        for i in range(3):
            entry[i] += counts[i]
        if len(counts) > 3 and counts[3] is not None:
            entry[3] = (entry[3] or 0) + counts[3]

    def add(self, row):
        """Take one row; False when it is left out (earlier than the last)."""
        t = row["t"]
        if self.last is not None and t < self.last["t"]:
            return False
        self.last, self.rows = row, self.rows + 1
        levels = {key: row[key] for key in ROW_COUNTS if is_count(row.get(key))}
        welcomes = row_welcomes(row)
        if welcomes is not None:
            levels["welcomes"] = welcomes

        digest = row.get("digest") if valid_digest_entry(row.get("digest")) else None
        balance = levels.get("balance")
        if digest is not None:
            bucket = self.hour(t - digest["seconds"] // 2)
            bucket["spent"] = bucket.get("spent", 0) + digest["spent"]
            bucket["funded"] = bucket.get("funded", 0) + digest.get("funded", 0)
            for name, counts in digest.get("sign_ins", {}).items():
                self.add_sign_ins(bucket, name, counts)
                self.sign_in_cover.update((hour, name) for hour in self.touched(t - digest["seconds"], t))
        elif balance is not None and self.balance is not None:
            change = balance - self.balance
            bucket = self.hour(t)
            bucket.setdefault("spent", 0)
            bucket.setdefault("funded", 0)
            if change >= FUNDING_MIN_SATS:
                bucket["funded"] += change
            else:
                bucket["spent"] -= change
        if balance is not None:
            self.balance = balance

        blocks = levels.get("shielded_blocks")
        if blocks is not None:
            if self.blocks is not None and blocks >= self.blocks:
                bucket = self.hour(t)
                bucket["blocks"] = bucket.get("blocks", 0) + blocks - self.blocks
            self.blocks = blocks
        welcomes = levels.get("welcomes")
        if welcomes is not None:
            recorded = "backfilled" not in row
            if self.welcomes is not None:
                before = self.current["welcomes"][1]
                grown = welcomes - self.welcomes if welcomes >= self.welcomes else None
                if recorded and self.welcomes_recorded:
                    self.recorded_welcomes.update(self.touched(before, t))
                    if grown is not None:
                        bucket = self.hour(t)
                        bucket["welcomes"] = bucket.get("welcomes", 0) + grown
                elif grown is not None:
                    self.hour(t)
                    self.welcome_spans.append([before, t, grown])
            self.welcomes, self.welcomes_recorded = welcomes, recorded

        faucet = row.get("faucet")
        if valid_faucet_entry(faucet):
            start = t - faucet["seconds"] // 2
            start -= start % HOUR
            self.hour(start)
            self.faucet.setdefault(start, faucet)

        sample = row_sign_ins(row)
        if sample is not None:
            if self.sample is not None:
                totals, covered = sign_in_totals([self.sample, sample], self.sample[0])
                for name in covered:
                    self.add_sign_ins(self.hour(t), name, totals[name])
                    self.sign_in_cover.update((hour, name) for hour in self.touched(self.sample[0], t))
            self.sample = sample

        admission = row.get("admission")
        if valid_admission_entry(admission):
            self.admission[admission["since"]] = (
                [admission[key] for key in ADMISSION_COUNTS] + [admission["top_network_share"]])
        wallets = row.get("wallets")
        if isinstance(wallets, dict):
            for day, counts in wallets.items():
                if valid_day(day) and valid_wallet_counts(counts):
                    self.wallets[day] = counts
        for key, value in levels.items():
            self.current[key] = [value, t]

        checks = row.get("checks") if isinstance(row.get("checks"), dict) else {}
        codes, failures = {}, {}
        for key, result in checks.items():
            if not isinstance(key, str) or not isinstance(result, str):
                continue
            codes[key] = {"ok": "o", "skip": "s"}.get(result, "f")
            if codes[key] == "f":
                failures[key] = result[:500]
        start = t - t % HOUR
        if t < self.fine_from and self.points and self.points[-1][0] == start:
            point = self.points[-1]
            point[1].update(levels)
            for key, code in codes.items():
                if CODE_RANK[code] > CODE_RANK.get(point[2].get(key), -1):
                    point[2][key] = code
            for key, failure in failures.items():
                point[3].setdefault(key, failure)
        else:
            self.points.append([t if t >= self.fine_from else start, levels, codes, failures])
        return True

    def data(self, generated):
        """The page's data as one JSON-ready object (see the page's script)."""
        points = self.points
        levels = {"t": [point[0] for point in points]}
        for key in LEVELS:
            levels[key] = [point[1].get(key) for point in points]

        texts, index, codes, fails = [], {}, {}, {}
        for key in sorted({key for point in points for key in point[2]}):
            codes[key] = "".join(point[2].get(key, "-") for point in points)
            fails[key] = []
            for i, point in enumerate(points):
                failure = point[3].get(key)
                if failure is not None:
                    if failure not in index:
                        index[failure] = len(texts)
                        texts.append(failure)
                    fails[key].append([i, index[failure]])

        hourly = {"t": [], "providers": {}}
        if self.hours:
            last = max(self.hours)
            first = max(min(self.hours), last - MAX_HOURLY_SECONDS // HOUR * HOUR)
            hours = list(range(first, last + HOUR, HOUR))
            buckets = [self.hours.get(hour, {}) for hour in hours]
            hourly["t"] = hours
            for key in ("spent", "funded", "blocks"):
                hourly[key] = [None if bucket.get(key) is None else max(bucket[key], 0) for bucket in buckets]
            # Welcomes per hour by the class docstring's precedence.
            welcomes = {hour: bucket["welcomes"] for hour, bucket in self.hours.items() if "welcomes" in bucket}
            for hour, entry in self.faucet.items():
                if hour not in self.recorded_welcomes:
                    welcomes[hour] = welcomes.get(hour, 0) + entry["welcomes"]
            for start, end, grown in self.welcome_spans:
                if not any(hour in self.faucet for hour in self.touched(start, end)):
                    welcomes[end - end % HOUR] = welcomes.get(end - end % HOUR, 0) + grown
            hourly["welcomes"] = [None if welcomes.get(hour) is None else max(welcomes[hour], 0) for hour in hours]
            hourly["welcome_sigils"] = [self.faucet[hour]["sigils"] if hour in self.faucet else None
                                        for hour in hours]

            def journal_failed(hour, name):
                """The journal's failed sign-ins of `name` in `hour`, where
                nothing else counts that provider's sign-ins in it."""
                entry = self.faucet.get(hour)
                if entry is None or (hour, name) in self.sign_in_cover:
                    return None
                return entry["failed"].get(name)

            names = {name for bucket in buckets for name in bucket.get("sign_ins", {})}
            names |= {name for hour, entry in self.faucet.items() for name in entry["failed"]
                      if (hour, name) not in self.sign_in_cover}
            for name in sorted(names, key=lambda name: (name not in PROVIDER_LABELS, name)):
                series = {"label": label(name)}
                for i, field in enumerate(SIGN_IN_FIELDS):
                    series[field] = [bucket["sign_ins"][name][i] if name in bucket.get("sign_ins", {})
                                     else journal_failed(hour, name) if field == "failed" else None
                                     for hour, bucket in zip(hours, buckets)]
                hourly["providers"][name] = series

        since = sorted(self.admission)
        admission = {"t": since}
        for i, key in enumerate((*ADMISSION_COUNTS, "share")):
            admission[key] = [self.admission[hour][i] for hour in since]
        days = sorted(self.wallets)
        wallets = {"days": days}
        for milestone in WALLET_MILESTONES:
            wallets[milestone] = [self.wallets[day].get(milestone) for day in days]

        checks = self.last.get("checks") if self.last and isinstance(self.last.get("checks"), dict) else {}
        failing = [[key, result] for key, result in sorted(checks.items())
                   if isinstance(result, str) and result not in ("ok", "skip")]
        return {"generated": generated, "last": self.last["t"] if self.last else None,
                "last_backfilled": bool(self.last and self.last.get("backfilled")),
                "rows": self.rows, "fine_from": self.fine_from, "stale": STALE_SECONDS,
                "levels": levels, "hourly": hourly, "admission": admission, "wallets": wallets,
                "health": {"codes": codes, "texts": texts, "fails": fails},
                "current": self.current, "failing": failing}


def csv_fields(row, wallets_today):
    """One metrics.csv line for `row` (CSV_COLUMNS): times in ISO 8601 UTC,
    blank where the row has no reading. `wallets_today` is the run's UTC
    day's wallet counts as known by then."""
    def value(key):
        number = reading(row, key)
        return "" if number is None else number

    def counts_text(counts):
        return ";".join(f"{name}:" + "/".join("" if c is None else str(c) for c in entry)
                        for name, entry in sorted(counts.items()))

    fields = [iso_utc(row["t"]), row["t"], row.get("backfilled", "") if isinstance(row.get("backfilled"), str)
              else ""]
    fields += [value(key) for key in ("balance", "tip", "shielded_blocks", "scanned_height", "newest",
                                      "open", "queued", "welcomed", "welcome_amount")]
    welcomes = row_welcomes(row)
    fields += ["" if welcomes is None else welcomes, value("enrolled"), value("places"), value("campaign")]
    sample = row_sign_ins(row)
    fields.append(iso_utc(sample[1]) if sample else "")
    providers = sample[2] if sample else {}
    for provider in CSV_PROVIDERS:
        entry = providers.get(provider, [])
        fields += [entry[i] if i < len(entry) else "" for i in range(len(SIGN_IN_FIELDS))]
    fields.append(counts_text({name: entry for name, entry in providers.items() if name not in CSV_PROVIDERS}))
    admission = row.get("admission")
    if valid_admission_entry(admission):
        hour = admission.get("hour")
        fields += [iso_utc(hour) if is_count(hour) else "", iso_utc(admission["since"]),
                   *[admission[key] for key in ADMISSION_COUNTS], admission["top_network_share"]]
    else:
        fields += [""] * (3 + len(ADMISSION_COUNTS))
    digest = row.get("digest")
    if valid_digest_entry(digest):
        fields += [digest["seconds"], digest["spent"], digest.get("funded", ""),
                   counts_text(digest.get("sign_ins", {}))]
    else:
        fields += [""] * 4
    faucet = row.get("faucet")
    if valid_faucet_entry(faucet):
        failed = faucet["failed"]
        fields += [faucet["welcomes"], faucet["sigils"], *[failed.get(provider, "") for provider in CSV_PROVIDERS],
                   ";".join(f"{name}:{count}" for name, count in sorted(failed.items())
                            if name not in CSV_PROVIDERS)]
    else:
        fields += [""] * (3 + len(CSV_PROVIDERS))
    fields.append(utc_day(row["t"]))
    fields += [(wallets_today or {}).get(milestone, "") for milestone in WALLET_MILESTONES]
    checks = row.get("checks")
    if isinstance(checks, dict):
        failing = sorted(key for key, result in checks.items()
                         if isinstance(key, str) and isinstance(result, str) and result not in ("ok", "skip"))
        fields += [len(failing), ";".join(failing)]
    else:
        fields += ["", ""]
    return fields


def write_atomically(path, text):
    """Write `text` to a temporary file beside `path`, then rename it over
    `path`, so a reader never sees half of it."""
    fd, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as file:
            file.write(text)
        os.replace(temporary, path)
    except BaseException:
        with contextlib.suppress(FileNotFoundError):
            os.unlink(temporary)
        raise


def page_html(data):
    """The page: PAGE_TEMPLATE with `data` inlined as JSON, every <, > and &
    escaped so no text in it can end the script element."""
    blob = (json.dumps(data, separators=(",", ":"), ensure_ascii=True)
            .replace("<", "\\u003c").replace(">", "\\u003e").replace("&", "\\u0026"))
    return PAGE_TEMPLATE.replace("/*DATA*/", blob)


def render_page(history, page, now, deadline=None):
    """Read the whole history and write `page`/index.html and
    `page`/metrics.csv, each through a temporary file renamed into place.
    TimeoutError once `deadline` has passed; the files are then left as
    they were."""
    page.mkdir(mode=0o700, exist_ok=True)
    last = read_last_row(history)
    builder = PageData((last["t"] if last else now) - FINE_SECONDS)
    fd, temporary = tempfile.mkstemp(prefix=".metrics.csv.", dir=page)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as file:
            writer = csv.writer(file, lineterminator="\n")
            writer.writerow(CSV_COLUMNS)
            for row in history_rows(history, deadline):
                if builder.add(row):
                    writer.writerow(csv_fields(row, builder.wallets.get(utc_day(row["t"]))))
        html = page_html(builder.data(now))
        if deadline is not None and time.monotonic() > deadline:
            raise TimeoutError("the run's time budget ran out")
        write_atomically(page / "index.html", html)
        os.replace(temporary, page / "metrics.csv")
    except BaseException:
        with contextlib.suppress(FileNotFoundError):
            os.unlink(temporary)
        raise


def record_run(config, now, results, observed):
    """Append this run's row to the history, then render the page, within
    the run's budget. Neither ever raises: a failure is printed, and the
    run's exit status stays what its alerts made it. A run without a state
    directory keeps no history."""
    if not config["state_dir"]:
        return
    history = config["state_dir"] / HISTORY_FILE
    try:
        append_history(history, history_row(now, results, observed, read_last_row(history)))
    except Exception as error:  # noqa: BLE001 -- the history must never fail the run
        print(f"history not appended: {type(error).__name__}: {error}", file=sys.stderr)
    left = config["run_end"] - time.monotonic()
    if left < RENDER_MIN_SECONDS:
        print(f"metrics page not rendered: only {left:.0f} s of the run's budget left", file=sys.stderr)
        return
    try:
        render_page(history, config["state_dir"] / PAGE_DIR, now,
                    config["run_end"] - RENDER_RESERVE_SECONDS)
    except Exception as error:  # noqa: BLE001 -- the page must never fail the run
        print(f"metrics page not rendered: {type(error).__name__}: {error}", file=sys.stderr)


# --- Back-fill -----------------------------------------------------------------
# History rows for the time before recording began, from files an operator
# gives (no network): the journal's check results, the state's unconfirmed
# record dated by Bitcoin block times, DIGEST messages from a Telegram
# export, and the faucet journal's welcome batches and failed sign-ins per
# hour. Every row carries `backfilled` with its source; admission counts
# cannot be back-filled (the wallet server keeps two hours of them), nor can
# the faucet's welcome requests, refusals or challenges (no line says them).


class BackfillError(Exception):
    pass


LABEL_PROVIDERS = {text: name for name, text in PROVIDER_LABELS.items()}
NUMBER = r"(\d[\d,]*)"
DIGEST_HEAD = re.compile(r"DIGEST past (\d+) min: (.*)")
DIGEST_WALLETS = re.compile(rf"; (?:{NUMBER} new wallets \({NUMBER} in all\)|wallets: {NUMBER} in all)(?=;|$)")
DIGEST_ENROLLED = re.compile(rf"; (?:{NUMBER} enrolled by GitHub/X sign-in \({NUMBER} this campaign\)"
                             rf"|enrolled by GitHub/X sign-in: {NUMBER} this campaign)(?=;|$)")
DIGEST_SIGN_INS = re.compile(rf"; ([A-Za-z0-9_-]+) sign-ins: {NUMBER} verified, {NUMBER} failed, "
                             rf"{NUMBER} cancelled(?:, {NUMBER} turned away for low activity)?(?=;|$)")
DIGEST_BLOCKS = re.compile(rf"; (?:{NUMBER} ledger blocks \({NUMBER} in all\)|ledger blocks: {NUMBER} in all)"
                           r"(?=;|$)")
DIGEST_SPEND = re.compile(rf"; publisher spent {NUMBER} sats(?: and received {NUMBER})? \({NUMBER} spent "
                          r"since [^)]*\)(?=;|$)")
DIGEST_BALANCE = re.compile(rf"; balance {NUMBER} sats(?:, about [^;]*)?$")
TIMED_LINE = re.compile(r"(\d{9,11}|\d{4}-\d\d-\d\dT\d\d:\d\d(?::\d\d)?Z)\s+(.*)")
# The faucet's line for a welcome batch it paid (pay_batch() in
# crates/cli/src/faucet.rs), N the batch's payees.
FAUCET_WELCOMED = re.compile(r"faucet: welcomed (\d{1,9}) on one sigil")
# The lines of the sign-ins the faucet's /status counts as failed
# (count_sign_in() with verified false, in crates/cli/src/faucet.rs), one
# line each, the provider's name first: a campaign sign-in whose user info
# could not be read (`faucet: <p> login failed: <cause>`) or lacks a count
# the activity minimums need (`faucet: the <p> user info has no follower
# count|post count at <where>`), and a names-service sign-in whose user info
# could not be read (`names: <p> login failed: <cause>`), which shares the
# counter. Matched from the start only: the rest is never read.
FAUCET_FAILED = re.compile(r"faucet: ([a-z0-9_-]{1,32}) login failed: "
                           r"|faucet: the ([a-z0-9_-]{1,32}) user info has no (?:follower|post) count at "
                           r"|names: ([a-z0-9_-]{1,32}) login failed: ")


def parse_check_line(message):
    """(key, result) from one of the lines main() prints for a check:
    `ok   <key>`, `FAIL <key>: <failure>` or `skip <key>: not judged this
    run: <reason>`; None for any other line."""
    if message.startswith("ok   ") and len(message) > 5:
        return message[5:], "ok"
    if message.startswith("FAIL "):
        key, separator, failure = message[5:].partition(": ")
        return (key, failure) if separator and key and failure else None
    if message.startswith("skip "):
        key, separator, _ = message[5:].partition(": not judged this run: ")
        return (key, "skip") if separator and key else None
    return None


def journal_entries(path):
    """(Unix seconds, message, the entry) for each valid line of
    `journalctl -o json` output; a torn or invalid line is skipped."""
    with open(path, encoding="utf-8", errors="replace") as file:
        for line in file:
            try:
                entry = json.loads(line)
            except (ValueError, RecursionError):
                continue
            if not isinstance(entry, dict):
                continue
            message = entry.get("MESSAGE")
            if isinstance(message, list):
                # journalctl gives a message that is not UTF-8 as its bytes.
                try:
                    message = bytes(message).decode("utf-8", "replace")
                except (TypeError, ValueError):
                    continue
            try:
                seconds = int(entry.get("__REALTIME_TIMESTAMP")) // 1_000_000
            except (TypeError, ValueError):
                continue
            if isinstance(message, str) and seconds >= 0:
                yield seconds, message.rstrip("\n"), entry


def journal_rows(path):
    """One row a run from `journalctl -u glass-mainnet-monitor -o json`:
    lines grouped by their unit invocation, `t` the run's first line's time,
    `checks` its check lines."""
    runs = {}
    for seconds, message, entry in journal_entries(path):
        invocation = entry.get("_SYSTEMD_INVOCATION_ID") or entry.get("INVOCATION_ID")
        if not isinstance(invocation, str):
            continue
        run = runs.setdefault(invocation, {"t": seconds, "checks": {}})
        run["t"] = min(run["t"], seconds)
        check = parse_check_line(message)
        if check:
            run["checks"][check[0]] = without_threshold(check[1])
    return [{"t": run["t"], "checks": run["checks"], "backfilled": "journal"}
            for run in runs.values() if run["checks"]]


def read_heights(path):
    """Bitcoin block times, {height: unix time}, from a JSON object or from
    lines of `height unix_time`."""
    text = Path(path).read_text(encoding="utf-8")
    try:
        parsed = json.loads(text)
    except ValueError:
        parsed = None
    heights = {}
    if isinstance(parsed, dict):
        for height, seconds in parsed.items():
            if not (str(height).isdigit() and is_count(seconds)):
                raise BackfillError(f"{path}: {height!r}: {seconds!r} is not a height and a Unix time")
            heights[int(height)] = seconds
        return heights
    for number, line in enumerate(text.splitlines(), 1):
        parts = line.split()
        if not parts:
            continue
        if len(parts) != 2 or not all(part.isdigit() for part in parts):
            raise BackfillError(f"{path}, line {number}: expected 'height unix_time'")
        heights[int(parts[0])] = int(parts[1])
    return heights


def state_rows(path, heights_path):
    """Rows from a state file's unconfirmed record, [height, newest]
    entries, at the times `heights_path` gives those heights."""
    try:
        state = json.loads(Path(path).read_text(encoding="utf-8"))
    except ValueError:
        raise BackfillError(f"{path} is not JSON") from None
    history = state.get("history") if isinstance(state, dict) else None
    if not valid_history(history):
        raise BackfillError(f"{path} has no unconfirmed record ('history') in the right shape")
    if isinstance(state.get("digest"), dict):
        print(f"{path}: the digest record holds only totals since it began: nothing to back-fill from it",
              file=sys.stderr)
    if heights_path is None:
        print(f"{path}: skipped: its record is by Bitcoin height, which only --heights dates",
              file=sys.stderr)
        return []
    heights = read_heights(heights_path)
    rows = [{"t": heights[height], "newest": newest, "scanned_height": height, "backfilled": "state"}
            for height, newest in history if height in heights]
    if len(rows) < len(history):
        print(f"{path}: {len(history) - len(rows)} of {len(history)} entries have no time in "
              f"{heights_path}: left out", file=sys.stderr)
    return rows


def message_text(text):
    """A Telegram export's message text: a string, or a list of strings and
    {type, text} entities."""
    if isinstance(text, str):
        return text
    if isinstance(text, list):
        return "".join(part if isinstance(part, str) else str(part.get("text", ""))
                       if isinstance(part, dict) else "" for part in text)
    return ""


def parse_digest(line):
    """The figures a DIGEST line (digest_text()) gives: the totals as row
    fields (`welcomes`, `enrolled`, `shielded_blocks`, `balance`) and the
    period's own under `digest` ({seconds, spent, funded?, sign_ins?}); None
    for a line that is not one."""
    head = DIGEST_HEAD.search(line)
    if not head:
        return None
    body = "; " + head.group(2).rstrip()

    def number(text):
        return int(text.replace(",", ""))

    spend = DIGEST_SPEND.search(body)
    if not spend:
        return None
    row, digest = {}, {"seconds": int(head.group(1)) * 60, "spent": number(spend.group(1))}
    if spend.group(2):
        digest["funded"] = number(spend.group(2))
    for pattern, key in ((DIGEST_WALLETS, "welcomes"), (DIGEST_ENROLLED, "enrolled"),
                         (DIGEST_BLOCKS, "shielded_blocks")):
        match = pattern.search(body)
        if match:
            row[key] = number(match.group(2) or match.group(3))
    balance = DIGEST_BALANCE.search(body)
    if balance:
        row["balance"] = number(balance.group(1))
    sign_ins = {}
    for match in DIGEST_SIGN_INS.finditer(body):
        name = LABEL_PROVIDERS.get(match.group(1), match.group(1))
        if PROVIDER_NAME.fullmatch(name):
            sign_ins[name] = [number(match.group(i)) for i in (2, 3, 4)] + (
                [number(match.group(5))] if match.group(5) else [])
    if sign_ins:
        digest["sign_ins"] = sign_ins
    row["digest"] = digest
    return row


def digest_rows(path):
    """One row a DIGEST message, at the message's time, from a Telegram
    Desktop export (result.json) or from lines of `<time> <message>`, the
    time in Unix seconds or ISO 8601 UTC (2026-12-19T10:00:00Z)."""
    text = Path(path).read_text(encoding="utf-8")
    try:
        export = json.loads(text)
    except ValueError:
        export = None
    entries = []
    if isinstance(export, dict) and isinstance(export.get("messages"), list):
        for message in export["messages"]:
            if not isinstance(message, dict):
                continue
            try:
                seconds = int(message.get("date_unixtime"))
            except (TypeError, ValueError):
                continue
            entries.append((seconds, message_text(message.get("text"))))
    else:
        for number, line in enumerate(text.splitlines(), 1):
            if not line.strip():
                continue
            match = TIMED_LINE.fullmatch(line.strip())
            if not match:
                raise BackfillError(f"{path}, line {number}: no time at its start: each line must be "
                                    "'<unix seconds or 2026-12-19T10:00:00Z> <DIGEST message>'")
            stamp = match.group(1)
            if stamp.isdigit():
                seconds = int(stamp)
            else:
                seconds = iso_seconds(stamp if stamp.count(":") == 2 else stamp[:-1] + ":00Z")
                if seconds is None:
                    raise BackfillError(f"{path}, line {number}: {stamp} is not a real time")
                seconds = int(seconds)
            entries.append((seconds, match.group(2)))
    rows = []
    for seconds, message in entries:
        for line in message.splitlines():
            row = parse_digest(line)
            if row is not None:
                rows.append({"t": seconds, **row, "backfilled": "digest"})
    return rows


def faucet_journal_rows(path):
    """One row a whole UTC clock hour from `journalctl -u
    glass-mainnet-faucet -o json`, at the hour's end, for every hour from
    the journal's first line's to its last's (hours without a matching line
    are zeros, since the journal shows nothing happened in them), with that
    hour's figures under `faucet`: `welcomes`, the payees of the welcome
    batches paid (the N of each `faucet: welcomed N on one sigil` line,
    which the faucet prints once a batch is paid, a claim paid on the same
    sigil not counted); `sigils`, how many such lines; and `failed`, the
    sign-ins that failed per provider, the lines the faucet's own /status
    `failed` counter counts (FAUCET_FAILED). Only the provider's name and
    the count are kept: no cause or other text from a line reaches a row."""
    first = last = None
    hours = {}
    for seconds, message, _ in journal_entries(path):
        first = seconds if first is None else min(first, seconds)
        last = seconds if last is None else max(last, seconds)
        welcomed = FAUCET_WELCOMED.fullmatch(message)
        failed = None if welcomed else FAUCET_FAILED.match(message)
        if not (welcomed or failed):
            continue
        hour = hours.setdefault(seconds - seconds % HOUR, {"welcomes": 0, "sigils": 0, "failed": {}})
        if welcomed:
            hour["welcomes"] += int(welcomed.group(1))
            hour["sigils"] += 1
        else:
            name = next(group for group in failed.groups() if group)
            if PROVIDER_NAME.fullmatch(name):
                hour["failed"][name] = hour["failed"].get(name, 0) + 1
    if first is None:
        return []
    # Every provider the journal names, and the two the faucet offers: a
    # provider without a failure line in an hour had none in it.
    names = sorted(set(PROVIDER_LABELS).union(*(hour["failed"] for hour in hours.values())))
    rows = []
    for start in range(first - first % HOUR, last - last % HOUR + HOUR, HOUR):
        hour = hours.get(start, {"welcomes": 0, "sigils": 0, "failed": {}})
        rows.append({"t": start + HOUR, "backfilled": "faucet", "faucet": {
            "seconds": HOUR, "welcomes": hour["welcomes"], "sigils": hour["sigils"],
            "failed": {name: hour["failed"].get(name, 0) for name in names}}})
    return rows


def combine(rows):
    """Back-filled rows in time order, those of one time made one (the
    fields of each, the first source's where they share one)."""
    merged = {}
    for row in rows:
        existing = merged.get(row["t"])
        if existing is None:
            merged[row["t"]] = dict(row)
            continue
        for key, value in row.items():
            if key != "backfilled":
                existing.setdefault(key, value)
        sources = existing["backfilled"].split("+")
        if row["backfilled"] not in sources:
            existing["backfilled"] = "+".join(sources + [row["backfilled"]])
    return [merged[t] for t in sorted(merged)]


def merge_history(path, rows):
    """Merge back-filled `rows` into the history at `path`, rewritten
    through a temporary file with the original's owner: in time order, only
    rows before the first recorded (not back-filled) row, and never at a
    time already present, so existing rows win. Invalid lines are dropped.
    Returns how many rows were added."""
    path = Path(path)
    existing = []
    if path.exists():
        for line in path.read_bytes().splitlines():
            row = parse_row(line)
            if row is not None:
                existing.append((row["t"], line.strip(), "backfilled" in row))
    times = {t for t, _, _ in existing}
    recorded = [t for t, _, backfilled in existing if not backfilled]
    first = min(recorded) if recorded else None
    added = [(row["t"], json.dumps(row, separators=(",", ":"), sort_keys=True).encode(), True)
             for row in rows if row["t"] not in times and (first is None or row["t"] < first)]
    lines = [line for _, line, _ in sorted(existing + added, key=lambda item: item[0])]
    fd, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as file:
            file.write(b"".join(line + b"\n" for line in lines))
        if path.exists():
            info = path.stat()
            with contextlib.suppress(PermissionError):
                os.chown(temporary, info.st_uid, info.st_gid)
        os.chmod(temporary, 0o600)
        os.replace(temporary, path)
    except BaseException:
        with contextlib.suppress(FileNotFoundError):
            os.unlink(temporary)
        raise
    return len(added)


def backfill(args):
    rows = []
    try:
        if args.journal:
            found = journal_rows(args.journal)
            print(f"{args.journal}: {len(found)} runs", file=sys.stderr)
            rows += found
        if args.state:
            found = state_rows(args.state, args.heights)
            print(f"{args.state}: {len(found)} rows", file=sys.stderr)
            rows += found
        if args.digests:
            found = digest_rows(args.digests)
            print(f"{args.digests}: {len(found)} digests", file=sys.stderr)
            rows += found
        if args.faucet_journal:
            found = faucet_journal_rows(args.faucet_journal)
            print(f"{args.faucet_journal}: {len(found)} hours", file=sys.stderr)
            rows += found
    except (OSError, BackfillError) as error:
        print(f"back-fill failed: {error}", file=sys.stderr)
        return 1
    rows = combine(rows)
    if args.merge:
        try:
            added = merge_history(args.merge, rows)
        except OSError as error:
            print(f"back-fill failed: {error}", file=sys.stderr)
            return 1
        print(f"merged {added} of {len(rows)} rows into {args.merge}", file=sys.stderr)
        return 0
    for row in rows:
        print(json.dumps(row, separators=(",", ":"), sort_keys=True))
    return 0


# The metrics page (page_html()): one file, no request of any kind beyond
# itself. Its script draws the inlined data (PageData.data()) as SVG; the
# derivations are done in Python, so it only slices, buckets and draws.
PAGE_TEMPLATE = r"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Shielded CSV mainnet metrics</title>
<style>
:root {
  color-scheme: light dark;
  --surface: #ffffff; --page: #f6f6f4; --text: #191919; --muted: #666666; --grid: #e7e7e7;
  --s1: #257de0; --s2: #f47230; --s3: #00b894; --s4: #6a4ce2;
  --ok: #0aac23; --fail: #dc3c3d; --skip: #b5b5b5; --none: #eeeeee; --warn-bg: #fff4d6;
}
@media (prefers-color-scheme: dark) {
  :root {
    --surface: #191919; --page: #111111; --text: #efefef; --muted: #9c9c9c; --grid: #303030;
    --s1: #338ced; --s2: #e76624; --s3: #00a888; --s4: #9887ef;
    --ok: #0aac23; --fail: #dc3c3d; --skip: #5c5c5c; --none: #262626; --warn-bg: #3a2e0c;
  }
}
* { box-sizing: border-box; }
body { margin: 0; background: var(--page); color: var(--text);
  font: 14px/1.4 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif; }
main { max-width: 1180px; margin: 0 auto; padding: 16px; }
h1 { font-size: 20px; margin: 0 0 4px; }
h2 { font-size: 16px; margin: 24px 0 8px; }
h3 { font-size: 14px; margin: 0 0 6px; font-weight: 600; }
.muted { color: var(--muted); }
.stale { background: var(--warn-bg); padding: 8px 12px; border-radius: 6px; margin: 8px 0; }
.tiles { display: grid; grid-template-columns: repeat(auto-fill, minmax(150px, 1fr)); gap: 8px; margin: 12px 0; }
.tile { background: var(--surface); border-radius: 8px; padding: 8px 12px; }
.tile b { display: block; font-size: 18px; font-variant-numeric: tabular-nums; }
.tile span { color: var(--muted); font-size: 12px; }
.failing { background: var(--surface); border-radius: 8px; padding: 8px 12px; margin: 8px 0; }
.failing li { margin: 2px 0; }
.bar { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; margin: 12px 0;
  position: sticky; top: 0; background: var(--page); padding: 8px 0; z-index: 2; }
.bar button { font: inherit; padding: 4px 12px; border-radius: 6px; border: 1px solid var(--grid);
  background: var(--surface); color: var(--text); cursor: pointer; }
.bar button[aria-pressed="true"] { border-color: var(--s1); box-shadow: inset 0 0 0 1px var(--s1); }
.bar a { margin-left: auto; color: var(--s1); }
.grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(min(100%, 520px), 1fr)); gap: 12px; }
.chart { background: var(--surface); border-radius: 8px; padding: 10px 12px; min-width: 0; }
.legend { display: flex; flex-wrap: wrap; gap: 4px 12px; font-size: 12px; color: var(--muted); margin-bottom: 4px; }
.legend i, .tip i { display: inline-block; width: 10px; height: 3px; border-radius: 2px; vertical-align: middle; margin-right: 4px; }
.plot { position: relative; }
.plot svg { display: block; width: 100%; touch-action: pan-y; }
.plot text { fill: var(--muted); font-size: 11px; }
.plot .gridline { stroke: var(--grid); stroke-width: 1; }
.plot .guide { stroke: var(--muted); stroke-width: 1; stroke-dasharray: 2 2; }
.tip { position: absolute; top: 0; pointer-events: none; background: var(--surface); color: var(--text);
  border: 1px solid var(--grid); border-radius: 6px; padding: 6px 8px; font-size: 12px; white-space: nowrap;
  box-shadow: 0 2px 8px rgba(0,0,0,.15); display: none; z-index: 1; max-width: 90vw; }
.tip.wrap { white-space: normal; width: max-content; max-width: min(420px, 90vw); }
.empty { color: var(--muted); margin: 24px 0; text-align: center; }
.health { background: var(--surface); border-radius: 8px; padding: 10px 12px; }
.hrow { display: grid; grid-template-columns: minmax(90px, 26%) 1fr; gap: 8px; align-items: center; margin: 2px 0; }
.hrow .name { font-size: 12px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.keys { display: flex; gap: 12px; font-size: 12px; color: var(--muted); margin-bottom: 6px; flex-wrap: wrap; }
.keys i { display: inline-block; width: 10px; height: 10px; border-radius: 2px; vertical-align: middle; margin-right: 4px; }
footer { margin: 24px 0; font-size: 12px; }
</style>
</head>
<body>
<main>
<h1>Shielded CSV mainnet metrics</h1>
<div class="muted" id="when"></div>
<div id="stale" class="stale" hidden></div>
<div class="tiles" id="tiles"></div>
<div id="failing"></div>
<div class="bar" id="ranges" role="group" aria-label="Time range"></div>
<div id="charts"></div>
<footer class="muted">Times are US Central Time (America/Chicago); wallet counts are per UTC day.
Everything here is public: readings of the node's public endpoints, of the publisher's balance on chain,
and whether the host's disk and services are healthy.
Rows marked back-filled were rebuilt from the monitor's journal, state or digests, or the faucet's journal
(welcomes paid, welcome sigils and failed sign-ins per hour).</footer>
</main>
<script type="application/json" id="data">/*DATA*/</script>
<script>
"use strict";
const D = JSON.parse(document.getElementById("data").textContent);
const TZ = "America/Chicago";
const fmtFull = new Intl.DateTimeFormat("en-US", {timeZone: TZ, month: "short", day: "numeric",
  hour: "2-digit", minute: "2-digit", hourCycle: "h23"});
const fmtTime = new Intl.DateTimeFormat("en-US", {timeZone: TZ, hour: "2-digit", minute: "2-digit", hourCycle: "h23"});
const fmtDay = new Intl.DateTimeFormat("en-US", {timeZone: TZ, month: "short", day: "numeric"});
const fmtUtcDay = new Intl.DateTimeFormat("en-US", {timeZone: "UTC", month: "short", day: "numeric"});
const parts = new Intl.DateTimeFormat("en-US", {timeZone: TZ, year: "numeric", month: "numeric", day: "numeric",
  hour: "numeric", minute: "numeric", second: "numeric", hourCycle: "h23"});
const RANGES = [["24 h", 86400], ["7 d", 7 * 86400], ["30 d", 30 * 86400], ["all", Infinity]];
const COLORS = ["var(--s1)", "var(--s2)", "var(--s3)", "var(--s4)"];
let range = 7 * 86400;

function esc(text) {
  return String(text).replace(/[&<>"]/g, c => ({"&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;"})[c]);
}
function num(v, digits) {
  if (v == null) return "\u2013";
  return v.toLocaleString("en-US", {maximumFractionDigits: digits == null ? 1 : digits});
}
function when(t) { return fmtFull.format(new Date(t * 1000)); }
function ago(seconds) {
  if (seconds < 90) return Math.round(seconds) + " s ago";
  if (seconds < 5400) return Math.round(seconds / 60) + " min ago";
  if (seconds < 172800) return Math.round(seconds / 3600) + " h ago";
  return Math.round(seconds / 86400) + " days ago";
}
// Seconds Central Time is ahead of UTC at `t` (negative).
function offset(t) {
  const p = {};
  for (const part of parts.formatToParts(new Date(t * 1000))) p[part.type] = part.value;
  return (Date.UTC(+p.year, p.month - 1, +p.day, +p.hour % 24, +p.minute, +p.second) / 1000) - Math.floor(t);
}
// The first index whose time is at or after `t`.
function from(times, t) {
  let lo = 0, hi = times.length;
  while (lo < hi) { const mid = (lo + hi) >> 1; if (times[mid] < t) lo = mid + 1; else hi = mid; }
  return lo;
}
function nearest(times, t) {
  const i = from(times, t);
  if (i <= 0) return 0;
  if (i >= times.length) return times.length - 1;
  return t - times[i - 1] < times[i] - t ? i - 1 : i;
}
// At most `max` points: each bucket the sum, the largest or the last
// reading of the points it stands for (null where it has none).
function bucket(times, columns, max, how) {
  const n = times.length;
  if (n <= max) return {t: times, columns, size: 1};
  const k = Math.ceil(n / max), t = [], out = columns.map(() => []);
  for (let i = 0; i < n; i += k) {
    t.push(times[i]);
    columns.forEach((column, j) => {
      let acc = null;
      for (let m = i; m < Math.min(i + k, n); m++) {
        const v = column[m];
        if (v == null) continue;
        acc = acc == null ? v : how === "sum" ? acc + v : how === "max" ? Math.max(acc, v) : v;
      }
      out[j].push(acc);
    });
  }
  return {t, columns: out, size: k};
}
function niceStep(span) {
  const raw = span / 4, power = Math.pow(10, Math.floor(Math.log10(raw)));
  const unit = raw / power;
  return (unit <= 1 ? 1 : unit <= 2 ? 2 : unit <= 2.5 ? 2.5 : unit <= 5 ? 5 : 10) * power;
}
function shortNumber(v) {
  const a = Math.abs(v);
  if (a >= 1e9) return num(v / 1e9, 2) + "G";
  if (a >= 1e6) return num(v / 1e6, 2) + "M";
  if (a >= 1e4) return num(v / 1e3, 1) + "k";
  return num(v, 2);
}
// Time ticks on Central Time's hours and days, or on UTC days for `utc`.
function timeTicks(t0, t1, utc) {
  const steps = [3600, 3 * 3600, 6 * 3600, 12 * 3600, 86400, 2 * 86400, 7 * 86400, 14 * 86400, 30 * 86400,
                 91 * 86400, 182 * 86400, 365 * 86400];
  const step = steps.find(s => (t1 - t0) / s <= 6) || steps[steps.length - 1];
  const ticks = [];
  const shift = utc ? 0 : offset(t0);
  let t = Math.ceil((t0 + shift) / step) * step - shift;
  for (let guard = 0; t <= t1 && guard < 50; guard++) {
    ticks.push(t);
    let next = t + step;
    // Across a change to or from daylight saving time, back to midnight.
    if (!utc && step >= 86400) next = Math.round((next + offset(next)) / 86400) * 86400 - offset(next);
    t = next;
    if (t <= ticks[ticks.length - 1]) t = ticks[ticks.length - 1] + step;
  }
  const label = utc ? (x => fmtUtcDay.format(new Date(x * 1000)))
    : step < 86400 && t1 - t0 <= 2 * 86400 ? (x => fmtTime.format(new Date(x * 1000)))
    : (x => fmtDay.format(new Date(x * 1000)));
  return ticks.map(x => [x, label(x)]);
}

// One chart. spec: {title, kind: "line" | "bar", t, series: [{name, v}],
// step (seconds a bar covers), how ("sum" | "max" | "last"), unit, extra
// (series shown on hover only), utc (times are UTC days), labels (hover
// text per point), zero (the y axis starts at 0), start, end}.
function chart(spec) {
  const box = document.createElement("section");
  box.className = "chart";
  let head = "<h3>" + esc(spec.title) + "</h3>";
  if (spec.series.length > 1) {
    head += "<div class=\"legend\">" + spec.series.map((s, i) =>
      "<span><i style=\"background:" + COLORS[i] + "\"></i>" + esc(s.name) + "</span>").join("") + "</div>";
  }
  box.innerHTML = head + "<div class=\"plot\"></div>";
  const plot = box.lastChild;
  box.draw = () => draw(plot, spec);
  return box;
}

function draw(plot, spec) {
  const i0 = from(spec.t, spec.start);
  const max = spec.kind === "bar" ? Math.max(24, Math.floor((plot.clientWidth || 600) / 4)) : 1500;
  const columns = spec.series.map(s => s.v.slice(i0)).concat((spec.extra || []).map(s => s.v.slice(i0)));
  const b = bucket(spec.t.slice(i0), columns, max, spec.how || (spec.kind === "bar" ? "sum" : "last"));
  const shown = b.columns.slice(0, spec.series.length), extra = b.columns.slice(spec.series.length);
  const values = shown.flat().filter(v => v != null);
  if (!values.length) { plot.innerHTML = "<p class=\"empty\">No readings in this range.</p>"; return; }
  const W = Math.max(260, plot.clientWidth || 600), H = 170, L = 52, R = 8, T = 8, B = 20;
  const pw = W - L - R, ph = H - T - B;
  const width = (spec.step || 0) * b.size;
  const t0 = Math.min(spec.start, b.t[0]);
  const t1 = Math.max(spec.end, b.t[b.t.length - 1] + width, t0 + 1);
  let lo = Math.min(...values), hi = Math.max(...values);
  if (spec.zero !== false || spec.kind === "bar") lo = Math.min(0, lo);
  if (hi === lo) hi = lo + 1;
  const ystep = niceStep(hi - lo);
  lo = Math.floor(lo / ystep) * ystep; hi = Math.ceil(hi / ystep) * ystep;
  const x = t => L + (t - t0) / (t1 - t0) * pw, y = v => T + ph - (v - lo) / (hi - lo) * ph;
  let svg = "";
  for (let v = lo; v <= hi + ystep / 2; v += ystep) {
    svg += "<line class=\"gridline\" x1=\"" + L + "\" x2=\"" + (W - R) + "\" y1=\"" + y(v) + "\" y2=\"" + y(v) + "\"/>"
      + "<text x=\"" + (L - 4) + "\" y=\"" + (y(v) + 4) + "\" text-anchor=\"end\">" + shortNumber(v) + "</text>";
  }
  for (const [t, text] of timeTicks(t0, t1, spec.utc)) {
    svg += "<text x=\"" + x(t) + "\" y=\"" + (H - 4) + "\" text-anchor=\"middle\">" + esc(text) + "</text>";
  }
  shown.forEach((column, j) => {
    const color = COLORS[j];
    if (spec.kind === "bar") {
      const w = Math.max(1, x(b.t[0] + width) - x(b.t[0]) - 1);
      column.forEach((v, i) => {
        if (v == null) return;
        const top = y(Math.max(v, 0)), base = y(Math.max(lo, 0));
        svg += "<rect x=\"" + x(b.t[i]) + "\" y=\"" + top + "\" width=\"" + w + "\" height=\"" + Math.max(0, base - top)
          + "\" fill=\"" + color + "\" rx=\"1\"/>";
      });
      return;
    }
    let path = "", run = 0;
    column.forEach((v, i) => {
      if (v == null) { if (run === 1) path += "h0.1"; run = 0; return; }
      path += (run ? "L" : "M") + x(b.t[i]).toFixed(1) + " " + y(v).toFixed(1);
      run++;
    });
    if (run === 1) path += "h0.1";
    svg += "<path d=\"" + path + "\" fill=\"none\" stroke=\"" + color + "\" stroke-width=\"2\" stroke-linejoin=\"round\" stroke-linecap=\"round\"/>";
    if (b.t.length <= 62) {
      column.forEach((v, i) => {
        if (v != null) svg += "<circle cx=\"" + x(b.t[i]) + "\" cy=\"" + y(v) + "\" r=\"2.5\" fill=\"" + color + "\"/>";
      });
    }
  });
  svg += "<line class=\"guide\" y1=\"" + T + "\" y2=\"" + (T + ph) + "\" x1=\"-9\" x2=\"-9\"/>";
  plot.innerHTML = "<svg viewBox=\"0 0 " + W + " " + H + "\" height=\"" + H + "\" role=\"img\" aria-label=\""
    + esc(spec.title) + "\">" + svg + "</svg><div class=\"tip\"></div>";
  const guide = plot.querySelector(".guide"), tip = plot.querySelector(".tip"), svgEl = plot.firstChild;
  const centre = width / 2;
  function show(event) {
    const box = svgEl.getBoundingClientRect();
    const px = (event.clientX - box.left) / box.width * W;
    if (px < L - 10 || px > W - R + 10) { hide(); return; }
    const t = t0 + (px - L) / pw * (t1 - t0) - centre;
    const i = nearest(b.t, t);
    const gx = x(b.t[i]) + (spec.kind === "bar" ? Math.max(1, x(b.t[0] + width) - x(b.t[0]) - 1) / 2 : 0);
    guide.setAttribute("x1", gx); guide.setAttribute("x2", gx);
    let head = spec.labels ? esc(spec.labels[i0 + i * b.size] || "")
      : width ? when(b.t[i]) + " \u2013 " + fmtTime.format(new Date((b.t[i] + width) * 1000)) : when(b.t[i]);
    if (spec.labels && b.size > 1) head += " (" + b.size + " days)";
    let rows = shown.map((column, j) => "<div><i style=\"background:" + COLORS[j] + "\"></i>"
      + esc(spec.series[j].name) + ": <b>" + num(column[i], spec.digits) + "</b>" + (spec.unit ? " " + spec.unit : "") + "</div>");
    rows = rows.concat(extra.map((column, j) => "<div>" + esc(spec.extra[j].name) + ": <b>" + num(column[i], spec.digits)
      + "</b>" + (spec.unit ? " " + spec.unit : "") + "</div>"));
    tip.innerHTML = "<div>" + head + "</div>" + rows.join("");
    tip.style.display = "block";
    const left = gx / W * box.width;
    tip.style.left = Math.max(0, Math.min(left + 12, box.width - tip.offsetWidth)) + "px";
  }
  function hide() { tip.style.display = "none"; guide.setAttribute("x1", -9); guide.setAttribute("x2", -9); }
  plot.onpointermove = show;
  plot.onpointerdown = show;
  plot.onpointerleave = hide;
}

// The health strip: a row of cells per check, each cell a run (or, over a
// long range, the runs it stands for: failed if any failed, else ok if any
// was judged, else not judged).
function health(start, end) {
  const box = document.createElement("section");
  box.className = "health";
  const H = D.health, times = D.levels.t, i0 = from(times, start);
  const keys = Object.keys(H.codes).filter(key => H.codes[key].slice(i0).replace(/-/g, "").length);
  box.innerHTML = "<h3>Checks, one cell per run</h3><div class=\"keys\"><span><i style=\"background:var(--ok)\"></i>ok</span>"
    + "<span><i style=\"background:var(--fail)\"></i>failed</span><span><i style=\"background:var(--skip)\"></i>not judged</span>"
    + "<span><i style=\"background:var(--none)\"></i>no result</span></div>";
  if (!keys.length) { box.innerHTML += "<p class=\"empty\">No check results in this range.</p>"; return box; }
  const fails = {};
  for (const key of keys) { fails[key] = new Map(H.fails[key]); }
  box.draw = () => {
    box.querySelectorAll(".hrow").forEach(row => row.remove());
    const n = times.length - i0;
    const width = Math.max(200, (box.clientWidth || 600) * 0.72);
    const k = Math.max(1, Math.ceil(n / Math.max(30, Math.floor(width / 4))));
    const cells = Math.ceil(n / k), cw = width / cells;
    for (const key of keys) {
      const codes = H.codes[key];
      const summary = [];
      for (let c = 0; c < cells; c++) {
        let code = "-", text = null, failed = 0;
        for (let i = i0 + c * k; i < Math.min(i0 + (c + 1) * k, times.length); i++) {
          const here = codes[i];
          if (here === "f") { failed++; if (text == null && fails[key].has(i)) text = H.texts[fails[key].get(i)]; }
          if (here === "f" || (here === "o" && code !== "f") || (here === "s" && code === "-")) code = here;
        }
        summary.push([code, text, failed, times[i0 + c * k], times[Math.min(i0 + (c + 1) * k, times.length) - 1]]);
      }
      const fill = {o: "var(--ok)", f: "var(--fail)", s: "var(--skip)", "-": "var(--none)"};
      let svg = "";
      summary.forEach(([code], c) => {
        svg += "<rect x=\"" + (c * cw) + "\" y=\"0\" width=\"" + Math.max(0.5, cw - (cw > 3 ? 1 : 0)) + "\" height=\"14\" fill=\"" + fill[code] + "\"/>";
      });
      const row = document.createElement("div");
      row.className = "hrow";
      row.innerHTML = "<div class=\"name\" title=\"" + esc(key) + "\">" + esc(key) + "</div><div class=\"plot\"><svg viewBox=\"0 0 "
        + width + " 14\" height=\"14\" preserveAspectRatio=\"none\">" + svg + "</svg><div class=\"tip wrap\"></div></div>";
      const plot = row.lastChild, tip = plot.lastChild;
      const show = event => {
        const r = plot.getBoundingClientRect();
        const c = Math.max(0, Math.min(cells - 1, Math.floor((event.clientX - r.left) / r.width * cells)));
        const [code, text, failed, a, z] = summary[c];
        const label = {o: "ok", f: "failed", s: "not judged", "-": "no result"}[code];
        tip.innerHTML = "<div>" + esc(when(a)) + (z > a ? " \u2013 " + esc(when(z)) : "") + "</div><div><b>" + label + "</b>"
          + (k > 1 && failed ? " (" + failed + " of " + k + " runs failed)" : "") + "</div>"
          + (text ? "<div>" + esc(text) + "</div>" : "");
        tip.style.display = "block";
        tip.style.top = "18px";
        tip.style.left = Math.max(0, Math.min(event.clientX - r.left + 8, r.width - tip.offsetWidth)) + "px";
      };
      plot.onpointermove = show;
      plot.onpointerdown = show;
      plot.onpointerleave = () => { tip.style.display = "none"; };
      box.appendChild(row);
    }
  };
  return box;
}

function header() {
  const last = D.last;
  const el = document.getElementById("when");
  if (last == null) { el.textContent = "No runs recorded yet."; return; }
  const age = Date.now() / 1000 - last;
  el.textContent = "Last run " + when(last) + " Central Time (" + ago(age) + "); " + num(D.rows, 0) + " rows recorded.";
  if (age > D.stale) {
    const stale = document.getElementById("stale");
    stale.hidden = false;
    stale.textContent = "The newest run is " + ago(age).replace(" ago", "") + " old: the monitor may have stopped, or its page is no longer being published.";
  }
  const c = D.current;
  const tiles = [["balance", "publisher balance, sats"], ["shielded_blocks", "L2 blocks in all"],
    ["open", "blocks awaiting L1 confirmation"], ["queued", "sigils queued"], ["welcomes", "welcomes paid in all"],
    ["enrolled", "enrolled this campaign"], ["places", "places left today"], ["tip", "Bitcoin tip height"]];
  document.getElementById("tiles").innerHTML = tiles.filter(([key]) => c[key]).map(([key, text]) => {
    const [v, t] = c[key];
    const old = t < last ? " (" + ago(last - t).replace(" ago", "") + " before the last run)" : "";
    return "<div class=\"tile\"><b>" + num(v, 0) + "</b><span>" + esc(text) + esc(old) + "</span></div>";
  }).join("") + "<div class=\"tile\"><b>" + D.failing.length + "</b><span>checks failing in the last run</span></div>";
  if (D.failing.length) {
    document.getElementById("failing").innerHTML = "<div class=\"failing\"><b>Failing in the last run</b><ul>"
      + D.failing.map(([key, text]) => "<li><b>" + esc(key) + "</b>: " + esc(text) + "</li>").join("") + "</ul></div>";
  }
}

function render() {
  const holder = document.getElementById("charts");
  holder.innerHTML = "";
  const end = D.last == null ? Date.now() / 1000 : D.last;
  const L = D.levels, Hr = D.hourly, A = D.admission, W = D.wallets;
  // Every chart shares one time axis: the range, or less where the history
  // begins later.
  const first = Math.min(...[L.t[0], Hr.t[0], A.t[0]].filter(t => t != null), end);
  const start = Math.max(end - range, first);
  const all = [];
  function section(title, charts) {
    const h = document.createElement("h2");
    h.textContent = title;
    const grid = document.createElement("div");
    grid.className = "grid";
    holder.append(h, grid);
    for (const spec of charts) {
      const box = chart(Object.assign({start, end}, spec));
      grid.appendChild(box);
      all.push(box);
    }
  }
  const line = (title, t, series, more) => Object.assign({title, kind: "line", t, series}, more || {});
  const bars = (title, t, series, more) => Object.assign({title, kind: "bar", t, series, step: 3600}, more || {});
  section("Publisher", [
    line("Publisher balance", L.t, [{name: "balance", v: L.balance}], {unit: "sats", zero: false, digits: 0}),
    bars("Sats spent per hour", Hr.t, [{name: "spent", v: Hr.spent || []}], {unit: "sats", digits: 0,
      extra: [{name: "funded", v: Hr.funded || []}]}),
  ]);
  section("Ledger", [
    line("L2 blocks in all", L.t, [{name: "blocks", v: L.shielded_blocks}], {zero: false, digits: 0}),
    bars("L2 blocks per hour", Hr.t, [{name: "blocks", v: Hr.blocks || []}], {digits: 0}),
    line("Awaiting L1 confirmation, and queued", L.t, [{name: "blocks awaiting L1 confirmation", v: L.open},
      {name: "sigils queued", v: L.queued}], {digits: 0}),
  ]);
  section("Faucet", [
    line("Enrolled this campaign, and places left today", L.t, [{name: "enrolled", v: L.enrolled},
      {name: "places left today", v: L.places}], {digits: 0}),
    line("Welcomes paid in all", L.t, [{name: "welcomes", v: L.welcomes}], {zero: false, digits: 0}),
    bars("Welcomes paid per hour", Hr.t, [{name: "welcomes", v: Hr.welcomes || []}], {digits: 0}),
    // Known only from a back-filled faucet journal: blank elsewhere.
    bars("Welcome sigils per hour", Hr.t, [{name: "sigils", v: Hr.welcome_sigils || []}], {digits: 0}),
  ]);
  section("Sign-ins per hour", Object.values(Hr.providers).map(p =>
    line(p.label + " sign-ins per hour", Hr.t, [{name: "verified", v: p.verified}, {name: "failed", v: p.failed},
      {name: "cancelled", v: p.denied}, {name: "turned away for low activity", v: p.inactive}],
      {how: "sum", step: 3600, digits: 0})));
  section("Welcome admission per whole hour", [
    line("Welcome requests per hour", A.t, [{name: "requests", v: A.requests}, {name: "welcomed", v: A.welcomed},
      {name: "refused at the caps", v: A.refused}, {name: "challenged", v: A.challenged}], {how: "sum", step: 3600, digits: 0}),
    line("Busiest network's share of the hour's requests", A.t, [{name: "share", v: A.share.map(v => v * 100)}],
      {how: "max", step: 3600, unit: "%", digits: 0}),
  ]);
  const days = W.days.map(day => Date.parse(day + "T00:00:00Z") / 1000);
  const dayStart = Math.min(Math.floor(start / 86400) * 86400, Math.floor(end / 86400) * 86400 - 86400);
  section("Wallets per UTC day", [
    Object.assign(line("Wallets per UTC day", days, [{name: "created", v: W.wallet_created},
      {name: "first coin received", v: W.first_coin_received}, {name: "first payment sent", v: W.first_payment_sent},
      {name: "backup restored", v: W.backup_restored}], {utc: true, labels: W.days.map(d => d + " (UTC)"), how: "sum", digits: 0}),
      {start: dayStart, end: Math.max(end, days.length ? days[days.length - 1] : end)}),
  ]);
  const h = document.createElement("h2");
  h.textContent = "Health";
  const strip = health(start, end);
  holder.append(h, strip);
  all.push(strip);
  for (const box of all) if (box.draw) box.draw();
}

header();
const bar = document.getElementById("ranges");
for (const [text, seconds] of RANGES) {
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = text;
  button.setAttribute("aria-pressed", String(seconds === range));
  button.onclick = () => {
    range = seconds;
    bar.querySelectorAll("button").forEach(b => b.setAttribute("aria-pressed", String(b === button)));
    render();
  };
  bar.appendChild(button);
}
const download = document.createElement("a");
download.href = "metrics.csv";
download.setAttribute("download", "");
download.textContent = "Download every run (metrics.csv)";
bar.appendChild(download);
render();
let resizing = null;
window.addEventListener("resize", () => { clearTimeout(resizing); resizing = setTimeout(render, 150); });
</script>
</body>
</html>
"""


# --- Alerting ---------------------------------------------------------------


def watched(config, key):
    """Whether the check `key` is still configured: an endpoint of
    MONITOR_HEALTH_URLS, or a sign-in, enrolment, admission, welcome rate
    or host check while it runs."""
    if key.startswith("endpoint "):
        return key[len("endpoint "):] in config["health_urls"]
    if key.startswith("sign-in "):
        return sign_ins_on(config)
    if key.startswith("enrolment "):
        return enrolment_on(config, key[len("enrolment "):])
    if key in ADMISSION_KEYS:
        return admission_on(config, key)
    if key == "welcome rate":
        return welcome_rate_on(config)
    if key == "disk":
        return disk_on(config)
    if key == "units":
        return bool(config["metrics"])
    return True


def transitions(config, state, results, now):
    """Update each check's record and return the messages due: a new
    failure, a repeat every repeat_seconds while it lasts, a recovery. Each
    message is {"kind", "key", "text"}. A Skipped check changes nothing."""
    messages = []
    checks = state["checks"]
    # An endpoint taken out of MONITOR_HEALTH_URLS, or a sign-in,
    # enrolment, admission, welcome rate or host check turned off, is no
    # longer watched.
    for key in [key for key in checks if not watched(config, key)]:
        del checks[key]
    for key, failure in sorted(results.items()):
        if isinstance(failure, Skipped):
            continue
        record = checks.get(key)
        if failure is None:
            if record:
                since = time.strftime('%Y-%m-%d %H:%M UTC', time.gmtime(record['since']))
                messages.append({"kind": "RESOLVED", "key": key,
                                 "text": f"RESOLVED {key} (failing since {since})"})
                del checks[key]
            continue
        if not record:
            checks[key] = {"since": now, "alerted": now}
            messages.append({"kind": "ALERT", "key": key, "text": f"ALERT {key}: {failure}"})
        elif now - record["alerted"] >= config["repeat_seconds"]:
            record["alerted"] = now
            messages.append({"kind": "STILL FAILING", "key": key,
                             "text": f"STILL FAILING {key}: {failure}"})
    return messages


def sink_identity(config):
    """Who the alerts go to, with no secret in it: the bot's public id and
    the group's, or a short hash of the webhook's URL."""
    if config["telegram_token"]:
        return (f"telegram {config['telegram_token'].partition(':')[0]} {config['telegram_chat']}"
                + (f" topic {config['telegram_topic']}" if config["telegram_topic"] else ""))
    return "webhook " + hashlib.sha256(config["webhook"].encode()).hexdigest()[:16]


def announce(config, state, results, now):
    """For alerts that now go somewhere new, before this run's transitions:
    an ALERT for each check failing until now whose ALERT is not still
    queued (queued ones go to the new recipient too). They go ahead of the
    queue, so the new recipient hears of each outage before any reminder or
    recovery of it, this run's included; each one's reminder clock starts
    again, so none is due this run."""
    alerted = {m["key"] for m in state["outbox"] if m["kind"] == "ALERT"}
    added = []
    for key, record in sorted(state["checks"].items()):
        if key in alerted or not watched(config, key):
            continue
        failure = results.get(key)
        detail = failure if isinstance(failure, str) and not isinstance(failure, Skipped) and failure else None
        since = time.strftime('%Y-%m-%d %H:%M UTC', time.gmtime(record['since']))
        record["alerted"] = now
        added.append({"kind": "ALERT", "key": key,
                      "text": f"ALERT {key}: " + (f"{detail} " if detail else "")
                      + f"(failing since {since}; alerts now come here)"})
    return added


def hand_over(outbox):
    """The queue as a new recipient gets it: a reminder or recovery whose
    ALERT is not ahead of it went to the old recipient, so it says so, and
    the new one never meets an outage it has not heard of unexplained."""
    alerted, result = set(), []
    for message in outbox:
        if message["kind"] == "ALERT":
            alerted.add(message["key"])
        elif (message["kind"] in ("STILL FAILING", "RESOLVED") and message["key"] not in alerted
              and not message.get("handed_over")):
            message = {**message, "handed_over": True,
                       "text": message["text"] + " [first reported before alerts came here]"}
        result.append(message)
    return result


def general_notes(config, outbox, general):
    """The queue with a note on each reminder or recovery of an outage whose
    ALERT went to General (`general`, the checks so reported): walked in
    order, so an ALERT ahead in the queue opens a new outage, which has no
    such note (if General takes that ALERT too, its batch says so)."""
    if not config["telegram_topic"]:
        return outbox
    general, view = set(general), []
    for message in outbox:
        if message["kind"] == "ALERT":
            general.discard(message["key"])
        elif message["key"] in general:
            message = {**message,
                       "text": message["text"] + " [first reported in General: the alert topic was unavailable]"}
            if message["kind"] == "RESOLVED":
                general.discard(message["key"])
        view.append(message)
    return view


def queue(outbox, messages):
    """Add `messages` to the undelivered `outbox`, keeping one reminder per
    check (the newest) and at most MAX_OUTBOX messages. Past it, reminders
    go first, then digests (the oldest first), then the oldest episode (an
    ALERT with its RESOLVED) of a check with more than one queued, then the
    oldest episode, then the oldest message: a flapping check cannot push
    out another's alert."""
    for message in messages:
        if message["kind"] == "STILL FAILING":
            outbox = [m for m in outbox if not (m["kind"] == "STILL FAILING"
                                                and m["key"] == message["key"])]
        outbox = outbox + [message]
    while len(outbox) > MAX_OUTBOX:
        reminder = next((i for i, m in enumerate(outbox) if m["kind"] == "STILL FAILING"), None)
        if reminder is None:
            reminder = next((i for i, m in enumerate(outbox) if m["kind"] == "DIGEST"), None)
        if reminder is not None:
            del outbox[reminder]
            continue
        pairs = [(i, j) for i, m in enumerate(outbox) if m["kind"] == "ALERT"
                 for j in [next((j for j in range(i + 1, len(outbox))
                                 if outbox[j]["kind"] == "RESOLVED"
                                 and outbox[j]["key"] == m["key"]), None)] if j is not None]
        keys = [outbox[i]["key"] for i, _ in pairs]
        pair = next((p for p, key in zip(pairs, keys) if keys.count(key) > 1),
                    pairs[0] if pairs else None)
        if pair is not None:
            del outbox[pair[1]], outbox[pair[0]]
        else:
            del outbox[0]
    return outbox


def compose(config, messages):
    return "\n".join(f"[{config['name']}] {message['text']}" for message in messages)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true",
                      help="check and print what would be sent; send nothing, save no state")
    mode.add_argument("--test-alert", action="store_true",
                      help="send one test message to the alert sink and exit")
    mode.add_argument("--find-telegram-chat", action="store_true",
                      help="print the id of the one group the bot's recent updates show it in")
    mode.add_argument("--backfill", action="store_true",
                      help="write history rows for the time before recording began, from the files "
                           "named below, to stdout (or merge them into --merge's history file)")
    sources = parser.add_argument_group("back-fill sources (with --backfill)")
    sources.add_argument("--journal", metavar="FILE",
                         help="the output of journalctl -u glass-mainnet-monitor -o json")
    sources.add_argument("--state", metavar="FILE", help="a copy of state.json (needs --heights)")
    sources.add_argument("--heights", metavar="FILE",
                         help="Bitcoin block times: a JSON object {height: unix time} or lines of "
                              "'height unix_time'")
    sources.add_argument("--digests", metavar="FILE",
                         help="a Telegram Desktop chat export (result.json) or lines of "
                              "'<unix time or ISO 8601 UTC> <DIGEST message>'")
    sources.add_argument("--faucet-journal", metavar="FILE",
                         help="the output of journalctl -u glass-mainnet-faucet -o json: welcomes paid, "
                              "welcome sigils and failed sign-ins per hour")
    sources.add_argument("--merge", metavar="HISTORY",
                         help="merge the rows into this history.jsonl instead of printing them")
    args = parser.parse_args(argv)
    given = [name for name in ("journal", "state", "heights", "digests", "faucet_journal", "merge")
             if getattr(args, name)]
    if args.backfill:
        if not any(getattr(args, name) for name in ("journal", "state", "digests", "faucet_journal")):
            parser.error("--backfill needs at least one of --journal, --state, --digests and --faucet-journal")
        return backfill(args)
    if given:
        parser.error(f"--{given[0].replace('_', '-')} is only for --backfill")
    try:
        config = load_config(need_sink=not args.dry_run and not args.find_telegram_chat)
        if args.find_telegram_chat and not config["telegram_token"]:
            raise ConfigError("MONITOR_TELEGRAM_BOT_TOKEN is not set")
        if (not args.dry_run and not args.test_alert and not args.find_telegram_chat
                and config["state_dir"] is None):
            raise ConfigError("no state directory: set STATE_DIRECTORY (systemd) or MONITOR_STATE_DIR")
    except ConfigError as error:
        print(f"configuration error: {error}", file=sys.stderr)
        return 2

    if args.find_telegram_chat:
        try:
            found, complete, aliases = find_telegram_chat(config)
        except TelegramError as error:
            print(f"could not read the bot's updates: {error.reason}", file=sys.stderr)
            return 1
        def show(found, topics):
            for ident, (title, topic) in found.items():
                print(f"  {ident}  {title}"
                      + (f"  (newest message in topic {topic})" if topics and topic is not None else ""),
                      file=sys.stderr)

        # A group already chosen (MONITOR_TELEGRAM_CHAT_ID) is the only one
        # looked at: found in the updates, it needs no others; not found,
        # no other group stands in for it.
        # The chosen group may be named by an id from before a move to a
        # supergroup, which the updates map to its id, or by an @username,
        # which only Telegram can say the current owner of (a group may
        # have renamed or dropped a name an update shows).
        chosen = config["telegram_chat"]
        if chosen:
            target = str(aliases.get(chosen, chosen))
            if chosen.startswith("@"):
                try:
                    chat = telegram_call(config, "getChat", {"chat_id": chosen})
                    ident = chat.get("id") if isinstance(chat, dict) else None
                    if not isinstance(ident, int) or isinstance(ident, bool):
                        raise TelegramError("Telegram's answer has no chat id")
                except TelegramError as error:
                    print(f"could not find the chosen group {chosen}: {error.reason}", file=sys.stderr)
                    return 1
                target = str(aliases.get(str(ident), ident))
            found = {ident: seen for ident, seen in found.items() if str(ident) == target}
            if not found:
                print(f"The bot's recent updates show nothing from the chosen group {chosen}: "
                      "send /start@<the bot's username> there (in the topic for alerts), then "
                      "try again within 24 hours.", file=sys.stderr)
                return 1
        if not complete and not chosen:
            print(f"The bot has more recent updates than one answer holds ({TELEGRAM_UPDATES_PAGE}), "
                  "so a newer one may name another group: set the chat id for alerts "
                  "(MONITOR_TELEGRAM_CHAT_ID). Groups in the oldest updates (their topics "
                  "may be out of date, so none is named):", file=sys.stderr)
            show(found, topics=False)
            return 1
        if len(found) == 1:
            ident, (_, topic) = next(iter(found.items()))
            print(ident)
            if chosen and str(ident) != chosen:
                print(f"The chosen group {chosen} has the id {ident} now; either works as "
                      "MONITOR_TELEGRAM_CHAT_ID while that name lasts.", file=sys.stderr)
            if topic is not None and complete:
                print(f"The newest message the bot saw there was in topic {topic}: to send the "
                      f"alerts there, set MONITOR_TELEGRAM_TOPIC_ID={topic} (in the deploy, the "
                      "staging variable MAINNET_MONITOR_TELEGRAM_TOPIC_ID).", file=sys.stderr)
            elif not complete:
                print(f"The bot has more recent updates than one answer holds ({TELEGRAM_UPDATES_PAGE}), "
                      "the oldest first, so the newest message there may be missing: no topic can "
                      "be named from them. Take the topic id from the topic's link instead "
                      "(t.me/c/<group>/<topic>).", file=sys.stderr)
            return 0
        if not found:
            print("The bot's recent updates show it in no group. Add the bot to the group, or "
                  "send /start@<the bot's username> there if it is in already, then try again "
                  "within 24 hours.", file=sys.stderr)
        else:
            print("The bot's recent updates show it in several groups; set the chat id of the one "
                  "for alerts (MONITOR_TELEGRAM_CHAT_ID), and its topic if not General "
                  "(MONITOR_TELEGRAM_TOPIC_ID):", file=sys.stderr)
            show(found, topics=True)
        return 1

    if args.test_alert:
        text = compose(config, [{"text": "test alert: this monitor's alerts arrive here"}])
        # Into the configured topic or not at all: a deploy must not install
        # a topic that takes no messages because General took the test.
        failure = deliver(config, {}, text, fallback=False)
        if failure:
            print(f"test alert not delivered: {failure}", file=sys.stderr)
            return 1
        print("test alert delivered")
        return 0

    path = config["state_dir"] / STATE_FILE if config["state_dir"] else None
    state = load_state(path)
    now = int(time.time())
    results, observed = run_checks(config, state, now)
    for key, failure in sorted(results.items()):
        if isinstance(failure, Skipped):
            print(f"skip {key}: not judged this run: {failure}")
        else:
            print(f"{'FAIL' if failure else 'ok  '} {key}" + (f": {failure}" if failure else ""))
    # Alerts that now go somewhere new (a deploy changed the sink): the new
    # recipient first hears of every check failing until now as an ALERT,
    # ahead of any reminder or recovery. Messages still queued go there too.
    # (A dry run may have no sink to compare.)
    if (config["webhook"] or config["telegram_token"]) and state["sink"] != sink_identity(config):
        state["outbox"] = announce(config, state, results, now) + hand_over(state["outbox"])
        state["sink"] = sink_identity(config)
    state["outbox"] = queue(state["outbox"], transitions(config, state, results, now)
                            + track(config, state, observed, now))

    if args.dry_run:
        if state["outbox"]:
            print("would send:\n" + compose(config, state["outbox"]))
        else:
            print("nothing to send")
        return 0

    # Saved before each send, so a run stopped during one leaves its
    # messages queued for the next; delivery is at least once. Each text the
    # sink takes leaves the queue at once, so a later one failing sends no
    # message twice.
    save_state(path, state)
    sent, status = 0, 0
    # A reminder or recovery of an outage whose ALERT went to General (the
    # topic took no messages then) says so, wherever it goes now. Each batch
    # is rendered from what the sends before it did.
    general = set(state["telegram_general"])
    while state["outbox"]:
        count, text = batches(config, general_notes(config, state["outbox"], general))[0]
        where = {}
        failure = deliver(config, state, text, where=where)
        if failure:
            save_state(path, state)
            print(f"alert not delivered, kept for the next run: {failure}"
                  + (f" ({sent} message(s) were sent first)" if sent else ""), file=sys.stderr)
            status = 1
            break
        for message in state["outbox"][:count]:
            if message["kind"] == "ALERT" and where.get("general"):
                general.add(message["key"])
            elif message["kind"] in ("ALERT", "RESOLVED"):
                general.discard(message["key"])
        state["telegram_general"] = sorted(general)
        state["outbox"] = state["outbox"][count:]
        sent += count
        save_state(path, state)
    if sent:
        print(f"sent {sent} message(s)")
    # The history and the page come after the sends, so they never delay an
    # alert, and nothing they do changes the run's exit status.
    record_run(config, now, results, observed)
    return status


if __name__ == "__main__":
    sys.exit(main())
