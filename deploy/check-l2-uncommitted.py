"""Recognize reconstructible state from an uncommitted first L2 startup.

Exit 0 permits replacing that first attempt; exit 1 preserves its identity.
This does not alter config or node files. The caller must stop the node and
check again before archiving its directory or changing identity. A preliminary
check while it runs is only advisory: signed state may appear immediately after
it. Never infer that an established network is disposable from an empty cache.

The publisher's durable sources are bundles.jsonl and queue.bin (including
incomplete temporary writes); a queue, a log holding any event, any external
courier data, or an unknown file pins identity. The node writes the log's
first line, naming its consensus version, when it first opens the directory:
a log that is exactly that line records nothing signed and is admissible.
The publisher SQLite cache is rebuildable and is created before origin
validation: only the known empty schema is admissible, its log offset zero
or the length of that one line. On a Bitcoin DA a start that finds that log
and no DA publication records writes the empty record file: only that exact
content, or none, is admissible for it and its temporary file.
Ledger files may already hold genesis and a scan checkpoint before catch-up
starts, of the current format 25 or of format 21 to 24, which a first
install interrupted before this format left behind. Bound their histories to one genesis entry and sigils to zero;
a checkpoint alone is scan policy, not a signed block. Any observed ledger
history beyond genesis pins identity. Bounds mirror the fixed records in
core/ledger/{store,tree,sigil_log,block_log}.rs, not a general ledger decoder.
The deploy_l2_startup CLI integration test checks these bounds against data
created by the real node; run it when changing startup or storage formats.
"""
import os
import pathlib
import re
import shutil
import sqlite3
import stat
import sys
import tempfile


# Current ledger startup layout: fixed record sizes, or bincode's genesis
# BlockEntry (height 0, two 32-byte roots, and an empty records vector).
FILE_SIZES = {
    'archive/publications.jsonl': {0},
    'archive/history/mmr_leaves': {0, 32},
    'archive/history/mmr_nodes': {0, 32},
    'archive/history-openings': {0, 68},
    'archive/sigils': {0},
    'archive/sigil_blocks': {0, 44},
    'archive/blocks.0.log': {0, 66},
}
DIRECTORIES = {'archive', 'archive/history', 'archive/snapshots'}
CHECKPOINTS = {'archive/state.bin', 'archive/state.bin.tmp'}
# The checkpoint formats whose first byte is known here. Each lays the
# ledger files out as FILE_SIZES bounds them.
CHECKPOINT_FORMATS = {21, 22, 23, 24, 25}
INDEX_FILES = {
    'archive/publisher-index.sqlite',
    'archive/publisher-index.sqlite-wal',
    'archive/publisher-index.sqlite-shm',
}
TABLES = {'progress', 'blocks', 'batches', 'carriers'}
LOG = 'archive/bundles.jsonl'
# The DA publication records with no record, as the node writes them.
RECORDS = {'archive/da-publications.json', 'archive/da-publications.json.tmp'}
EMPTY_RECORDS = {b'', b'{"version":1,"records":[]}'}
# The whole of a log no event has been written to.
VERSION_LINE = re.compile(rb'\{"event":"version","consensus":[0-9]{1,10}\}\n')


def regular_directory(path):
    return stat.S_ISDIR(path.lstat().st_mode)


def empty_index(path, log_size):
    # SQLite may write SHM even on a read-only WAL connection. Read a private
    # copy instead, retaining the WAL so a committed block cannot be hidden.
    with tempfile.TemporaryDirectory(prefix='l2-index-check-') as temporary:
        copied = pathlib.Path(temporary) / path.name
        shutil.copyfile(path, copied)
        wal = path.with_name(path.name + '-wal')
        if wal.exists():
            shutil.copyfile(wal, copied.with_name(copied.name + '-wal'))
        # The private copy must allow SQLite to create any WAL/SHM sidecars
        # it needs, including for a WAL database closed by the Rust node.
        db = sqlite3.connect(copied.as_uri() + '?mode=rw', uri=True, timeout=0.1)
        try:
            if db.execute('PRAGMA user_version').fetchone() not in ((5,), (6,), (7,), (8,), (9,), (10,), (11,)):
                return False
            if db.execute('PRAGMA quick_check').fetchall() != [('ok',)]:
                return False
            objects = db.execute("SELECT type,name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'").fetchall()
            if {name for kind, name in objects if kind == 'table'} != TABLES:
                return False
            if any(kind not in {'table', 'index'} for kind, _ in objects):
                return False
            # Nothing applied, or only the log's version line.
            if db.execute('SELECT id,offset FROM progress').fetchall() not in ([(1, 0)], [(1, log_size)]):
                return False
            return all(db.execute('SELECT 1 FROM ' + table + ' LIMIT 1').fetchone() is None
                       for table in TABLES - {'progress'})
        finally:
            db.close()


def state_paths(node_dir):
    def unreadable(error):
        raise error
    # Unlike Path.rglob, explicitly propagate directory enumeration errors.
    for root, directories, files in os.walk(node_dir, onerror=unreadable, followlinks=False):
        for name in directories + files:
            yield pathlib.Path(root) / name


def replaceable(config_dir, node_dir):
    # Refuse symlinked roots and recovery records rather than following them.
    if not regular_directory(config_dir):
        return False
    pending = config_dir / 'l2-config-pending'
    if pending.is_symlink():
        return False
    if not pending.exists():
        if (config_dir / 'glass_coins_l2.toml').exists() or (config_dir / 'glass_coins_l2.toml').is_symlink():
            return False
        return not node_dir.exists() and not node_dir.is_symlink() or (
            regular_directory(node_dir) and next(node_dir.iterdir(), None) is None)
    if not regular_directory(pending):
        return False
    saved_config = pending / 'glass_coins_l2.toml'
    if saved_config.exists() or saved_config.is_symlink():
        return False
    if not node_dir.exists():
        return not node_dir.is_symlink()
    if not regular_directory(node_dir):
        return False
    present = set()
    log_size = 0
    for path in state_paths(node_dir):
        relative = path.relative_to(node_dir).as_posix()
        mode = path.lstat().st_mode
        if stat.S_ISDIR(mode):
            if relative not in DIRECTORIES:
                return False
            continue
        if not stat.S_ISREG(mode):
            return False
        present.add(relative)
        if relative in FILE_SIZES:
            if path.stat().st_size not in FILE_SIZES[relative]:
                return False
        elif relative in CHECKPOINTS:
            # The sidecar carries cursor/identity and file counts, not signed
            # bodies. Unknown versions/layouts stay for operator inspection.
            if not 1 <= path.stat().st_size <= 65536:
                return False
            with path.open('rb') as checkpoint:
                if checkpoint.read(1) not in {bytes([known]) for known in CHECKPOINT_FORMATS}:
                    return False
        elif relative == LOG:
            # Bounded read: the one admissible log is a single short line.
            with path.open('rb') as log:
                contents = log.read(256)
            if not VERSION_LINE.fullmatch(contents):
                return False
            log_size = len(contents)
        elif relative in RECORDS:
            with path.open('rb') as records:
                if records.read(64) not in EMPTY_RECORDS:
                    return False
        elif relative not in INDEX_FILES:
            return False
    index = node_dir / 'archive/publisher-index.sqlite'
    if any(name in present for name in INDEX_FILES) and not index.exists():
        return False
    return not index.exists() or empty_index(index, log_size)


def main():
    try:
        config_dir, node_dir = map(pathlib.Path, sys.argv[1:])
        safe = replaceable(config_dir, node_dir)
    except (OSError, ValueError, sqlite3.Error):
        safe = False
    if not safe:
        print('L2 identity is established or startup state requires inspection', file=sys.stderr)
    return 0 if safe else 1


if __name__ == '__main__':
    raise SystemExit(main())
