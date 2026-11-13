#!/usr/bin/env python3
"""Keep the host transaction open until the runner has checked public HTTPS."""
import contextlib
import shlex
import subprocess
import sys

READY = "GLASS_CADDY_READY"
HELPER = "/usr/local/sbin/glasscoins-caddy-transaction"


def close_input(process):
    if process.stdin is not None:
        with contextlib.suppress(BrokenPipeError, OSError):
            process.stdin.close()
        process.stdin = None


def wait_for_host(process):
    # Closing stdin asks an unaccepted transaction to roll back. Keep draining
    # stdout so a host that logs during restoration can finish before SSH exits.
    try:
        remaining, _ = process.communicate(timeout=180)
    except subprocess.TimeoutExpired:
        process.terminate()
        try:
            process.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.communicate()
        return 1
    if remaining:
        print(remaining, end="", flush=True)
    return process.returncode


def main(argv):
    if len(argv) != 5:
        print("usage: caddy-transaction-client.py SSH_CONFIG STAGE VERSION SHA512 HTTPS_ORIGIN", file=sys.stderr)
        return 64
    ssh_config, stage, version, checksum, origin = argv
    if not origin.startswith("https://"):
        return 64
    # Install by rename so another running helper keeps its original inode.
    # The stage directory is root-only; none of these arguments are shell code.
    remote = "\n".join([
        "set -eu",
        "stage=" + shlex.quote(stage),
        "temporary_helper=$(mktemp /usr/local/sbin/.glasscoins-caddy.XXXXXXXX)",
        "trap 'rm -f \"$temporary_helper\"' EXIT",
        'install -m 755 "$stage/caddy-transaction.sh" "$temporary_helper"',
        'mv -f "$temporary_helper" ' + shlex.quote(HELPER),
        "exec " + shlex.join([HELPER, "deploy", stage, version, checksum, origin]),
    ])
    process = subprocess.Popen(
        ["ssh", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3", "-F", ssh_config, "deploy", remote],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1,
    )
    accepted = False
    saw_ready = False
    try:
        for line in process.stdout:
            print(line, end="", flush=True)
            if line.rstrip("\n") != READY:
                continue
            saw_ready = True
            try:
                check = subprocess.run([
                    "curl", "-fsS", "--connect-timeout", "5", "--max-time", "10",
                    "--retry", "20", "--retry-delay", "3", "--retry-all-errors",
                    "--retry-max-time", "90", "-o", "/dev/null",
                    origin.rstrip("/") + "/network.json",
                ], timeout=105)
                accepted = check.returncode == 0
            except (OSError, subprocess.TimeoutExpired) as error:
                print("Outside HTTPS check failed: " + str(error), file=sys.stderr)
            process.stdin.write("accept\n" if accepted else "reject\n")
            process.stdin.flush()
            close_input(process)
            # Handoff immediately: communicate drains host logs with a bounded
            # wait, even when the host keeps stdout open during restoration.
            break
    except (OSError, RuntimeError) as error:
        print("Caddy transaction failed: " + str(error), file=sys.stderr)
        accepted = False
    except KeyboardInterrupt:
        accepted = False
    finally:
        close_input(process)
        status = wait_for_host(process)
    if status:
        return status if status > 0 else 1
    return 0 if saw_ready and accepted else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
