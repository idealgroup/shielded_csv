"""Read-only check of active-chain transactions and private LND settlement data."""
import hashlib
import json
from decimal import Decimal
from pathlib import Path
import re
import subprocess
import sys

from render import require


def core(*args):
    output = subprocess.run(["bitcoin-cli", "-conf=/etc/bitcoin/bitcoin.conf",
                             "-datadir=/var/lib/bitcoind", *map(str, args)],
                            capture_output=True, check=True, timeout=30).stdout.decode().strip()
    return output if args[0] == "getblockhash" else json.loads(output, parse_float=Decimal)


def digest(text):
    require(re.fullmatch("[0-9a-f]{64}", text), "invalid digest")
    return text


def verify(plan, evidence, payment, rpc=core):
    require(plan["mode"] == "rehearsal" and plan["bitcoin_budget_sats"] == 2000
            and plan["lightning_budget_sats"] == 110, "expected bounded rehearsal")
    info = rpc("getblockchaininfo")
    require(info["chain"] == "main" and info["initialblockdownload"] is False, "Core not ready")
    require(re.fullmatch("[0-9a-f]{40}", evidence["release_sha"]) and evidence["network_id"] == digest(plan["network_id"]),
            "missing release or network binding")
    blocks = {}

    def confirmed(name):
        ref = evidence[name]
        txid = digest(ref["txid"])
        height = ref["height"]
        require(type(height) is int and height > 0, "invalid height")
        block = digest(rpc("getblockhash", height))
        blocks[name] = (height, block)
        tx = rpc("getrawtransaction", txid, "true", block)
        require(tx["in_active_chain"] is True and tx["txid"] == txid and tx["blockhash"] == block
                and tx["confirmations"] >= 1, "missing active-chain confirmation")
        return tx

    reveal = confirmed("reveal")
    spend = confirmed("payout")
    require(reveal["txid"] != spend["txid"] and any(
        vin.get("txid") == digest(evidence["commit"]) and len(vin.get("txinwitness", [])) >= 2
        for vin in reveal["vin"]), "wrong witness transaction")
    outputs = spend["vout"]
    script = plan["script"]
    require(re.fullmatch(r"0014[0-9a-f]{40}|(?:0020|5120)[0-9a-f]{64}", script)
            and outputs[0]["scriptPubKey"]["hex"] == script
            and outputs[1]["scriptPubKey"]["hex"] == "6a20" + digest(evidence["withdrawal"]),
            "wrong payout destination or commitment")
    paid = Decimal(outputs[0]["value"]) * 100_000_000
    require(0 < paid < 2000 and paid == evidence["received_sats"], "unexpected amount received")
    require(payment["status"] == "SUCCEEDED" and payment["payment_hash"] == digest(plan["payment_hash"])
            and hashlib.sha256(bytes.fromhex(digest(payment["payment_preimage"]))).hexdigest() == payment["payment_hash"]
            and int(payment["value_msat"]) == 100_000 and 0 <= int(payment["fee_msat"]) <= 10_000,
            "Lightning payment mismatch")
    for height, block in blocks.values():
        require(rpc("getblockhash", height) == block, "chain changed during verification")


if __name__ == "__main__":
    try:
        plan, evidence = (json.loads(Path(name).read_text()) for name in sys.argv[1:])
        verify(plan, evidence, json.load(sys.stdin))
    except (KeyError, IndexError, OSError, TypeError, ValueError, ArithmeticError, subprocess.SubprocessError):
        raise SystemExit("Incomplete or mismatched evidence. Hold launch and inspect locally.") from None
    print("Confirmed reveal and payout, matching Lightning settlement. Verify ledger and recipient independently.")
