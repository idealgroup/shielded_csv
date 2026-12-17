"""Read a node's shielded_csv.toml for its web app, without a TOML package.

The deploy scripts that build a web app's network.json from a node config
(network-identity.py, staging/network-json.py) read it here, so that the app
pins exactly what the node runs with: `app_settings` gives every network.json
value the node's config decides.

The reader takes a strict subset of TOML, and the whole file must be in it
before any one setting is read or defaulted:

- blank lines and `#` comments;
- table headers of bare names, `[section]` or `[section.sub]`;
- `key = value` lines with a bare key (letters, digits, `_` and `-`), whose
  value ends on the same line and is no inline table, with an optional
  trailing comment.

Anything else stops the build with the number of the line: a quoted or
escaped key (`"marker"`), a dotted key (`publisher.pubkey = ...`), an inline
table, a multi-line string or array, an array-of-tables or quoted header, a
key or header set twice. Each of those can name a setting of the network's
identity in a form this reader would otherwise miss or misplace, and the
app would then be built with a default its node does not have: on another
network. The node itself is the full TOML parser; this reader only has to
refuse what it does not take.

The settings the app needs are read only in their plainest form: a string as
`"..."` without escapes, an integer as a plain non-negative decimal. Error
messages name keys and line numbers, never values, since a node config may
hold secrets.
"""
import re

_WS = "[ \t]*"
_BARE = "[A-Za-z0-9_-]+"
_HEADER = re.compile(rf"\[{_WS}({_BARE}(?:{_WS}\.{_WS}{_BARE})*){_WS}\]{_WS}(?:#.*)?")
_ASSIGNMENT = re.compile(rf"({_BARE}){_WS}={_WS}(.*)")
_STRING = re.compile(r'"([^"\\]*)"')
_INTEGER = re.compile(r"0|[1-9][0-9]*")
_KEY = re.compile(r"[0-9a-fA-F]{64}")
# A validator service key (XMSS): 49 bytes of hex.
_SERVICE_KEY = re.compile(r"[0-9a-fA-F]{98}")
# The node's DA marker rule (`check_da_marker` in
# crates/core/src/parameters.rs): whole bytes of hex, at most a txid's 32.
_MARKER = re.compile(r"(?:[0-9a-fA-F]{2}){0,32}")
# The prime of secp256k1's field.
_FIELD = 2**256 - 2**32 - 977
_CONTROL = re.compile(r"[\x00-\x08\x0a-\x1f\x7f]")

# The largest value of the node's u32 settings.
U32_MAX = 2**32 - 1

# The node's own values for the consensus windows a config leaves unset:
# `MAX_ANCHOR_AGE` and `UNIQUENESS_WINDOW` in crates/core/src/parameters.rs.
DEFAULT_MAX_ANCHOR_AGE = 100
DEFAULT_UNIQUENESS_WINDOW = 10000


def _refuse(number, why):
    raise SystemExit(
        f"cannot read line {number} of the node config: {why}; this reader takes only "
        "comments, [section] headers of bare names and bare `key = value` lines that end "
        "on their line (deploy/node_config.py)")


def _value(text, number):
    """`text`, an assignment's right-hand side, without its trailing comment.
    Refuses a value that does not end on this line or is an inline table."""
    quote = None
    depth = 0
    offset = 0
    while offset < len(text):
        char = text[offset]
        if quote is None:
            if char == "#":
                break
            if text.startswith('"""', offset) or text.startswith("'''", offset):
                _refuse(number, "a multi-line string")
            if char in "\"'":
                quote = char
            elif char == "{":
                _refuse(number, "an inline table")
            elif char == "[":
                depth += 1
            elif char == "]":
                depth -= 1
                if depth < 0:
                    _refuse(number, "an unbalanced array")
        elif quote == '"' and char == "\\":
            offset += 1
        elif char == quote:
            quote = None
        offset += 1
    if quote is not None:
        _refuse(number, "an unterminated string")
    if depth:
        _refuse(number, "an array that does not end on its line")
    value = text[:offset].rstrip(" \t")
    if not value:
        _refuse(number, "a key without a value")
    return value


def read(config):
    """Every setting of `config`, as {(section, key): (line number, value
    text without its comment)}, with "" for the top of the file and `a.b`
    for `[a.b]`. Raises SystemExit, naming
    the line, at anything outside the subset the module describes."""
    section = ""
    sections = {""}
    values = {}
    # TOML ends a line only at LF or CRLF. str.splitlines would also split
    # at characters a TOML comment or string may hold, such as U+2028, and
    # read what follows as a setting the node does not have. Read the file
    # with newline="" (`read_file`) so that a lone CR reaches the check.
    for number, line in enumerate(config.split("\n"), 1):
        line = line.removesuffix("\r")
        if _CONTROL.search(line):
            _refuse(number, "a control character, which TOML takes in no comment or value")
        stripped = line.strip(" \t")
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("["):
            header = _HEADER.fullmatch(stripped)
            if not header:
                _refuse(number, "a table header that is not plain names in single brackets")
            section = re.sub(r"[ \t]", "", header.group(1))
            if section in sections:
                _refuse(number, f"[{section}] is opened twice")
            sections.add(section)
            continue
        assignment = _ASSIGNMENT.fullmatch(stripped)
        if not assignment:
            _refuse(number, "a quoted, escaped or dotted key, or no `key = value`")
        key = assignment.group(1)
        if (section, key) in values:
            _refuse(number, f"{key} is set twice")
        values[(section, key)] = (number, _value(assignment.group(2), number))
    return values


def read_file(path):
    """The text of the config at `path`, its line ends as they are."""
    with open(path, encoding="utf-8", newline="") as file:
        return file.read()


def _where(section, key):
    return f"{key} in [{section}]" if section else f"{key} at the top of the node config"


def setting(config, section, key):
    """The quoted value of `key` in `[section]` ("" for the top of the file),
    None when it is not set there. Raises SystemExit when the config is not
    in the subset `read` takes, or the key is set but not as one plainly
    quoted string."""
    found = read(config).get((section, key))
    if found is None:
        return None
    string = _STRING.fullmatch(found[1])
    if not string:
        raise SystemExit(f"cannot read {_where(section, key)} (line {found[0]}); "
                         "set it as a plainly quoted string, without escapes")
    return string.group(1)


def integer(config, section, key):
    """The value of `key` in `[section]` as an integer, None when it is not
    set there. Raises SystemExit when the config is not in the subset `read`
    takes, or the key is set but not as a plain non-negative decimal integer
    (no sign, underscores, leading zeros, other base or quotes) that fits
    the node's u32."""
    found = read(config).get((section, key))
    if found is None:
        return None
    if not _INTEGER.fullmatch(found[1]) or int(found[1]) > U32_MAX:
        raise SystemExit(f"cannot read {_where(section, key)} (line {found[0]}); "
                         f"set it as a plain decimal integer from 0 to {U32_MAX}")
    return int(found[1])


def boolean(config, section, key):
    """The value of `key` in `[section]` as a bool, None when it is not set
    there. Raises SystemExit when the config is not in the subset `read`
    takes, or the key is set but not as a bare `true` or `false`."""
    found = read(config).get((section, key))
    if found is None:
        return None
    if found[1] not in ("true", "false"):
        raise SystemExit(f"cannot read {_where(section, key)} (line {found[0]}); "
                         "set it as true or false")
    return found[1] == "true"


def _is_x_only_key(text):
    """Whether `text` is an x-only secp256k1 public key as the node parses
    one (`XOnlyPublicKey`): 32 bytes of hex that are the x coordinate of a
    point on the curve y^2 = x^3 + 7. Most of the 64-digit strings that are
    not keys fail here, as they do in the node at startup: x must be below
    the field prime and x^3 + 7 must have a square root (Euler's criterion;
    no point has y = 0)."""
    if not _KEY.fullmatch(text):
        return False
    x = int(text, 16)
    return x < _FIELD and pow((pow(x, 3, _FIELD) + 7) % _FIELD, (_FIELD - 1) // 2, _FIELD) == 1


def _service_key(config):
    """The validator's service key `[validator] service_key` pins,
    lower-cased. Unset, or anything but 49 bytes of hex (a placeholder among
    them), stops the build: the app could pin no key its node signs with."""
    service_key = setting(config, "validator", "service_key")
    if service_key is None:
        raise SystemExit("[validator] service_key is not set in the node config; the app cannot "
                         "pin a validator key the build does not know")
    if _SERVICE_KEY.fullmatch(service_key):
        return service_key.lower()
    raise SystemExit("[validator] service_key in the node config is not a service key: fill it "
                     "with the 49 bytes (98 hex digits) `shielded_csv node keygen` printed")


def _public_key(config, section):
    """The key `[section] pubkey` pins, lower-cased. Unset, or anything but
    a key the node would take (`_is_x_only_key`), stops the build: the node
    then pins a key the build cannot know, or does not start."""
    pubkey = setting(config, section, "pubkey")
    if pubkey is None:
        raise SystemExit(f"[{section}] pubkey is not set in the node config; "
                         f"the app cannot pin a {section} key the build does not know")
    if _is_x_only_key(pubkey):
        return pubkey.lower()
    raise SystemExit(f"[{section}] pubkey in the node config is not a public key")


def _marker(config):
    """The node's DA marker, "" when unset. One the node would refuse at
    startup stops the build: an empty string or an even number of hex
    digits, at most 64. The case is kept: the network identity hashes the
    marker as configured."""
    marker = setting(config, "", "marker") or ""
    if _MARKER.fullmatch(marker):
        return marker
    raise SystemExit("marker in the node config is not a DA marker the node runs under: "
                     "it takes an even number of hex digits, at most 64, or none")


def app_settings(config):
    """The network.json values `config` decides: {key: value}, where a value
    of None means the key is removed.

    - The node's DA marker, "" when unset (`_marker`); the build fails on
      one the node refuses at startup.
    - `uniqueness_window`, `max_anchor_age`: the node's, its own defaults
      (DEFAULT_UNIQUENESS_WINDOW, DEFAULT_MAX_ANCHOR_AGE) when unset; the
      build fails unless 1 <= max_anchor_age <= uniqueness_window, as the
      node does.
    - `nonce`: the network nonce (64 hex digits), absent when unset, which
      the node and the wallet then take as the zero nonce.
    - `morps_key`: MORPS's family key (64 hex digits) when the network's
      account proofs are MORPS's, absent for Mock's. The site then serves
      the key directory file at /morps-keys.bin.
    - `sequencing`: "validator" under validator sequencing; under L1
      sequencing (also the node's default) the key is absent, as in the
      checked-in local network.json.
    - `validator`: the `[validator] service_key` (`_service_key`), required
      and 98 hex digits: the validator's one key, which the wallet pins to
      verify signed roots in either mode, and under validator sequencing
      receipts and blocks. The identity includes it only under validator
      sequencing. A placeholder stops the build.
    - `publisher_key`: under L1 sequencing the `[publisher]` pubkey, required
      in the same way. Under validator sequencing the validator is the
      publisher, so the key is absent; a `[publisher] pubkey` stops the
      build, since it names no key there.

    With the consensus version these are the network identity the wallet
    derives, creates accounts under and checks every signed root under: an
    app built with another value of any of them takes none of its node's
    roots.
    """
    values = {"marker": _marker(config)}
    window = integer(config, "", "uniqueness_window")
    age = integer(config, "", "max_anchor_age")
    window = DEFAULT_UNIQUENESS_WINDOW if window is None else window
    age = DEFAULT_MAX_ANCHOR_AGE if age is None else age
    if not 1 <= age <= window:
        raise SystemExit(f"max_anchor_age {age} and uniqueness_window {window} are not a network "
                         "the node runs: it needs 1 <= max_anchor_age <= uniqueness_window")
    values["uniqueness_window"] = window
    values["max_anchor_age"] = age
    nonce = setting(config, "", "nonce")
    if nonce is not None and not _KEY.fullmatch(nonce):
        raise SystemExit("nonce in the node config is not 32 bytes of hex")
    values["nonce"] = None if nonce is None else nonce.lower()
    morps_key = setting(config, "", "morps_key")
    if morps_key is not None and not _KEY.fullmatch(morps_key):
        raise SystemExit("morps_key in the node config is not 32 bytes of hex")
    values["morps_key"] = None if morps_key is None else morps_key.lower()
    sequencing = setting(config, "", "sequencing")
    if sequencing not in (None, "l1", "validator"):
        raise SystemExit('sequencing in the node config must be "l1" or "validator"')
    values["sequencing"] = "validator" if sequencing == "validator" else None
    values["validator"] = _service_key(config)
    if sequencing == "validator":
        if setting(config, "publisher", "pubkey") is not None:
            raise SystemExit("[publisher] pubkey is set in the node config, but under validator "
                             "sequencing the validator's service key is the publisher: leave it "
                             "unset")
        values["publisher_key"] = None
    else:
        values["publisher_key"] = _public_key(config, "publisher")
    return values


def apply(network, values):
    """Write `values` (from `app_settings`) into `network`."""
    for key, value in values.items():
        if value is None:
            network.pop(key, None)
        else:
            network[key] = value
