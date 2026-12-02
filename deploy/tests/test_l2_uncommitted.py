"""First-start recovery recognizes empty caches without dropping signed state."""
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
CHECKER = ROOT / 'deploy/check-l2-uncommitted.py'
VERSION_LINE = b'{"event":"version","consensus":14}\n'


def startup_index(path):
    db = sqlite3.connect(path)
    db.executescript('''
        PRAGMA journal_mode=WAL;
        PRAGMA user_version=8;
        CREATE TABLE progress (id INTEGER PRIMARY KEY CHECK(id=1), offset INTEGER NOT NULL);
        INSERT INTO progress VALUES (1,0);
        CREATE TABLE blocks (ordinal INTEGER PRIMARY KEY, body BLOB NOT NULL, batch TEXT);
        CREATE INDEX unposted ON blocks(batch,ordinal);
        CREATE TABLE batches (id INTEGER PRIMARY KEY, bid TEXT UNIQUE, body BLOB,
            handles TEXT NOT NULL DEFAULT '[]', landed TEXT NOT NULL DEFAULT '[]',
            ingested INTEGER NOT NULL DEFAULT 0, refused TEXT, accepted TEXT, on_chain INTEGER NOT NULL DEFAULT 1, max_landing INTEGER);
        CREATE TABLE carriers (handle TEXT PRIMARY KEY, batch INTEGER NOT NULL);
    ''')
    db.commit()
    return db


def initialize_startup(node_dir, checkpoint=True):
    """Create current genesis-size files and the empty publisher cache schema."""
    archive = Path(node_dir) / 'archive'
    (archive / 'history').mkdir(parents=True)
    (archive / 'snapshots').mkdir()
    for name, size in [('publications.jsonl', 0), ('sigils', 0), ('sigil_blocks', 44),
                       ('history-openings', 68), ('blocks.0.log', 66),
                       ('history/mmr_leaves', 32), ('history/mmr_nodes', 32)]:
        (archive / name).write_bytes(bytes(size))
    # The node names the log's consensus version as it opens the directory.
    (archive / 'bundles.jsonl').write_bytes(VERSION_LINE)
    if checkpoint:
        (archive / 'state.bin').write_bytes(bytes([23]) + b'public checkpoint')
    db = startup_index(archive / 'publisher-index.sqlite')
    db.close()


class UncommittedState(unittest.TestCase):
    def fixture(self, base, pending=True):
        config = base / 'config'; config.mkdir()
        if pending:
            (config / 'l2-config-pending').mkdir()
        node = base / 'node'; node.mkdir()
        return config, node

    def check(self, config, node, expected):
        # Exercise both installed script and the literal-stdin setup invocation.
        for args, payload in [([sys.executable, str(CHECKER), str(config), str(node)], None),
                              ([sys.executable, '-', str(config), str(node)], CHECKER.read_text())]:
            result = subprocess.run(args, input=payload, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0 if expected else 1, result.stderr)

    def test_no_attempt_requires_no_config_and_empty_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            config, node = self.fixture(Path(tmp), pending=False)
            self.check(config, node, True)
            node.rmdir()
            self.check(config, node, True)
            node.mkdir(); (node / 'unknown').touch()
            self.check(config, node, False)
            (node / 'unknown').unlink(); (config / 'glass_coins_l2.toml').touch()
            self.check(config, node, False)

    def test_empty_startup_index_genesis_and_scan_checkpoint_are_reconstructible(self):
        with tempfile.TemporaryDirectory() as tmp:
            config, node = self.fixture(Path(tmp))
            initialize_startup(node)
            self.check(config, node, True)
            (config / 'l2-config-pending/glass_coins_l2.toml').touch()
            self.check(config, node, False)

    def test_a_checkpoint_of_either_known_format_is_reconstructible(self):
        # A first install interrupted under format 21 to 24 left its
        # checkpoint behind; the ledger files beside it are bounded as under
        # format 25.
        for known in (21, 22, 23, 24, 25):
            with tempfile.TemporaryDirectory() as tmp:
                config, node = self.fixture(Path(tmp))
                initialize_startup(node)
                state = node / 'archive/state.bin'
                state.write_bytes(bytes([known]) + b'public checkpoint')
                self.check(config, node, True)
                (node / 'archive/state.bin.tmp').write_bytes(bytes([known]))
                self.check(config, node, True)
                # History beyond genesis still pins the identity.
                (node / 'archive/history/mmr_leaves').write_bytes(bytes(64))
                self.check(config, node, False)
        for unknown in (0, 20, 26):
            with tempfile.TemporaryDirectory() as tmp:
                config, node = self.fixture(Path(tmp))
                initialize_startup(node)
                (node / 'archive/state.bin').write_bytes(bytes([unknown]) + b'public checkpoint')
                self.check(config, node, False)

    def test_a_log_is_reconstructible_only_while_it_is_just_its_version_line(self):
        signed = VERSION_LINE + b'{"event":"sequenced","block":"00"}\n'
        for contents, expected in [(VERSION_LINE, True), (b'{"event":"version","consensus":7}\n', True),
                                   (signed, False), (VERSION_LINE * 2, False), (VERSION_LINE[:-1], False),
                                   (b'{"event":"version"}\n', False), (b'{"event":"sequenced","block":"00"}\n', False),
                                   (b'{"event":"version","consensus":14}\r\n', False),
                                   (VERSION_LINE + bytes(300), False), (b'', False)]:
            with self.subTest(contents=contents[:60]), tempfile.TemporaryDirectory() as tmp:
                config, node = self.fixture(Path(tmp))
                initialize_startup(node)
                (node / 'archive/bundles.jsonl').write_bytes(contents)
                self.check(config, node, expected)
        # The index may have applied that one line and nothing more.
        for offset, expected in [(len(VERSION_LINE), True), (len(VERSION_LINE) + 1, False), (1, False)]:
            with self.subTest(offset=offset), tempfile.TemporaryDirectory() as tmp:
                config, node = self.fixture(Path(tmp))
                initialize_startup(node)
                with sqlite3.connect(node / 'archive/publisher-index.sqlite') as db:
                    db.execute('UPDATE progress SET offset=?', (offset,))
                self.check(config, node, expected)

    def test_only_empty_da_publication_records_are_reconstructible(self):
        # A start that found the version line and no records writes the
        # empty record file; one holding a record pins the identity.
        empty = b'{"version":1,"records":[]}'
        held = b'{"version":1,"records":[{"payload":"00"}]}'
        for name in ['archive/da-publications.json', 'archive/da-publications.json.tmp']:
            for contents, expected in [(empty, True), (b'', True), (held, False),
                                       (empty + b' ', False)]:
                with self.subTest(name=name, contents=contents), tempfile.TemporaryDirectory() as tmp:
                    config, node = self.fixture(Path(tmp))
                    initialize_startup(node)
                    (node / name).write_bytes(contents)
                    self.check(config, node, expected)

    def test_signed_queued_external_or_unknown_files_always_preserve_identity(self):
        for name in ['archive/bundles.jsonl', 'archive/queue.bin', 'archive/queue.bin.tmp',
                     'archive/publication-scan.json', 'courier/store', 'archive/unknown',
                     'archive/snapshots/0000000000000000.smt']:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                config, node = self.fixture(Path(tmp))
                path = node / name; path.parent.mkdir(parents=True, exist_ok=True); path.touch()
                self.check(config, node, False)

    def test_history_beyond_genesis_and_nonempty_publications_are_preserved(self):
        for name, size in [('history/mmr_leaves', 64), ('history/mmr_nodes', 64),
                           ('history-openings', 136), ('sigils', 160), ('sigil_blocks', 88),
                           ('blocks.0.log', 67), ('publications.jsonl', 1)]:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                config, node = self.fixture(Path(tmp))
                path = node / 'archive' / name; path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(bytes(size))
                self.check(config, node, False)

    def test_nonempty_unknown_and_corrupt_sqlite_are_preserved(self):
        for change in ["INSERT INTO blocks VALUES(1,X'01',NULL)",
                       "INSERT INTO batches(id) VALUES(1)",
                       "INSERT INTO carriers VALUES('handle',1)", "UPDATE progress SET offset=1",
                       "PRAGMA user_version=99", "CREATE TABLE unknown(body BLOB)"]:
            with self.subTest(change=change), tempfile.TemporaryDirectory() as tmp:
                config, node = self.fixture(Path(tmp)); archive = node / 'archive'; archive.mkdir()
                with startup_index(archive / 'publisher-index.sqlite') as db:
                    db.execute(change)
                self.check(config, node, False)
        with tempfile.TemporaryDirectory() as tmp:
            config, node = self.fixture(Path(tmp)); archive = node / 'archive'; archive.mkdir()
            (archive / 'publisher-index.sqlite').write_bytes(b'not SQLite')
            self.check(config, node, False)

    def test_wal_state_is_read_without_modifying_original_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            config, node = self.fixture(Path(tmp)); archive = node / 'archive'; archive.mkdir()
            db = startup_index(archive / 'publisher-index.sqlite')
            try:
                before = {path.name: path.read_bytes() for path in archive.iterdir()}
                self.check(config, node, True)
                self.assertEqual({path.name: path.read_bytes() for path in archive.iterdir()}, before)
                db.execute("INSERT INTO blocks VALUES(1,X'01',NULL)"); db.commit()
                self.check(config, node, False)
            finally:
                db.close()

    def test_symlinks_are_not_followed(self):
        for target in ['archive', 'archive/state.bin', 'archive/publisher-index.sqlite', 'unknown']:
            with self.subTest(target=target), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp); config, node = self.fixture(base)
                path = node / target; path.parent.mkdir(parents=True, exist_ok=True)
                path.symlink_to(base / 'missing')
                self.check(config, node, False)
