"""Identity comparison must not mistake quoted TOML keys for absent fields."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
VERIFY = ROOT / 'deploy/verify-l2-network.py'
SOURCE = (ROOT / 'deploy/glass_coins_l2.toml').read_text()


class NetworkIdentity(unittest.TestCase):
    def compare(self, old_text, new_text, expected=0, message=None, require_origin=False, require_complete=False):
        with tempfile.TemporaryDirectory() as temporary:
            old, new = Path(temporary) / 'old.toml', Path(temporary) / 'new.toml'
            if old_text is not None:
                old.write_text(old_text)
            new.write_text(new_text)
            flags = ['--require-origin'] if require_origin else []
            if require_complete:
                flags.append('--require-complete')
            result = subprocess.run([sys.executable, str(VERIFY), *flags, str(old), str(new)],
                                    capture_output=True, text=True)
        self.assertEqual(result.returncode, expected, result.stderr)
        if message is not None:
            self.assertIn(message, result.stderr)

    def test_quoted_origin_matches_bare_key_and_refuses_changes_in_either_file(self):
        for key in ['"scan_start_height"', "'scan_start_height'", r'"\u0073can_start_height"']:
            with self.subTest(key=key):
                quoted = SOURCE.replace('scan_start_height = 0', f'{key} = 1')
                bare = SOURCE.replace('scan_start_height = 0', 'scan_start_height = 1')
                changed = SOURCE.replace('scan_start_height = 0', 'scan_start_height = 123')
                self.compare(quoted, bare)
                self.compare(quoted, changed, 1, 'refusing automatic network identity change')
                self.compare(bare, quoted.replace(f'{key} = 1', f'{key} = 123'),
                             1, 'refusing automatic network identity change')

    def test_quoted_tables_and_public_key_names_preserve_their_identity(self):
        for table, key in [('"publisher"', '"pubkey"'),
                           ("'publisher'", "'pubkey'"),
                           (r'"pub\u006cisher"', r'"pub\u006bey"')]:
            with self.subTest(table=table, key=key):
                old = SOURCE.replace('[publisher]', f'[ {table} ]').replace(
                    'pubkey = "L2_PUBLISHER_PUBKEY"', f'{key} = "L2_PUBLISHER_PUBKEY"')
                self.compare(old, SOURCE)
                self.compare(old, SOURCE.replace('"L2_PUBLISHER_PUBKEY"', '"another publisher"'),
                             1, 'refusing automatic network identity change')
        old = SOURCE.replace('[validator]', '["validator"]').replace(
            'pubkey = "L2_VALIDATOR_PUBKEY"', "'pubkey' = \"L2_VALIDATOR_PUBKEY\"")
        self.compare(old, SOURCE)
        self.compare(old, SOURCE.replace('"L2_VALIDATOR_PUBKEY"', '"another validator"'),
                     1, 'refusing automatic network identity change')

    def test_dotted_public_keys_are_compared_in_the_same_namespace(self):
        old = '''scan_start_height = 0
marker = "5c06"
publisher."pubkey" = "L2_PUBLISHER_PUBKEY"
'validator'.pubkey = "L2_VALIDATOR_PUBKEY"
'''
        self.compare(old, SOURCE)
        self.compare(old, SOURCE.replace('"L2_PUBLISHER_PUBKEY"', '"another publisher"'),
                     1, 'refusing automatic network identity change')

    def test_only_a_truly_missing_legacy_origin_is_adopted(self):
        legacy = SOURCE.replace('scan_start_height = 0', '')
        # Identity-looking text inside comments or unrelated values is not a key.
        legacy = 'note = "scan_start_height = 123"\n# "scan_start_height" = 123\n' + legacy
        self.compare(legacy, SOURCE)
        self.compare(legacy, SOURCE.replace('scan_start_height = 0', 'scan_start_height = 123'))

    def test_unrelated_values_and_nested_tables_do_not_change_identity(self):
        old = SOURCE.replace('interval = 5', "interval = 6\nnote = 'arbitrary = value'")
        old += '\n["unrelated".nested]\npubkey = "unrelated public key"\n'
        self.compare(old, SOURCE)

    def test_unsupported_key_and_table_encodings_fail_closed(self):
        for old in [SOURCE.replace('scan_start_height = 0', r'"\U00000073can_start_height" = 1'),
                    SOURCE.replace('scan_start_height = 0', '"scan_start_height = 1'),
                    SOURCE.replace('[publisher]', '[[publisher]]'),
                    SOURCE.replace('[publisher]', '["publisher" invalid]')]:
            with self.subTest(old=old):
                self.compare(old, SOURCE, 1, 'unsupported network identity')

    def test_quoted_aliases_cannot_hide_duplicate_identity_fields(self):
        duplicate = SOURCE.replace('scan_start_height = 0',
                                   'scan_start_height = 0\n"scan_start_height" = 0')
        self.compare(duplicate, SOURCE, 1, 'duplicate network identity field')

    def test_required_origin_refuses_a_missing_original_or_legacy_origin(self):
        self.compare(None, SOURCE)
        self.compare(None, SOURCE, 1, 'original config is missing', require_origin=True)
        legacy = SOURCE.replace('scan_start_height = 0', '')
        self.compare(legacy, SOURCE)
        self.compare(legacy, SOURCE, 1, 'missing an explicit network scan origin', require_origin=True)

    def test_required_origin_compares_explicit_quoted_and_bare_origins(self):
        for key in ['scan_start_height', '"scan_start_height"', "'scan_start_height'",
                    r'"\u0073can_start_height"']:
            with self.subTest(key=key):
                old = SOURCE.replace('scan_start_height = 0', f'{key} = 1')
                self.compare(old, SOURCE.replace('scan_start_height = 0', 'scan_start_height = 1'),
                             require_origin=True)
                self.compare(old, SOURCE, 1, 'refusing automatic network identity change',
                             require_origin=True)

    def test_multiline_values_cannot_hide_an_origin_behind_fake_headers(self):
        for opening, closing in [('"""', '"""'), ("'" * 3, "'" * 3), ('["""', '"""]')]:
            with self.subTest(opening=opening):
                prefix = f'note = {opening}\n[publisher]\ntext{closing}\n'
                old = prefix + SOURCE.replace('scan_start_height = 0', 'scan_start_height = 1')
                self.compare(old, SOURCE, 1, 'unsupported network identity multiline encoding')
        # Triple double-quotes inside a single-line literal are harmless text.
        unrelated = "note = 'contains \"\"\" as ordinary text'\n" + SOURCE
        self.compare(unrelated, SOURCE)

    def test_multiline_containers_cannot_forge_section_tracking(self):
        for prefix in ['note = [\n["publisher"]\n]\n',
                       'note = {\nlabel = "publisher"\n}\n',
                       'note = [ # the closing bracket is only comment text ]\n1\n]\n']:
            with self.subTest(prefix=prefix):
                old = prefix + SOURCE.replace('scan_start_height = 0', 'scan_start_height = 1')
                self.compare(old, SOURCE, 1, 'unsupported network identity multiline encoding')

    def test_single_line_containers_ignore_quoted_brackets_and_comment_markers(self):
        prefix = '''note = { samples = ["[publisher]", "# key = value", "{ }"], nested = { text = ' [ ] # ' } } # [ignored]
'''
        self.compare(prefix + SOURCE, SOURCE)
        self.compare(prefix + SOURCE, SOURCE.replace('scan_start_height = 0', 'scan_start_height = 123'),
                     1, 'refusing automatic network identity change')

    def test_mismatched_containers_fail_closed(self):
        for value in ['[{]}', '{]', '[]]', '{ note = "}"']:
            with self.subTest(value=value):
                self.compare(f'note = {value}\n' + SOURCE, SOURCE, 1, 'unsupported network identity')

    def test_complete_identity_probe_requires_all_fields(self):
        self.compare(SOURCE, SOURCE, require_complete=True)
        quoted = SOURCE.replace('scan_start_height = 0', '"scan_start_height" = 0')
        self.compare(quoted, SOURCE, require_complete=True)
        self.compare(None, SOURCE, 1, 'original config is missing', require_complete=True)
        for incomplete in ['scan_start_height = 0\n',
                           SOURCE.replace('scan_start_height = 0', ''),
                           SOURCE.replace('marker = "5c06"', ''),
                           SOURCE.replace('pubkey = "L2_PUBLISHER_PUBKEY"', ''),
                           SOURCE.replace('pubkey = "L2_VALIDATOR_PUBKEY"', '')]:
            with self.subTest(incomplete=incomplete):
                self.compare(incomplete, incomplete, 1, 'missing a complete explicit network identity',
                             require_complete=True)
