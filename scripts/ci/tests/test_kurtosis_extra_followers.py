"""compare() of testing/kurtosis/scripts/verify-extra-followers.sh with a fake cast and kurtosis."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[3]
SCRIPT = REPO / "testing/kurtosis/scripts/verify-extra-followers.sh"
FOLLOWER = "http://127.0.0.1:9545"
REFERENCE = "http://reference"
CAST = """#!/usr/bin/env bash
url="${@: -1}"
case "$url" in http://127.0.0.1:9545) node=follower ;; *) node=reference ;; esac
case "$1" in
    block)
        if [[ "$3" == --field ]]; then echo 1; else cat "$STATE/$node-$2.json"; fi ;;
    to-dec) printf '%d\\n' "$2" ;;
    balance | nonce) echo 7 ;;
esac
"""
KURTOSIS = """#!/usr/bin/env bash
echo 127.0.0.1:9545
"""


def block(number, hash):
    return {"number": hex(number), "hash": hash, "stateRoot": "0xs", "receiptsRoot": "0xr",
            "transactionsRoot": "0xt"}


class ExtraFollowerCompareTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="eez-extra-followers.")
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        tools = root / "bin"
        tools.mkdir()
        for name, text in (("cast", CAST), ("kurtosis", KURTOSIS)):
            (tools / name).write_text(text)
            (tools / name).chmod(0o755)
        self.state = root / "state"
        self.state.mkdir()
        source = SCRIPT.read_text()
        begin = source.index("header() {")
        (root / "compare.sh").write_text(source[begin:source.index("\ncompare_all() {", begin)])
        self.env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"], STATE=str(self.state),
                        FIXTURE=str(root))

    def chain(self, follower_safe_hash):
        for node in ("follower", "reference"):
            for number, hash in ((0, "0x000"), (1, "0xaaa")):
                (self.state / f"{node}-{number}.json").write_text(json.dumps(block(number, hash)))
        (self.state / "follower-safe.json").write_text(json.dumps(block(1, follower_safe_hash)))

    def compare(self):
        return subprocess.run(["bash", "-c", f'''set -euo pipefail
KURTOSIS_ENCLAVE=enclave reference={REFERENCE} account=0xaccount settled=0xaaa height=1
source "$FIXTURE/compare.sh"
compare follower
'''], env=self.env, capture_output=True, text=True, timeout=10)

    def test_safe_tag_on_another_block_at_the_settled_height_fails(self):
        # Every block by number matches, but the safe tag names another block.
        self.chain("0xbbb")
        result = self.compare()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("follower safe block 1 on " + FOLLOWER, result.stderr)

    def test_safe_tag_on_the_canonical_block_passes(self):
        self.chain("0xaaa")
        result = self.compare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("follower: blocks 0..1 match eez-node", result.stdout)


if __name__ == "__main__":
    unittest.main()
