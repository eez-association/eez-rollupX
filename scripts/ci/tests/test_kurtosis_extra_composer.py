"""Helpers of testing/kurtosis/scripts/verify-extra-composer.sh with a fake cast."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[3]
SCRIPT = REPO / "testing/kurtosis/scripts/verify-extra-composer.sh"
CAST = """#!/usr/bin/env bash
echo "$*" >> "$STATE/trace"
case "$1" in
    send)
        touch "$STATE/mined"
        [[ ! -f "$STATE/send-times-out" ]] || exit 1
        if [[ -f "$STATE/sent" ]]; then echo '{"status":"0x0"}'; else echo '{"status":"0x1"}'; fi
        touch "$STATE/sent" ;;
    call)
        case "$3" in
            'threshold()(uint256)') if [[ -f "$STATE/mined" ]]; then echo 2; else echo 1; fi ;;
            'verificationKey(address)(bytes32)') if [[ -f "$STATE/mined" ]]; then echo 0xkey; else echo 0x00; fi ;;
        esac ;;
    block-number) if [[ -f "$STATE/height" ]]; then cat "$STATE/height"; else echo 5; fi ;;
    block) cat "$STATE/block-$2.json" ;;
    nonce) echo 5 ;;
    receipt) cat "$STATE/receipt-$2.json" ;;
    tx) cat "$STATE/tx-$2-$3" ;;
esac
"""
POSTER = "0x00000000000000000000000000000000000000aa"
REGISTRY = "0x00000000000000000000000000000000000000ee"
SELECTOR = "0x12345678"
SYSTEMS = ["0x" + digit * 40 for digit in "123"]


def helpers(start, end):
    source = SCRIPT.read_text()
    begin = source.index(start)
    return source[begin:source.index(end, begin)]


class ExtraComposerHelpersTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="eez-extra-composer.")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        tools = self.root / "bin"
        tools.mkdir()
        (tools / "cast").write_text(CAST)
        (tools / "cast").chmod(0o755)
        self.state = self.root / "state"
        self.state.mkdir()
        (self.root / "helpers.sh").write_text(helpers("send() {", "\nwait_listening() {"))
        (self.root / "member.sh").write_text(helpers("member_env() {", "\nstart_native() {"))
        (self.root / "settle.sh").write_text(helpers("# A reverted post emits", "\nkurtosis files download"))
        self.env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"], STATE=str(self.state),
                        REPO=str(REPO), FIXTURE=str(self.root))

    def run_helpers(self, body, **env):
        return subprocess.run(["bash", "-c", '''set -euo pipefail
L1=http://l1 EEZ_ROLLUP_MANAGER_ADDRESS=0xmanager
systems=(0xsystem) vkeys=(0xkey)
unset SECONDS
SECONDS=0
sleep() { SECONDS=$((SECONDS + $1)); }
source "$REPO/testing/kurtosis/scripts/lib.sh"
source "$FIXTURE/helpers.sh"
''' + body], env=dict(self.env, **env), capture_output=True, text=True, timeout=10)

    def sends(self):
        trace = self.state / "trace"
        return [line for line in trace.read_text().splitlines() if line.startswith("send ")] if trace.exists() else []

    def test_manager_call_mined_after_a_timeout_is_not_sent_again(self):
        for call in ("send_unless threshold_is 2 -- 0xowner 0xmanager 'setThreshold(uint256)' 2",
                     "send_unless proof_system_added 0 -- 0xowner 0xmanager 'addProofSystem(address,bytes32)' 0xsystem 0xkey"):
            with self.subTest(call=call):
                for path in self.state.iterdir():
                    path.unlink()
                (self.state / "send-times-out").touch()
                result = self.run_helpers(call)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(len(self.sends()), 1)

    def test_manager_call_is_not_sent_when_the_chain_already_has_its_state(self):
        (self.state / "mined").touch()
        result = self.run_helpers("send_unless threshold_is 2 -- 0xowner 0xmanager 'setThreshold(uint256)' 2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.sends(), [])

    def test_ordinary_send_still_returns_the_receipt_and_fails_after_five_reverts(self):
        result = self.run_helpers("send 0xowner 0xposter --value 1ether")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, '{"status":"0x1"}\n')
        result = self.run_helpers("send 0xowner 0xposter --value 1ether")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.sends()), 6)

    def test_waiting_for_l1_blocks_stops_at_a_deadline(self):
        result = self.run_helpers("wait_l1_blocks 2")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("L1 did not reach block 7", result.stderr)

    def mine_posts(self, statuses):
        """Mine one post of the poster per L1 block from block 3, and one transfer of another sender in block 4."""
        for block in (1, 2, 3, 4, 5):
            (self.state / f"block-{block}.json").write_text('{"transactions": []}')
        for index, status in enumerate(statuses):
            self.mine_post(3 + index, index + 1, status)

    def mine_post(self, block, index, status, members=(0, 1)):
        tx = f"0x{index:064x}"
        transactions = [{"from": POSTER.upper().replace("0X", "0x"), "hash": tx}]
        if block == 4:
            transactions.insert(0, {"from": "0x" + "b" * 40, "hash": "0x" + "f" * 64})
        (self.state / f"block-{block}.json").write_text(json.dumps({"transactions": transactions}))
        (self.state / f"receipt-{tx}.json").write_text(json.dumps({"status": status}))
        (self.state / f"tx-{tx}-to").write_text(REGISTRY + "\n")
        proofs = "".join("00" * 12 + SYSTEMS[member][2:] for member in members)
        (self.state / f"tx-{tx}-input").write_text(SELECTOR + proofs + "\n")

    def wait_settled(self, count):
        return self.run_helpers(f'''poster={POSTER} EEZ_REGISTRY_ADDRESS={REGISTRY} post_selector={SELECTOR}
systems=({" ".join(SYSTEMS)}) batches=() scanned=2 settled=0
source "$FIXTURE/settle.sh"
wait_settled all-members {count} 480
echo "settled=$settled"
''')

    def test_a_reverted_post_between_settled_posts_fails_the_check(self):
        # A reverted post emits no BatchPosted event, so a check of the registry logs misses it.
        self.mine_posts(["0x1", "0x0", "0x1"])
        result = self.wait_settled(2)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(f"all-members: 0x{2:064x} reverted", result.stderr)

    def test_every_post_of_the_poster_is_checked_once(self):
        self.mine_posts(["0x1", "0x1", "0x1"])
        result = self.wait_settled(2)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count("settled with proofs from members [0 1 ]"), 3)
        self.assertIn("settled=3\n", result.stdout)
        self.assertNotIn("f" * 64, (self.state / "trace").read_text())

    def test_quorum_transitions_validate_every_in_flight_post(self):
        source = SCRIPT.read_text()
        (self.root / "phases.sh").write_text(source[source.index("\nwait_settled all-members"):])
        posts = ((3, (0, 1)), (4, (0, 1)), (5, (0, 2)), (7, (0, 1)), (8, (0, 1)), (15, (0, 1)))
        for reverted_block in (5, 8, None):
            with self.subTest(reverted_block=reverted_block):
                (self.state / "height").write_text("4\n")
                (self.state / "trace").write_text("")
                (self.root / "builder-sends").write_text("5\n")
                for block in range(3, 16):
                    (self.state / f"block-{block}.json").write_text('{"transactions": []}')
                for block, members in posts:
                    self.mine_post(block, block, "0x0" if block == reverted_block else "0x1", members)

                result = self.run_helpers(f'''poster={POSTER} EEZ_REGISTRY_ADDRESS={REGISTRY} post_selector={SELECTOR}
systems=({" ".join(SYSTEMS)}) batches=() scanned=2 settled=0
work="$FIXTURE" ports=(1000 1001 1002)
advance() {{ echo "$(( $(cat "$STATE/height") + $1 ))" > "$STATE/height"; }}
wait_l1_blocks() {{ advance "$1"; }}
sleep() {{ SECONDS=$((SECONDS + $1)); advance 1; }}
stop_native() {{ :; }}
start_native() {{ :; }}
wait_listening() {{ :; }}
source "$FIXTURE/settle.sh"
source "$FIXTURE/phases.sh"
''')
                if reverted_block is None:
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn("extra composer settled 6 batches", result.stdout)
                    receipts = [line.split()[1] for line in (self.state / "trace").read_text().splitlines()
                                if line.startswith("receipt ")]
                    self.assertEqual(receipts, [f"0x{block:064x}" for block, _ in posts])
                else:
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertIn(f"transition: 0x{reverted_block:064x} reverted", result.stderr)

    def test_block_time_comes_from_the_devnet_arguments(self):
        args = self.root / "args.yaml"
        for text, expected in (("eez:\n  l2_block_time_ms: 1000\n", "1000\n"),
                               ("eez:\n  l2_block_time_ms: \"3000\"\n", "3000\n"),
                               ("eez:\n  l1_block_time_ms: 12000\n", "2000\n"),
                               ("eez:\n  l2_block_time_ms: 1500\n", None)):
            with self.subTest(text=text):
                args.write_text(text)
                result = self.run_helpers("l2_block_time_ms", KURTOSIS_ARGS_FILE=str(args))
                self.assertEqual(result.returncode == 0, expected is not None, result.stderr)
                if expected is not None:
                    self.assertEqual(result.stdout, expected)

    def test_quorum_members_and_composer_get_the_network_block_time(self):
        out = self.root / "out"
        out.mkdir()
        (out / "deployments.env").write_text("EEZ_ROLLUP_ID=1\n")
        result = subprocess.run(["bash", "-c", '''set -euo pipefail
work="$FIXTURE" block_time_ms=1000
keys=(0xk) attesters=(0xa) systems=(0xs) vkeys=(0xv)
source "$FIXTURE/member.sh"
member_env 0
'''], env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("EEZ_L2_BLOCK_TIME_SECS=1\n", result.stdout)
        composer = helpers("start_composer() {", "\n# A reverted post emits")
        self.assertIn('--env "EEZ_L2_BLOCK_TIME_MS=$block_time_ms"', composer)
        self.assertNotIn("EEZ_L2_BLOCK_TIME_MS=2000", SCRIPT.read_text())


if __name__ == "__main__":
    unittest.main()
