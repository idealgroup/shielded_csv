"""Check the same payout discovery contract on loopback and public HTTPS."""
import datetime
import json
import os
import sys

OPENING = "2026-12-25T08:00:00Z"


def check(status, code, first, now, lightning=None, *, withdrawals="providers"):
    if not isinstance(status, dict):
        return False
    if withdrawals == "deferred":
        return status == {"withdrawals": "deferred"} and code == "503"
    if withdrawals != "providers" or "withdrawals" in status:
        return False
    before = now < datetime.datetime.fromisoformat(OPENING.replace("Z", "+00:00"))
    if code == "200":
        url = status.get("lightning")
        return (not before and status.get("opens_at") == OPENING and bool(url)
                and (lightning is None or url == lightning))
    if code != "503":
        return False
    # Only a healthy pair of providers advertises the scheduled opening.
    if set(status) == {"bridge", "gate", "opens_at"}:
        return before and status["opens_at"] == OPENING
    # An outage must not block a routine repair.
    return not first and set(status) in (set(), {"bridge", "gate"})


if __name__ == "__main__":
    body, code, first, timestamp, *expected = sys.argv[1:]
    status = json.loads(body)
    withdrawals = os.environ.get("MAINNET_WITHDRAWALS", "providers")
    if not check(status, code, first == "true", datetime.datetime.fromisoformat(timestamp),
                 *expected, withdrawals=withdrawals):
        raise SystemExit("Unexpected payout discovery state")
    if withdrawals == "deferred":
        print("Withdrawals deliberately deferred. No providers advertised.")
    elif code == "503":
        if "opens_at" in status:
            print(f"Both providers ready. Withdrawals scheduled for {OPENING}.")
        else:
            print("::warning::Payout discovery is closed to new withdrawals")
