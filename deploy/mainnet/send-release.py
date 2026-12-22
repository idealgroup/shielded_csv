"""Stream the approved archive over one SSH session and acknowledge the external launch checks."""
import os
from pathlib import Path
import shutil
import subprocess
import sys

PUBLIC_CHECK = Path(__file__).with_name("check-public.sh")


def install(inputs, first, withdrawals, web=False):
    if first and web:
        raise ValueError("a web-only release cannot be a first start")
    command = ["ssh", "-T", "-F", str(inputs / "ssh/config"), "deploy", "install"]
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as receiver:
        try:
            with (inputs / "release.tar").open("rb") as archive:
                receiver.stdin.write(f"{os.fstat(archive.fileno()).st_size}\n".encode("ascii"))
                shutil.copyfileobj(archive, receiver.stdin)
            receiver.stdin.flush()
            response = receiver.stdout.readline(128)
            pending = response in (b"first=pending\n", b"cutover=pending\n")
            if pending:
                phase = "first" if response == b"first=pending\n" else "cutover"
                if (phase == "first") != first or web or withdrawals != "deferred":
                    raise ValueError("unexpected pending phase for the approved release mode")
                # On EOF/timeout the first start stays incomplete or cutover
                # restores maintenance. The host waits at most 180 seconds.
                check = "maintenance" if first else "cutover"
                subprocess.run(["bash", PUBLIC_CHECK, check], check=True, timeout=150)
                receiver.stdin.write(b"accept\n")
                receiver.stdin.flush()
                response = receiver.stdout.readline(128)
        finally:
            # On check failure or timeout, signal rejection to the waiting receiver.
            receiver.stdin.close()

        if receiver.stdout.read(1) or receiver.wait() != 0:
            raise ValueError("receiver failed or sent an unexpected response")
    if pending:
        if response != f"install={phase}\n".encode("ascii"):
            raise ValueError("receiver did not confirm the accepted phase")
        return phase
    # A web install replaced the static files only. The routine check
    # compares the served sidecars with this build's.
    if web and response == b"install=web\n":
        phase, check = "web", "routine"
    elif web:
        raise ValueError("receiver reported an unexpected install result")
    elif not first and response == b"install=activation\n" and withdrawals == "providers":
        phase = check = "activation"
    elif not first and response == b"install=routine\n":
        phase = check = "routine"
    else:
        raise ValueError("receiver reported an unexpected install result")
    subprocess.run(["bash", PUBLIC_CHECK, check], check=True)
    return phase


if __name__ == "__main__":
    try:
        phase = install(Path(os.environ["INPUTS"]), os.environ["FIRST_START"] == "true",
                        os.environ["MAINNET_WITHDRAWALS"], os.environ["WEB_ONLY"] == "true")
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"Release or public check failed: {error}")
    print(f"install={phase}")
