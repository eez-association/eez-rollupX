"""Static Compose validation of the standalone prover: no daemon, deployment, or credentials required."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[3]
SETTINGS = {
    "EEZ_STACK_NAME": "testnet-prover",
    "EEZ_PROOF_SIGNER_IMAGE": "ghcr.io/eez-association/eez-rollupx-proof-signer@sha256:" + "ab" * 32,
    "EEZ_L1_CHAIN_CONFIG": "chiado",
    "EEZ_PROOF_SIGNER_ADDR": "0.0.0.0:50061",
    "EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS": "2048",
    "EEZ_PROOF_SIGNER_TLS_DIR": "/fixture/prover-tls",
    "FRESH_GENESIS": "/fixture/genesis.json",
    "EEZ_PROOF_SIGNER_KEY": "0x" + "11" * 32,
    "EEZ_ATTESTER_ADDRESS": "0x" + "22" * 20,
    "EEZ_PROOF_SYSTEM": "0x" + "33" * 20,
    "EEZ_VKEY": "0x" + "44" * 32,
}


@unittest.skipUnless(shutil.which("docker"), "Docker Compose CLI is required (no daemon needed)")
class ProverConfigTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="eez-prover-config-test.")
        self.addCleanup(self.temp.cleanup)
        self.dir = Path(self.temp.name)
        shutil.copy2(REPO / "docker-compose.prover.yml", self.dir)
        # The first prover's identity, as a deployment record holds it.
        (self.dir / "deployments.env").write_text(
            "EEZ_REGISTRY_ADDRESS=0x" + "55" * 20 + "\nEEZ_ATTESTER_ADDRESS=0x" + "66" * 20 +
            "\nEEZ_PROOF_SYSTEM=0x" + "77" * 20 + "\nEEZ_VKEY=0x" + "88" * 32 + "\n")

    def render(self, settings):
        environment = {k: v for k, v in os.environ.items() if not k.startswith(("EEZ_", "COMPOSE_", "FRESH_"))}
        return subprocess.run(
            ["docker", "compose", "-f", "docker-compose.prover.yml", "config", "--format", "json"],
            cwd=self.dir, env={**environment, **settings}, text=True, capture_output=True)

    def test_renders_one_signer_with_its_own_identity(self):
        result = self.render(SETTINGS)
        self.assertEqual(result.returncode, 0, result.stderr)
        services = json.loads(result.stdout)["services"]
        self.assertEqual(set(services), {"eez-proof-signer"})
        signer = services["eez-proof-signer"]
        env = signer["environment"]
        for name in ("EEZ_ATTESTER_ADDRESS", "EEZ_PROOF_SYSTEM", "EEZ_VKEY", "EEZ_PROOF_SIGNER_KEY",
                     "EEZ_L1_CHAIN_CONFIG", "EEZ_PROOF_SIGNER_ADDR", "EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS"):
            self.assertEqual(env[name], SETTINGS[name], name)
        self.assertEqual(env["EEZ_REGISTRY_ADDRESS"], "0x" + "55" * 20)
        self.assertEqual(env["EEZ_PROOF_SIGNER_TLS_DIR"], "/run/eez/signer-tls")
        self.assertEqual(signer["image"], SETTINGS["EEZ_PROOF_SIGNER_IMAGE"])
        self.assertEqual(signer["container_name"], "eez-proof-signer-testnet-prover")
        mounts = {v["source"]: v for v in signer["volumes"]}
        for source, target in ((SETTINGS["FRESH_GENESIS"], "/app/genesis.json"),
                               (SETTINGS["EEZ_PROOF_SIGNER_TLS_DIR"], "/run/eez/signer-tls")):
            self.assertEqual(mounts[source]["target"], target)
            self.assertTrue(mounts[source]["read_only"])
            self.assertFalse(mounts[source]["bind"].get("create_host_path", False))

    def test_every_identity_setting_is_required(self):
        for name in SETTINGS:
            with self.subTest(missing=name):
                result = self.render({**SETTINGS, name: ""})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(name, result.stderr)

    def test_example_lists_every_required_setting(self):
        example = (REPO / ".env.prover.example").read_text()
        for name in SETTINGS:
            self.assertRegex(example, rf"(?m)^{name}=", name)
        self.assertRegex(example, r"(?m)^COMPOSE_FILE=docker-compose\.prover\.yml$")


if __name__ == "__main__":
    unittest.main()
