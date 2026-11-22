"""Reject identity changes before installation, without requiring TOML packages.

The identity is the scan origin, the marker, the consensus windows, the
sequencing mode and the pinned keys. Under validator sequencing the
validator is the publisher, so the publisher compared is the effective one:
the `[publisher] pubkey` a config names, or the validator key when it names
none. Naming none and naming the validator key are therefore the same
identity. A new config there that names any other publisher key is refused,
as the node refuses to start with one. An installed config that names a
separate publisher key belongs to a network whose publisher was not its
validator; a config without that key is another network, with another
genesis, so the change is refused and that network must be provisioned
explicitly. Under L1 sequencing the publisher key must not change.

Only the deployed identity fields are read. Unsupported encodings of those
fields fail closed; the node remains responsible for full TOML validation.
Multiline values are refused so their contents cannot alter section tracking.
"""
import argparse
import json
import pathlib
import re

PUBLISHER = ('publisher', 'pubkey')
VALIDATOR = ('validator', 'pubkey')
FIELDS = {(None, 'scan_start_height'), (None, 'marker'), PUBLISHER, VALIDATOR}
# The consensus windows and the sequencing mode are part of the network
# identity. The comparison applies the node's defaults, so stating a
# default explicitly (or dropping it) is no change, and a complete config
# need not state them. The two window defaults are the node's
# (DEFAULT_UNIQUENESS_WINDOW and DEFAULT_MAX_ANCHOR_AGE in node_config.py,
# from crates/core/src/parameters.rs), repeated here because this script is
# copied to the host alone; deploy/tests/test_l2_identity.py checks they agree.
UNIQUENESS_WINDOW = (None, 'uniqueness_window')
MAX_ANCHOR_AGE = (None, 'max_anchor_age')
SEQUENCING = (None, 'sequencing')
DEFAULT_UNIQUENESS_WINDOW = 10000
DEFAULT_MAX_ANCHOR_AGE = 100
DEFAULTS = {
    UNIQUENESS_WINDOW: DEFAULT_UNIQUENESS_WINDOW,
    MAX_ANCHOR_AGE: DEFAULT_MAX_ANCHOR_AGE,
    SEQUENCING: 'l1',
}

# Read key paths rather than assuming quoted/dotted keys are absent. TOML's
# literal keys need no decoding; basic keys use the JSON-compatible escapes.
# Unsupported escapes (for example TOML's \U form) are refused explicitly.
KEY = r'''(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')'''
KEY_PATH = KEY + r'(?:\s*\.\s*' + KEY + r')*'
HEADER = re.compile(r'\s*\[\s*(' + KEY_PATH + r')\s*\]\s*(?:#.*)?')
ASSIGNMENT = re.compile(r'\s*(' + KEY_PATH + r')\s*=\s*(.*)')


def key_path(text):
    path = []
    for token in re.findall(KEY, text):
        if token.startswith('"'):
            try:
                token = json.loads(token)
            except ValueError:
                raise SystemExit('unsupported network identity key encoding; verify configuration manually')
        elif token.startswith("'"):
            token = token[1:-1]
        path.append(token)
    return tuple(path)


def check_single_line_value(text):
    # Unrelated values need no TOML decoding, but their strings/containers
    # must end on this line: continuations can look like identity sections.
    quote = None
    containers = []
    offset = 0
    while offset < len(text):
        char = text[offset]
        if quote is None:
            if char == '#':
                break
            if text[offset:offset + 3] in ('"""', "'" * 3):
                raise SystemExit('unsupported network identity multiline encoding; verify configuration manually')
            if char in ('"', "'"):
                quote = char
            elif char in '[{':
                containers.append(char)
            elif char in ']}':
                if not containers or containers.pop() != {']': '[', '}': '{'}[char]:
                    raise SystemExit('unsupported network identity container encoding; verify configuration manually')
        elif quote == '"' and char == "\\":
            offset += 1
        elif char == quote:
            quote = None
        offset += 1
    if quote is not None:
        raise SystemExit('unsupported network identity string encoding; verify configuration manually')
    if containers:
        raise SystemExit('unsupported network identity multiline encoding; verify configuration manually')


def identity(path):
    section = ()
    result = {}
    # TOML ends a line only at LF or CRLF. str.splitlines would also split at
    # separators TOML keeps inside a comment or a string (U+2028, U+0085,
    # form feed, ...), and read the rest of such a comment as a setting the
    # node never sees. Bytes are decoded as they are, with no newline
    # translation, and a lone CR is refused instead of ending a line.
    text = path.read_bytes().decode('utf-8')
    if re.search(r'\r(?!\n)', text):
        raise SystemExit('unsupported network identity line ending; verify configuration manually')
    for line in text.split('\n'):
        if line.endswith('\r'):
            line = line[:-1]
        header = HEADER.fullmatch(line)
        if header:
            section = key_path(header[1])
            continue
        if line.lstrip().startswith('['):
            raise SystemExit('unsupported network identity table encoding; verify configuration manually')
        assignment = ASSIGNMENT.match(line)
        if not assignment:
            if line.lstrip().startswith(('"', "'")) or ('=' in line and not line.lstrip().startswith('#')):
                raise SystemExit('unsupported network identity key encoding; verify configuration manually')
            continue
        check_single_line_value(assignment[2])
        path = section + key_path(assignment[1])
        key = (None, path[0]) if len(path) == 1 else path
        if key not in FIELDS and key not in DEFAULTS:
            continue
        if key in result:
            raise SystemExit('duplicate network identity field')
        text = assignment[2]
        try:
            value, end = json.JSONDecoder().raw_decode(text)
        except ValueError:
            raise SystemExit('unsupported network identity encoding; verify configuration manually')
        if text[end:].strip() and not text[end:].lstrip().startswith('#'):
            raise SystemExit('unsupported network identity suffix')
        if key[1] == 'scan_start_height':
            if type(value) is not int or not 0 <= value <= 4294967295:
                raise SystemExit('invalid network scan origin')
        elif key in (UNIQUENESS_WINDOW, MAX_ANCHOR_AGE):
            # The node reads both as u32.
            if type(value) is not int or not 0 <= value <= 4294967295:
                raise SystemExit('invalid network consensus window')
        elif key == SEQUENCING:
            if value not in ('l1', 'validator'):
                raise SystemExit('invalid network sequencing mode')
        elif not isinstance(value, str):
            raise SystemExit('invalid network identity string')
        result[key] = value.lower() if key[1] == 'pubkey' else value
    return result

def validator_sequenced(config):
    return config.get(SEQUENCING, DEFAULTS[SEQUENCING]) == 'validator'


def check_publisher(config, which):
    # Under validator sequencing the validator is the publisher.
    if validator_sequenced(config) and PUBLISHER in config and config[PUBLISHER] != config.get(VALIDATOR):
        raise SystemExit(f'refusing automatic network identity change: the {which} config names a '
                         '[publisher] pubkey other than its [validator] pubkey under validator '
                         'sequencing, where the validator is the publisher')


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--require-origin', action='store_true',
                    help='require an existing original config with an explicit scan origin')
parser.add_argument('--require-complete', action='store_true',
                    help='require an existing original config with every explicit identity field')
parser.add_argument('old_path', type=pathlib.Path)
parser.add_argument('new_path', type=pathlib.Path)
args = parser.parse_args()
old_path, new_path = args.old_path, args.new_path
if (args.require_origin or args.require_complete) and not old_path.exists():
    raise SystemExit('original config is missing; cannot verify its explicit network scan origin')
if old_path.exists():
    old, new = identity(old_path), identity(new_path)
    # A first install has nothing to compare; the node itself refuses a
    # separate publisher key under validator sequencing at startup.
    check_publisher(new, 'new')
    explicit = set(old) - set(DEFAULTS)
    complete = explicit == FIELDS or (validator_sequenced(old) and explicit == FIELDS - {PUBLISHER})
    if args.require_complete and not complete:
        raise SystemExit('original config is missing a complete explicit network identity')
    if args.require_origin and (None, 'scan_start_height') not in old:
        raise SystemExit('original config is missing an explicit network scan origin')
    # Legacy configs did not pin an origin. The operator supplies a verified
    # historical origin through L2_SCAN_START_HEIGHT; keys must still match.
    if (None, 'scan_start_height') not in old:
        old[(None, 'scan_start_height')] = new.get((None, 'scan_start_height'))
    for key, default in DEFAULTS.items():
        old.setdefault(key, default)
        new.setdefault(key, default)
    for config in (old, new):
        if validator_sequenced(config) and VALIDATOR in config:
            # The effective publisher: naming none is naming the validator.
            config.setdefault(PUBLISHER, config[VALIDATOR])
    for key in sorted(FIELDS | set(DEFAULTS), key=str):
        if old.get(key) != new.get(key):
            raise SystemExit(f'refusing automatic network identity change: {key}; provision a new network explicitly')
