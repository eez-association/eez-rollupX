"""Validate both execution modes and failure-only diagnostics, including the gate."""
import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

try:
    import yaml
except ImportError:
    yaml = None


REPO = Path(__file__).resolve().parents[3]


@unittest.skipIf(yaml is None, "PyYAML not installed; validate workflows with actionlint")
class WorkflowContractTest(unittest.TestCase):
    def setUp(self):
        self.jobs = yaml.safe_load((REPO / ".github/workflows/ci.yml").read_text())["jobs"]
        self.gate = self.jobs["ci-result"]["steps"][0]["run"]

    CALLER = ("caller-images", "caller-kurtosis-e2e", "caller-native-e2e")

    def result(self, published, requested=False, changed="true"):
        outputs = {"build-runtime": {"published": published}, "caller-contract-changes": {"changed": changed}}
        return {name: {"result": "skipped" if published == "false" and name in
                       ("embedded-e2e", "cross-chain-e2e", "kurtosis-e2e", *self.CALLER) or
                       changed == "false" and name in self.CALLER or
                       name == "streaming-deadline-measurement" and not requested else "success",
                       "outputs": outputs.get(name, {})}
                for name in self.jobs["ci-result"]["needs"]}

    def run_gate(self, results, requested="false"):
        return subprocess.run(["bash", "-e", "-c", self.gate], text=True, capture_output=True,
                              env=dict(os.environ, RESULTS=json.dumps(results), PYTHONOPTIMIZE="1",
                                       MEASUREMENT_REQUESTED=requested))

    def test_both_execution_modes_pass_and_every_required_lane_fails_closed(self):
        for mode in ("true", "false"):
            results = self.result(mode)
            self.assertEqual(self.run_gate(results).returncode, 0)
            for name in results:
                broken = copy.deepcopy(results)
                broken[name]["result"] = "failure"
                with self.subTest(mode=mode, job=name):
                    self.assertNotEqual(self.run_gate(broken).returncode, 0)
        for mode in (None, "", "invalid"):
            self.assertNotEqual(self.run_gate(self.result(mode)).returncode, 0)

    def test_all_jobs_participate_in_gate(self):
        self.assertEqual(set(self.jobs)-{"ci-result"}, set(self.jobs["ci-result"]["needs"]))
        results = self.result("true")
        results["kurtosis-e2e"]["result"] = "skipped"
        self.assertNotEqual(self.run_gate(results).returncode, 0)

    def test_debug_unit_lane_is_required_in_both_execution_modes(self):
        # It does not depend on publication, so it must never be skipped.
        self.assertIn("debug-unit-tests", self.jobs["ci-result"]["needs"])
        for mode in ("true", "false"):
            for state in ("failure", "cancelled", "skipped"):
                with self.subTest(mode=mode, state=state):
                    results = self.result(mode)
                    results["debug-unit-tests"]["result"] = state
                    self.assertNotEqual(self.run_gate(results).returncode, 0)

    def test_native_matrices_cover_every_partition_and_block_promotion_on_failure(self):
        for name in ("embedded-e2e", "cross-chain-e2e"):
            job = self.jobs[name]
            partitions = job["strategy"]["matrix"]["partition"]
            self.assertEqual(partitions, [f"slice:{i}/4" for i in range(1, 5)])
            self.assertFalse(job["strategy"]["fail-fast"])
            self.assertNotIn("continue-on-error", job)
            execution = next(s for s in job["steps"] if "run-native-suite.sh" in s.get("run", ""))
            self.assertEqual(execution["env"]["NEXTEST_PARTITION"], "${{ matrix.partition }}")
            self.assertIn('"$NEXTEST_PARTITION"', execution["run"])
            self.assertNotIn("continue-on-error", execution)
            upload = next(s for s in job["steps"] if s.get("uses", "").startswith("actions/upload-artifact@"))
            self.assertIn("${{ strategy.job-index }}", upload["with"]["name"])
            for state in ("failure", "cancelled", "skipped"):
                results = self.result("true")
                results[name]["result"] = state
                self.assertNotEqual(self.run_gate(results).returncode, 0)

    def test_native_submodule_retries_precede_payload_consumption_and_fail_closed(self):
        for name in ("embedded-e2e", "cross-chain-e2e"):
            steps = self.jobs[name]["steps"]
            checkout = next(step for step in steps if step.get("uses", "").startswith("actions/checkout@"))
            self.assertFalse(checkout["with"]["persist-credentials"])
            self.assertNotIn("submodules", checkout["with"])
            initialize = next(step for step in steps if step.get("run") == "bash scripts/ci/init-submodules.sh")
            payload = next(step for step in steps if step.get("uses") == "./.github/actions/native-test-artifact")
            self.assertEqual(initialize["timeout-minutes"], 6)
            self.assertNotIn("continue-on-error", initialize)
            self.assertLess(steps.index(checkout), steps.index(initialize))
            self.assertLess(steps.index(initialize), steps.index(payload))

    def test_promotion_is_after_the_gate_and_only_on_main(self):
        job = self.jobs["ci-result"]
        promotion = job["steps"][1]
        self.assertEqual(promotion["if"],
                         "${{ success() && github.ref == 'refs/heads/main' && needs.build-runtime.outputs.published == 'true' }}")
        self.assertFalse(job["concurrency"]["cancel-in-progress"])
        self.assertIn("github.ref", job["concurrency"]["group"])
        self.assertEqual(job["permissions"]["packages"], "write")
        self.assertEqual(promotion["env"]["IMAGES"], "${{ needs.build-runtime.outputs.images }}")
        producer = yaml.safe_load((REPO / ".github/workflows/build-runtime.yml").read_text())
        trigger = producer.get("on", producer.get(True))
        self.assertEqual(trigger["workflow_call"]["outputs"]["images"]["value"],
                         "${{ jobs.build.outputs.images }}")
        self.assertEqual(producer["jobs"]["build"]["outputs"]["images"], "${{ steps.payloads.outputs.images }}")

    def promote(self, *, current=True, fail_api=False, fail_publish=False, images=None):
        with tempfile.TemporaryDirectory(prefix="eez-image-promotion.") as directory:
            root = Path(directory)
            shim = r'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
tool = Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ["PROMOTION_LOG"], "a") as log:
    log.write(json.dumps([tool, *args]) + "\n")
if tool == "gh":
    if os.environ["FAIL_API"] == "true": sys.exit(1)
    print(os.environ["MAIN_HEAD"])
elif args[0] == "login":
    assert sys.stdin.read() == "fixture-token"
elif args[:3] == ["buildx", "imagetools", "create"]:
    if os.environ["FAIL_PUBLISH"] == "true": sys.exit(1)
elif args[0] != "logout":
    raise SystemExit("Unexpected Docker operation")
'''
            for name in ("docker", "gh"):
                path = root / name
                path.write_text(shim)
                path.chmod(0o755)
            references = {role: {"reference": f"ghcr.io/eduadiez/rollupx-{suffix}@sha256:" + digit * 64}
                          for role, suffix, digit in (("node", "node", "1"),
                                                      ("signer", "proof-signer", "2"),
                                                      ("deploy", "deploy", "3"))}
            result = subprocess.run(
                ["bash", "-e", "-o", "pipefail", "-c", self.jobs["ci-result"]["steps"][1]["run"]],
                text=True, capture_output=True, env={**os.environ,
                    "PATH": str(root) + os.pathsep + os.environ["PATH"],
                    "GH_TOKEN": "fixture-token", "GITHUB_ACTOR": "operator",
                    "GITHUB_REPOSITORY": "eduadiez/rollupX", "GITHUB_SHA": "a" * 40,
                    "GITHUB_STEP_SUMMARY": str(root / "summary"),
                    "IMAGES": json.dumps(references if images is None else images),
                    "MAIN_HEAD": ("a" if current else "b") * 40,
                    "FAIL_API": str(fail_api).lower(), "FAIL_PUBLISH": str(fail_publish).lower(),
                    "PROMOTION_LOG": str(root / "commands"),
                },
            )
            commands = [json.loads(line) for line in (root / "commands").read_text().splitlines()]
            copies = [command for command in commands if command[1:4] == ["buildx", "imagetools", "create"]]
            return result, copies, references

    def test_promotion_tags_exact_tested_digests_with_bare_commit_and_latest(self):
        result, copies, images = self.promote()
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = {(image["reference"].split("@")[0] + ":" + tag, image["reference"])
                    for image in images.values() for tag in ("a" * 40, "latest")}
        self.assertEqual({(c[c.index("--tag") + 1], c[-1]) for c in copies}, expected)
        self.assertEqual(len(copies), 6)
        self.assertTrue(all("--prefer-index=false" in c for c in copies))

    def test_older_run_publishes_commit_tags_without_moving_latest(self):
        result, copies, _ = self.promote(current=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(copies), 3)
        self.assertTrue(all(c[c.index("--tag") + 1].endswith(":" + "a" * 40) for c in copies))
        self.assertIn("latest unchanged", result.stdout)

    def test_failed_lookup_or_publication_fails_ci_without_claiming_release(self):
        result, copies, _ = self.promote(fail_api=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(copies), 3)
        self.assertFalse(any(c[c.index("--tag") + 1].endswith(":latest") for c in copies))
        result, copies, _ = self.promote(fail_publish=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(copies), 1)

    def test_missing_producer_images_fail_before_tagging(self):
        for images in ({}, {"deploy": {"reference": "ghcr.io/eduadiez/rollupx-deploy@sha256:" + "3" * 64}},
                       {role: {"reference": "ghcr.io/eduadiez/rollupx-node:latest"}
                        for role in ("node", "signer", "deploy")}):
            with self.subTest(images=images):
                result, copies, _ = self.promote(images=images)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(copies, [])

    def test_initial_lanes_keep_lint_unit_and_runtime_checks(self):
        self.assertEqual({name for name, job in self.jobs.items() if not job.get("needs")},
                         {"build-runtime", "lint", "debug-unit-tests", "caller-contract-changes"})
        lint = "\n".join(s.get("run", "") for s in self.jobs["lint"]["steps"])
        for command in ("cargo fmt", "cargo deny check", "cargo audit", "cargo clippy",
                        "unittest discover"):
            self.assertIn(command, lint)
        self.assertNotIn("contract-tests", self.jobs)
        network = (REPO / "testing/kurtosis/run-ci.sh").read_text()
        self.assertIn('bash "$REPO/scripts/update-eezl2-genesis.sh" --check', network)
        self.assertLess(network.index("update-eezl2-genesis.sh"), network.index('bash "$HERE/start.sh"'))

    def test_lint_initializes_one_target_and_preserves_optional_hosted_caching(self):
        steps = self.jobs["lint"]["steps"]
        commands = [step.get("run", "") for step in steps]
        init = commands.index("bash scripts/ci/init-cargo-target.sh")
        self.assertEqual(commands.count(commands[init]), 1)
        self.assertLess(init, next(i for i, cmd in enumerate(commands) if "cargo fmt" in cmd))
        self.assertLess(init, next(i for i, cmd in enumerate(commands) if "cargo clippy" in cmd))
        self.assertEqual(self.jobs["lint"]["env"]["CARGO_INCREMENTAL"], "0")
        cache = next(s for s in steps if s.get("uses", "").startswith("Swatinem/rust-cache@"))
        self.assertEqual(cache["if"], "${{ runner.environment == 'github-hosted' }}")
        for key in ("cache-targets", "cache-on-failure", "cache-bin"):
            self.assertEqual(cache["with"][key], "false")
        compiler = next(s for s in steps if s.get("uses") == "./.github/actions/compiler-cache")
        self.assertEqual(compiler["with"]["enabled"], "${{ vars.CI_COMPILER_CACHE != 'false' }}")

    def test_lint_installs_cast_before_tests_that_decode_real_transactions(self):
        steps = self.jobs["lint"]["steps"]
        install = next(i for i, step in enumerate(steps)
                       if step.get("uses", "").startswith("foundry-rs/foundry-toolchain@"))
        tests = next(i for i, step in enumerate(steps)
                     if "unittest discover" in step.get("run", ""))
        self.assertLess(install, tests)
        self.assertEqual(steps[install]["with"], {"version": "v1.7.1"})

    def test_kurtosis_consumer_requires_publication_and_unconditional_login(self):
        caller = self.jobs["kurtosis-e2e"]
        self.assertEqual(caller["if"], "${{ needs.build-runtime.outputs.published == 'true' }}")
        self.assertEqual(set(caller["with"]), {"runtime-ref"})
        workflow = yaml.safe_load((REPO / ".github/workflows/kurtosis-e2e.yml").read_text())
        trigger = workflow.get("on", workflow.get(True))  # PyYAML's YAML 1.1 parses 'on' as true.
        inputs = trigger["workflow_call"]["inputs"]
        self.assertTrue(inputs["runtime-ref"]["required"])
        # Optional caller inputs must default to the upstream behavior.
        self.assertEqual({name: spec["default"] for name, spec in inputs.items() if name != "runtime-ref"}, {
            "source-repository": "", "source-sha": "", "scenarios": '["all"]', "forge-build-threads": "1",
            "extra-followers": "[]", "proof-signer-image": "", "composer-image": "",
            "images-artifact": ""})
        steps = workflow["jobs"]["kurtosis-e2e"]["steps"]
        self.assertFalse(any("init-cargo-target.sh" in s.get("run", "") for s in steps))
        diagnostics = next(s for s in steps if s.get("run") == "bash scripts/ci/cargo-failure-diagnostics.sh")
        self.assertEqual(diagnostics["if"], "failure()")
        login = next(s for s in steps if s.get("id") == "ghcr-login")
        self.assertNotIn("if", login)
        prepare = next(s for s in steps if "prepare-runtime-artifacts.sh" in s.get("run", ""))
        self.assertEqual(prepare["env"]["EEZ_EXPECT_PUBLISHED"], "true")
        self.assertLess(steps.index(login), steps.index(prepare))

    def test_caller_self_test_runs_only_for_published_contract_changes(self):
        for mode in ("true", "false"):
            for changed in ("true", "false"):
                with self.subTest(published=mode, changed=changed):
                    results = self.result(mode, changed=changed)
                    self.assertEqual(self.run_gate(results).returncode, 0)
                    for name in self.CALLER:
                        broken = copy.deepcopy(results)
                        broken[name]["result"] = "success" if broken[name]["result"] == "skipped" else "skipped"
                        self.assertNotEqual(self.run_gate(broken).returncode, 0, name)
        for changed in (None, "", "maybe"):
            with self.subTest(changed=changed):
                self.assertNotEqual(self.run_gate(self.result("true", changed=changed)).returncode, 0)

    def test_caller_self_test_calls_the_reusable_workflows_with_the_candidate_signer(self):
        images = self.jobs["caller-images"]
        self.assertEqual(set(images["needs"]), {"build-runtime", "caller-contract-changes"})
        self.assertEqual(images["if"], "${{ needs.build-runtime.outputs.published == 'true' && "
                                       "needs.caller-contract-changes.outputs.changed == 'true' }}")
        save = images["steps"][0]
        caller_image = save["env"]["CALLER_IMAGE"]
        self.assertEqual(save["env"]["ARTIFACT"], "caller-images-${{ github.run_id }}-${{ github.run_attempt }}")
        self.assertIn("docker pull", save["run"])
        self.assertIn('docker save "$CALLER_IMAGE"', save["run"])
        self.assertEqual(images["steps"][1]["with"]["name"], "${{ steps.save.outputs.artifact }}")
        for name, workflow, image_input in (("caller-kurtosis-e2e", "kurtosis-e2e.yml", "proof-signer-image"),
                                            ("caller-native-e2e", "native-e2e.yml", "external-proof-signer-image")):
            with self.subTest(job=name):
                job = self.jobs[name]
                self.assertEqual(job["uses"], f"./.github/workflows/{workflow}")
                self.assertEqual(set(job["needs"]), {"build-runtime", "caller-images"})
                self.assertNotIn("if", job)
                self.assertEqual(job["permissions"], {"contents": "read", "packages": "read"})
                inputs, _ = self.caller_steps(workflow, workflow.removesuffix(".yml"))
                self.assertLessEqual(set(job["with"]), set(inputs))
                self.assertEqual(job["with"][image_input], caller_image)
                self.assertEqual(job["with"]["images-artifact"], "${{ needs.caller-images.outputs.artifact }}")
                self.assertEqual(job["with"]["source-repository"], "${{ github.repository }}")
                self.assertEqual(job["with"]["source-sha"], "${{ github.sha }}")
                for entry in json.loads(job["with"].get("scenarios", job["with"].get("tests", "[]"))):
                    self.assertTrue(entry)
        self.assertEqual(json.loads(self.jobs["caller-kurtosis-e2e"]["with"]["scenarios"]), ["waves-basic"])
        self.assertEqual(json.loads(self.jobs["caller-native-e2e"]["with"]["tests"]),
                         ["test(=streaming::shared_stateless_signer_composers_recover_from_native_l1_reorg)"])

    def test_caller_contract_changes_select_the_self_test(self):
        detect = self.jobs["caller-contract-changes"]["steps"][1]
        with tempfile.TemporaryDirectory() as directory:
            def git(*command):
                return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false",
                                       *command], cwd=directory, check=True, capture_output=True,
                                      text=True).stdout.strip()

            def commit(path):
                Path(directory, path).parent.mkdir(parents=True, exist_ok=True)
                Path(directory, path).write_text(str(len(git("log", "--oneline", "--all").splitlines())))
                git("add", "-A")
                git("commit", "-q", "-m", path)
                return git("rev-parse", "HEAD")

            git("init", "-q")
            commit("README.md")
            for path, changed in (("crates/eez-testkit/src/external.rs", "true"), ("README.md", "false"),
                                  ("testing/kurtosis/run-ci.sh", "true"), ("crates/eez-node/src/lib.rs", "false"),
                                  (".github/workflows/native-e2e.yml", "true"),
                                  ("scripts/ci/check-external-proof-signer.sh", "true"),
                                  (".github/workflows/ci.yml", "true"),
                                  ("crates/eez-node-e2e/tests/streaming.rs", "true"),
                                  ("crates/eez-node-e2e/tests/queue_reorg.rs", "false"),
                                  ("scripts/ci/install-kurtosis.sh", "true"),
                                  ("scripts/ci/install-nextest.sh", "true"),
                                  ("crates/eez-node-e2e/tests/streaming/deadlines.rs", "true"),
                                  (".config/nextest.toml", "true")):
                before = git("rev-parse", "HEAD")
                commit(path)
                for event, base, expected in (("push", before, changed), ("pull_request", "", changed),
                                              ("workflow_dispatch", "", "true"), ("push", "0" * 40, "true")):
                    with self.subTest(path=path, event=event, base=base):
                        with tempfile.NamedTemporaryFile("r") as output:
                            result = subprocess.run(["bash", "-e", "-c", detect["run"]], cwd=directory,
                                                    capture_output=True, text=True, timeout=10,
                                                    env=dict(os.environ, EVENT=event, BEFORE=base,
                                                             GITHUB_OUTPUT=output.name))
                            self.assertEqual(result.returncode, 0, result.stderr)
                            self.assertEqual(Path(output.name).read_text(), f"changed={expected}\n")

    def caller_steps(self, path, job):
        workflow = yaml.safe_load((REPO / ".github/workflows" / path).read_text())
        trigger = workflow.get("on", workflow.get(True))  # PyYAML's YAML 1.1 parses 'on' as true.
        return trigger["workflow_call"]["inputs"], workflow["jobs"][job]

    def run_input_check(self, step, **env):
        return subprocess.run(["bash", "-e", "-c", step["run"]], env=dict(os.environ, **env),
                              capture_output=True, text=True, timeout=10)

    SOURCE_CASES = ((("", ""), True), (("eez-association/eez-rollupX", "c" * 40), True),
                    (("eez-association/eez-rollupX", ""), False), (("", "c" * 40), False),
                    (("eez-association/eez-rollupX", "main"), False))

    def check_source_inputs(self, step, **env):
        for (repository, sha), passes in self.SOURCE_CASES:
            with self.subTest(repository=repository, sha=sha):
                result = self.run_input_check(step, SOURCE_REPOSITORY=repository, SOURCE_SHA=sha, **env)
                self.assertEqual(result.returncode == 0, passes, result.stderr)

    def test_kurtosis_caller_inputs_reach_only_their_gated_steps(self):
        _, job = self.caller_steps("kurtosis-e2e.yml", "kurtosis-e2e")
        self.assertEqual(job["strategy"], {"fail-fast": False, "matrix": {"scenario": "${{ fromJSON(inputs.scenarios) }}"}})
        self.assertIn("matrix.scenario == 'all' && 'Kurtosis E2E'", job["name"])
        self.assertEqual({name: job["env"][name] for name in (
            "EEZ_CI_SCENARIO", "EEZ_FORGE_BUILD_THREADS", "EEZ_EXTRA_FOLLOWERS", "EEZ_EXTRA_COMPOSER_IMAGE",
            "EEZ_SOURCE_REPOSITORY", "EEZ_SOURCE_SHA")}, {
            "EEZ_CI_SCENARIO": "${{ matrix.scenario }}",
            "EEZ_FORGE_BUILD_THREADS": "${{ inputs.forge-build-threads }}",
            "EEZ_EXTRA_FOLLOWERS": "${{ inputs.extra-followers }}",
            "EEZ_EXTRA_COMPOSER_IMAGE": "${{ inputs.composer-image }}",
            "EEZ_SOURCE_REPOSITORY": "${{ inputs.source-repository }}",
            "EEZ_SOURCE_SHA": "${{ inputs.source-sha }}"})
        self.assertNotIn("EEZ_PROOF_SIGNER_IMAGE", job["env"])
        steps = job["steps"]
        by_name = {step.get("name"): step for step in steps}
        self.assertEqual(steps[0]["name"], "Check caller inputs")
        self.check_source_inputs(steps[0])
        self.assertEqual(steps[1]["with"]["repository"], "${{ inputs.source-repository || github.repository }}")
        self.assertEqual(steps[1]["with"]["ref"], "${{ inputs.source-sha }}")
        self.assertEqual(by_name["Use the caller's proof signer image"]["if"], "${{ inputs.proof-signer-image != '' }}")
        for name in ("Download caller images", "Load caller images"):
            self.assertEqual(by_name[name]["if"], "${{ inputs.images-artifact != '' }}")
        self.assertIn("load-caller-images.sh", by_name["Load caller images"]["run"])
        upload = next(step for step in steps if step.get("uses", "").startswith("actions/upload-artifact@"))
        self.assertIn("matrix.scenario == 'all' && format('kurtosis-e2e-{0}-{1}', github.run_id, github.run_attempt)",
                      upload["with"]["name"])
        signer = by_name["Use the caller's proof signer image"]
        with tempfile.NamedTemporaryFile("r") as github_env:
            for image, passes in (("my-prover:eez", True), ("my-prover:eez\nEEZ_NODE_IMAGE=x", False),
                                  ("--privileged", False), ("my prover", False)):
                with self.subTest(image=image):
                    result = self.run_input_check(signer, IMAGE=image, GITHUB_ENV=github_env.name)
                    self.assertEqual(result.returncode == 0, passes, result.stderr)
            self.assertEqual(Path(github_env.name).read_text(), "EEZ_PROOF_SIGNER_IMAGE=my-prover:eez\n")

    def test_kurtosis_caller_followers_are_checked_before_their_images_load(self):
        _, job = self.caller_steps("kurtosis-e2e.yml", "kurtosis-e2e")
        load = next(step for step in job["steps"] if step.get("name") == "Load caller images")
        with tempfile.TemporaryDirectory() as directory:
            loader = Path(directory, "scripts/ci/load-caller-images.sh")
            loader.parent.mkdir(parents=True)
            loader.write_text('printf "%s\\n" "$@" > "$ARGUMENTS"\n')
            arguments = Path(directory, "arguments")
            for followers, loaded in (
                ("[]", ["/runner/caller-images", "my-prover:eez", "", ""]),
                ('[{"name": "my-follower", "image": "client:eez"}]',
                 ["/runner/caller-images", "my-prover:eez", "", "client:eez"]),
                ('{"name": "my-follower", "image": "client:eez"}', None),
                ('[{"name": "my-follower"}]', None),
                ('[{"name": "my-follower", "image": "--privileged"}]', None),
                ("not json", None),
            ):
                with self.subTest(followers=followers):
                    arguments.unlink(missing_ok=True)
                    result = subprocess.run(["bash", "-e", "-c", load["run"]], cwd=directory, capture_output=True,
                                            text=True, timeout=10, env=dict(
                                                os.environ, EEZ_EXTRA_FOLLOWERS=followers, RUNNER_TEMP="/runner",
                                                PROOF_SIGNER_IMAGE="my-prover:eez", EEZ_EXTRA_COMPOSER_IMAGE="",
                                                ARGUMENTS=str(arguments)))
                    self.assertEqual(result.returncode == 0, loaded is not None, result.stderr)
                    self.assertEqual(arguments.read_text().splitlines() if arguments.exists() else None, loaded)

    def test_native_caller_workflow_defaults_gates_and_input_checks(self):
        inputs, job = self.caller_steps("native-e2e.yml", "native-e2e")
        self.assertEqual({name for name, spec in inputs.items() if spec.get("required")}, {"tests-ref", "tests"})
        self.assertEqual({name: spec["default"] for name, spec in inputs.items() if not spec.get("required")}, {
            "source-repository": "", "source-sha": "", "suite": "cross-chain", "external-proof-signer-image": "",
            "external-follower-image": "", "external-follower-env": "{}", "images-artifact": ""})
        self.assertEqual(job["strategy"]["matrix"]["test"], "${{ fromJSON(inputs.tests) }}")
        self.assertEqual(job["env"]["EEZ_NATIVE_TEST_FILTER"], "${{ matrix.test }}")
        self.assertEqual(job["env"]["EEZ_TEST_EXTERNAL_PROOF_SIGNER_IMAGE"], "${{ inputs.external-proof-signer-image }}")
        self.assertEqual(job["env"]["EEZ_TEST_EXTERNAL_FOLLOWER_IMAGE"], "${{ inputs.external-follower-image }}")
        self.assertEqual(job["env"]["EEZ_TEST_EXTERNAL_FOLLOWER_ENV"], "${{ inputs.external-follower-env }}")
        self.assertEqual(job["env"]["EEZ_SOURCE_REPOSITORY"], "${{ inputs.source-repository }}")
        self.assertEqual(job["env"]["EEZ_SOURCE_SHA"], "${{ inputs.source-sha }}")
        steps = job["steps"]
        by_name = {step.get("name"): step for step in steps}
        self.assertEqual(steps[0]["name"], "Check caller inputs")
        self.assertEqual(steps[1]["with"]["repository"], "${{ inputs.source-repository || github.repository }}")
        for name in ("Download caller images", "Load caller images"):
            self.assertEqual(by_name[name]["if"], "${{ inputs.images-artifact != '' }}")
        self.assertIn("load-caller-images.sh", by_name["Load caller images"]["run"])
        self.assertEqual(by_name["Check that the external proof signer signed"]["if"],
                         "${{ inputs.external-proof-signer-image != '' }}")
        cleanup = by_name["Remove external containers"]
        self.assertEqual(cleanup["if"], "always()")
        for label in ("eez.test.external-proof-signer=1", "eez.test.external-follower=1"):
            self.assertIn(label, cleanup["run"])
        self.assertEqual(cleanup["run"].count("--filter"), 1)
        self.assertIn('docker logs "$container"', cleanup["run"])
        self.assertLess(cleanup["run"].index("docker logs"), cleanup["run"].index("docker rm"))
        self.assertLess(steps.index(cleanup), steps.index(next(
            step for step in steps if step.get("uses", "").startswith("actions/upload-artifact@"))))
        follower = by_name["Check that the external follower ran"]
        self.assertEqual(follower["if"], "${{ inputs.external-follower-image != '' }}")
        with tempfile.TemporaryDirectory() as directory:
            logs = Path(directory, "artifacts/cross-chain-e2e/logs")
            logs.mkdir(parents=True)
            run = dict(cwd=directory, env=dict(os.environ, SUITE="cross-chain"), capture_output=True, text=True)
            self.assertNotEqual(subprocess.run(["bash", "-e", "-c", follower["run"]], **run).returncode, 0)
            (logs / "eez-external-follower-1-0.log").write_text("ready\n")
            self.assertEqual(subprocess.run(["bash", "-e", "-c", follower["run"]], **run).returncode, 0)
        self.check_source_inputs(steps[0], FOLLOWER_ENV="{}", SUITE="cross-chain")
        for follower_env, passes in (
            ('{"MY_FLAG": "1"}', True),
            ('{"MY_FLAG": 1}', False),
            ("[]", False),
            ('{"EEZ_RPC_PORT": "1"}', False),
            ('{"EEZ_L2_REFERENCE_RPC_URL": "http://other"}', False),
            ('{"DOCKER_HOST": "tcp://other"}', False),
            ('{"LD_PRELOAD": "x.so"}', False),
            ('{"PATH": "/tmp"}', False),
            ('{"MY FLAG": "1"}', False),
            ('{"MY_FLAG": "a\\nB=c"}', False),
        ):
            with self.subTest(follower_env=follower_env):
                result = self.run_input_check(steps[0], SOURCE_REPOSITORY="", SOURCE_SHA="",
                                              FOLLOWER_ENV=follower_env, SUITE="cross-chain")
                self.assertEqual(result.returncode == 0, passes, result.stderr)
        for suite, passes in (("embedded", True), ("cross-chain", True), ("../..", False), ("", False)):
            with self.subTest(suite=suite):
                result = self.run_input_check(steps[0], SOURCE_REPOSITORY="", SOURCE_SHA="",
                                              FOLLOWER_ENV="{}", SUITE=suite)
                self.assertEqual(result.returncode == 0, passes, result.stderr)

    def test_every_job_uses_hosted_runners_without_selection_overrides(self):
        # A default is insufficient: stale repo variables or reusable-workflow
        # inputs must not route public PR code back onto a private runner.
        for path in (REPO / ".github/workflows").glob("*.yml"):
            workflow = yaml.safe_load(path.read_text())
            trigger = workflow.get("on", workflow.get(True))
            for event in ("workflow_dispatch", "workflow_call"):
                inputs = (trigger.get(event) or {}).get("inputs", {})
                with self.subTest(path=path.name, event=event):
                    self.assertFalse({"runner", "cargo-state-cache"} & set(inputs))
            for name, job in workflow["jobs"].items():
                with self.subTest(path=path.name, job=name):
                    if "uses" in job:
                        self.assertFalse({"runner", "cargo-state-cache"} & set(job.get("with", {})))
                    else:
                        self.assertEqual(job["runs-on"], "ubuntu-24.04")

    def test_success_never_uploads_diagnostics_and_quota_never_hides_test_failure(self):
        for path in (REPO / ".github/workflows").glob("*.yml"):
            for name, job in yaml.safe_load(path.read_text())["jobs"].items():
                for step in job.get("steps", []):
                    if step.get("uses", "").startswith("actions/upload-artifact@"):
                        with self.subTest(path=path, step=step["name"]):
                            if path.name == "ci.yml" and name == "caller-images":
                                # The caller self-test consumes this archive in later jobs.
                                self.assertNotIn("if", step)
                                self.assertFalse(step.get("continue-on-error", False))
                                self.assertEqual(step["with"]["retention-days"], 1)
                            elif path.name == "ci.yml" and name == "streaming-deadline-measurement":
                                # This job's successful measurements are requested
                                # results, not default-run diagnostic uploads.
                                self.assertEqual(job["if"], "${{ github.event_name == 'workflow_dispatch' && inputs.measure_streaming_deadlines && needs.build-runtime.outputs.published == 'true' }}")
                                self.assertEqual(step["if"], "always()")
                                self.assertFalse(step.get("continue-on-error", False))
                                self.assertEqual(step["with"]["path"].split(), [
                                    "artifacts/streaming-deadlines", "artifacts/streaming-deadlines.artifact-provenance.json",
                                    "artifacts/streaming-deadlines.artifact-post.json", "artifacts/streaming-deadlines.log"])
                            else:
                                self.assertIn("failure()", step["if"])
                                self.assertTrue(step["continue-on-error"])
                            self.assertLessEqual(step["with"]["retention-days"], 3)

    def test_no_publication_kurtosis_requires_verified_candidate(self):
        steps = yaml.safe_load((REPO / ".github/workflows/build-runtime.yml").read_text())["jobs"]["build"]["steps"]
        by_id = {s["id"]: s for s in steps if "id" in s}
        self.assertIn("steps.local-runtime.outcome == 'success'", by_id["local-kurtosis"]["if"])
        self.assertIn("prepare-runtime-artifacts.sh", by_id["local-runtime"]["run"])
        self.assertEqual(by_id["local-runtime"]["env"]["EEZ_EXPECT_PUBLISHED"], "false")
        self.assertTrue(all(not s.get("continue-on-error", False) for s in steps if "run" in s))

    def test_hosted_protocol_concurrency_is_bounded_in_both_publication_paths(self):
        workflow = yaml.safe_load((REPO / ".github/workflows/kurtosis-e2e.yml").read_text())
        self.assertEqual(workflow["jobs"]["kurtosis-e2e"]["env"]["EEZ_PROTOCOL_MAX_PARALLEL"], "4")
        producer = yaml.safe_load((REPO / ".github/workflows/build-runtime.yml").read_text())
        local = next(s for s in producer["jobs"]["build"]["steps"]
                     if s.get("run") == "bash testing/kurtosis/run-ci.sh")
        self.assertEqual(local["env"]["EEZ_PROTOCOL_MAX_PARALLEL"], "4")

    def test_kurtosis_protocol_compiler_cache_is_exact_and_precedes_the_suite(self):
        steps = yaml.safe_load((REPO / ".github/workflows/kurtosis-e2e.yml").read_text())["jobs"]["kurtosis-e2e"]["steps"]
        caches = [s for s in steps if s.get("uses", "").startswith("actions/cache@")]
        self.assertEqual(len(caches), 1)
        cache = caches[0]
        self.assertRegex(cache["uses"], r"^actions/cache@[0-9a-f]{40}( |$)")
        self.assertEqual(set(cache["with"]), {"path", "key"})  # no restore-keys prefix fallback
        self.assertEqual(cache["with"]["path"].split(), ["eez-core-protocol/out", "eez-core-protocol/cache"])
        self.assertIn("foundry-v1.7.1", cache["with"]["key"])
        self.assertIn("steps.protocol-cache-key.outputs.pin", cache["with"]["key"])
        key = next(s for s in steps if s.get("id") == "protocol-cache-key")
        self.assertIn("git rev-parse HEAD:eez-core-protocol", key["run"])
        index = {s.get("name"): i for i, s in enumerate(steps)}
        self.assertLess(index["Initialize submodules"], steps.index(cache))
        self.assertLess(steps.index(cache), index["Run Enclave"])
        foundry = next(s for s in steps if s.get("uses", "").startswith("foundry-rs/foundry-toolchain@"))
        self.assertEqual(foundry["with"]["version"], "v1.7.1")

    def test_compile_cap_is_not_repository_configuration(self):
        # The producer sizes the cap from its Docker daemon. Overrides belong to
        # the runner environment (the DinD sidecar's limits), not to workflows.
        job = yaml.safe_load((REPO / ".github/workflows/build-runtime.yml").read_text())["jobs"]["build"]
        self.assertFalse({"EEZ_CI_BUILD_CPUS", "EEZ_CI_BUILD_MEMORY"} & set(job["env"]))
        for path in (REPO / ".github").rglob("*.yml"):
            with self.subTest(path=path.name):
                text = path.read_text()
                for name in ("CI_BUILD_CPUS", "CI_BUILD_MEMORY"):
                    self.assertNotIn(name, text)

    def test_hosted_build_cannot_enable_or_restore_homelab_cargo_state(self):
        workflow = yaml.safe_load((REPO / ".github/workflows/build-runtime.yml").read_text())
        job = workflow["jobs"]["build"]
        steps = job["steps"]
        by_id = {s["id"]: s for s in steps if "id" in s}
        self.assertEqual(job["env"]["EEZ_CARGO_STATE_CACHE"], "false")
        self.assertFalse({"cargo-state", "cargo-restore", "cargo-export"} & set(by_id))
        self.assertFalse(any(s.get("uses", "").startswith("actions/cache/") for s in steps))
        unit = next(s for s in steps if '--suite producer' in s.get("run", ""))
        build = next(s for s in steps if s.get("run") == 'bash scripts/ci/build-runtime-artifacts.sh')
        self.assertLess(steps.index(build), steps.index(unit))
        self.assertNotIn("continue-on-error", unit)
        self.assertNotIn("continue-on-error", build)


if __name__ == "__main__":
    unittest.main()
