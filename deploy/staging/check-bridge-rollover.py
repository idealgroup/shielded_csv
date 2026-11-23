#!/usr/bin/env python3
"""Guard the staging deploy against switching bridge stores with payouts open.

A build that changes the bridge's store format gets a new `[bridge] data_dir`
(the node refuses another format's store). The new store knows nothing of the
old one, and both pay from the same payout key, so a payout the old store
signed and has not seen final could lose its inputs to a payout of the new
store, and one it recorded and has not signed would never be paid. This
script says whether the installed store may be left behind:

    check-bridge-rollover.py INSTALLED_CONFIG STAGED_CONFIG [--esplora URL]
    check-bridge-rollover.py --switches INSTALLED_CONFIG STAGED_CONFIG

With `--switches` it only compares the two configs and reads no store: status
0 if the installed config names a bridge store and the staged one names
another, 3 if not, and any other status is a failure the caller stops on.
The caller stops the node on 0, so that the store cannot
change, before the full check reads it. Without `--switches`, status 0 means
the deploy may go on: no store is left behind, or every claim in it is
reconciled. Status 1 lists what is open, or says why the store could not be
inspected: a log that does not read as the bridge replays it, or a chain that
does not answer, stops the deploy like an open payout. The caller starts the
node again on failure, so the old store keeps settling.

A claim is reconciled when it expired or was rejected, was paid over
Lightning, or was paid on-chain by a signed transaction with at least six
confirmations, the depth past which the bridge itself stops rechecking a
payout. Open are: a claim acknowledged and not yet settled, which the next
settlement pass may pay (a replacement claim counts as a fresh
acknowledgement, as in the bridge's own replay); a claim recorded as paid
on-chain with no signed transaction; a signed transaction below that depth or
unknown to the chain; and a Lightning payment still pending.

Two kinds of payout can stay open for ever and need an operator: a Lightning
payment the bridge has given up on, and a signed transaction whose inputs
another confirmed transaction spent. An operator who has settled one outside
the bridge records it in `rollover-reconciled` beside the log, one line per
claim: the withdrawal key in hex, then a note saying how it was settled. The
guard takes such a line only where it can see that the bridge will never make
the original payment itself, since a refused deploy starts the old bridge
again:

- for a Lightning payment, only when the last reason the bridge logged for it
  is one of the two it never pays after: the invoice expired unpaid, or it was
  already paid outside the withdrawal. A payment still payable or in flight
  stays open whatever the file says;
- for a signed transaction, only when the chain shows it conflicted: it is
  not confirmed, and one of its inputs is spent by another transaction at
  least six confirmations deep.

It prints each line it relied on, and refuses a file naming a key in any
other state, so a stale or mistyped file cannot wave anything else through.

The configs are read by the deploy's own strict reader (`node_config.py`), so
a setting written in a form it does not take stops the deploy and is never
read as "no bridge store".

The log is read as data: only the event, key, state and transaction fields.
"""
import hashlib
import json
import pathlib
import re
import sys
import urllib.error
import urllib.request

# Beside this script on the host, one directory up in the repository.
HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import node_config  # noqa: E402

LOG_FILE = 'withdrawals.jsonl'
RECONCILED_FILE = 'rollover-reconciled'
FINAL_DEPTH = 6
# The status of `--switches` when no store is left behind: one a failure of
# the script itself cannot be mistaken for.
NO_SWITCH = 3
MUTINYNET_ESPLORA = 'https://mutinynet.com/api'
HEX = re.compile(r'[0-9a-f]+\Z')
STATES = {'acknowledged', 'lightning_pending', 'paid', 'expired', 'rejected'}
# The reasons the bridge logs for a pending Lightning payment it will never
# make (crates/node/src/bridge.rs, `settle_lightning`): each pass that finds
# one of these logs it and moves on without paying.
TERMINAL_LIGHTNING = {
    'Lightning invoice expired unpaid; funds remain in this claim and need operator recovery',
    'invoice was already paid outside this withdrawal; manual recovery required',
}


def bridge_data_dir(config):
    """`[bridge] data_dir` of a node config: None when there is no config (a
    first install) or it sets none. Raises SystemExit when the config is not
    one the deploy's reader takes."""
    try:
        text = node_config.read_file(config)
    except FileNotFoundError:
        return None
    return node_config.setting(text, 'bridge', 'data_dir')


def varint(data, at):
    first = data[at]
    if first < 0xfd:
        return first, at + 1
    width = {0xfd: 2, 0xfe: 4, 0xff: 8}[first]
    return int.from_bytes(data[at + 1:at + 1 + width], 'little'), at + 1 + width


def decode(raw):
    """The txid and the outpoints spent by a consensus-encoded transaction.
    The txid is the double SHA-256 of the encoding without its witness,
    byte-reversed, hex."""
    segwit = raw[4] == 0 and raw[5] == 1
    at = body = 6 if segwit else 4
    spent = []
    inputs, at = varint(raw, at)
    for _ in range(inputs):
        spent.append((raw[at:at + 32][::-1].hex(), int.from_bytes(raw[at + 32:at + 36], 'little')))
        at += 36
        script, at = varint(raw, at)
        at += script + 4
    outputs, at = varint(raw, at)
    for _ in range(outputs):
        at += 8
        script, at = varint(raw, at)
        at += script
    if not spent or at + 4 > len(raw):
        raise ValueError('truncated transaction')
    stripped = raw[:4] + raw[body:at] + raw[-4:]
    return hashlib.sha256(hashlib.sha256(stripped).digest()).digest()[::-1].hex(), spent


def read_store(directory):
    """The claims of a bridge store by key, `{state, lightning, transaction}`,
    replayed as the bridge replays its log. A missing log is an empty store;
    anything that does not replay ends the check."""
    claims = {}
    path = pathlib.Path(directory) / LOG_FILE
    try:
        text = path.read_text()
    except FileNotFoundError:
        return claims
    except (OSError, ValueError) as error:
        raise SystemExit(f'{path}: cannot be read: {error}')
    lines = text.split('\n')
    # An unterminated final record is a torn write, which the bridge
    # truncates when it starts; every terminated record must replay.
    lines.pop()
    for number, line in enumerate(lines, 1):
        def refuse(why):
            raise SystemExit(f'{path}:{number}: {why}')
        try:
            entry = json.loads(line)
            key = entry['key']
            event = entry['event']
        except (ValueError, KeyError, TypeError):
            refuse('not a bridge log record')
        if not isinstance(key, str):
            refuse('not a bridge log record')
        if event == 'claimed':
            # A replacement of a held claim is acknowledged anew.
            if claims.get(key, {}).get('state') == 'paid':
                refuse('replacement of a paid claim')
            claims[key] = {'state': 'acknowledged', 'lightning': False, 'transaction': None,
                           'reason': None}
            continue
        claim = claims.get(key)
        if claim is None:
            refuse('a record of an unknown claim')
        if event == 'settled':
            state = entry.get('state')
            if state not in STATES:
                refuse('an unknown claim state')
            claim['state'] = state
            payout = entry.get('payout') or {}
            claim['lightning'] = bool(payout.get('lightning'))
            claim['reason'] = entry.get('reason')
        elif event == 'signed':
            if claim['state'] != 'paid' or claim['transaction'] is not None:
                refuse('a payout of an unpaid or already signed claim')
            claim['transaction'] = entry.get('transaction')
        elif event != 'lightning_attempt':
            refuse('an unknown event')
    return claims


def read_reconciled(directory):
    """The keys an operator recorded as settled outside the bridge."""
    path = pathlib.Path(directory) / RECONCILED_FILE
    try:
        lines = path.read_text().splitlines()
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as error:
        raise SystemExit(f'{path}: cannot be read: {error}')
    keys = {}
    for number, line in enumerate(lines, 1):
        if not line.strip() or line.lstrip().startswith('#'):
            continue
        key, _, note = line.strip().partition(' ')
        if not re.fullmatch(r'[0-9a-f]{64}', key) or not note.strip():
            raise SystemExit(f'{path}:{number}: expected a withdrawal key in hex and a note')
        keys[key] = note.strip()
    return keys


def get_json(url):
    with urllib.request.urlopen(url, timeout=20) as response:
        return json.loads(response.read(1 << 20))


def confirmations_of(status, tip):
    """Confirmations an esplora status object states, 0 when unconfirmed."""
    if not status.get('confirmed'):
        return 0
    return tip - int(status['block_height']) + 1


def depth(esplora, transaction_id, tip):
    """Confirmations of a transaction, 0 in the mempool, None if unknown."""
    try:
        status = get_json(f'{esplora}/tx/{transaction_id}/status')
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise
    return confirmations_of(status, tip)


def conflicted(esplora, transaction_id, spent, tip):
    """Whether another transaction, final on the chain, spent an input of
    this one: the payout can then never confirm."""
    for previous, vout in spent:
        try:
            outspend = get_json(f'{esplora}/tx/{previous}/outspend/{vout}')
        except urllib.error.HTTPError as error:
            if error.code == 404:
                continue
            raise
        if (outspend.get('spent') and outspend.get('txid') != transaction_id
                and confirmations_of(outspend.get('status') or {}, tip) >= FINAL_DEPTH):
            return True
    return False


def open_payouts(claims, reconciled, esplora):
    """Every claim of `claims` that is not reconciled, as lines of text."""
    found = []
    signed = []
    used = set()

    def by_operator(key, what):
        used.add(key)
        print(f'{key}: {what} taken as settled by the operator: {reconciled[key]}')

    for key, claim in sorted(claims.items()):
        if claim['transaction'] is not None:
            signed.append((key, claim['transaction']))
        elif claim['state'] == 'acknowledged':
            found.append(f'{key}: acknowledged, not yet settled')
        elif claim['state'] == 'lightning_pending':
            if key not in reconciled:
                found.append(f'{key}: Lightning payment pending')
            elif claim['reason'] in TERMINAL_LIGHTNING:
                by_operator(key, 'pending Lightning payment the bridge will not make')
            else:
                used.add(key)
                found.append(f'{key}: recorded in {RECONCILED_FILE}, but the bridge may still '
                             'make this Lightning payment: it has not logged the invoice as '
                             'expired unpaid or paid elsewhere')
        elif claim['state'] == 'paid' and not claim['lightning']:
            found.append(f'{key}: recorded as paid, no signed transaction')
    if signed:
        tip = int(get_json(f'{esplora}/blocks/tip/height'))
        for key, transaction in signed:
            if not isinstance(transaction, str) or not HEX.match(transaction):
                found.append(f'{key}: signed transaction is not hex')
                continue
            try:
                transaction_id, spent = decode(bytes.fromhex(transaction))
            except (ValueError, IndexError, KeyError):
                found.append(f'{key}: signed transaction does not decode')
                continue
            confirmations = depth(esplora, transaction_id, tip)
            if confirmations is not None and confirmations >= FINAL_DEPTH:
                continue
            if key in reconciled:
                used.add(key)
                if not confirmations and conflicted(esplora, transaction_id, spent, tip):
                    by_operator(key, f'payout {transaction_id}, conflicted on the chain,')
                else:
                    found.append(f'{key}: recorded in {RECONCILED_FILE}, but the chain does not '
                                 f'show signed transaction {transaction_id} conflicted: none of '
                                 f'its inputs is spent by another transaction {FINAL_DEPTH} '
                                 'confirmations deep')
            elif confirmations is None:
                found.append(f'{key}: signed transaction {transaction_id} is unknown to the chain')
            else:
                found.append(f'{key}: signed transaction {transaction_id} has '
                             f'{confirmations} of {FINAL_DEPTH} confirmations')
    for key in sorted(set(reconciled) - used):
        found.append(f'{key}: recorded in {RECONCILED_FILE}, but it is not a pending Lightning '
                     'payment or an unconfirmed signed payout of this store')
    return found


def main(arguments):
    switches = '--switches' in arguments
    esplora = MUTINYNET_ESPLORA
    if '--esplora' in arguments:
        esplora = arguments[arguments.index('--esplora') + 1].rstrip('/')
        del arguments[arguments.index('--esplora'):arguments.index('--esplora') + 2]
    paths = [argument for argument in arguments if argument != '--switches']
    if len(paths) != 2:
        raise SystemExit(__doc__)
    installed, staged = (bridge_data_dir(path) for path in paths)
    if installed is None or installed == staged:
        return NO_SWITCH if switches else 0
    if switches:
        return 0
    claims = read_store(installed)
    reconciled = read_reconciled(installed)
    try:
        found = open_payouts(claims, reconciled, esplora)
    except (OSError, ValueError, KeyError) as error:
        print(f'cannot check the payouts of {installed} against {esplora}: {error}',
              file=sys.stderr)
        return 1
    if found:
        print(f'the bridge store {installed} has claims that are not reconciled; '
              f'the deploy would switch to {staged}:', file=sys.stderr)
        for line in found:
            print(f'  {line}', file=sys.stderr)
        return 1
    print(f'bridge store {installed}: {len(claims)} claims, all reconciled')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
