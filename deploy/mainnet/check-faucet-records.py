"""Refuse a mainnet faucet start, or an upgrade, that would remake lost records.

    check-faucet-records.py CONFIG RECORDS MARKER NETWORK_RECORD [UTC_TIMESTAMP]

Run as root: by the installer before it changes anything, and by
shielded-csv-mainnet-faucet.service before every start (`ExecStartPre=+`), a plain
restart included. Until the installed campaign ends (UTC; a repeating one
never does), the faucet's window records in RECORDS must be ones it could
have left:

- it writes `issued.json`, then `spent.json`, then `tokens.key`, so the
  files present must be the first of those (none, `issued.json` alone, the
  two records, or all three); any other set is a restore that lost one, and
  a record made empty in its place would pay redeemed tokens or enrol
  accounts again. Records without the secret, from a stop before it was
  made, are the faucet's to judge: it refuses them when they hold entries.
- once MARKER exists, all three must: the window's records were seen whole,
  and a start without them would make a new secret and empty records, so
  every enrolled account could enrol again.

Once MARKER exists `welcomed.json` must exist too, whenever the check runs.
A start that finds all three records writes MARKER (root's, 0600), holding
the network ID from NETWORK_RECORD's first line, so a later restore of the
faucet's directory cannot take it away. A file of zero bytes counts as
missing. Nothing here reads a record's contents or prints a config value.
"""
import datetime
import os
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import node_config  # noqa: E402

ORDER = ("issued.json", "spent.json", "tokens.key")


def campaign_over(config, now):
    text = node_config.read_file(config)
    start = datetime.date.fromisoformat(node_config.setting(text, "faucet", "campaign_start"))
    hour = node_config.integer(text, "faucet", "campaign_start_hour_utc") or 0
    opening = datetime.datetime.combine(start, datetime.time(hour, tzinfo=datetime.timezone.utc))
    days = node_config.integer(text, "faucet", "campaign_days")
    repeat = node_config.boolean(text, "faucet", "campaign_repeat")
    return repeat is False and days is not None and now >= opening + datetime.timedelta(days=days)


def present(path):
    try:
        return path.stat().st_size > 0
    except FileNotFoundError:
        return False


def check(config, records, marker, network_record, now):
    marked = marker.exists()
    if marked and not present(records / "welcomed.json"):
        raise SystemExit("Missing the faucet's welcome record. Restore the faucet wallet directory whole.")
    if campaign_over(config, now):
        return
    found = [present(records / name) for name in ORDER]
    count = sum(found)
    if found != [True] * count + [False] * (len(ORDER) - count) or (marked and 0 < count < len(ORDER)):
        raise SystemExit("Incomplete faucet campaign records. Restore the token secret, issuance "
                         "and spent records together.")
    if marked and count == 0:
        raise SystemExit("Missing the faucet's opened campaign records. Restore tokens.key, "
                         "issued.json and spent.json before starting the faucet.")
    if count == len(ORDER) and not marked:
        network = network_record.read_text().splitlines()[0]
        temporary = marker.with_name(marker.name + ".new")
        descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(descriptor, "w") as file:
            file.write(network + "\n")
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, marker)
        # The rename is durable only once the directory holding it is.
        directory = os.open(marker.parent, os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)


def main(argv):
    if len(argv) not in (5, 6):
        raise SystemExit(__doc__.splitlines()[2].strip())
    config, records, marker, network_record = map(Path, argv[1:5])
    if len(argv) == 6:
        now = datetime.datetime.fromisoformat(argv[5])
        if now.tzinfo is None:
            raise SystemExit("Expected a timestamp with a UTC offset")
    else:
        now = datetime.datetime.now(datetime.timezone.utc)
    check(config, records, marker, network_record, now)


if __name__ == "__main__":
    main(sys.argv)
