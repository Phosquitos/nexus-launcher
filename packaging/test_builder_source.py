import re
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class BuilderSourceTests(unittest.TestCase):
    def test_builder_image_is_a_pinned_official_rust_manifest(self):
        containerfile = (ROOT / "packaging/Containerfile").read_text(encoding="utf-8")
        froms = re.findall(r"^FROM\s+(\S+)\s*$", containerfile, re.MULTILINE)
        self.assertEqual(len(froms), 1)
        match = re.fullmatch(r"docker\.io/library/rust@sha256:([0-9a-f]{64})", froms[0])
        self.assertIsNotNone(match, froms[0])

    def test_registry_mirror_is_the_same_official_namespace(self):
        config = tomllib.loads((ROOT / "packaging/registries.conf").read_text(encoding="utf-8"))
        self.assertEqual(config["unqualified-search-registries"], [])
        self.assertNotIn("credential-helpers", config)
        self.assertEqual(len(config["registry"]), 1)
        registry = config["registry"][0]
        self.assertEqual(registry["prefix"], "docker.io/library")
        self.assertEqual(registry["location"], "docker.io/library")
        self.assertIs(registry["mirror-by-digest-only"], True)
        self.assertFalse(registry.get("insecure", False))
        self.assertFalse(registry.get("blocked", False))
        self.assertEqual(len(registry["mirror"]), 1)
        mirror = registry["mirror"][0]
        self.assertEqual(mirror, {"location": "public.ecr.aws/docker/library"})

    def test_every_builder_pull_uses_the_reviewed_registry_config(self):
        build = (ROOT / "build-appimage.sh").read_text(encoding="utf-8")
        self.assertIn(
            'bash "$tmp/src/packaging/prepare-builder-base.sh" \\\n'
            '    "$tmp/src/packaging/registries.conf" \\\n'
            '    "$tmp/src/packaging/registries-docker-hub.conf" \\\n'
            '    "$tmp/context/Containerfile"',
            build,
        )
        self.assertIn("podman build --pull=never --platform linux/amd64", build)
        workflow = (ROOT / ".github/workflows/native-ci.yml").read_text(encoding="utf-8")
        self.assertIn(
            'bash "$scratch/source/packaging/prepare-builder-base.sh" \\\n'
            '            "$scratch/source/packaging/registries.conf" \\\n'
            '            "$scratch/source/packaging/registries-docker-hub.conf" \\\n'
            '            "$scratch/context/Containerfile"',
            workflow,
        )
        self.assertIn("podman build --quiet --pull=never --platform linux/amd64", workflow)

    def test_fallback_registry_is_docker_hub_only(self):
        config = tomllib.loads(
            (ROOT / "packaging/registries-docker-hub.conf").read_text(encoding="utf-8")
        )
        self.assertEqual(config["unqualified-search-registries"], [])
        self.assertNotIn("credential-helpers", config)
        self.assertEqual(config["registry"], [{
            "prefix": "docker.io/library",
            "location": "docker.io/library",
            "mirror-by-digest-only": True,
        }])


class PrepareBuilderBaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.registries = self.directory / "registries.conf"
        self.registries.write_text("unqualified-search-registries = []\n", encoding="utf-8")
        self.fallback = self.directory / "registries-docker-hub.conf"
        self.fallback.write_text("unqualified-search-registries = []\n", encoding="utf-8")
        self.containerfile = self.directory / "Containerfile"
        self.digest = "a" * 64
        self.containerfile.write_text(
            f"FROM docker.io/library/rust@sha256:{self.digest}\n", encoding="utf-8"
        )
        self.bin = self.directory / "bin"
        self.bin.mkdir()
        self.log = self.directory / "podman.log"
        self.podman = self.bin / "podman"
        self.podman.write_text(
            "#!/usr/bin/env bash\n"
            'printf "%s\\n" "$*" >> "$FAKE_LOG"\n'
            'if [[ $1 == pull ]]; then\n'
            '  printf "%s\\n" "$CONTAINERS_REGISTRIES_CONF" >> "$FAKE_LOG"\n'
            '  if [[ $CONTAINERS_REGISTRIES_CONF == "$FAKE_FALLBACK" ]]; then\n'
            "    exit ${FAKE_FALLBACK_PULL_EXIT:-0}\n"
            "  fi\n"
            "  exit ${FAKE_PULL_EXIT:-0}\n"
            "fi\n"
            'if [[ $1 == image && $2 == exists ]]; then\n'
            "  exit ${FAKE_IMAGE_EXISTS:-1}\n"
            "fi\n"
            'if [[ $1 == image && $2 == inspect ]]; then\n'
            '  case "$*" in\n'
            "    *'.Digest'*) printf '%s\\n' \"$FAKE_DIGEST\";;\n"
            "    *'.Os'*) printf '%s\\n' \"$FAKE_PLATFORM\";;\n"
            '    *) exit 3;;\n'
            "  esac\n"
            "  exit 0\n"
            "fi\n"
            "exit 3\n",
            encoding="utf-8",
        )
        self.podman.chmod(0o755)

    def run_helper(self, **extra_environment):
        environment = {
            "PATH": f"{self.bin}:/usr/bin:/bin",
            "FAKE_LOG": str(self.log),
            "FAKE_DIGEST": f"sha256:{self.digest}",
            "FAKE_PLATFORM": "linux/amd64",
            "FAKE_IMAGE_EXISTS": "1",
            "FAKE_FALLBACK": str(self.fallback),
            **extra_environment,
        }
        return subprocess.run(
            ["bash", str(ROOT / "packaging/prepare-builder-base.sh"),
             str(self.registries), str(self.fallback), str(self.containerfile)],
            env=environment, text=True, capture_output=True, check=False,
        )

    def test_pulls_pinned_base_with_reviewed_registry_config(self):
        result = self.run_helper()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(calls[0], f"image exists docker.io/library/rust@sha256:{self.digest}")
        self.assertEqual(calls[1], f"pull --platform linux/amd64 --quiet "
                                    f"docker.io/library/rust@sha256:{self.digest}")
        self.assertEqual(calls[2], str(self.registries))
        self.assertNotIn(str(self.fallback), calls)

    def test_retries_a_failed_pull_from_docker_hub(self):
        result = self.run_helper(FAKE_PULL_EXIT="125")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(calls[1], f"pull --platform linux/amd64 --quiet "
                                    f"docker.io/library/rust@sha256:{self.digest}")
        self.assertEqual(calls[2], str(self.registries))
        self.assertEqual(calls[3], f"pull --platform linux/amd64 --quiet "
                                    f"docker.io/library/rust@sha256:{self.digest}")
        self.assertEqual(calls[4], str(self.fallback))
        self.assertIn("retrying from Docker Hub", result.stderr)

    def test_fails_when_docker_hub_retry_also_fails(self):
        result = self.run_helper(FAKE_PULL_EXIT="125", FAKE_FALLBACK_PULL_EXIT="125")
        self.assertNotEqual(result.returncode, 0)
        calls = self.log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(calls[4], str(self.fallback))

    def test_reuses_a_preexisting_image_without_pulling(self):
        result = self.run_helper(FAKE_IMAGE_EXISTS="0")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(calls[0], f"image exists docker.io/library/rust@sha256:{self.digest}")
        self.assertFalse(any(call.startswith("pull ") for call in calls))

    def test_propagates_a_local_image_storage_error(self):
        result = self.run_helper(FAKE_IMAGE_EXISTS="125")
        self.assertEqual(result.returncode, 125)
        calls = self.log.read_text(encoding="utf-8").splitlines()
        self.assertFalse(any(call.startswith("pull ") for call in calls))

    def test_rejects_a_floating_tag_before_invoking_podman(self):
        self.containerfile.write_text("FROM docker.io/library/rust:1.100.0\n", encoding="utf-8")
        result = self.run_helper()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHA-256 digest", result.stderr)
        self.assertFalse(self.log.exists())

    def test_rejects_a_digest_mismatch(self):
        result = self.run_helper(FAKE_DIGEST="sha256:" + "b" * 64)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("digest mismatch", result.stderr)

    def test_rejects_a_platform_mismatch(self):
        result = self.run_helper(FAKE_PLATFORM="linux/arm64")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("platform mismatch", result.stderr)

if __name__ == "__main__":
    unittest.main()
