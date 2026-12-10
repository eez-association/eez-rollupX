"""Helpers of testing/kurtosis/scripts/verify-extra-composer.sh with a fake cast."""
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
    block-number) echo 5 ;;
esac
"""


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
        composer = helpers("start_composer() {", "\nposter_batches() {")
        self.assertIn('--env "EEZ_L2_BLOCK_TIME_MS=$block_time_ms"', composer)
        self.assertNotIn("EEZ_L2_BLOCK_TIME_MS=2000", SCRIPT.read_text())


if __name__ == "__main__":
    unittest.main()
