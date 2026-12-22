"""Static Ethereum Compose validation: no daemon, deployment, or credentials required."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[3]
FEE_RECIPIENT = "0x0000000000000000000000000000000000000f00"
COMMIT = "fa916b13254a36423cad130080dde367bb18a7d6"
STALE_ENDPOINTS = {"EEZ_STARTUP_RELAY_URL": "http://relay:9062", "EEZ_STARTUP_FOLLOWER_RPC_URL": "invalid"}


@unittest.skipUnless(shutil.which("docker"),
                     "Docker Compose CLI is required (no daemon needed)")
class EthereumConfigTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="eez-ethereum-config-test.")
        self.addCleanup(self.temp.cleanup)
        self.repo = Path(self.temp.name) / "repo"
        self.repo.mkdir()
        for name in ("docker-compose.ethereum-node.yml", ".env.ethereum.example"):
            shutil.copy2(REPO / name, self.repo / name)
        example = (self.repo / ".env.ethereum.example").read_text()
        self.assertIn("\nEEZ_L2_FEE_RECIPIENT=\n", example)
        self.assertIn(":<full-commit>\n", example)
        # The example pins nothing on purpose; a real .env pins one commit.
        configured = example.replace(
            "\nEEZ_L2_FEE_RECIPIENT=\n", f"\nEEZ_L2_FEE_RECIPIENT={FEE_RECIPIENT}\n"
        ).replace(":<full-commit>\n", f":{COMMIT}\n")
        (self.repo / ".env").write_text(configured)
        (self.repo / "deployments.env").touch()

    def render(self, overrides=None, dotenv=None):
        if dotenv is not None:
            (self.repo / ".env").write_text(dotenv)
        environment = {k: v for k, v in os.environ.items()
                       if not k.startswith(("EEZ_", "LH_", "COMPOSE_"))}
        return subprocess.run(
            ["docker", "compose", "config", "--no-env-resolution", "--format", "json"],
            cwd=self.repo, env={**environment, **(overrides or {})},
            text=True, capture_output=True,
        )

    def services(self, overrides=None, dotenv=None):
        result = self.render(overrides, dotenv)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)["services"]

    def hoodi_config(self, *overlays):
        guide = (REPO / "docs/runbooks/hoodi-syncblock-shift.md").read_text()
        example = guide.split("```dotenv\n", 1)[1].split("```", 1)[0].strip()
        config = dict(line.strip().split("=", 1) for line in example.splitlines())
        files = [*config["COMPOSE_FILE"].split(":"), *overlays]
        for name in files[1:]:
            shutil.copy2(REPO / name, self.repo / name)
        return dict(config, COMPOSE_FILE=":".join(files), EEZ_NODE_IMAGE=f"eez-hoodi-node:{COMMIT}",
                    EEZ_PROVERS="https://prover.invalid:50061", EEZ_PROVER_TLS_DIR="/tmp/fixture")

    def test_hoodi_shift_uses_a_separate_l1_only_follower_and_remote_signers(self):
        config = self.hoodi_config()
        refused = self.render({**config, "LIGHTHOUSE_IMAGE": ""})
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("LIGHTHOUSE_IMAGE", refused.stderr)
        services = self.services(config)
        self.assertEqual(set(services), {"eez-node", "eez-follower", "lighthouse"})
        self.assertEqual(services["lighthouse"]["image"], config["LIGHTHOUSE_IMAGE"])
        node, follower = services["eez-node"], services["eez-follower"]
        layout = (REPO / "docs/runbooks/composer-host-layout.md").read_text()
        checkout = layout.split("sparse-checkout set", 1)[1].split("\n\n", 1)[0]
        for overlay in (*config["COMPOSE_FILE"].split(":"), "docker-compose.hoodi-cpus.yml",
                        "docker-compose.prover-cpus.yml"):
            self.assertIn("/" + overlay, checkout.split())
        self.assertIn('"' + " ".join(sorted(services)) + '"', layout.split('case "$svc" in ', 1)[1].split(")", 1)[0])
        env = node["environment"]
        self.assertEqual(env["EEZ_L1_POSTBATCH_PRIORITY_PERCENTILE"], "90")
        self.assertEqual(env["EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE"], "1000000000")
        builders = env["EEZ_L1_BUILDER_RPC_URL"].split(",")
        self.assertEqual(len(set(builders)), 4)
        self.assertTrue(all(url.startswith("https://") for url in builders))
        self.assertTrue(all("cpuset" not in role for role in services.values()))
        self.assertEqual(node["environment"]["EEZ_SETTLEMENT_PURE_L2_MODE"], "always")
        self.assertEqual(node["environment"]["EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS"], "30")
        self.assertEqual(node["environment"]["EEZ_MAX_SPECULATIVE_DEPTH"], "0")
        self.assertEqual(node["image"], follower["image"])
        self.assertEqual(node["environment"]["EEZ_L1_CHAIN"], "hoodi")
        self.assertNotIn("eez-follower", node.get("depends_on", {}))
        for role in self.services(config | STALE_ENDPOINTS).values():
            self.assertTrue(STALE_ENDPOINTS.keys().isdisjoint(role.get("environment", {})))
        self.assertIn("--http.port=18788", follower["command"])
        self.assertEqual(follower["environment"]["EEZ_L1_CHAIN_CONFIG"], "hoodi")
        template = (self.repo / ".env").read_text()
        minimal = template.replace("EEZ_SETTLEMENT_START_AFTER_BLOCK=3\n", "")
        self.assertEqual(self.services(config, dotenv=minimal), services)
        for position, delay in ((None, None), ("", ""), ("4", "800"), ("invalid", "-1")):
            with self.subTest(position=position, delay=delay):
                roles = services if position is None else self.services(dict(
                    config, EEZ_SETTLEMENT_START_AFTER_BLOCK=position, EEZ_SETTLEMENT_START_DELAY_MS=delay))
                for role in ("eez-node", "eez-follower"):
                    env = roles[role]["environment"]
                    self.assertEqual(env["EEZ_L1_CHAIN_ID"], "560048", role)
                    self.assertEqual(env["EEZ_SETTLEMENT_START_AFTER_BLOCK"], "2", role)
                    self.assertEqual(env["EEZ_SETTLEMENT_START_DELAY_MS"], "1250", role)
        for key in ("EEZ_SEQUENCER_RPC", "EEZ_L1_POSTER_KEY", "EEZ_PROOF_SIGNER_KEY", "EEZ_PROVERS"):
            self.assertNotIn(key, follower["environment"])
        mounts = [{v["target"]: v["source"] for v in role["volumes"]} for role in (node, follower)]
        self.assertNotEqual(mounts[0]["/l2"], mounts[1]["/l2"])
        self.assertEqual(mounts[0]["/app/genesis.json"], mounts[1]["/app/genesis.json"])

    def test_hoodi_cpu_override_covers_the_whole_node_stack(self):
        config = self.hoodi_config("docker-compose.hoodi-cpus.yml")
        for missing in ({}, {"EEZ_HOODI_CPUSET": ""}):
            result = self.render(config | missing)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("EEZ_HOODI_CPUSET", result.stderr)
        roles = self.services(config | {"EEZ_HOODI_CPUSET": "0-3,8-11", "EEZ_PROVER_CPUSET": "4-7"})
        self.assertEqual(set(roles), {"eez-node", "eez-follower", "lighthouse"})
        for role in roles.values():
            self.assertEqual(role["cpuset"], "0-3,8-11")

    def test_retired_startup_endpoints_are_not_forwarded(self):
        services = self.services(STALE_ENDPOINTS)
        for role in services.values():
            self.assertTrue(STALE_ENDPOINTS.keys().isdisjoint(role.get("environment", {})))

    def test_scheduler_preserves_absence_empty_invalid_and_shell_precedence(self):
        env_file = self.repo / ".env"
        fixture = env_file.read_text()
        env_file.write_text(fixture.replace("EEZ_SETTLEMENT_START_AFTER_BLOCK=3\n", ""))
        for key in ("EEZ_SETTLEMENT_START_AFTER_BLOCK", "EEZ_SETTLEMENT_START_DELAY_MS"):
            for value in (None, "3", "250", "", "0", "-1", "invalid"):
                with self.subTest(key=key, value=value):
                    services = self.services({} if value is None else {key: value})
                    self.assertEqual(services["eez-node"]["environment"].get(key), value)
                    self.assertNotIn(key, services["eez-proof-signer"]["environment"])
        env_file.write_text(fixture + "\nEEZ_SETTLEMENT_START_DELAY_MS=100\n")
        node = self.services({"EEZ_SETTLEMENT_START_AFTER_BLOCK": "2",
                              "EEZ_SETTLEMENT_START_DELAY_MS": "250"})["eez-node"]["environment"]
        self.assertEqual(node["EEZ_SETTLEMENT_START_AFTER_BLOCK"], "2")
        self.assertEqual(node["EEZ_SETTLEMENT_START_DELAY_MS"], "250")
        self.assertIsNone(node.get("EEZ_PREPARATION_TIME_MS"))

    def test_obsolete_preparation_reaches_runtime_for_rejection(self):
        for value in (None, "1000", "", "invalid"):
            with self.subTest(value=value):
                overrides = {} if value is None else {"EEZ_PREPARATION_TIME_MS": value}
                node = self.services(overrides)["eez-node"]["environment"]
                self.assertEqual(node.get("EEZ_PREPARATION_TIME_MS"), value)
                self.assertEqual(node["EEZ_SETTLEMENT_START_AFTER_BLOCK"], "3")

    def test_example_selects_mainnet_for_every_service(self):
        services = self.services()
        node = services["eez-node"]["environment"]
        self.assertEqual(node["EEZ_L1_CHAIN"], "mainnet")
        self.assertEqual(node["EEZ_L1_CHAIN_ID"], "1")
        self.assertEqual(node["EEZ_CROSS_CHAIN_SOURCE_CHAIN_IDS"], "1")
        self.assertNotIn("EEZ_L1_CHAIN_PATH", node)
        self.assertEqual((node["EEZ_L1_BLOCK_TIME_MS"], node["EEZ_L2_BLOCK_TIME_MS"]),
                         ("12000", "2000"))
        self.assertEqual(node["EEZ_L1_BLOB_SIDECAR_ENCODING"], "eip7594")
        signer = services["eez-proof-signer"]["environment"]
        self.assertEqual(signer["EEZ_L1_CHAIN_CONFIG"], "mainnet")
        lighthouse = services["lighthouse"]["command"]
        self.assertIn("--network=mainnet", lighthouse)
        self.assertIn("--semi-supernode", lighthouse)
        self.assertIn("--checkpoint-sync-url=https://mainnet.checkpoint.sigp.io", lighthouse)
        self.assertFalse([arg for arg in lighthouse if arg.startswith("--testnet-dir")])
        self.assertEqual(
            {s["container_name"] for s in services.values()},
            {"eez-node-ethereum", "eez-proof-signer-ethereum", "eez-ethereum-lighthouse"},
        )

    def test_one_network_value_switches_all_services_for_a_rehearsal(self):
        services = self.services({"EEZ_L1_NETWORK": "hoodi", "EEZ_L1_CHAIN_ID": "560048",
                                  "LH_CHECKPOINT_URL": "https://checkpoint-sync.hoodi.ethpandaops.io"})
        node = services["eez-node"]["environment"]
        self.assertEqual(node["EEZ_L1_CHAIN"], "hoodi")
        self.assertEqual(node["EEZ_CROSS_CHAIN_SOURCE_CHAIN_IDS"], "560048")
        self.assertEqual(services["eez-proof-signer"]["environment"]["EEZ_L1_CHAIN_CONFIG"], "hoodi")
        self.assertIn("--network=hoodi", services["lighthouse"]["command"])

    def test_bundle_signing_key_and_builders_reach_only_the_node(self):
        services = self.services({"EEZ_L1_BUNDLE_SIGNING_KEY": "0x" + "11" * 32})
        node = services["eez-node"]["environment"]
        self.assertEqual(node["EEZ_L1_BUNDLE_SIGNING_KEY"], "0x" + "11" * 32)
        self.assertEqual(
            node["EEZ_L1_BUILDER_RPC_URL"],
            "https://rpc.titanbuilder.xyz,https://rpc.buildernet.org,https://rpc.quasar.win",
        )
        for name in ("EEZ_L1_BUNDLE_SIGNING_KEY", "EEZ_L1_POSTER_KEY"):
            self.assertNotIn(name, services["eez-proof-signer"]["environment"])
        self.assertNotIn("EEZ_PROOF_SIGNER_KEY", node)

    def test_example_fee_limits_and_cadence_reach_the_node(self):
        services = self.services()
        node = services["eez-node"]["environment"]
        for name, value in (
            ("EEZ_L1_POSTBATCH_MAX_FEE_PER_GAS", "10000000000"),
            ("EEZ_L1_POSTBATCH_MAX_FEE_PER_BLOB_GAS", "2000000000"),
            ("EEZ_L1_POSTBATCH_PRIORITY_PERCENTILE", "50"),
            ("EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "50000000"),
            ("EEZ_L1_POSTBATCH_MAX_PRIORITY_FEE", "2000000000"),
            ("EEZ_L1_POSTBATCH_CROSS_CHAIN_PRIORITY_PERCENTILE", "90"),
            ("EEZ_L1_POSTBATCH_CROSS_CHAIN_MAX_PRIORITY_FEE", "3500000000"),
            ("EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS", "7200"),
            ("EEZ_SETTLEMENT_PURE_L2_INTERVAL_MS", "900000"),
        ):
            self.assertEqual(node.get(name), value, name)
        self.assertIsNone(node.get("EEZ_L1_POSTBATCH_PRIORITY_FEE"))
        self.assertIsNone(node.get("EEZ_MAX_BLOCKS_PER_BATCH"))
        signer = services["eez-proof-signer"]["environment"]
        # One proof window covers a whole idle cycle.
        self.assertGreaterEqual(int(signer["EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS"]),
                                int(node["EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS"]))
        budget = sum(int(node[name]) for name in (
            "EEZ_PROOF_TIME_MS", "EEZ_SUBMISSION_SLACK_MS")) + 150
        position = int(node["EEZ_SETTLEMENT_START_AFTER_BLOCK"])
        delay = int(node.get("EEZ_SETTLEMENT_START_DELAY_MS") or "0")
        self.assertLess(budget, (6 - position) * 2000 - delay)

    def test_priority_percentile_is_absent_unless_configured(self):
        configured = (self.repo / ".env").read_text()
        line = "EEZ_L1_POSTBATCH_PRIORITY_PERCENTILE=50\n"
        self.assertIn(line, configured)
        node = self.services(dotenv=configured.replace(line, ""))["eez-node"]["environment"]
        # Absent keeps the runtime default (90) rather than a Compose value.
        self.assertIsNone(node.get("EEZ_L1_POSTBATCH_PRIORITY_PERCENTILE"))

    def test_cross_chain_priority_is_absent_unless_configured(self):
        configured = (self.repo / ".env").read_text()
        lines = (
            "EEZ_L1_POSTBATCH_CROSS_CHAIN_PRIORITY_PERCENTILE=90\n",
            "EEZ_L1_POSTBATCH_CROSS_CHAIN_MAX_PRIORITY_FEE=3500000000\n",
        )
        for line in lines:
            self.assertIn(line, configured)
            configured = configured.replace(line, "")
        node = self.services(dotenv=configured)["eez-node"]["environment"]
        # Absent prices cross-chain bundles with the base settings.
        for name in ("EEZ_L1_POSTBATCH_CROSS_CHAIN_PRIORITY_PERCENTILE",
                     "EEZ_L1_POSTBATCH_CROSS_CHAIN_MAX_PRIORITY_FEE"):
            self.assertIsNone(node.get(name), name)

    def test_post_batch_target_reaches_the_node_only_when_configured(self):
        configured = (self.repo / ".env").read_text()
        self.assertIn("# EEZ_L1_POSTBATCH_TARGET=\n", configured)
        node = self.services(dotenv=configured)["eez-node"]["environment"]
        # Absent posts directly to the registry.
        self.assertIsNone(node.get("EEZ_L1_POSTBATCH_TARGET"))
        target = "0x5f531064587c3e4D08145a6f564Ce06Bf33D3E84"
        services = self.services(dotenv=configured + f"EEZ_L1_POSTBATCH_TARGET={target}\n")
        node = services["eez-node"]["environment"]
        self.assertEqual(node.get("EEZ_L1_POSTBATCH_TARGET"), target)
        for service in ("eez-proof-signer", "lighthouse"):
            environment = services[service].get("environment") or {}
            self.assertNotIn("EEZ_L1_POSTBATCH_TARGET", environment, service)

    def test_required_choices_fail_when_absent_or_empty(self):
        configured = (self.repo / ".env").read_text()
        for line, name in (
            ("EEZ_L1_NETWORK=mainnet\n", "EEZ_L1_NETWORK"),
            ("EEZ_L1_CHAIN_ID=1\n", "EEZ_L1_CHAIN_ID"),
            (f"EEZ_NODE_IMAGE=ghcr.io/eez-association/eez-rollupx-node:{COMMIT}\n", "EEZ_NODE_IMAGE"),
            (f"EEZ_PROOF_SIGNER_IMAGE=ghcr.io/eez-association/eez-rollupx-proof-signer:{COMMIT}\n",
             "EEZ_PROOF_SIGNER_IMAGE"),
            ("LH_CHECKPOINT_URL=https://mainnet.checkpoint.sigp.io\n", "LH_CHECKPOINT_URL"),
            ("L1_SNAPSHOT_DIR=./data/ethereum-l1\n", "L1_SNAPSHOT_DIR"),
        ):
            self.assertIn(line, configured)
            for replacement in ("", line.split("=")[0] + "=\n"):
                with self.subTest(name=name, replacement=replacement):
                    result = self.render(dotenv=configured.replace(line, replacement))
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("eez-proof-signer" if name == "EEZ_PROOF_SIGNER_IMAGE" else name, result.stderr)
        self.render(dotenv=configured)


if __name__ == "__main__":
    unittest.main()
