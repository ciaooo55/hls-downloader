"""Unit tests for CR-P2-15: binding real shipped FFmpeg identity into CycloneDX SBOM."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
SBOM_SCRIPT = REPO_ROOT / "scripts" / "release" / "generate_sbom.py"
THIRD_PARTY_MANIFEST = REPO_ROOT / "config" / "release" / "third-party-components.json"


def _load_sbom_module():
    spec = importlib.util.spec_from_file_location("generate_sbom", SBOM_SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SBOM = _load_sbom_module()


def _write_portable_zip(zip_path: Path, ffmpeg_bytes: bytes | None) -> str | None:
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("HLSDownloader/HLSDownloader.exe", b"stub-launcher")
        if ffmpeg_bytes is not None:
            archive.writestr("HLSDownloader/app/resources/ffmpeg.exe", ffmpeg_bytes)
            return hashlib.sha256(ffmpeg_bytes).hexdigest().lower()
    return None


def _write_artifact_manifest(
    manifest_path: Path,
    *,
    ffmpeg_entry: dict | None,
) -> None:
    payload: dict = {
        "schema": 1,
        "product_version": "10.1.0",
        "package_tier": "formal",
        "ui_runtime": "native",
    }
    if ffmpeg_entry is not None:
        payload["third_party"] = {"ffmpeg": ffmpeg_entry}
    manifest_path.write_text(json.dumps(payload, indent=2), encoding="utf-8")


class TestSbomFfmpegIdentity(unittest.TestCase):
    def setUp(self) -> None:
        self.expected_version = json.loads(
            THIRD_PARTY_MANIFEST.read_text(encoding="utf-8-sig")
        )["components"][0]["version"]

    def test_parse_ffmpeg_version_accepts_release_and_btbn_banners(self) -> None:
        ver, raw = SBOM.parse_ffmpeg_version(
            "ffmpeg version n9.0.2-17-g2a571b6068-20260930 Copyright (c) 2000-2026 the FFmpeg developers\n"
            "built with gcc 15.2.0"
        )
        self.assertEqual(ver, "9.0.2")
        self.assertEqual(raw, "n9.0.2-17-g2a571b6068-20260930")

        ver2, raw2 = SBOM.parse_ffmpeg_version("ffmpeg version 9.0.2 Copyright (c) 2000-2026")
        self.assertEqual(ver2, "9.0.2")
        self.assertEqual(raw2, "9.0.2")

        ver3, raw3 = SBOM.parse_ffmpeg_version("n9.0.2-17-g2a571b6068")
        self.assertEqual(ver3, "9.0.2")
        self.assertEqual(raw3, "n9.0.2-17-g2a571b6068")

    def test_parse_ffmpeg_version_rejects_unparseable_and_git_master(self) -> None:
        for bad in (
            "",
            "   \n  ",
            "ffmpeg version N-123456-gabcdef0123 Copyright (c) 2000-2026",
            "not ffmpeg at all",
            "9.0.2 extra tokens",
        ):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    SBOM.parse_ffmpeg_version(bad)

    def test_resolve_ffmpeg_identity_binds_manifest_and_portable_zip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            zip_path = tmp_dir / "portable.zip"
            manifest_path = tmp_dir / "ARTIFACT-MANIFEST.json"
            digest = _write_portable_zip(zip_path, b"real-ffmpeg-9.0.2-binary")
            assert digest is not None
            _write_artifact_manifest(
                manifest_path,
                ffmpeg_entry={
                    "version": self.expected_version,
                    "raw_version": f"n{self.expected_version}-17-g2a571b6068-20260930",
                    "path": "app/resources/ffmpeg.exe",
                    "sha256": digest,
                },
            )

            resolved = SBOM.resolve_ffmpeg_identity(
                THIRD_PARTY_MANIFEST,
                artifact_manifest_path=manifest_path,
                portable_zip_path=zip_path,
            )
            self.assertEqual(resolved["version"], self.expected_version)
            self.assertEqual(resolved["sha256"], digest)
            self.assertEqual(resolved["path"], "app/resources/ffmpeg.exe")
            self.assertEqual(
                resolved["raw_version"],
                f"n{self.expected_version}-17-g2a571b6068-20260930",
            )

    def test_resolve_ffmpeg_identity_fails_closed_without_inputs(self) -> None:
        with self.assertRaises(ValueError):
            SBOM.resolve_ffmpeg_identity(THIRD_PARTY_MANIFEST)

        with self.assertRaises(ValueError):
            SBOM.resolve_ffmpeg_identity(
                THIRD_PARTY_MANIFEST,
                ffmpeg_version=self.expected_version,
            )

        with self.assertRaises(ValueError):
            SBOM.resolve_ffmpeg_identity(
                THIRD_PARTY_MANIFEST,
                ffmpeg_sha256="a" * 64,
            )

    def test_resolve_ffmpeg_identity_fails_closed_on_version_mismatch(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            SBOM.resolve_ffmpeg_identity(
                THIRD_PARTY_MANIFEST,
                ffmpeg_version="ffmpeg version 7.1.1 Copyright (c) 2000-2025",
                ffmpeg_sha256="a" * 64,
            )
        self.assertIn("version mismatch", str(ctx.exception).lower())

    def test_resolve_ffmpeg_identity_fails_closed_on_portable_zip_tamper(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            zip_path = tmp_dir / "portable.zip"
            manifest_path = tmp_dir / "ARTIFACT-MANIFEST.json"
            _write_portable_zip(zip_path, b"tampered-ffmpeg-bytes")
            declared_digest = hashlib.sha256(b"expected-ffmpeg-bytes").hexdigest().lower()
            _write_artifact_manifest(
                manifest_path,
                ffmpeg_entry={
                    "version": self.expected_version,
                    "path": "app/resources/ffmpeg.exe",
                    "sha256": declared_digest,
                },
            )

            with self.assertRaises(ValueError) as ctx:
                SBOM.resolve_ffmpeg_identity(
                    THIRD_PARTY_MANIFEST,
                    artifact_manifest_path=manifest_path,
                    portable_zip_path=zip_path,
                )
            self.assertIn("sha-256 mismatch", str(ctx.exception).lower())

    def test_resolve_ffmpeg_identity_fails_closed_when_portable_zip_missing_ffmpeg(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            zip_path = tmp_dir / "portable.zip"
            manifest_path = tmp_dir / "ARTIFACT-MANIFEST.json"
            _write_portable_zip(zip_path, None)
            _write_artifact_manifest(
                manifest_path,
                ffmpeg_entry={
                    "version": self.expected_version,
                    "path": "app/resources/ffmpeg.exe",
                    "sha256": "b" * 64,
                },
            )

            with self.assertRaises(ValueError) as ctx:
                SBOM.resolve_ffmpeg_identity(
                    THIRD_PARTY_MANIFEST,
                    artifact_manifest_path=manifest_path,
                    portable_zip_path=zip_path,
                )
            self.assertIn("missing packaged entry", str(ctx.exception).lower())

    def test_resolve_ffmpeg_identity_fails_closed_when_manifest_missing_ffmpeg(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            manifest_path = Path(tmp) / "ARTIFACT-MANIFEST.json"
            _write_artifact_manifest(manifest_path, ffmpeg_entry=None)
            with self.assertRaises(ValueError):
                SBOM.resolve_ffmpeg_identity(
                    THIRD_PARTY_MANIFEST,
                    artifact_manifest_path=manifest_path,
                )

    def test_resolve_ffmpeg_identity_enforces_optional_binary_sha256(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            custom_manifest = Path(tmp) / "third-party-components.json"
            data = json.loads(THIRD_PARTY_MANIFEST.read_text(encoding="utf-8-sig"))
            for comp in data["components"]:
                if comp["id"] == "ffmpeg":
                    comp["binary_sha256"] = "c" * 64
            custom_manifest.write_text(json.dumps(data), encoding="utf-8")

            with self.assertRaises(ValueError):
                SBOM.resolve_ffmpeg_identity(
                    custom_manifest,
                    ffmpeg_version=self.expected_version,
                    ffmpeg_sha256="d" * 64,
                )

            resolved = SBOM.resolve_ffmpeg_identity(
                custom_manifest,
                ffmpeg_version=self.expected_version,
                ffmpeg_sha256="C" * 64,
            )
            self.assertEqual(resolved["sha256"], "c" * 64)

    def test_bundled_third_party_components_binds_hash_and_rejects_unbound(self) -> None:
        with self.assertRaises(ValueError):
            SBOM.bundled_third_party_components(THIRD_PARTY_MANIFEST, ffmpeg_identity=None)

        digest = "e" * 64
        raw_ver = f"n{self.expected_version}-17-g2a571b6068-20260930"
        components = SBOM.bundled_third_party_components(
            THIRD_PARTY_MANIFEST,
            ffmpeg_identity={
                "version": self.expected_version,
                "raw_version": raw_ver,
                "path": "app/resources/ffmpeg.exe",
                "sha256": digest,
            },
        )
        by_name = {item["name"]: item for item in components}
        self.assertEqual(
            set(by_name.keys()),
            {"ffmpeg", "libmpv", "vulkan-loader", "curl-impersonate"},
        )
        ffmpeg = by_name["ffmpeg"]
        self.assertEqual(ffmpeg["version"], self.expected_version)
        self.assertEqual(ffmpeg["hashes"], [{"alg": "SHA-256", "content": digest}])
        props = {p["name"]: p["value"] for p in ffmpeg["properties"]}
        self.assertEqual(props["hls-downloader:packaged-path"], "app/resources/ffmpeg.exe")
        self.assertEqual(props["hls-downloader:ffmpeg-raw-version"], raw_ver)

    def test_cli_fails_closed_without_ffmpeg_identity(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_path = Path(tmp) / "sbom.cdx.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(SBOM_SCRIPT),
                    "--version",
                    "10.1.0",
                    "--output",
                    str(out_path),
                    "--ui-runtime",
                    "native",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertFalse(out_path.exists())

    def test_full_sbom_serial_number_reflects_ffmpeg_sha256(self) -> None:
        try:
            import tomllib  # noqa: F401
            import yaml  # noqa: F401
        except ModuleNotFoundError:
            self.skipTest("Requires Python 3.11+ tomllib and PyYAML for full SBOM generation")

        sbom_a = SBOM.build_sbom(
            "10.1.0",
            "native",
            ffmpeg_identity={
                "version": self.expected_version,
                "path": "app/resources/ffmpeg.exe",
                "sha256": "1" * 64,
            },
        )
        sbom_b = SBOM.build_sbom(
            "10.1.0",
            "native",
            ffmpeg_identity={
                "version": self.expected_version,
                "path": "app/resources/ffmpeg.exe",
                "sha256": "2" * 64,
            },
        )
        self.assertNotEqual(sbom_a["serialNumber"], sbom_b["serialNumber"])
        ffmpeg_a = [c for c in sbom_a["components"] if c["name"] == "ffmpeg"][0]
        self.assertEqual(ffmpeg_a["hashes"], [{"alg": "SHA-256", "content": "1" * 64}])


if __name__ == "__main__":
    unittest.main()
