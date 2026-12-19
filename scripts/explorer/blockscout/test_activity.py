import io
import json
import os
from unittest import TestCase
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

import check_activity as activity


PAYER = "0x" + "11" * 20
SENDER = "0x" + "22" * 20
RECIPIENT = "0x" + "33" * 20
TX = "0x" + "44" * 32
BLOCK = "0x" + "55" * 32
WEI = "1000000000000000001"


class FrameDiscoveryTests(TestCase):
    def setUp(self):
        inclusion = dict(blockNumber="0x4", blockHash=BLOCK, transactionIndex="0x0")
        self.tx = dict(inclusion, hash=TX, type="0x6", value="0x0", to=None, **{"from": PAYER})
        self.move = {"logIndex": "1", "from": SENDER, "to": RECIPIENT, "value": WEI}
        self.row = {**self.tx, "to": "", "value": "0", "type": "6", "txreceipt_status": "1",
                    "blockNumber": "4", "isError": "0", "nativeTransfers": [self.move]}
        topics = [activity.TRANSFER] + ["0x" + "00" * 12 + a[2:] for a in (SENDER, RECIPIENT)]
        self.event = dict(inclusion, transactionHash=TX, logIndex="0x1", address=activity.EMITTER,
                          topics=topics, data=f"0x{int(WEI):064x}", removed=False)
        token = dict(self.event, logIndex="0x0", address=PAYER)
        self.receipt = dict(inclusion, transactionHash=TX, status="0x1", logs=[token, self.event])
        self.row.update(transactionIndex="0", input="0x", contractAddress="")
        self.tx.update(chainId=hex(5757), input="0x", frameProfile="eip8141", raw="0x0600",
                       frames=[dict(mode="0x2", target=SENDER), dict(mode="0x2", target=PAYER)])
        self.row["to"] = SENDER
        self.receipt.update(type="0x6", to=None, **{"from": PAYER},
                            frameReceipts=[dict(status="0x1", logs=[entry.copy()]) for entry in self.receipt["logs"]])
        self.blocks = {"finalized": {"number": "0x5"},
                       "0x4": {"number": "0x4", "hash": BLOCK, "transactions": [TX]}}
        rpc = {("eth_getTransactionByHash", TX): self.tx,
               ("eth_getTransactionReceipt", TX): self.receipt}
        self.enterContext(patch.object(activity.check, "rpc", side_effect=lambda *args: rpc[args]))
        self.enterContext(patch.object(activity.check, "block", side_effect=self.blocks.__getitem__))

    def test_address_only(self):
        self.enterContext(patch.dict(os.environ, ZKSYS_HOST="explorer.example.invalid"))
        data = json.dumps(dict(status="1", result=[self.row])).encode()
        with patch.object(activity, "urlopen", return_value=io.BytesIO(data)) as get:
            rows = activity.history(RECIPIENT)
        get.assert_called_once()
        url = urlsplit(get.call_args.args[0])
        self.assertEqual(url.path, "/api")
        self.assertEqual(parse_qs(url.query), dict(module=["account"], action=["txlist"],
                         address=[RECIPIENT], frame_transfers=["1"], frame_candidates=["1"], sort=["desc"], page=["1"], offset=["30"]))
        self.assertEqual(activity.find_payment(rows, RECIPIENT, WEI),
                         dict(hash=TX, blockHash=BLOCK, blockNumber=4, logIndex=1, recipient=RECIPIENT, wei=WEI))

    def retained(self):
        self.tx["value"] = "0x63"
        self.tx["frames"].append(dict(mode="0x2", target=PAYER))
        self.row.update(isError="1", txreceipt_status="0", nativeTransfers=[], nativeTransferCandidates=[self.move],
                        value="99")
        self.receipt["status"] = "0x0"
        self.receipt["frameReceipts"].append(dict(status="0x0", logs=[]))

    def test_retained_only_when_requested(self):
        self.retained()
        with self.assertRaises(SystemExit):
            activity.find_payment([self.row], RECIPIENT, WEI)
        result = activity.find_payment([self.row], RECIPIENT, WEI, retained=True)
        self.assertEqual(result, dict(hash=TX, blockHash=BLOCK, blockNumber=4, logIndex=1,
                                      recipient=RECIPIENT, wei=WEI, retained=True))

    def test_retained_requires_exact_frame_projection(self):
        self.retained()
        token, success, failure = self.receipt["frameReceipts"]
        for subject, change in (
            (self.tx, dict(chainId=hex(57057))), (self.tx, dict(frameProfile="legacy")),
            (self.tx, dict(input="0xff")), (self.tx, dict(to=RECIPIENT)),
            (self.row, dict(to="")), (self.row, dict(transactionIndex="1")),
            (self.row, dict(value="100")), (self.row, dict(nativeTransfers=[self.move])),
            (self.row, dict(txreceipt_status="1")), (self.row, dict(nativeTransferCandidates=[])),
            (self.tx["frames"][0], dict(target=RECIPIENT)),
            (self.receipt, dict(status="0x1")), (self.receipt, dict(transactionIndex="0x2")),
            (self.receipt, dict(frameReceipts=[])), (self.receipt, dict(frameReceipts=[success])),
            (self.receipt, dict(frameReceipts=[success, token, failure])),
            (self.tx, dict(raw="0x0200")), (self.tx, dict(v="0x0")),
            (self.receipt, {"from": RECIPIENT}), (self.receipt, dict(to=SENDER)),
            (failure, dict(logs=[self.event])), (failure, dict(status="0x1")),
            (success, dict(logs=[])), (success["logs"][0], dict(address=PAYER)),
            (success["logs"][0], dict(logIndex="0x2")), (self.event, dict(removed=True)),
            (self.blocks["0x4"], dict(transactions=[BLOCK, TX])),
        ):
            with self.subTest(change=change), patch.dict(subject, change), self.assertRaises(SystemExit):
                activity.find_payment([self.row], RECIPIENT, WEI, retained=True)

    def test_multiple_external_targets_stay_unprojected(self):
        self.tx["frames"][1]["target"] = "0x" + "aa" * 20
        self.row["to"] = ""
        self.assertEqual(activity.find_payment([self.row], RECIPIENT, WEI)["hash"], TX)

    def test_consistent_but_wrong_log_positions(self):
        for bad in ("0x0", "0x3"):
            self.event["logIndex"] = self.receipt["frameReceipts"][1]["logs"][0]["logIndex"] = bad
            self.move["logIndex"] = str(int(bad, 16))
            with self.assertRaises(SystemExit):
                activity.find_payment([self.row], RECIPIENT, WEI)

    def test_profile_before_lookup(self):
        env = dict(RECIPIENT=RECIPIENT, AMOUNT_WEI=WEI, ZKSYS_CHAIN="5757",
                   ZKSYS_PUBLIC_RPC="https://rpc.example.invalid",
                   ZKSYS_GENESIS_HASH=TX, ZKSYS_GENESIS_ROOT=BLOCK,
                   ZKSYS_CHECKPOINT_HEIGHT="4", ZKSYS_CHECKPOINT_HASH=BLOCK)
        with patch.dict(os.environ, env, clear=True), patch.object(activity.check, "main") as verify, \
                patch.object(activity, "history", return_value=[self.row]) as get, \
                patch("sys.stdout", new_callable=io.StringIO) as output:
            verify.side_effect = SystemExit("Wrong zkSYS chain ID")
            with self.assertRaisesRegex(SystemExit, "Wrong zkSYS chain ID"):
                activity.main()
            get.assert_not_called()
            self.assertEqual(os.environ["RPC"], env["ZKSYS_PUBLIC_RPC"])
            self.assertEqual(os.environ["CHECKPOINT_HASH"], BLOCK)
            verify.side_effect = None
            activity.main()
            get.assert_called_once_with(RECIPIENT)
            self.assertEqual(json.loads(output.getvalue())["hash"], TX)

    def test_missing_or_duplicate(self):
        for rows in ([], [dict(self.row, nativeTransfers=[])], [self.row, self.row],
                     [self.row, dict(self.row, nativeTransfers=[])],
                     [dict(self.row, nativeTransfers=[self.move, self.move])]):
            with self.assertRaises(SystemExit):
                activity.find_payment(rows, RECIPIENT, WEI)

    def test_requires_canonical_native_receipt(self):
        for subject, change in (
            (self.blocks["finalized"], dict(number="0x3")),
            (self.blocks["0x4"], dict(hash=TX)),
            (self.blocks["0x4"], dict(transactions=[])),
            (self.tx, dict(to=RECIPIENT)),
            (self.tx, dict(type="0x2")),
            (self.row, dict(to=RECIPIENT)),
            (self.row, dict(value="1")),
            (self.move, dict(logIndex="20")),
            (self.move, {"from": PAYER}),
            (self.receipt, dict(status="0x0")),
            (self.receipt, dict(blockHash=TX)),
            (self.event, dict(removed=True)),
            (self.event, dict(transactionHash=BLOCK)),
            (self.event, dict(data="0x" + "00" * 32)),
            (self.event, dict(address=PAYER)),
        ):
            with self.subTest(change=change), patch.dict(subject, change), self.assertRaises(SystemExit):
                activity.find_payment([self.row], RECIPIENT, WEI)
