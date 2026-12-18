"""Every generator of a web app's network.json takes the node's network
settings from its config, or stops the build: never a default the node does
not have.

The two generators are the main deploy's network-identity.py and staging's
network-json.py, both reading through deploy/node_config.py. The config
renderer render-l2-node-config.sh, which puts a validator key, scan start
height and host in place of a template's placeholders, is checked here too.
"""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

from deploy_test_support import ROOT

sys.path.insert(0, str(ROOT / 'deploy'))
import node_config  # noqa: E402

LOCAL = json.loads((ROOT / 'web/client/network.json').read_text())
IDENTITY = ROOT / 'deploy/network-identity.py'
STAGING = ROOT / 'deploy/staging/network-json.py'
RENDER = ROOT / 'deploy/render-l2-node-config.sh'
# A validator service key (49 bytes of hex) in place of the main and staging
# configs' placeholders: no key exists for those networks yet.
SERVICE_KEY = 'a1' * 49

# (section, key, a plain value line's right-hand side) for every setting of
# the network identity, and the validator key the wallet pins.
SETTINGS = [
    ('', 'marker', '"d3b6"'),
    ('', 'uniqueness_window', '300'),
    ('', 'max_anchor_age', '90'),
    ('', 'sequencing', '"validator"'),
    ('publisher', 'pubkey', '"' + 'c0' * 32 + '"'),
    ('validator', 'service_key', '"' + 'd3' * 49 + '"'),
]


def run_generator(name, config):
    """Run generator `name` on `config` (text) and the checked-in local
    network.json, as its workflow does. Returns (result, network)."""
    with tempfile.TemporaryDirectory() as temporary:
        toml = Path(temporary) / 'shielded_csv.toml'
        toml.write_text(config)
        network_path = Path(temporary) / 'network.json'
        network_path.write_text(json.dumps(LOCAL, indent=2) + '\n')
        if name == 'staging':
            command = [STAGING, 'staging.example.org', 'faucet.staging.example.org']
        else:
            command = [IDENTITY]
        result = subprocess.run([sys.executable, *map(str, command), str(toml), str(network_path)],
                                capture_output=True, text=True)
        return result, json.loads(network_path.read_text())


SHIPPED = {
    'main': (ROOT / 'deploy/shielded_csv.toml').read_text(),
    'staging': (ROOT / 'deploy/staging/shielded_csv.toml').read_text(),
}
# Each generator's input with a service key in place of its placeholder.
PLACEHOLDERS = {'main': 'VALIDATOR_SERVICE_KEY', 'staging': 'STAGING_VALIDATOR_SERVICE_KEY'}
GENERATORS = {name: config.replace(f'service_key = "{PLACEHOLDERS[name]}"', f'service_key = "{SERVICE_KEY}"')
              for name, config in SHIPPED.items()}


def without(config, section, key):
    """`config` without a plain `key = ...` line in `[section]`."""
    out, current = [], ''
    for line in config.splitlines(keepends=True):
        header = re.fullmatch(r'\[([A-Za-z0-9_.-]+)\]\s*', line)
        if header:
            current = header.group(1)
        elif current == section and re.match(rf'{key}\s*=', line):
            continue
        out.append(line)
    return ''.join(out)


def in_section(config, section, line):
    """`config` with `line` added to `[section]` (or the top)."""
    if not section:
        return line + '\n' + config
    return re.sub(rf'(?m)^\[{section}\]\n', lambda match: match.group() + line + '\n', config, count=1)


def escaped(key):
    return '"\\u{:04x}{}"'.format(ord(key[0]), key[1:])


def disguises(section, key, value):
    """Edits of a config that set `key` in `[section]` to `value` in a form
    the reader does not take, with the plain line removed, so that a reader
    missing it would see the setting unset and default it."""
    forms = {
        'quoted key': lambda c: in_section(without(c, section, key), section, f'"{key}" = {value}'),
        'literal key': lambda c: in_section(without(c, section, key), section, f"'{key}' = {value}"),
        'escaped key': lambda c: in_section(without(c, section, key), section, f'{escaped(key)} = {value}'),
        'escaped key without spaces': lambda c: in_section(without(c, section, key), section,
                                                           f'{escaped(key)}={value}'),
        'multi-line string': lambda c: in_section(without(c, section, key), section,
                                                  f'note = """\n{key} = {value}\n"""'),
    }
    if section:
        forms.update({
            'dotted key at the top': lambda c: in_section(without(c, section, key), '',
                                                          f'{section}.{key} = {value}'),
            'quoted dotted key': lambda c: in_section(without(c, section, key), '',
                                                      f'"{section}"."{key}" = {value}'),
            'inline table': lambda c: in_section(without(c, section, key), '',
                                                 f'{section} = {{ {key} = {value} }}'),
            'quoted table header': lambda c: c.replace(f'\n[{section}]\n', f'\n["{section}"]\n', 1),
            'escaped table header': lambda c: c.replace(f'\n[{section}]\n', f'\n[{escaped(section)}]\n', 1),
            'array-of-tables header': lambda c: c.replace(f'\n[{section}]\n', f'\n[[{section}]]\n', 1),
        })
    else:
        forms.update({
            'empty quoted table in a dotted key': lambda c: in_section(without(c, section, key), '',
                                                                 f'"".{key} = {value}'),
            'whitespace before a quoted key': lambda c: in_section(without(c, section, key), '',
                                                                   f'  "{key}"  =  {value}'),
        })
    return forms


class Generators(unittest.TestCase):
    def test_the_checked_in_configs_are_all_read(self):
        for name, config in [*GENERATORS.items(),
                             ('example', (ROOT / 'config/shielded_csv.example.toml').read_text())]:
            with self.subTest(config=name):
                self.assertTrue(node_config.read(config))
        for name in GENERATORS:
            with self.subTest(generator=name):
                result, _ = run_generator(name, GENERATORS[name])
                self.assertEqual(result.returncode, 0, result.stderr)
        example = (ROOT / 'config/shielded_csv.example.toml').read_text()
        values = node_config.app_settings(example.replace('service_key = "VALIDATOR_SERVICE_KEY"',
                                                          f'service_key = "{SERVICE_KEY}"'))
        self.assertEqual((values['uniqueness_window'], values['max_anchor_age']), (200, 100))

    def test_a_setting_in_a_form_the_reader_does_not_take_stops_every_generator(self):
        for name, config in GENERATORS.items():
            for section, key, value in SETTINGS:
                for form, edit in disguises(section, key, value).items():
                    edited = edit(config)
                    self.assertNotEqual(edited, config)
                    with self.subTest(generator=name, setting=f'[{section}] {key}', form=form):
                        result, network = run_generator(name, edited)
                        self.assertNotEqual(result.returncode, 0, json.dumps(network))
                        self.assertIn('cannot read', result.stderr)
                        self.assertEqual(network['chain'], 'local', 'the file is left as it was')

    def test_no_secret_value_reaches_an_error(self):
        secret = 'ab' * 32
        for line in [f'"secret" = "{secret}"', f'secret = """{secret}"""', f'secret = {{ k = "{secret}" }}']:
            with self.subTest(line=line):
                result, _ = run_generator('main', in_section(GENERATORS['main'], 'validator', line))
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn(secret, result.stderr + result.stdout)

    def test_unrelated_settings_of_any_value_type_are_read(self):
        extra = ('note = "a # b = c [x]"  # a comment\nlist = ["[publisher]", 1, [2, 3]]\n'
                 "literal = 'pubkey = \"x\"'\nratio = 1.5\nwhen = 1979-05-27T07:32:00Z\nflag = false\n")
        for name, config in GENERATORS.items():
            with self.subTest(generator=name):
                result, plain = run_generator(name, config)
                self.assertEqual(result.returncode, 0, result.stderr)
                result, network = run_generator(name, extra + in_section(config, 'validator', extra))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(network, plain)

    def test_values_that_do_not_end_on_their_line_stop_the_build(self):
        # A continuation line could otherwise read as a header or a setting.
        for prefix in ['note = [\n"x",\n]\n', 'note = [\n[validator]\n]\n', "note = '''\nmarker = \"ffff\"\n'''\n",
                       'note = "unterminated\n', 'note = ]\n', 'note = {}\n', 'note =\n']:
            for name, config in GENERATORS.items():
                with self.subTest(generator=name, prefix=prefix):
                    result, _ = run_generator(name, prefix + config)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('cannot read line 1', result.stderr)

    def test_only_lf_and_crlf_end_a_line(self):
        for name, config in GENERATORS.items():
            marker = node_config.setting(config, '', 'marker')
            for separator in ['\u2028', '\u2029', '\x85']:
                with self.subTest(generator=name, separator=repr(separator)):
                    # These can occur in a TOML comment without ending it.
                    hidden = f'# a comment{separator}marker = "ffff"\n'
                    result, network = run_generator(name, hidden + config)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(network['marker'], marker)
            for separator in ['\x0b', '\x0c', '\x1c', '\r']:
                with self.subTest(generator=name, separator=repr(separator)):
                    invalid = f'# a comment{separator}marker = "ffff"\n'
                    result, _ = run_generator(name, invalid + config)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('cannot read line 1', result.stderr)
            result, network = run_generator(name, config.replace('\n', '\r\n'))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(network['marker'], marker)

    def test_settings_set_twice_or_tables_opened_twice_stop_the_build(self):
        for name, config in GENERATORS.items():
            for edit in [lambda c: in_section(c, 'validator', 'service_key = "' + 'd3' * 49 + '"'),
                         lambda c: in_section(c, '', 'marker = "ffff"'),
                         lambda c: c + '\n[validator]\nenable = true\n']:
                with self.subTest(generator=name):
                    result, _ = run_generator(name, edit(config))
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('cannot read', result.stderr)

    def test_unset_windows_are_the_node_defaults(self):
        node = (ROOT / 'crates/core/src/parameters.rs').read_text()
        defaults = {name: int(re.search(rf'pub const {name}: u32 = (\d+);', node).group(1))
                    for name in ['UNIQUENESS_WINDOW', 'MAX_ANCHOR_AGE']}
        self.assertEqual(defaults, {'UNIQUENESS_WINDOW': node_config.DEFAULT_UNIQUENESS_WINDOW,
                                    'MAX_ANCHOR_AGE': node_config.DEFAULT_MAX_ANCHOR_AGE})
        for name, config in GENERATORS.items():
            for removed, expected in [(['uniqueness_window', 'max_anchor_age'], (10000, 100)),
                                      (['max_anchor_age'], (200, 100)),
                                      (['uniqueness_window'], (10000, 100))]:
                edited = config
                for key in removed:
                    edited = without(edited, '', key)
                with self.subTest(generator=name, removed=removed):
                    result, network = run_generator(name, edited)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual((network['uniqueness_window'], network['max_anchor_age']), expected)

    def test_set_windows_reach_the_app_as_integers(self):
        for name, config in GENERATORS.items():
            edited = in_section(in_section(without(without(config, '', 'uniqueness_window'), '', 'max_anchor_age'),
                                           '', 'uniqueness_window = 4294967295 # the most'), '', 'max_anchor_age = 90')
            with self.subTest(generator=name):
                result, network = run_generator(name, edited)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIs(type(network['uniqueness_window']), int)
                self.assertEqual((network['uniqueness_window'], network['max_anchor_age']), (4294967295, 90))

    def test_a_window_that_is_not_a_plain_integer_or_not_a_network_stops_the_build(self):
        for name, config in GENERATORS.items():
            for key, value, message in [
                *[(key, bad, 'cannot read') for key in ['uniqueness_window', 'max_anchor_age']
                  for bad in ['-1', '+200', '1_000', '0x10', '0o10', '200.0', '1e3', '"200"', "'200'",
                              '0200', 'true', '200 trailing', '4294967296', 'inf', '[200]']],
                ('max_anchor_age', '0', 'max_anchor_age <= uniqueness_window'),
                ('max_anchor_age', '201', 'max_anchor_age <= uniqueness_window'),
                ('uniqueness_window', '99', 'max_anchor_age <= uniqueness_window'),
            ]:
                with self.subTest(generator=name, key=key, value=value):
                    result, network = run_generator(name, in_section(without(config, '', key), '', f'{key} = {value}'))
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(message, result.stderr)
                    self.assertEqual(network['chain'], 'local')
        # Unset, B is the node's 10000, which A may not exceed either.
        result, _ = run_generator('main', in_section(without(without(GENERATORS['main'], '', 'uniqueness_window'),
                                                             '', 'max_anchor_age'), '', 'max_anchor_age = 10001'))
        self.assertNotEqual(result.returncode, 0)

    def test_sequencing_follows_the_config_and_is_absent_under_l1(self):
        self.assertNotIn('sequencing', LOCAL)
        for name, config in GENERATORS.items():
            for value, expected in [(None, None), ('"l1"', None), ('"validator"', 'validator')]:
                edited = without(config, '', 'sequencing')
                # Under L1 sequencing the publisher has a key of its own;
                # under validator sequencing the validator is the publisher.
                if expected is None and node_config.setting(edited, 'publisher', 'pubkey') is None:
                    edited = in_section(edited, 'publisher', f'pubkey = "{LOCAL["publisher_key"]}"')
                elif expected == 'validator':
                    edited = without(edited, 'publisher', 'pubkey')
                if value:
                    edited = in_section(edited, '', f'sequencing = {value}')
                with self.subTest(generator=name, sequencing=value):
                    result, network = run_generator(name, edited)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(network.get('sequencing'), expected)
            for bad in ['"L1"', '"Validator"', '""', 'true']:
                with self.subTest(generator=name, sequencing=bad):
                    result, _ = run_generator(name, in_section(without(config, '', 'sequencing'), '',
                                                               f'sequencing = {bad}'))
                    self.assertNotEqual(result.returncode, 0)

    def test_the_morps_key_follows_the_config_and_is_absent_for_mock(self):
        self.assertNotIn('morps_key', LOCAL)
        key = 'E5' * 32
        for name, config in GENERATORS.items():
            for value, expected in [(None, None), (f'"{key}"', key.lower())]:
                edited = without(config, '', 'morps_key')
                if value:
                    edited = in_section(edited, '', f'morps_key = {value}')
                with self.subTest(generator=name, morps_key=value):
                    result, network = run_generator(name, edited)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(network.get('morps_key'), expected)
            for bad in ['"e5"', '""', 'true']:
                with self.subTest(generator=name, morps_key=bad):
                    result, _ = run_generator(name, in_section(without(config, '', 'morps_key'), '',
                                                               f'morps_key = {bad}'))
                    self.assertNotEqual(result.returncode, 0)

    def test_a_publisher_key_the_node_does_not_parse_stops_the_build(self):
        for name, config in GENERATORS.items():
            for broken in ['ff' * 32, 'd0' * 32, '00' * 32]:
                with self.subTest(generator=name, key=broken[:2]):
                    edited = in_section(without(config, 'publisher', 'pubkey'), 'publisher', f'pubkey = "{broken}"')
                    result, network = run_generator(name, edited)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('[publisher] pubkey', result.stderr)
                    self.assertEqual(network['chain'], 'local')

    def test_a_marker_the_node_refuses_stops_the_build(self):
        # The node's rule: an even number of hex digits, at most 64, or none.
        for name, config in GENERATORS.items():
            set_marker = lambda value: in_section(without(config, '', 'marker'), '', f'marker = "{value}"')
            for bad in ['xyz', '5c0', '5c0g', '0x5c05', ' 5c05', '5c' * 33]:
                with self.subTest(generator=name, marker=bad):
                    result, network = run_generator(name, set_marker(bad))
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('marker', result.stderr)
                    self.assertEqual(network['chain'], 'local')
            # A valid marker keeps its case, which the network identity hashes.
            for good in ['', '5C05', '5c' * 32]:
                with self.subTest(generator=name, marker=good):
                    result, network = run_generator(name, set_marker(good))
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(network['marker'], good)

    def test_the_validator_key_is_the_configs_and_required(self):
        custom = 'D3' * 49
        for name, config in GENERATORS.items():
            set_key = lambda c, line: in_section(without(c, 'validator', 'service_key'), 'validator', line)
            with self.subTest(generator=name):
                result, network = run_generator(name, set_key(config, f'service_key = "{custom}"  # ours'))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(network['validator'], custom.lower())
                self.assertNotEqual(network['validator'], LOCAL['validator'])
                # Unset, a placeholder, a wrong length (a BIP340 key's 32
                # bytes among them) or not hex stops the build.
                for broken in [None, 'service_key = "d0d0"', 'service_key = "' + 'd0' * 32 + '"',
                               'service_key = "' + 'd0' * 48 + '"', 'service_key = "' + 'd0' * 50 + '"',
                               'service_key = "' + 'zz' * 49 + '"', 'service_key = "' + 'd0' * 49 + '#"',
                               *(['service_key = "' + p + '"' for p in PLACEHOLDERS.values()]),
                               'service_key = "@VALIDATOR@"', 'service_key = "L2_VALIDATOR_SERVICE_KEY"']:
                    edited = without(config, 'validator', 'service_key') if broken is None else set_key(config, broken)
                    result, network = run_generator(name, edited)
                    self.assertNotEqual(result.returncode, 0, broken)
                    self.assertIn('[validator] service_key', result.stderr)
                    self.assertEqual(network['chain'], 'local')

    def test_a_shipped_placeholder_stops_the_build_with_what_to_do(self):
        # No service key exists for main or staging: their shipped configs
        # stop the app build, naming the setting and keygen, and leave
        # network.json as it was.
        for name in PLACEHOLDERS:
            with self.subTest(generator=name):
                result, network = run_generator(name, SHIPPED[name])
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('[validator] service_key', result.stderr)
                self.assertIn('shielded_csv node keygen', result.stderr)
                self.assertNotIn('Traceback', result.stderr)
                self.assertEqual(network['chain'], 'local')
        # The checked-in local network.json pins the placeholder, not a key.
        self.assertEqual(LOCAL['validator'], 'VALIDATOR_SERVICE_KEY')

    def test_under_validator_sequencing_the_validator_is_the_publisher(self):
        # The app pins no separate publisher key there: network.json loses
        # the local file's. Any [publisher] pubkey stops the build: the
        # validator's service key is the publisher, and a BIP340 key names
        # no key there.
        for name in ['staging']:
            config = GENERATORS[name]
            with self.subTest(generator=name):
                result, network = run_generator(name, config)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn('publisher_key', network)
                other = in_section(config, 'publisher', f'pubkey = "{LOCAL["publisher_key"]}"')
                result, unchanged = run_generator(name, other)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('[publisher] pubkey', result.stderr)
                self.assertEqual(unchanged['chain'], 'local')

    def test_a_template_with_placeholder_keys_stops_the_build(self):
        # A config names its keys by placeholders until it is rendered; the
        # script takes no option that would keep a key from network.json
        # in their place.
        template = in_section(without(GENERATORS['staging'], 'validator', 'service_key'), 'validator',
                              'service_key = "L2_VALIDATOR_SERVICE_KEY"')
        with tempfile.TemporaryDirectory() as temporary:
            toml = Path(temporary) / 'shielded_csv.toml'
            toml.write_text(template)
            path = Path(temporary) / 'network.json'
            path.write_text(json.dumps(LOCAL))
            for flags in [[], ['--publisher-placeholder', 'L2_PUBLISHER_PUBKEY',
                               '--validator-placeholder', 'L2_VALIDATOR_SERVICE_KEY']]:
                with self.subTest(flags=flags):
                    result = subprocess.run([sys.executable, str(IDENTITY), *flags, str(toml), str(path)],
                                            capture_output=True, text=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(json.loads(path.read_text()), LOCAL)


# A template as render-l2-node-config.sh takes one: the validator key, the
# scan start height and the public host as placeholders.
TEMPLATE = ('sequencing = "validator"\nscan_start_height = 0\n[validator]\n'
            'service_key = "L2_VALIDATOR_SERVICE_KEY"\n[courier]\nurl = "https://DEPLOY_HOST/courier"\n')
RENDER_ENV = {'L2_VALIDATOR_SERVICE_KEY': 'b0' * 49, 'L2_SCAN_START_HEIGHT': '123456', 'DEPLOY_HOST': 'l2.example'}


class Render(unittest.TestCase):
    def render(self, base, template=TEMPLATE, **env):
        """Render `template` in `base`; returns the result and the output path."""
        (base / 'template.toml').write_text(template)
        output = base / 'out.toml'
        result = subprocess.run(['bash', str(RENDER), str(base / 'template.toml'), str(output)],
                                env={**os.environ, **RENDER_ENV, **env}, capture_output=True, text=True)
        return result, output

    def test_the_placeholders_are_filled_and_the_output_is_private(self):
        with tempfile.TemporaryDirectory() as temporary:
            result, output = self.render(Path(temporary))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(output.stat().st_mode & 0o077, 0)
            text = output.read_text()
            self.assertIn('service_key = "' + 'b0' * 49 + '"\n', text)
            self.assertIn('scan_start_height = 123456\n', text)
            self.assertIn('\nurl = "https://l2.example/courier"\n', text)
            self.assertNotIn('L2_VALIDATOR_SERVICE_KEY', text)
            self.assertEqual(node_config.app_settings(text)['validator'], 'b0' * 49)
        with tempfile.TemporaryDirectory() as temporary:
            result, output = self.render(Path(temporary), L2_SCAN_START_HEIGHT='4294967295')
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn('scan_start_height = 4294967295\n', output.read_text())

    def test_an_invalid_value_leaves_no_output(self):
        for name, value in [('L2_SCAN_START_HEIGHT', origin)
                            for origin in ['', 'abc', '-1', '01', '4294967296', '99999999999999999999']] + \
                           [('L2_VALIDATOR_SERVICE_KEY', bad) for bad in ['', 'aa' * 48, 'zz' * 49, 'aa' * 49 + '#', 'aa' * 32]] + \
                           [('DEPLOY_HOST', bad) for bad in ['', 'Host.example', 'a/b', 'example.org-']]:
            with self.subTest(name=name, value=value), tempfile.TemporaryDirectory() as temporary:
                result, output = self.render(Path(temporary), **{name: value})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f'invalid {name}', result.stdout)
                self.assertEqual(sorted(path.name for path in Path(temporary).iterdir()), ['template.toml'])

    def test_a_template_without_the_origin_line_is_refused(self):
        with tempfile.TemporaryDirectory() as temporary:
            result, output = self.render(Path(temporary), TEMPLATE.replace('scan_start_height = 0',
                                                                           'scan_start_height = 5'),
                                         L2_SCAN_START_HEIGHT='7')
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(sorted(path.name for path in Path(temporary).iterdir()), ['template.toml'])


if __name__ == '__main__':
    unittest.main()
