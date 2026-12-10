"""Caller images: archive loading and the external proof-signer check."""
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[3]
DOCKER = """#!/bin/sh
echo "$*" >> "$TRACE"
if [ -n "${LOADED:-}" ]; then
    printf '%s\\n' "$LOADED"
else
    tar -xOf "$3" manifest.json | jq -r '.[].RepoTags[] | "Loaded image: " + .'
fi
"""


class CallerImageTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="eez-caller-images.")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.archives = self.root / "archives"
        self.archives.mkdir()
        tools = self.root / "bin"
        tools.mkdir()
        (tools / "docker").write_text(DOCKER)
        (tools / "docker").chmod(0o755)
        self.trace = self.root / "trace"
        self.env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"], TRACE=str(self.trace))

    def archive(self, name, *tags, key="RepoTags"):
        manifest = json.dumps([{"Config": "config.json", key: list(tags), "Layers": []}]).encode()
        with tarfile.open(self.archives / name, "w") as archive:
            entry = tarfile.TarInfo("manifest.json")
            entry.size = len(manifest)
            archive.addfile(entry, io.BytesIO(manifest))

    def load(self, *images, **env):
        return subprocess.run(["bash", str(REPO / "scripts/ci/load-caller-images.sh"), str(self.archives), *images],
                              env=dict(self.env, **env), capture_output=True, text=True, timeout=10)

    def reset(self):
        for archive in self.archives.iterdir():
            archive.unlink()
        self.trace.unlink(missing_ok=True)

    def loaded(self):
        return self.trace.read_text().splitlines() if self.trace.exists() else []

    def test_archives_of_caller_inputs_are_loaded(self):
        self.archive("follower.tar", "my-client:eez")
        self.archive("signer.tar", "my-prover:latest")
        result = self.load("", "my-client:eez", "my-prover")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertCountEqual(self.loaded(), [f"load --input {self.archives / name}"
                                              for name in ("follower.tar", "signer.tar")])

    def test_an_archive_cannot_replace_another_image(self):
        for tags in (("eez-node:ci-abc",), ("my-client:eez", "eez-proof-signer:ci-abc"), (),
                     ("client:eez",), ("my-client:eez-old",), ("my-client",)):
            with self.subTest(tags=tags):
                self.reset()
                self.archive("images.tar", *tags)
                result = self.load("my-client:eez")
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.loaded(), [])

    def test_one_invalid_archive_loads_nothing(self):
        self.archive("a-valid.tar", "my-client:eez")
        self.archive("b-invalid.tar", "eez-node:ci-abc")
        result = self.load("my-client:eez")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("b-invalid.tar", result.stderr)
        self.assertEqual(self.loaded(), [])

    def test_an_input_cannot_name_an_image_of_the_kurtosis_network(self):
        for image in ("ghcr.io/paradigmxyz/reth:latest", "sigp/lighthouse:v8.1.2",
                      "docker.io/sigp/lighthouse:v8.1.2", "ethpandaops/mev-boost:develop",
                      "ethpandaops/reth-rbuilder:develop"):
            with self.subTest(image=image):
                self.reset()
                self.archive("images.tar", image)
                result = self.load(image)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("image of the Kurtosis network", result.stderr)
                self.assertEqual(self.loaded(), [])

    def test_a_tag_key_in_another_case_is_rejected(self):
        self.archive("images.tar", "eez-node:ci-abc", key="repoTags")
        result = self.load("my-client:eez")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.loaded(), [])

    def test_what_docker_loaded_must_be_an_input(self):
        self.archive("images.tar", "my-client:eez")
        image_id = "Loaded image ID: sha256:" + "a" * 64
        for output, passes in (("Loaded image: eez-node:ci-abc", False), (image_id, False), ("nothing", False),
                               ("Loaded image: my-client:eez\n" + image_id, True),
                               ("Loaded image: my-client:eez\nLoaded image: eez-node:ci-abc", False)):
            with self.subTest(output=output):
                self.trace.unlink(missing_ok=True)
                result = self.load("my-client:eez", LOADED=output)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)

    def test_missing_archives_fail(self):
        result = self.load("my-client:eez")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no image archive", result.stderr)


class ExternalProofSignerCheckTest(unittest.TestCase):
    MARKER = "external proof signer: image my-prover:eez, container c, listener 127.0.0.1:1\n"
    SIGNED = '{"fields":{"event_name":"eez.proof_signer.window_signed","rpc_version":2}}\n'

    def check(self, logs):
        with tempfile.TemporaryDirectory(prefix="eez-external-signer.") as directory:
            for name, text in logs.items():
                Path(directory, name).write_text(text)
            return subprocess.run(["bash", str(REPO / "scripts/ci/check-external-proof-signer.sh"), directory],
                                  capture_output=True, text=True, timeout=10)

    def test_external_signers_must_sign_a_window_in_the_native_test_layout(self):
        native = {"eez-proof-signer-1-0.log": self.SIGNED}
        top_level = '{"event_name":"eez.proof_signer.window_signed","rpc_version":2}\n'
        cases = (
            ("no external signer", native, False),
            ("no signed window", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER}), False),
            ("other event", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED.replace(
                "window_signed", "window_rejected")}), False),
            ("event name at the top level", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + top_level}),
             False),
            ("no rpc_version", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED.replace(
                ',"rpc_version":2', "")}), False),
            ("other rpc_version", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED.replace(
                '"rpc_version":2', '"rpc_version":1')}), False),
            ("event name in a non-JSON line", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER +
                                                                "eez.proof_signer.window_signed rpc_version=2\n"}), False),
            ("signed", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + "not json\n" + self.SIGNED}), True),
            ("string rpc_version", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED.replace(
                '"rpc_version":2', '"rpc_version":"2"')}), True),
            ("one of two signs, the other expects no signature", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED,
                                           "eez-proof-signer-2-0.log": self.MARKER}), True),
        )
        for name, logs, passes in cases:
            with self.subTest(name=name):
                result = self.check(logs)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)

if __name__ == "__main__":
    unittest.main()
