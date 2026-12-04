"""Relay fault controls must hold the intended retry, not a maintenance post."""
import copy
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "builder-stub.py"
SPEC = importlib.util.spec_from_file_location("builder_stub", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def bundle(*transactions):
    return {"jsonrpc": "2.0", "id": 1, "method": "eth_sendBundle",
            "params": [{"txs": list(transactions), "blockNumber": "0x10",
                        "minTimestamp": 100, "maxTimestamp": 100}]}


class BuilderControlTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="eez-builder-control.")
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.forwarded = []

    def forward(self, request, **_):
        self.forwarded.append(json.loads(request.data))
        return io.BytesIO(b'{"jsonrpc":"2.0","id":1,"result":{"bundleHash":"0x01"}}')

    def send(self, body, upstream=None, capture_dir=None):
        # Exercise the real request handler with only HTTP transport replaced.
        handler = object.__new__(MODULE.Handler)
        raw = json.dumps(body).encode()
        handler.headers = {"Content-Length": str(len(raw))}
        handler.rfile = io.BytesIO(raw)
        handler.wfile = io.BytesIO()
        handler.upstream = "http://fixture.invalid"
        handler.passthrough_bundles = True
        handler.test_control_dir = str(self.directory)
        handler.capture_dir = capture_dir
        handler.send_response = lambda *_: None
        handler.send_header = lambda *_: None
        handler.end_headers = lambda: None
        with patch.object(MODULE.urllib.request, "urlopen", side_effect=upstream or self.forward):
            handler.do_POST()
        return json.loads(handler.wfile.getvalue())

    def release(self, expected, replacement=None):
        def on_sleep(_):
            held = json.loads((self.directory / "held-bundle.json").read_text())
            self.assertEqual(held, expected)
            (self.directory / "released-bundle.json").write_text(
                json.dumps(replacement or expected))
        return on_sleep

    def test_log_field_omission_only_changes_matching_events_and_can_be_cleared(self):
        control = self.directory / "omit-log-field.json"
        control.write_text(json.dumps({"topic": "0x01", "field": "logIndex"}))
        result = [{"topics": ["0x01"], "logIndex": "0x0"},
                  {"topics": ["0x02"], "logIndex": "0x1"},
                  {"topics": [], "logIndex": "0x2"}]

        def upstream(*_, **__):
            return io.BytesIO(json.dumps({"result": result}).encode())

        logs = self.send({"method": "eth_getLogs"}, upstream=upstream)["result"]
        self.assertIsNone(logs[0]["logIndex"])
        self.assertEqual(logs[1:], result[1:])
        self.assertEqual(self.send({"method": "eth_getTransactionReceipt"},
                                   upstream=upstream)["result"], result)
        control.write_text("null")
        self.assertEqual(self.send({"method": "eth_getLogs"}, upstream=upstream)["result"], result)

    def test_blob_carrier_is_retained_before_partial_rpc_failure_or_lost_response(self):
        captures = self.directory / "captures"
        captures.mkdir()
        request = bundle("0x030102", "0x0203")

        def fail_after_accepting_prefix(_, **__):
            files = list(captures.glob("blob-*.json"))
            self.assertEqual(len(files), 1)
            self.assertEqual(json.loads(files[0].read_text())["raw"], "0x030102")
            return io.BytesIO(b'{"jsonrpc":"2.0","id":1,"error":{"code":-32003,"message":"txpool is full"}}')

        reply = self.send(request, upstream=fail_after_accepting_prefix, capture_dir=str(captures))
        self.assertEqual(reply["error"]["code"], -32003)

        def lost_response(*args, **kwargs):
            fail_after_accepting_prefix(*args, **kwargs)
            raise TimeoutError("response lost after prefix accepted")

        with self.assertRaises(TimeoutError):
            self.send(request, upstream=lost_response, capture_dir=str(captures))
        self.assertEqual(len(list(captures.glob("blob-*.json"))), 1)

    def test_targeted_hold_skips_maintenance_and_unrelated_users(self):
        retry = bundle("0x0304", "0x0202")
        hold = self.directory / "hold-next.json"
        hold.write_text(json.dumps({"transaction": "0x0202"}))
        maintenance = bundle("0x0301")
        unrelated = bundle("0x0302", "0x0201")
        with patch.object(MODULE.time, "sleep", side_effect=self.release(retry)):
            self.send(maintenance)
            self.send(unrelated)
            self.assertEqual(self.forwarded, [maintenance, unrelated])
            self.assertTrue(hold.exists())
            self.assertFalse((self.directory / "held-bundle.json").exists())
            self.send(retry)
        self.assertFalse(hold.exists())
        self.assertEqual(self.forwarded, [maintenance, unrelated, retry])
        # The control is one-shot; a later request must not be held again.
        (self.directory / "released-bundle.json").unlink()
        with patch.object(MODULE.time, "sleep", side_effect=AssertionError("held twice")):
            self.send(maintenance)

    def test_hold_with_skip_forwards_that_many_matching_bundles_first(self):
        first, second, third = bundle("0x0301"), bundle("0x0302"), bundle("0x0303")
        hold = self.directory / "hold-next.json"
        hold.write_text(json.dumps({"skip": 1}))
        with patch.object(MODULE.time, "sleep", side_effect=self.release(second)):
            self.send(first)
            self.assertEqual(self.forwarded, [first])
            self.assertEqual(json.loads(hold.read_text()), {"skip": 0})
            self.assertFalse((self.directory / "held-bundle.json").exists())
            self.send(second)
        self.assertEqual(json.loads((self.directory / "held-bundle.json").read_text()), second)
        self.assertFalse(hold.exists())
        (self.directory / "released-bundle.json").unlink()
        with patch.object(MODULE.time, "sleep", side_effect=AssertionError("held twice")):
            self.send(third)
        self.assertEqual(self.forwarded, [first, second, third])

    def test_hold_rejects_an_invalid_skip(self):
        (self.directory / "hold-next.json").write_text(json.dumps({"skip": -1}))
        with self.assertRaises(ValueError):
            self.send(bundle("0x0301"))

    def test_pause_blocks_every_recomposition_until_delivery_resumes(self):
        first, second, third = bundle("0x0301"), bundle("0x0302"), bundle("0x0303")
        pause = self.directory / "pause-after.json"
        pause.write_text(json.dumps({"skip": 1}))
        self.assertIn("result", self.send(first))
        self.assertFalse((self.directory / "paused-bundle.json").exists())
        for request in [second, third, second]:
            self.assertEqual(self.send(request)["error"], {
                "code": -32000, "message": "test relay paused"})
        self.assertEqual(self.forwarded, [first])
        self.assertEqual(json.loads((self.directory / "paused-bundle.json").read_text()), second)
        # The barrier affects bundle submission only, not persistence reads.
        read = {"jsonrpc": "2.0", "id": 4, "method": "eth_blockNumber", "params": []}
        self.assertIn("result", self.send(read))
        pause.unlink()
        self.assertIn("result", self.send(third))
        self.assertEqual(self.forwarded, [first, read, third])

    def test_pause_can_block_immediately_and_rejects_invalid_skip(self):
        pause = self.directory / "pause-after.json"
        pause.write_text(json.dumps({"skip": 0}))
        self.assertIn("error", self.send(bundle("0x0301")))
        self.assertEqual(self.forwarded, [])
        for skip in [-1, "1"]:
            with self.subTest(skip=skip):
                pause.write_text(json.dumps({"skip": skip}))
                with self.assertRaises(ValueError):
                    self.send(bundle("0x0301"))

    def test_rpc_outage_affects_only_selected_methods_and_recovers(self):
        request = {"jsonrpc": "2.0", "id": 5,
                   "method": "eth_maxPriorityFeePerGas", "params": []}
        control = self.directory / "rpc-errors.json"
        control.write_text(json.dumps([request["method"]]))
        self.assertIn("error", self.send(request))
        self.assertEqual(self.forwarded, [])
        healthy = dict(request, method="eth_blockNumber")
        self.send(healthy)
        self.assertEqual(self.forwarded, [healthy])
        control.write_text("[]")
        self.send(request)
        self.assertEqual(self.forwarded[-1], request)

    def test_dropped_bundle_is_acknowledged_once_without_forwarding(self):
        (self.directory / "drop-next.json").write_text("{}")
        request = bundle("0x0300")
        self.assertIn("bundleHash", self.send(request)["result"])
        self.assertEqual(self.forwarded, [])
        self.assertEqual(
            json.loads((self.directory / "dropped-bundle.json").read_text()), request)
        self.send(request)
        self.assertEqual(self.forwarded, [request])

    def test_only_first_receipt_after_dropped_ack_is_held(self):
        (self.directory / "drop-next.json").write_text('{"holdFirstReceipt":true}')
        self.assertIn("bundleHash", self.send(bundle("0x0300"))["result"])
        receipt = {"jsonrpc": "2.0", "id": 2, "method": "eth_getTransactionReceipt",
                   "params": ["0x01"]}
        independent = dict(receipt, id=3)

        def release(_):
            held = self.directory / "held-receipt.json"
            self.assertEqual(json.loads(held.read_text()), "0x01")
            self.send(independent)
            self.assertEqual(self.forwarded, [independent])
            held.unlink()

        with patch.object(MODULE.time, "sleep", side_effect=release):
            self.send(receipt)
        self.assertEqual(self.forwarded, [independent, receipt])

    def test_reported_head_lag_can_clear_without_affecting_exact_header_reads(self):
        control = self.directory / "reported-head.json"
        control.write_text("10")
        request = {"jsonrpc": "2.0", "id": 7, "method": "eth_blockNumber", "params": []}
        self.assertEqual(self.send(request), {"jsonrpc": "2.0", "id": 7, "result": "0xa"})
        self.assertEqual(self.forwarded, [])
        header = dict(request, method="eth_getBlockByNumber", params=["0xb", False])
        self.send(header)
        self.assertEqual(self.forwarded, [header])
        control.write_text("null")
        self.send(request)
        self.assertEqual(self.forwarded[-1], request)

    def test_history_pruning_preserves_raw_headers_and_inclusive_boundary(self):
        control = self.directory / "pruned-before.json"
        control.write_text("10")
        for start in ("earliest", "0x0", "0x9"):
            request = {"jsonrpc": "2.0", "id": 1, "method": "eth_getLogs",
                       "params": [{"fromBlock": start, "toBlock": "0x20"}]}
            self.assertEqual(self.send(request)["error"]["code"], 4444)
            for method in ("eth_getBlockByNumber", "eth_getHeaderByNumber"):
                request = {"jsonrpc": "2.0", "id": 1, "method": method,
                           "params": [start, False]}
                self.assertEqual(self.send(request)["error"]["code"], 4444)
        self.assertEqual(self.forwarded, [])
        for method, params in (("eth_getLogs", [{"fromBlock": "0xa"}]),
                               ("eth_getBlockByNumber", ["0xa", False]),
                               ("eth_getBlockByNumber", ["finalized", False]),
                               ("eth_getHeaderByNumber", ["0xa"]),
                               ("debug_getRawHeader", ["0x0"])):
            request = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
            self.send(request)
            self.assertEqual(self.forwarded[-1], request)
        control.write_text("0")
        request = {"jsonrpc": "2.0", "id": 1, "method": "eth_getLogs",
                   "params": [{"fromBlock": "0x0"}]}
        self.send(request)
        self.assertEqual(self.forwarded[-1], request)

        # With pruning disabled, even malformed params belong to the upstream
        # RPC's validation; the fault control must not intercept them.
        request["params"] = []
        self.send(request)
        self.assertEqual(self.forwarded[-1], request)

    def test_controlled_consensus_forwards_one_post_after_capturing_its_blob(self):
        (self.directory / "raw-transactions.json").write_text("{}")
        captures = self.directory / "captures"
        captures.mkdir()
        request = bundle("0x030102")

        def forward(raw, **kwargs):
            files = list(captures.glob("blob-*.json"))
            self.assertEqual(len(files), 1)
            self.assertEqual(json.loads(files[0].read_text())["raw"], "0x030102")
            return self.forward(raw, **kwargs)

        self.send(request, upstream=forward, capture_dir=str(captures))
        self.assertEqual(self.forwarded, [{"jsonrpc": "2.0", "id": 1,
            "method": "eth_sendRawTransaction", "params": ["0x030102"]}])

    def test_five_dropped_bundles_then_normal_delivery(self):
        (self.directory / "drop-next.json").write_text(json.dumps({"remaining": 5}))
        for index in range(5):
            request = bundle("0x030" + str(index))
            self.assertIn("bundleHash", self.send(request)["result"])
            self.assertEqual(self.forwarded, [])
            self.assertEqual(json.loads((self.directory / "dropped-bundle.json").read_text()), request)
        self.assertFalse((self.directory / "drop-next.json").exists())
        self.send(request)
        self.assertEqual(self.forwarded, [request])

    def test_controlled_consensus_forwards_companions_in_order(self):
        (self.directory / "raw-transactions.json").write_text("{}")
        self.send(bundle("0x030102", "0x0203"))
        self.assertEqual([r["params"] for r in self.forwarded],
                         [["0x030102"], ["0x0203"]])
        self.assertTrue(all(r["method"] == "eth_sendRawTransaction" for r in self.forwarded))

    def test_controlled_consensus_stops_after_a_companion_error(self):
        (self.directory / "raw-transactions.json").write_text("{}")
        def forward(raw, **kwargs):
            reply = self.forward(raw, **kwargs)
            if len(self.forwarded) == 2:
                return io.BytesIO(json.dumps({"error": {"code": -32003}}).encode())
            return reply
        reply = self.send(bundle("0x030102", "0x0203", "0x0204"), upstream=forward)
        self.assertEqual(reply["error"]["code"], -32003)
        self.assertEqual(len(self.forwarded), 2)

    def test_controlled_consensus_rejects_an_empty_bundle(self):
        (self.directory / "raw-transactions.json").write_text("{}")
        self.assertEqual(self.send(bundle())["error"]["code"], -32602)
        self.assertEqual(self.forwarded, [])

    def test_controlled_consensus_preserves_hold_and_drop_barriers(self):
        (self.directory / "raw-transactions.json").write_text("{}")
        (self.directory / "drop-next.json").write_text("{}")
        request = bundle("0x030102")
        self.send(request)
        self.assertEqual(self.forwarded, [])
        (self.directory / "hold-next.json").write_text("{}")
        with patch.object(MODULE.time, "sleep", side_effect=self.release(request)):
            self.send(request)
        self.assertEqual(self.forwarded[0]["method"], "eth_sendRawTransaction")

    def test_omission_arms_exact_retry_before_forwarding(self):
        for omitted in range(3):
            with self.subTest(omitted=omitted):
                original = bundle("0x0300", "0x0201", "0x0202", "0x0203")
                raw = original["params"][0]["txs"][omitted + 1]
                (self.directory / "omit-user.json").write_text(
                    json.dumps({"userIndex": omitted, "holdRetry": True}))

                def forward(request, **kwargs):
                    control = json.loads((self.directory / "hold-next.json").read_text())
                    self.assertEqual(control, {"transaction": raw})
                    return self.forward(request, **kwargs)

                self.send(original, upstream=forward)
                expected = copy.deepcopy(original)
                del expected["params"][0]["txs"][omitted + 1]
                self.assertEqual(self.forwarded[-1], expected)
                record = json.loads((self.directory / "omission.json").read_text())
                self.assertEqual(record, {"original": original, "forwarded": expected,
                                          "omittedUser": omitted})
                (self.directory / "hold-next.json").unlink()

    def test_ordinary_omission_does_not_arm_a_hold(self):
        (self.directory / "omit-user.json").write_text(json.dumps({"userIndex": 1}))
        original = bundle("0x0300", "0x0201", "0x0202", "0x0203")
        self.send(original)
        self.assertFalse((self.directory / "hold-next.json").exists())
        self.assertEqual(self.forwarded[0]["params"][0]["txs"],
                         ["0x0300", "0x0201", "0x0203"])

    def test_unfiltered_hold_preserves_explicit_release_sequence(self):
        (self.directory / "hold-next.json").write_text("{}")
        original = bundle("0x0300")
        replacement = bundle("0x0201", "0x0300", "0x0202")
        with patch.object(MODULE.time, "sleep", side_effect=self.release(original, replacement)):
            self.send(original)
        self.assertEqual(self.forwarded, [replacement])

    def test_concurrent_control_claim_does_not_fail_another_request(self):
        hold = self.directory / "hold-next.json"
        hold.write_text("{}")
        original = bundle("0x0300")

        def already_claimed(*_):
            hold.unlink()
            raise FileNotFoundError("another request claimed the hold")

        with patch.object(MODULE.os, "replace", side_effect=already_claimed):
            self.send(original)
        self.assertEqual(self.forwarded, [original])
        self.assertFalse((self.directory / "held-bundle.json").exists())

    def test_unreleased_matching_retry_times_out_without_forwarding(self):
        (self.directory / "hold-next.json").write_text(json.dumps({"transaction": "0x0202"}))
        retry = bundle("0x0300", "0x0202")
        with patch.object(MODULE.time, "monotonic", side_effect=[0, 61]):
            with self.assertRaisesRegex(TimeoutError, "test did not release held bundle"):
                self.send(retry)
        self.assertEqual(self.forwarded, [])
        self.assertEqual(json.loads((self.directory / "held-bundle.json").read_text()), retry)


if __name__ == "__main__":
    unittest.main()
