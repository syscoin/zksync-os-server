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
        inclusion = dict(blockNumber="0x4", blockHash=BLOCK)
        self.tx = dict(inclusion, hash=TX, type="0x6", value="0x0", to=None, **{"from": PAYER})
        self.move = {"logIndex": "19", "from": SENDER, "to": RECIPIENT, "value": WEI}
        self.row = {**self.tx, "to": "", "value": "0", "type": "6", "txreceipt_status": "1",
                    "blockNumber": "4", "isError": "0", "nativeTransfers": [self.move]}
        topics = [activity.TRANSFER] + ["0x" + "00" * 12 + a[2:] for a in (SENDER, RECIPIENT)]
        self.event = dict(inclusion, transactionHash=TX, logIndex="0x13", address=activity.EMITTER,
                          topics=topics, data=f"0x{int(WEI):064x}", removed=False)
        token = dict(self.event, logIndex="0x14", address=PAYER)
        self.receipt = dict(inclusion, transactionHash=TX, status="0x1", logs=[token, self.event])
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
                         address=[RECIPIENT], frame_transfers=["1"], sort=["desc"], page=["1"], offset=["30"]))
        self.assertEqual(activity.find_payment(rows, RECIPIENT, WEI),
                         dict(hash=TX, blockHash=BLOCK, blockNumber=4, logIndex=19, recipient=RECIPIENT, wei=WEI))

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
