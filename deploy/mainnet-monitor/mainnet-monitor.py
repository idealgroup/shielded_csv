#!/usr/bin/env python3
"""Watch a shielded CSV mainnet node from outside and send alerts to a Telegram
group or a webhook.

One run checks the node once and exits; a systemd timer runs it every few
minutes (glass-mainnet-monitor.timer). It holds no key: it reads the node's
public endpoints and the mainnet host's read-only Bitcoin metrics (what its
own bitcoind reports), and sends alerts through a Telegram bot or to an
incoming webhook. It also watches for welcome coins being farmed, from the
wallet server's hourly admission counts and the faucet's /status (see
check_admission() and check_welcome_rate()). Every MONITOR_DIGEST_SECONDS it
also sends a DIGEST: new
wallets, enrolments and how sign-ins ended at each provider (from the
faucet's /status), ledger blocks, and what the publisher spent (see track()).
Every host, URL and address comes from the environment (monitor.env.example
lists them; README.md says what each check means). Python 3.10+, stdlib only.

    mainnet-monitor.py              check, alert on changes, save state
    mainnet-monitor.py --dry-run    check and print what would be sent;
                                    nothing is sent and the state file is
                                    left as it was (the run works on a copy)
    mainnet-monitor.py --test-alert send one test message, touch no state
    mainnet-monitor.py --find-telegram-chat
                                    print the id of the one group the
                                    Telegram bot's recent updates show it in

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


class ConfigError(Exception):
    pass


class FetchError(Exception):
    pass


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
        "repeat_seconds": env_int("MONITOR_REPEAT_SECONDS", 3600),
        # The sign-in check's window (0: no check) and the failures in it
        # that can fail it (see check_sign_ins()).
        "sign_in_window": env_int("MONITOR_SIGN_IN_WINDOW_SECONDS", 3600),
        "sign_in_min_failures": env_int("MONITOR_SIGN_IN_MIN_FAILURES", 3),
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
            ("MONITOR_ADMISSION_URL", [config["admission"]] if config["admission"] else [], False)]:
        for url in urls:
            if not url_valid(url, base):
                raise ConfigError(f"{setting}: {url!r} is not an http or https URL with a host "
                                  "and a numeric port" + (", and no query or fragment" if base else ""))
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


def fetch(url, config, *, follow_redirects):
    """GET `url` and return its body; FetchError on anything but a 2xx,
    including a malformed URL, a body larger than MAX_BODY, a response cut
    off mid-body and one not complete within MONITOR_TIMEOUT_SECONDS;
    BudgetSpent when the checks' share of the run's time runs out first.
    Without `follow_redirects` a 3xx is a failure: the node's own routes must
    answer 2xx themselves, not send the reader to some other page."""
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
        raise FetchError(f"HTTP {error.code}") from None
    except urllib.error.URLError as error:
        raise FetchError(str(error.reason)) from None
    except http.client.HTTPException as error:
        raise FetchError(type(error).__name__) from None
    except (OSError, ValueError) as error:
        raise FetchError(type(error).__name__ + (f": {error}" if str(error) else "")) from None


def fetch_json(url, config):
    """A JSON answer from the mainnet host (its explorer or its Bitcoin
    metrics), which must answer directly."""
    body = fetch(url, config, follow_redirects=False)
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
            "welcomes": []}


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
    about once in 160,000 blocks), or one behind the headers it knows."""
    if not config["metrics"]:
        return None
    url = config["metrics"]
    try:
        metrics = fetch_json(url, config)
    except BudgetSpent as error:
        skip(results, ["bitcoind", "balance"], str(error))
        return None
    except FetchError as error:
        results["bitcoind"] = f"bitcoin metrics {url} unreachable: {error}"
        return None
    if not valid_metrics(metrics):
        results["bitcoind"] = f"bitcoin metrics {url} answered in the wrong shape"
        return None
    blocks, headers = metrics["blocks"], metrics["headers"]
    if metrics["chain"] != "main":
        # Not mainnet's chain: its balance and tip say nothing of mainnet's,
        # so they judge neither check, failing or recovered.
        results["bitcoind"] = f"bitcoind reports chain {metrics['chain']!r}, not 'main'"
        skip(results, ["balance", "scan lag"], "bitcoind is not on mainnet")
        return None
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


def check_admission(config, results):
    """The last whole hour's admission counts (the answer's `previous`):
    `welcome caps` fails with MONITOR_WELCOME_REFUSED_MAX or more requests
    refused at their per-client caps; `welcome network` fails when the
    busiest network made MONITOR_WELCOME_NETWORK_SHARE_PERCENT or more of
    at least MONITOR_WELCOME_NETWORK_MIN_REQUESTS requests. An hour the
    server did not count whole (it started within it) judges neither. An
    answer that cannot be read, or is in the wrong shape, fails `admission`
    and judges neither. Without MONITOR_ADMISSION_URL none of them runs, and
    with a threshold of 0 its check does not (see watched())."""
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


def run_checks(config, state, now):
    """The checks' results, and what the digest reads from the same
    answers: `balance`, the DA balance (confirmed and unconfirmed) when
    bitcoind is current, `blocks`, the ledger blocks /status lists, and
    `faucet`, the faucet's /status (fetch_faucet())."""
    results, observed = {}, {}
    check_endpoints(config, results)
    tip = check_bitcoind(config, now, results, observed)
    check_explorer(config, state, tip, now, results, observed)
    observed["faucet"] = fetch_faucet(config)
    check_sign_ins(config, state, observed["faucet"], now, results)
    check_admission(config, results)
    check_welcome_rate(config, state, observed["faucet"], now, results)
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


# --- Alerting ---------------------------------------------------------------


def watched(config, key):
    """Whether the check `key` is still configured: an endpoint of
    MONITOR_HEALTH_URLS, or a sign-in, admission or welcome rate check
    while it runs."""
    if key.startswith("endpoint "):
        return key[len("endpoint "):] in config["health_urls"]
    if key.startswith("sign-in "):
        return sign_ins_on(config)
    if key in ADMISSION_KEYS:
        return admission_on(config, key)
    if key == "welcome rate":
        return welcome_rate_on(config)
    return True


def transitions(config, state, results, now):
    """Update each check's record and return the messages due: a new
    failure, a repeat every repeat_seconds while it lasts, a recovery. Each
    message is {"kind", "key", "text"}. A Skipped check changes nothing."""
    messages = []
    checks = state["checks"]
    # An endpoint taken out of MONITOR_HEALTH_URLS, or a sign-in, admission
    # or welcome rate check turned off, is no longer watched.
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
    args = parser.parse_args(argv)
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
    sent = 0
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
            return 1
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
    return 0


if __name__ == "__main__":
    sys.exit(main())
