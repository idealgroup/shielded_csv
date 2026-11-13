"""Reject identity changes before installation, without requiring TOML packages.

Only the deployed identity fields are read. Unsupported encodings of those
fields fail closed; the node remains responsible for full TOML validation.
"""
import json
import pathlib
import re
import sys

FIELDS = {(None, 'scan_start_height'), (None, 'marker'), ('publisher', 'pubkey'), ('validator', 'pubkey')}

def identity(path):
    section = None
    result = {}
    for line in path.read_text().splitlines():
        header = re.fullmatch(r'\s*\[([a-z_]+)\]\s*(?:#.*)?', line)
        if header:
            section = header[1]
            continue
        assignment = re.match(r'\s*([a-z_]+)\s*=\s*(.*)', line)
        if not assignment or (section, assignment[1]) not in FIELDS:
            continue
        key = (section, assignment[1])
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
        elif not isinstance(value, str):
            raise SystemExit('invalid network identity string')
        result[key] = value.lower() if key[1] == 'pubkey' else value
    return result

old_path, new_path = map(pathlib.Path, sys.argv[1:])
if old_path.exists():
    old, new = identity(old_path), identity(new_path)
    # Legacy configs did not pin an origin. The operator supplies a verified
    # historical origin through L2_SCAN_START_HEIGHT; keys must still match.
    if (None, 'scan_start_height') not in old:
        old[(None, 'scan_start_height')] = new.get((None, 'scan_start_height'))
    for key in FIELDS:
        if old.get(key) != new.get(key):
            raise SystemExit(f'refusing automatic network identity change: {key}; provision a new network explicitly')
