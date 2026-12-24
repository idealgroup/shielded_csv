#!/usr/bin/env python3
"""Serve read-only Bitcoin metrics from this host's bitcoind to the monitor.

The external monitor (deploy/mainnet-monitor) runs on the staging host and
cannot reach bitcoind, whose JSON-RPC stays on this host's loopback. This
service asks bitcoind a fixed set of read-only questions and serves the
answers as one JSON document, GET /metrics on 127.0.0.3:9580, which Caddy
forwards from /monitor/bitcoin to the monitor's address only (site.caddy).
Nothing a request carries reaches bitcoind: no method, parameter or wallet
name comes from it.

    {"chain": "main", "blocks": 880000, "headers": 880000,
     "initial_block_download": false, "tip_time": 1765900000,
     "da_balance": {"confirmed": 2000000, "pending": 0},
     "disk": {"free": 120000000000, "total": 160000000000},
     "failed_units": []}

`blocks` is the tip height and `tip_time` its header's time (Unix seconds).
`da_balance` is what the publisher can spend, in sats: the unspent outputs
of the node's DA watch-only wallet at the publisher's address, confirmed
and unconfirmed apart, leaving out those a pending transaction spends. It
is the publisher's own query (`spendable_utxos` in
crates/node/src/da/network.rs): the wallet keeps the descriptor of any
earlier DA key, and what is left at an old address is not spendable by
the current one. The node writes its address to ADDRESS_FILE at each
start (it is public, on chain); this service never reads the key. When the address is not
written yet or bitcoind cannot list the outputs (the node has not loaded the
wallet yet), `da_balance` is null and `da_error` says why.
The same document reports this host's own health, for the faults no
public health URL shows: `disk` is the root filesystem's space in bytes,
{"free": ..., "total": ...}, `free` being what an unprivileged writer can
still use (df's Avail), and `failed_units` the units of the mainnet network
systemd holds as failed, by name: those matching UNIT_PATTERNS, as
`systemctl list-units --state=failed` lists them. A unit that is merely
inactive (a oneshot between its timer's runs, the ingress rollback after
boot) is not failed. When either cannot be read, it is null and
`disk_error` or `units_error` says why; neither changes the Bitcoin answers.
No path but / is measured. Of systemd's text only unit names are passed on
from a listing, and one in any other form is reported as unreadable; when
systemctl fails, `units_error` carries its exit status and the first
ERROR_CHARACTERS of its own error message, in printable ASCII.

A failure to read the chain itself answers 503 with `error` and the host's
facts alone, so a full disk or a failed unit is still reported while
bitcoind is down:

    {"error": "bitcoind unreadable: ...", "disk": {...}, "failed_units": [...]}

Answers are kept for CACHE_SECONDS from when each is ready, so no request
rate reaches bitcoind faster than that. GET /health, for the installer on
this host only (Caddy forwards /metrics alone), answers the chain from
getblockchaininfo.

It authenticates with bitcoind's cookie file, read afresh for each call (a
restarted bitcoind writes a new one), and never prints it. Python 3.10+,
stdlib only.
"""
from __future__ import annotations

import argparse
import base64
import decimal
import http.client
import http.server
import json
import os
import re
import stat
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

RPC_URL = "http://127.0.0.1:8332"
COOKIE = "/var/lib/bitcoind/.cookie"
# The node's DA watch-only wallet (DEFAULT_WATCH_WALLET in
# crates/node/src/da/network.rs): it holds the DA key's descriptor alone.
WALLET = "glass-coins-watch"
# Written by the node at each start ([publisher] address_file in
# deploy/glass_coins_mainnet.toml).
ADDRESS_FILE = "/run/glasscoins-node-mainnet/publisher-address"
# A Taproot address, the only kind the publisher has: bech32m, lower case.
ADDRESS = re.compile(r"(bc|tb|bcrt)1p[02-9ac-hj-np-z]{58}")
# The units of the mainnet network (deploy/install-mainnet-node.sh installs
# them): the node's, whose name lacks the prefix, and every other. A name
# outside UNIT is never passed on.
UNIT_PATTERNS = ("glass-mainnet-*", "glasscoins-node-mainnet.service")
UNIT = re.compile(r"(glass-mainnet-[a-z0-9@_.-]{1,80}|glasscoins-node-mainnet)\.[a-z]{1,16}")
SYSTEMCTL = "/usr/bin/systemctl"
# How much of systemctl's error message is passed on.
ERROR_CHARACTERS = 160
LISTEN = ("127.0.0.3", 9580)
CACHE_SECONDS = 10
TIMEOUT = 10
SATS_PER_BTC = 100_000_000


class RpcError(Exception):
    """bitcoind answered with an error, or could not be asked."""


def call(options, method, params=(), wallet=None):
    try:
        cookie = Path(options.cookie).read_bytes().strip()
    except OSError as error:
        raise RpcError(f"the RPC cookie could not be read ({type(error).__name__})") from None
    url = options.rpc + (f"/wallet/{wallet}" if wallet else "")
    request = urllib.request.Request(url, method="POST", data=json.dumps(
        {"jsonrpc": "1.0", "id": "metrics", "method": method, "params": list(params)}).encode(),
        headers={"Content-Type": "application/json",
                 "Authorization": "Basic " + base64.b64encode(cookie).decode()})
    # No proxy, whatever the environment says: the RPC is on the loopback.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        try:
            with opener.open(request, timeout=TIMEOUT) as response:
                body = response.read()
        except urllib.error.HTTPError as error:
            # bitcoind answers an RPC error with a status of 404 or 500 and
            # a JSON body naming it; 401 has none.
            with error:
                if error.code == 401:
                    raise RpcError("bitcoind refused the cookie (HTTP 401)") from None
                body = error.read()
    except (OSError, urllib.error.URLError, http.client.HTTPException) as error:
        # Including an answer cut short (IncompleteRead): the call failed.
        raise RpcError(f"bitcoind could not be reached ({type(error).__name__})") from None
    try:
        # Amounts are decimal BTC: read them exactly, never as floats.
        answer = json.loads(body, parse_float=decimal.Decimal)
    except ValueError:
        raise RpcError(f"bitcoind's answer to {method} is not JSON") from None
    if not isinstance(answer, dict):
        raise RpcError(f"bitcoind's answer to {method} is in the wrong shape")
    if answer.get("error"):
        message = answer["error"].get("message") if isinstance(answer["error"], dict) else None
        raise RpcError(f"{method}: {str(message)[:200]}")
    return answer.get("result")


def sats(amount):
    value = decimal.Decimal(amount) * SATS_PER_BTC
    if value != value.to_integral_value():
        raise RpcError("an amount finer than a satoshi")
    return int(value)


def publisher_address(options):
    # A regular file only, as the installer writes it: never through a link
    # (which could name an old address), and never a pipe or device, whose
    # read could block every later answer. Opening without blocking and
    # checking what was opened makes both refusals immediate.
    try:
        descriptor = os.open(options.address_file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                raise RpcError("the recorded publisher address is not in a regular file")
            data = os.read(descriptor, 256)
        finally:
            os.close(descriptor)
        address = data.decode("ascii").strip()
    except (OSError, ValueError) as error:
        # Missing, a link (ELOOP), unreadable, or not text: none to use.
        raise RpcError(f"the node has not written its publisher address ({type(error).__name__})") from None
    if not ADDRESS.fullmatch(address):
        raise RpcError("the recorded publisher address is not a Taproot address")
    return address


def disk(options):
    """The root filesystem's space in bytes. ProtectSystem=strict mounts /
    read-only for this service, which changes no count statvfs gives."""
    usage = os.statvfs(options.disk)
    return {"free": usage.f_bavail * usage.f_frsize, "total": usage.f_blocks * usage.f_frsize}


def error_text(data):
    """A command's error output as one short line of printable ASCII."""
    text = " ".join(data.decode("utf-8", "replace").split())
    return re.sub(r"[^ -~]", "?", text)[:ERROR_CHARACTERS]


def failed_units(options):
    """The names of the network's failed units, or RpcError. systemctl asks
    systemd over the D-Bus system socket, which any user may for a listing
    if dbus-daemon can look up its account. It cannot look up a dynamic
    user, so the unit runs under a provisioned one."""
    try:
        listing = subprocess.run(
            [options.systemctl, "list-units", "--state=failed", "--plain", "--no-legend",
             "--no-pager", "--full", *UNIT_PATTERNS],
            stdin=subprocess.DEVNULL, capture_output=True, timeout=TIMEOUT,
            env={"LC_ALL": "C", "SYSTEMD_COLORS": "0"})
    except (OSError, subprocess.SubprocessError) as error:
        raise RpcError(f"systemctl could not be run ({type(error).__name__})") from None
    if listing.returncode != 0:
        reason = error_text(listing.stderr)
        raise RpcError(f"systemctl list-units exited with {listing.returncode}" + (f": {reason}" if reason else ""))
    names = []
    for line in listing.stdout.decode("utf-8", "replace").splitlines():
        words = line.split()
        # A failed unit may be marked with a bullet ahead of its name.
        while words and words[0] in ("\u25cf", "*"):
            words.pop(0)
        if not words:
            continue
        if not UNIT.fullmatch(words[0]):
            raise RpcError("systemctl listed the units in an unexpected form")
        names.append(words[0])
    return sorted(set(names))


def host_facts(document, options):
    """Add this host's disk and failed units to `document`, or why not.
    They are served with the chain's answer and with the 503 alike: neither
    depends on bitcoind."""
    try:
        document["disk"] = disk(options)
    except OSError as error:
        document["disk"], document["disk_error"] = None, f"statvfs failed ({type(error).__name__})"
    try:
        document["failed_units"] = failed_units(options)
    except RpcError as error:
        document["failed_units"], document["units_error"] = None, str(error)


def metrics(options):
    """The Bitcoin answers, or RpcError when bitcoind cannot give the
    chain. The host's facts are added by the caller (host_facts())."""
    info = call(options, "getblockchaininfo")
    header = call(options, "getblockheader", [info["bestblockhash"]])
    document = {
        "chain": info["chain"],
        "blocks": info["blocks"],
        "headers": info["headers"],
        "initial_block_download": info["initialblockdownload"],
        "tip_time": header["time"],
        "da_balance": None,
    }
    try:
        outputs = call(options, "listunspent", [0, 9_999_999, [publisher_address(options)], True],
                       wallet=options.wallet)
        confirmed = sum(sats(output["amount"]) for output in outputs if output["confirmations"] > 0)
        pending = sum(sats(output["amount"]) for output in outputs if output["confirmations"] <= 0)
        document["da_balance"] = {"confirmed": confirmed, "pending": pending}
    except (RpcError, KeyError, TypeError) as error:
        document["da_error"] = f"the DA watch wallet {options.wallet!r}: {error}"
    return document


def handler(options):
    cache = {"at": None, "status": 503, "body": b""}
    # Requests run on threads of their own, so /health never waits behind a
    # slow wallet query; /metrics still asks bitcoind one at a time.
    asking = threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        server_version = "glass-bitcoin-metrics"
        sys_version = ""
        timeout = TIMEOUT

        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path == "/health":
                # The installer's readiness check: the chain alone, which
                # never waits on the wallet. Caddy never forwards it.
                try:
                    return self.reply(200, {"chain": call(options, "getblockchaininfo")["chain"]})
                except (RpcError, KeyError, TypeError):
                    return self.reply(503, {"error": "bitcoind unreadable"})
            if self.path != "/metrics":
                return self.reply(404, {"error": "not found"})
            with asking:
                self.refresh()
                status, body = cache["status"], cache["body"]
            self.reply(status, body)

        def refresh(self):
            if cache["at"] is None or time.monotonic() - cache["at"] >= CACHE_SECONDS:
                # Served whether or not bitcoind answers: a full disk or a
                # failed unit is reported while bitcoind is down too.
                host = {}
                host_facts(host, options)
                try:
                    cache["status"], cache["body"] = 200, json.dumps({**metrics(options), **host}).encode()
                except (RpcError, KeyError, TypeError) as error:
                    message = str(error) if isinstance(error, RpcError) else "an unexpected answer"
                    print(f"bitcoind unreadable: {message}", file=sys.stderr)
                    cache["status"] = 503
                    cache["body"] = json.dumps({"error": f"bitcoind unreadable: {message}", **host}).encode()
                # From when the answer is ready: a slow one is still kept
                # CACHE_SECONDS, so bitcoind is never asked back to back.
                cache["at"] = time.monotonic()

        def reply(self, status, body):
            data = body if isinstance(body, bytes) else json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(data)

    return Handler


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--listen", default=f"{LISTEN[0]}:{LISTEN[1]}")
    parser.add_argument("--rpc", default=RPC_URL)
    parser.add_argument("--cookie", default=COOKIE)
    parser.add_argument("--wallet", default=WALLET)
    parser.add_argument("--address-file", default=ADDRESS_FILE)
    parser.add_argument("--systemctl", default=SYSTEMCTL)
    parser.add_argument("--disk", default="/")
    options = parser.parse_args()
    host, _, port = options.listen.rpartition(":")
    # Caddy and the installer are the only clients; /metrics asks bitcoind at
    # most once each CACHE_SECONDS, one request at a time.
    server = http.server.ThreadingHTTPServer((host, int(port)), handler(options))
    server.daemon_threads = True
    server.serve_forever()


if __name__ == "__main__":
    main()
