"""Check, on the host, that a node config's validator key is in place.

    check-validator-key.py CONFIG USER [AWAY_DIR ...]

The validator's secret key file is made offline by `glass node keygen` and
installed on its host once; a deploy never makes it, carries it or copies it (docs/consensus.md, The
validator key). This runs before a deploy installs a node: it reads
`[validator] service_key`, `service_key_file`, `service_leaves` and
`data_dir` from CONFIG (node_config.py, staged beside it) and refuses,
naming what is wrong and never printing a key's bytes, unless:

- the key file is a regular file (no link) owned by USER, mode 0600 or
  stricter, written by keygen over `service_leaves` with the parameter of
  `service_key` (its root is a hash over the whole tree: the node checks it
  at startup and refuses another key's file);
- `data_dir`, the duties' leaf stores, is a directory (no link) owned by
  USER and writable by no one else, and each of its leaf files that exists
  is a regular file owned by USER: a key file beside fresh stores would sign
  its used leaves again, so the deploy never makes the directory either;
- once the key has signed, which the node records in `<key file>.used`
  beside the key file, all three leaf files exist: the node refuses to
  start without one rather than sign its used leaves again; a marker of
  GLXUSED2 requires roots.checkpoints too, and GLXUSED1 (written before
  checkpoints) has the node create it once; before that, USER may create
  the marker in the key file's directory;
- neither is inside an AWAY_DIR, a directory a reset or a new network moves
  aside.

The bottom-subtree caches `glass node keygen --data-dir` leaves in
`data_dir` (`subtree-*`) are public and rebuilt when missing: none there is
a warning (the first signatures after a start take about a minute), never a
refusal. Unlike the key file and the leaf stores they may be deleted.

Exit 0 when all hold, 1 otherwise.
"""
import grp
import os
import pathlib
import pwd
import re
import stat
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import node_config  # noqa: E402

# The key file `glass node keygen` writes (crates/node/src/validator/store.rs,
# write_key_file; crates/core/src/xmss.rs, SecretKey::to_bytes):
# magic ‖ 0x00 ‖ prf key[32] ‖ parameter[18] ‖ start_le64 ‖ end_le64 ‖
# one 31-byte root per bottom subtree of 2^16 leaves.
MAGIC = b"GLXSKEY1"
KIND = 0
PRF = 32
PARAMETER = 18
NODE = 31
SUBTREE = 1 << 16
# A service public key is root[31] ‖ parameter[18].
PUBLIC_KEY = NODE + PARAMETER
LEAF_FILES = ("roots.leaves", "blocks.leaves", "receipts.leaves")
CHECKPOINT_FILE = "roots.checkpoints"
USED_BEFORE_CHECKPOINTS = b"GLXUSED1"
USED_MAGIC = b"GLXUSED2"
LEAVES = re.compile(r"\[[ \t]*(0|[1-9][0-9]*)[ \t]*,[ \t]*(0|[1-9][0-9]*)[ \t]*\]")
HOW = ("it is made offline with `glass node keygen` and installed on this host once "
       "(docs/consensus.md, The validator key); a deploy never makes or copies it")


def refuse(why):
    raise SystemExit(f"the validator's key is not in place: {why}")


def absolute(config, key):
    value = node_config.setting(config, "validator", key)
    if value is None or not value.startswith("/") or ".." in pathlib.PurePosixPath(value).parts:
        refuse(f"[validator] {key} is not an absolute path")
    return pathlib.Path(os.path.normpath(value))


def inside(path, directory):
    directory = pathlib.Path(os.path.normpath(directory))
    return path == directory or directory in path.parents


def owned(path, uid, what):
    try:
        status = path.lstat()
    except FileNotFoundError:
        refuse(f"{what} {path} does not exist; {HOW}")
    if status.st_uid != uid:
        refuse(f"{what} {path} is not owned by the node's user")
    return status


def creatable(directory, user, uid):
    """Whether `user` may create a file in `directory`, by its mode bits."""
    status = directory.stat()
    groups = {pwd.getpwnam(user).pw_gid} | {group.gr_gid for group in grp.getgrall()
                                            if user in group.gr_mem}
    return ((status.st_uid == uid and status.st_mode & 0o300 == 0o300)
            or (status.st_gid in groups and status.st_mode & 0o030 == 0o030)
            or status.st_mode & 0o003 == 0o003)


def check(config, user, away):
    service_key = node_config.setting(config, "validator", "service_key")
    if service_key is None or not re.fullmatch(r"[0-9a-fA-F]{%d}" % (2 * PUBLIC_KEY), service_key):
        refuse("[validator] service_key is not a service key (98 hex digits)")
    found = node_config.read(config).get(("validator", "service_leaves"))
    leaves = LEAVES.fullmatch(found[1]) if found else None
    if not leaves:
        refuse("[validator] service_leaves is not [start, end]")
    start, end = int(leaves.group(1)), int(leaves.group(2))
    if start % SUBTREE or end % SUBTREE or end <= start:
        refuse("[validator] service_leaves is not whole bottom subtrees")
    key_file = absolute(config, "service_key_file")
    data_dir = absolute(config, "data_dir")
    for directory in away:
        for path, what in ((key_file, "service_key_file"), (data_dir, "data_dir")):
            if inside(path, directory):
                refuse(f"[validator] {what} is inside {directory}, which a reset moves aside")
    uid = pwd.getpwnam(user).pw_uid

    status = owned(key_file, uid, "the key file")
    if not stat.S_ISREG(status.st_mode):
        refuse(f"the key file {key_file} is not a regular file")
    if status.st_mode & 0o077:
        refuse(f"the key file {key_file} is readable or writable by others than its owner: chmod 600")
    layout = 1 + PRF + PARAMETER + 16 + NODE * ((end - start) // SUBTREE)
    with open(key_file, "rb") as file:
        data = file.read(len(MAGIC) + layout + 1)
    body = data[len(MAGIC):]
    if not data.startswith(MAGIC) or len(body) != layout or body[0] != KIND:
        refuse(f"{key_file} is not a service key file over [validator] service_leaves")
    parameter = body[1 + PRF:1 + PRF + PARAMETER]
    range_bytes = body[1 + PRF + PARAMETER:1 + PRF + PARAMETER + 16]
    if (int.from_bytes(range_bytes[:8], "little"), int.from_bytes(range_bytes[8:], "little")) != (start, end):
        refuse(f"{key_file} is not active over [validator] service_leaves")
    if parameter != bytes.fromhex(service_key)[NODE:]:
        refuse(f"{key_file} holds another key than [validator] service_key")

    status = owned(data_dir, uid, "the leaf store directory")
    if not stat.S_ISDIR(status.st_mode):
        refuse(f"the leaf store directory {data_dir} is not a directory")
    if status.st_mode & 0o022:
        refuse(f"the leaf store directory {data_dir} is writable by others than its owner")
    for name in LEAF_FILES + (CHECKPOINT_FILE,):
        path = data_dir / name
        if path.exists() or path.is_symlink():
            if not stat.S_ISREG(owned(path, uid, "the leaf store").st_mode):
                refuse(f"the leaf store {path} is not a regular file")
    marker = key_file.with_name(key_file.name + ".used")
    if marker.exists() or marker.is_symlink():
        try:
            held = marker.read_bytes()
        except OSError as error:
            refuse(f"{marker} cannot be read ({error.strerror}): the node would refuse to start")
        if held not in (USED_BEFORE_CHECKPOINTS, USED_MAGIC):
            refuse(f"{marker} is not a used marker: the node would refuse to start")
        required = LEAF_FILES
        if held == USED_MAGIC:
            required += (CHECKPOINT_FILE,)
        missing = [name for name in required
                   if not ((data_dir / name).exists() or (data_dir / name).is_symlink())]
        if missing:
            refuse(f"{marker} records that the key has signed, but {data_dir} has no "
                   f"{', '.join(missing)}: the node would refuse to start, since a fresh store "
                   "would sign its used leaves again; restore the stores, never delete the marker")
    elif not creatable(key_file.parent, user, uid):
        refuse(f"the node's user cannot create {marker} in {key_file.parent}, which the node "
               "writes before it first signs")
    if not any(data_dir.glob("subtree-*")):
        print(f"warning: {data_dir} holds no bottom-subtree cache (subtree-*): the validator "
              "builds it, about a minute, before its first signatures", file=sys.stderr)


def main():
    if len(sys.argv) < 3:
        raise SystemExit("usage: check-validator-key.py CONFIG USER [AWAY_DIR ...]")
    config_path, user, *away = sys.argv[1:]
    try:
        check(node_config.read_file(config_path), user, away)
    except KeyError:
        refuse(f"the host has no user {user}")
    except OSError as error:
        refuse(f"cannot read {error.filename}: {error.strerror}")


if __name__ == "__main__":
    main()
