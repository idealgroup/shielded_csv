#!/usr/bin/env python3
"""Copy the mainnet monitor's metrics page out of its private state
directory, where the web server cannot read it, to a directory it serves.

    publish-page.py SOURCE DESTINATION

glass-mainnet-monitor.service runs it as root after every run
(ExecStopPost), with SOURCE the run's page directory and DESTINATION
/var/lib/glass-mainnet-metrics-page. Each of index.html and metrics.csv is
copied when it is a regular file of at most MAX_BYTES, to a temporary file
in DESTINATION (mode 0644), then renamed over the published one, so the
web server never serves half a file. The source directory is writable by
the unprivileged run, so nothing in it is trusted: links are never followed
(neither the directory nor a file may be one), and anything that is not a
regular file is refused. A file not there yet (no run has rendered it) is
left as it was. Exit status 1 when any file was refused or could not be
copied, 2 on wrong arguments. Python 3.10+, standard library only.
"""
import os
import stat
import sys
import tempfile

NAMES = ("index.html", "metrics.csv")
MAX_BYTES = 32 * 1024 * 1024


def copy(source_dir, name, destination):
    """Copy `name` from the open directory `source_dir` into `destination`.
    Returns None, or why it was not copied."""
    try:
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC, dir_fd=source_dir)
    except FileNotFoundError:
        return None
    except OSError as error:
        # O_NOFOLLOW refuses a link with ELOOP.
        return f"{name}: not opened ({error.strerror})"
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            return f"{name}: not a regular file"
        if info.st_size > MAX_BYTES:
            return f"{name}: larger than {MAX_BYTES} bytes"
        chunks, size = [], 0
        while size <= MAX_BYTES:
            chunk = os.read(fd, 1024 * 1024)
            if not chunk:
                break
            chunks.append(chunk)
            size += len(chunk)
        if size > MAX_BYTES:
            return f"{name}: larger than {MAX_BYTES} bytes"
    finally:
        os.close(fd)
    out, temporary = tempfile.mkstemp(prefix=f".{name}.", dir=destination)
    try:
        with os.fdopen(out, "wb") as file:
            file.write(b"".join(chunks))
            file.flush()
            os.fchmod(file.fileno(), 0o644)
            os.fsync(file.fileno())
        os.replace(temporary, os.path.join(destination, name))
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise
    return None


def main(argv):
    if len(argv) != 3:
        print("usage: publish-page.py SOURCE DESTINATION", file=sys.stderr)
        return 2
    source, destination = argv[1], argv[2]
    if os.path.islink(destination) or (os.path.exists(destination) and not os.path.isdir(destination)):
        print(f"{destination} is not a directory; nothing was published", file=sys.stderr)
        return 1
    os.makedirs(destination, mode=0o755, exist_ok=True)
    os.chmod(destination, 0o755)
    try:
        source_dir = os.open(source, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except FileNotFoundError:
        return 0
    except OSError as error:
        print(f"{source}: not a directory to publish from ({error.strerror}); nothing was published",
              file=sys.stderr)
        return 1
    failed = False
    try:
        for name in NAMES:
            try:
                problem = copy(source_dir, name, destination)
            except OSError as error:
                problem = f"{name}: not copied ({error.strerror})"
            if problem:
                print(f"{source}/{problem}; not published", file=sys.stderr)
                failed = True
    finally:
        os.close(source_dir)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
