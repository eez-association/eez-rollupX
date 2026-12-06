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
DOCKER = '#!/bin/sh\necho "$*" >> "$TRACE"\n'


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

    def archive(self, name, *tags):
        manifest = json.dumps([{"Config": "config.json", "RepoTags": list(tags), "Layers": []}]).encode()
        with tarfile.open(self.archives / name, "w") as archive:
            entry = tarfile.TarInfo("manifest.json")
            entry.size = len(manifest)
            archive.addfile(entry, io.BytesIO(manifest))

    def load(self, *images):
        return subprocess.run(["bash", str(REPO / "scripts/ci/load-caller-images.sh"), str(self.archives), *images],
                              env=self.env, capture_output=True, text=True, timeout=10)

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
        for tags in (("eez-node:ci-abc",), ("my-client:eez", "eez-proof-signer:ci-abc"), ()):
            with self.subTest(tags=tags):
                for archive in self.archives.iterdir():
                    archive.unlink()
                self.archive("images.tar", *tags)
                result = self.load("my-client:eez")
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.loaded(), [])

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

    def test_every_external_signer_must_sign_a_window(self):
        native = {"eez-proof-signer-1-0.log": self.SIGNED}
        cases = (
            ("no external signer", native, False),
            ("no signed window", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER}), False),
            ("other event", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED.replace(
                "window_signed", "window_rejected")}), False),
            ("one of two", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED,
                                           "eez-proof-signer-2-0.log": self.MARKER}), False),
            ("signed", dict(native, **{"eez-proof-signer-1-1.log": self.MARKER + self.SIGNED}), True),
        )
        for name, logs, passes in cases:
            with self.subTest(name=name):
                result = self.check(logs)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
