"""Read-only post-indexing check for a finalized native Frame payment."""
import json
import os
import re
import sys
from urllib.parse import urlencode
from urllib.request import urlopen

import check

EMITTER = "0xfffffffffffffffffffffffffffffffffffffffe"
TRANSFER = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def history(address):
    # Match Pali's first page. Do not look up a known hash or search token history.
    query = urlencode(dict(module="account", action="txlist", address=address,
                           frame_transfers=1, frame_candidates=1, sort="desc", page=1, offset=30))
    with urlopen(f"https://{os.environ['ZKSYS_HOST']}/api?{query}", timeout=15) as response:
        payload = response.read(256 * 1024 + 1)
    require(len(payload) <= 256 * 1024, "First page exceeds the mobile history limit")
    page = json.loads(payload)
    require(page.get("status") == "1" and isinstance(page.get("result"), list),
            "Explorer returned no account history")
    return page["result"]


def check_frames(row, block, tx, receipt, recipient, retained):
    # The RPC leaves "to" null. Blockscout indexes the distinct external SENDER
    # target when there is only one, even if the envelope ultimately failed.
    calls, outcomes = tx.get("frames"), receipt.get("frameReceipts")
    require(tx.get("frameProfile") == "eip8141" and tx.get("chainId") == hex(5757)
            and tx.get("input") == row.get("input") == "0x" and tx["to"] is None
            and not row.get("contractAddress") and (not retained or row.get("nativeTransfers") == [])
            and re.fullmatch(r"0x06(?:[0-9a-fA-F]{2})+", tx.get("raw", ""))
            and not any(k in tx for k in ("signature", "r", "s", "v", "yParity"))
            and receipt["to"] is None and receipt["from"].lower() == tx["from"].lower()
            and receipt.get("type") == "0x6" and isinstance(calls, list) and isinstance(outcomes, list)
            and 0 < len(calls) == len(outcomes) <= 64, "Expected a 5757 Frame with individual outcomes")
    targets = {call["target"].lower() for call in calls if call["mode"] == "0x2"
               and call.get("target") and call["target"].lower() != tx["from"].lower()}
    projected = next(iter(targets)) if len(targets) == 1 else ""
    require(recipient not in targets and (row["to"] or "").lower() == projected, "Wrong Frame target")
    index = int(row["transactionIndex"])
    require(0 <= index < len(block["transactions"]) and block["transactions"][index] == tx["hash"]
            and hex(index) == tx["transactionIndex"] == receipt["transactionIndex"], "Wrong transaction position")

    # An index candidate cannot establish a transfer. Reconstruct the ordered
    # consensus logs from successful frames, including unrelated events.
    logs = []
    failed = False
    for frame in outcomes:
        require(isinstance(frame.get("logs"), list), "Expected a frame log list")
        if frame["status"] == "0x1":
            logs.extend(frame["logs"])
        else:
            require(frame["status"] in ("0x0", "0x2") and not frame["logs"], "Invalid failed frame")
            failed = True
    require(failed == retained and 0 < len(logs) <= 512 and logs == receipt["logs"], "Frame log projection mismatch")
    start = int(logs[0]["logIndex"], 16) if index else 0
    for position, log in enumerate(logs, start):
        require(log["logIndex"] == hex(position), "Wrong receipt log order")
        require(not log.get("removed") and all(log[k] == receipt[k] for k in
                ("transactionHash", "transactionIndex", "blockNumber", "blockHash")), "Misplaced frame log")


def find_payment(rows, recipient, wei, *, retained=False):
    field = "nativeTransferCandidates" if retained else "nativeTransfers"
    matches = [(row, move) for row in rows for move in row.get(field, [])
               if move["to"].lower() == recipient and move["value"] == wei]
    require(len(matches) == 1, "Expected one indexed native payment to this recipient at this amount")
    row, move = matches[0]
    txid = row["hash"].lower()
    require(re.fullmatch("0x[0-9a-f]{64}", txid) and int(txid, 16) and
            sum(r["hash"].lower() == txid for r in rows) == 1, "Invalid or duplicate transaction")
    status = 0 if retained else 1
    require(row["type"] in (6, "6", "0x6") and (retained or row["value"] == "0") and
            row["txreceipt_status"] == str(status) and row["isError"] == str(1 - status), "Wrong Frame outcome")
    payer, target = row["from"].lower(), (row["to"] or "").lower()
    require(recipient not in (payer, target, move["from"].lower()), "Use a log-only recipient")

    height = int(row["blockNumber"])
    require(0 < height <= int(check.block("finalized")["number"], 16), "Payment is not finalized")
    block = check.block(hex(height))
    require(int(block["number"], 16) == height and block["hash"].lower() == row["blockHash"].lower()
            and txid in block["transactions"], "Indexed transaction is not in the canonical block")
    tx = check.rpc("eth_getTransactionByHash", txid)
    receipt = check.rpc("eth_getTransactionReceipt", txid)
    require(tx["hash"] == txid and int(tx["type"], 16) == 6 and int(tx["value"], 16) == int(row["value"])
            and tx["from"].lower() == payer,
            "Wrong outer transaction")
    require(receipt["transactionHash"] == txid and int(receipt["status"], 16) == status
            and receipt["blockHash"] == tx["blockHash"] == block["hash"]
            and int(receipt["blockNumber"], 16) == int(tx["blockNumber"], 16) == height,
            "Receipt does not match indexed inclusion")

    check_frames(row, block, tx, receipt, recipient, retained)

    # ERC-20 uses the same topic. Only the reserved emitter describes native SYS.
    require(re.fullmatch(r"0|[1-9][0-9]{0,15}", str(move["logIndex"])) and
            int(move["logIndex"]) < 2**53, "Invalid explorer log index")
    logs = [entry for entry in receipt["logs"] if int(entry["logIndex"], 16) == int(move["logIndex"])]
    require(len(logs) == 1, "Missing or duplicate receipt position")
    event = logs[0]
    topics = [TRANSFER, "0x" + move["from"][2:].lower().zfill(64), "0x" + recipient[2:].zfill(64)]
    require(re.fullmatch("0x[0-9a-fA-F]{40}", move["from"]) and not event.get("removed")
            and event["transactionHash"] == txid and event["blockHash"] == block["hash"]
            and int(event["blockNumber"], 16) == height and event["address"].lower() == EMITTER
            and [t.lower() for t in event["topics"]] == topics
            and event["data"].lower() == f"0x{int(wei):064x}", "Native receipt log mismatch")
    result = dict(hash=txid, blockHash=block["hash"], blockNumber=height,
                  logIndex=int(move["logIndex"]), recipient=recipient, wei=wei)
    if retained:
        result["retained"] = True
    return result


def main():
    recipient = os.environ["RECIPIENT"].lower()
    wei = os.environ["AMOUNT_WEI"]
    require(re.fullmatch("0x[0-9a-f]{40}", recipient) and int(recipient, 16), "Invalid recipient")
    require(re.fullmatch("[1-9][0-9]{0,77}", wei) and int(wei) < 2**256, "Invalid payment amount")
    require(os.environ["ZKSYS_CHAIN"] == "5757", "Requires the v33 5757 deployment")
    os.environ["CHAIN_ID"] = os.environ["ZKSYS_CHAIN"]
    os.environ["RPC"] = os.environ["ZKSYS_PUBLIC_RPC"]
    for name in ("GENESIS_HASH", "GENESIS_ROOT", "CHECKPOINT_HEIGHT", "CHECKPOINT_HASH"):
        os.environ[name] = os.environ["ZKSYS_" + name]
    case = os.getenv("ACTIVITY_CASE", "success")
    require(case in ("success", "retained"), "Use ACTIVITY_CASE=success or retained")
    check.main()
    print(json.dumps(find_payment(history(recipient), recipient, wei, retained=case == "retained")))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        sys.exit(f"Activity check failed ({type(error).__name__})")
