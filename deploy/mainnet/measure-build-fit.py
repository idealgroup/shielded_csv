"""Measure whole-runner resource use through tool setup, compilation and packaging."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time


STATS = Path(os.environ["RUNNER_TEMP"]) / "mainnet-build-measurements"
SAMPLES = STATS / "samples.jsonl"
INTERVAL = 1


def snapshot():
    memory = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        key, value = line.split(":", 1)
        if key in ("MemAvailable", "MemTotal"):
            memory[key] = int(value.split()[0]) * 1024
    disks = {}
    # The workspace, artifacts and Nix store may live on different mounts.
    for path in [Path(os.environ["GITHUB_WORKSPACE"]), STATS, Path("/nix")]:
        if path.exists():
            device = str(path.stat().st_dev)
            fs = os.statvfs(path)
            disks.setdefault(device, {"path": str(path), "size": fs.f_blocks * fs.f_frsize,
                                      "free": fs.f_bavail * fs.f_frsize})
    return {"time": time.monotonic(), "ram_total": memory["MemTotal"],
            "ram_available": memory["MemAvailable"], "disks": disks}


def sample():
    with SAMPLES.open("a", encoding="utf-8", buffering=1) as log:
        while not (STATS / "stop").exists():
            log.write(json.dumps(snapshot()) + "\n")
            time.sleep(INTERVAL)


def start():
    STATS.mkdir()
    SAMPLES.write_text(json.dumps(snapshot()) + "\n", encoding="utf-8")
    with (STATS / "sampler.log").open("w", encoding="utf-8") as log:
        subprocess.Popen([sys.executable, __file__, "sample"], stdin=subprocess.DEVNULL,
                         stdout=log, stderr=log, start_new_session=True)


def gib(size):
    return f"{size / 2**30:.2f} GiB"


def report():
    end = snapshot()
    (STATS / "stop").touch()
    # Ignore a partial final line only if the job killed the sampler. A stale
    # sample still fails the job after writing the available measurements.
    rows = [json.loads(line) for line in SAMPLES.read_text().splitlines(keepends=True)
            if line.endswith("\n")]
    gap = max(b["time"] - a["time"] for a, b in zip(rows, rows[1:] + [end]))
    rows.append(end)
    elapsed = rows[-1]["time"] - rows[0]["time"]
    total = end["ram_total"]
    minimum = min(row["ram_available"] for row in rows)
    lines = ["### Build resource measurements", "",
             f"- Measured revision `{os.environ['GITHUB_SHA']}` with "
             f"`accelerated_x86={os.environ['ACCELERATED_X86']}` on image "
             f"`{os.environ.get('ImageVersion', 'unknown')}`.",
             f"- The measured steps took {elapsed:.1f} seconds.",
             f"- Runner memory measured {gib(total)} total, {gib(total - minimum)} peak observed use, "
             f"{gib(minimum)} minimum available.",
             f"- Recorded {len(rows)} samples. The longest interval was {gap:.1f} seconds."]
    devices = {device for row in rows for device in row["disks"]}
    for device in sorted(devices):
        disk = [row["disks"][device] for row in rows if device in row["disks"]]
        low = min(point["free"] for point in disk)
        lines.append(f"- The filesystem containing `{disk[0]['path']}` had {gib(disk[0]['size'])} total, "
                     f"{gib(disk[0]['free'])} initially free, {gib(low)} minimum free, "
                     f"{gib(disk[0]['free'] - low)} maximum observed consumption since first sample.")
    if os.environ.get("INPUTS"):
        archive = Path(os.environ["INPUTS"]) / "release.tar"
        if archive.is_file():
            lines.append(f"- The release archive contains {archive.stat().st_size:,} bytes.")
    details = "\n".join(lines) + "\n"
    print(details, end="")
    with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a", encoding="utf-8") as summary:
        summary.write(details)
    if len(rows) < 3 or gap > 30:
        raise SystemExit("Incomplete build resource measurements (sampler stopped or stalled).")


if __name__ == "__main__":
    {"start": start, "sample": sample, "report": report}[sys.argv[1]]()
