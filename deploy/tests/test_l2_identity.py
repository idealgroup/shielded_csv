"""Identity comparison must not mistake quoted TOML keys for absent fields."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
VERIFY = ROOT / 'deploy/verify-l2-network.py'
SOURCE = (ROOT / 'deploy/glass_coins_l2.toml').read_text()
NO_PUBLISHER_KEY = '# No pubkey: under validator sequencing the validator is the publisher.'
assert NO_PUBLISHER_KEY in SOURCE
# The template as it was when the network named a publisher key of its own.
SEPARATE = SOURCE.replace(NO_PUBLISHER_KEY, 'pubkey = "L2_PUBLISHER_PUBKEY"')
# An L1-sequenced config, where the publisher has a key of its own.
L1 = SEPARATE.replace('sequencing = "validator"\n', '')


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
                old = L1.replace('[publisher]', f'[ {table} ]').replace(
                    'pubkey = "L2_PUBLISHER_PUBKEY"', f'{key} = "L2_PUBLISHER_PUBKEY"')
                self.compare(old, L1)
                self.compare(old, L1.replace('"L2_PUBLISHER_PUBKEY"', '"another publisher"'),
                             1, 'refusing automatic network identity change')
        old = SOURCE.replace('[validator]', '["validator"]').replace(
            'pubkey = "L2_VALIDATOR_PUBKEY"', "'pubkey' = \"L2_VALIDATOR_PUBKEY\"")
        self.compare(old, SOURCE)
        self.compare(old, SOURCE.replace('"L2_VALIDATOR_PUBKEY"', '"another validator"'),
                     1, 'refusing automatic network identity change')

    def test_dotted_public_keys_are_compared_in_the_same_namespace(self):
        old = '''scan_start_height = 0
uniqueness_window = 200
marker = "5c06"
publisher."pubkey" = "L2_PUBLISHER_PUBKEY"
'validator'.pubkey = "L2_VALIDATOR_PUBKEY"
'''
        self.compare(old, L1)
        self.compare(old, L1.replace('"L2_PUBLISHER_PUBKEY"', '"another publisher"'),
                     1, 'refusing automatic network identity change')
        # Under validator sequencing the publisher is the validator.
        old = old.replace('marker = "5c06"', 'sequencing = "validator"\nmarker = "5c06"').replace(
            '"L2_PUBLISHER_PUBKEY"', '"L2_VALIDATOR_PUBKEY"')
        self.compare(old, SOURCE)
        self.compare(old, SOURCE.replace('"L2_VALIDATOR_PUBKEY"', '"another validator"'),
                     1, 'refusing automatic network identity change')

    def test_under_validator_sequencing_the_publisher_is_the_validator(self):
        # Naming no publisher key and naming the validator's are the same
        # identity, in either direction.
        as_validator = SOURCE.replace(NO_PUBLISHER_KEY, 'pubkey = "L2_VALIDATOR_PUBKEY"')
        for flags in [{}, {'require_complete': True}, {'require_origin': True}]:
            with self.subTest(flags=flags):
                self.compare(SOURCE, SOURCE, **flags)
                self.compare(SOURCE, as_validator, **flags)
                self.compare(as_validator, SOURCE, **flags)
                self.compare(as_validator, as_validator, **flags)
                # An installed network whose publisher was a key of its own
                # is another network than one whose publisher is its
                # validator: a deploy must not replace it.
                for new in [SOURCE, as_validator]:
                    self.compare(SEPARATE, new, 1,
                                 "refusing automatic network identity change: ('publisher', 'pubkey')",
                                 **flags)
                # A separate publisher key in the new config is refused,
                # the old one included.
                for other in [SEPARATE, SOURCE.replace(NO_PUBLISHER_KEY, 'pubkey = "another publisher"')]:
                    self.compare(SOURCE, other, 1, 'other than its [validator] pubkey', **flags)
                    self.compare(SEPARATE, other, 1, 'other than its [validator] pubkey', **flags)
                # Marker, origin and validator key changes are still refused.
                for old, new in [('marker = "5c06"', 'marker = "5c07"'),
                                 ('scan_start_height = 0', 'scan_start_height = 1'),
                                 ('"L2_VALIDATOR_PUBKEY"', '"another validator"')]:
                    self.compare(SOURCE, SOURCE.replace(old, new), 1,
                                 'refusing automatic network identity change', **flags)
        # Under L1 sequencing the publisher key must not change, nor go.
        self.compare(L1, L1.replace('pubkey = "L2_PUBLISHER_PUBKEY"', ''), 1,
                     "('publisher', 'pubkey')")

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
        # Under validator sequencing the publisher is the validator, so the
        # identity is complete without a publisher key; under L1 it is not.
        as_validator = SOURCE.replace(NO_PUBLISHER_KEY, 'pubkey = "L2_VALIDATOR_PUBKEY"')
        self.compare(as_validator, SOURCE, require_complete=True)
        self.compare(L1, L1, require_complete=True)
        for incomplete in ['scan_start_height = 0\n',
                           SOURCE.replace('scan_start_height = 0', ''),
                           SOURCE.replace('marker = "5c06"', ''),
                           L1.replace('pubkey = "L2_PUBLISHER_PUBKEY"', ''),
                           SOURCE.replace('pubkey = "L2_VALIDATOR_PUBKEY"', '')]:
            with self.subTest(incomplete=incomplete):
                self.compare(incomplete, incomplete, 1, 'missing a complete explicit network identity',
                             require_complete=True)

    def test_a_changed_da_marker_is_an_identity_change(self):
        other = SOURCE.replace('marker = "5c06"', 'marker = "5c07"')
        quoted = SOURCE.replace('marker = "5c06"', '"marker" = "5c06"')
        for flags in [{}, {'require_complete': True}, {'require_origin': True}]:
            with self.subTest(flags=flags):
                self.compare(quoted, SOURCE, **flags)
                self.compare(SOURCE, other, 1, 'refusing automatic network identity change', **flags)
        self.compare(SOURCE, SOURCE.replace('marker = "5c06"', 'marker = 7'),
                     1, 'invalid network identity string')

    def test_only_toml_line_endings_end_a_line(self):
        # TOML ends a line at LF or CRLF alone. A separator such as U+2028
        # inside a comment does not start a new line for the node, so what
        # follows it is no setting: the installed window stays the default
        # (100), and a config that sets 90 changes the identity.
        ninety = SOURCE.replace('max_anchor_age = 100', 'max_anchor_age = 90')
        for separator in ['\u2028', '\u2029', '\x85', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e']:
            with self.subTest(separator=repr(separator)):
                hidden = SOURCE.replace('max_anchor_age = 100', f'# was{separator}max_anchor_age = 90')
                self.compare(hidden, SOURCE)
                self.compare(hidden, ninety, 1, 'refusing automatic network identity change')
        self.compare(SOURCE.replace('\n', '\r\n'), SOURCE)
        self.compare(SOURCE.replace('\n', '\r\n'), ninety, 1, 'refusing automatic network identity change')
        lone = SOURCE.replace('max_anchor_age = 100', '# was\rmax_anchor_age = 90')
        self.compare(lone, SOURCE, 1, 'unsupported network identity line ending')
        self.compare(SOURCE, lone, 1, 'unsupported network identity line ending')

    def test_changed_consensus_windows_or_sequencing_are_identity_changes(self):
        # Each is part of the network identity: installing a config with
        # another value makes the node refuse its checkpoint, and the
        # retained signed-block log no longer replays under the new one.
        for flags in [{}, {'require_complete': True}, {'require_origin': True}]:
            for old, new in [('uniqueness_window = 200', 'uniqueness_window = 300'),
                             ('max_anchor_age = 100', 'max_anchor_age = 50'),
                             ('sequencing = "validator"', 'sequencing = "l1"'),
                             ('uniqueness_window = 200', ''),
                             ('sequencing = "validator"', '')]:
                with self.subTest(flags=flags, old=old, new=new):
                    changed = SOURCE.replace(old, new)
                    if old.startswith('sequencing'):
                        # Under L1 sequencing the publisher has a key of its
                        # own, which a complete identity names.
                        changed = changed.replace(NO_PUBLISHER_KEY, 'pubkey = "L2_PUBLISHER_PUBKEY"')
                    self.compare(SOURCE, changed, 1,
                                 'refusing automatic network identity change', **flags)
                    if new:
                        self.compare(changed, SOURCE, 1,
                                     'refusing automatic network identity change', **flags)
        # Omitted sequencing is L1, which a validator-sequenced config is not.
        # Its publisher key is the validator's here, so only the mode differs.
        l1 = SOURCE.replace('sequencing = "validator"', '').replace(
            NO_PUBLISHER_KEY, 'pubkey = "L2_VALIDATOR_PUBKEY"')
        self.compare(l1, SOURCE, 1, "(None, 'sequencing')")
        self.compare(SOURCE, l1, 1, "(None, 'sequencing')")

    def test_a_default_stated_or_omitted_is_no_change(self):
        # The node reads an omitted window or sequencing mode as its default:
        # stating that default explicitly, or dropping it, keeps the identity.
        omitted = L1.replace('uniqueness_window = 200\n', '').replace(
            'max_anchor_age = 100\n', '')
        stated = omitted.replace('marker = "5c06"', 'marker = "5c06"\nuniqueness_window = 10000\n'
                                 'max_anchor_age = 100\nsequencing = "l1"')
        self.assertNotIn('uniqueness_window', omitted)
        for flags in [{}, {'require_complete': True}, {'require_origin': True}]:
            with self.subTest(flags=flags):
                self.compare(omitted, stated, **flags)
                self.compare(stated, omitted, **flags)
                self.compare(omitted, omitted, **flags)
        # max_anchor_age = 100 is the default too, so it may come and go here.
        self.compare(SOURCE, SOURCE.replace('max_anchor_age = 100\n', ''))
        self.compare(SOURCE.replace('max_anchor_age = 100\n', ''), SOURCE)
        self.compare(omitted, stated.replace('uniqueness_window = 10000', 'uniqueness_window = 200'),
                     1, 'refusing automatic network identity change')
        # Quoted keys name the same settings.
        quoted = SOURCE.replace('uniqueness_window = 200', '"uniqueness_window" = 200')
        self.compare(quoted, SOURCE)
        self.compare(quoted, SOURCE.replace('uniqueness_window = 200', 'uniqueness_window = 201'),
                     1, 'refusing automatic network identity change')

    def test_windows_and_sequencing_of_another_type_fail_closed(self):
        for key, value, message in [
                ('uniqueness_window', '"200"', 'invalid network consensus window'),
                ('uniqueness_window', '-1', 'invalid network consensus window'),
                ('uniqueness_window', '4294967296', 'invalid network consensus window'),
                ('uniqueness_window', '200.0', 'invalid network consensus window'),
                ('uniqueness_window', 'true', 'invalid network consensus window'),
                ('max_anchor_age', '"100"', 'invalid network consensus window'),
                ('max_anchor_age', '1_00', 'unsupported network identity'),
                ('sequencing', '1', 'invalid network sequencing mode'),
                ('sequencing', '"Validator"', 'invalid network sequencing mode'),
                ('sequencing', '""', 'invalid network sequencing mode')]:
            with self.subTest(key=key, value=value):
                current = next(line for line in SOURCE.splitlines() if line.startswith(key + ' ='))
                broken = SOURCE.replace(current, f'{key} = {value}')
                self.compare(broken, SOURCE, 1, message)
                self.compare(SOURCE, broken, 1, message)
        # The largest u32 is a window the guard reads.
        largest = SOURCE.replace('uniqueness_window = 200', 'uniqueness_window = 4294967295')
        self.compare(largest, largest)

    def test_window_defaults_are_the_node_configs(self):
        # verify-l2-network.py runs on the host alone, so it repeats the
        # defaults node_config.py takes from the node.
        sys.path.insert(0, str(ROOT / 'deploy'))
        try:
            import node_config
        finally:
            sys.path.pop(0)
        source = VERIFY.read_text()
        for name in ['DEFAULT_UNIQUENESS_WINDOW', 'DEFAULT_MAX_ANCHOR_AGE']:
            with self.subTest(name=name):
                self.assertIn(f'{name} = {getattr(node_config, name)}\n', source)

if __name__ == '__main__':
    unittest.main()
