"""Generate a deterministic CycloneDX SBOM from committed dependency locks and packaged FFmpeg identity."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import uuid
import zipfile
from pathlib import Path
from urllib.parse import quote


ROOT = Path(__file__).resolve().parents[2]
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
FFMPEG_BANNER_RE = re.compile(r"^ffmpeg\s+version\s+(\S+)", re.IGNORECASE)
FFMPEG_SEMVER_RE = re.compile(r"^n?(\d+\.\d+(?:\.\d+)?)(?:$|[-+_])", re.IGNORECASE)


def component(
    kind: str,
    ecosystem: str,
    name: str,
    version: str,
    *,
    sha256: str | None = None,
    properties: list[dict[str, str]] | None = None,
) -> dict:
    normalized_name = name.strip()
    normalized_version = version.split("(", 1)[0].strip()
    purl_name = quote(normalized_name, safe="/")
    payload: dict = {
        "type": kind,
        "bom-ref": f"pkg:{ecosystem}/{purl_name}@{normalized_version}",
        "name": normalized_name,
        "version": normalized_version,
        "purl": f"pkg:{ecosystem}/{purl_name}@{normalized_version}",
    }
    if sha256 is not None:
        payload["hashes"] = [
            {
                "alg": "SHA-256",
                "content": normalize_sha256(sha256, f"{normalized_name} sha256"),
            }
        ]
    if properties:
        payload["properties"] = properties
    return payload


def normalize_sha256(value: str, label: str = "SHA-256") -> str:
    if not isinstance(value, str):
        raise ValueError(f"{label} must be a 64-character hex string")
    normalized = value.strip().lower()
    if not SHA256_RE.fullmatch(normalized):
        raise ValueError(f"{label} is not a valid 64-character hex SHA-256 digest: {value!r}")
    return normalized


def parse_ffmpeg_version(text: str) -> tuple[str, str]:
    if not isinstance(text, str):
        raise ValueError(f"FFmpeg version must be a string, got {type(text).__name__}")
    first_line = ""
    for line in text.splitlines():
        trimmed = line.strip()
        if trimmed:
            first_line = trimmed
            break
    if not first_line:
        raise ValueError("FFmpeg version string is empty")
    banner = FFMPEG_BANNER_RE.match(first_line)
    if banner:
        raw_token = banner.group(1).strip()
    else:
        if any(ch.isspace() for ch in first_line):
            raise ValueError(f"Unrecognized FFmpeg version string: {first_line!r}")
        raw_token = first_line
    semver = FFMPEG_SEMVER_RE.match(raw_token)
    if not semver:
        raise ValueError(f"Unable to parse semantic FFmpeg version from {raw_token!r}")
    return semver.group(1), raw_token


def sha256_from_portable_zip(zip_path: Path, packaged_rel_path: str) -> str:
    rel = packaged_rel_path.replace("\\", "/").lstrip("/")
    expected_entry = f"HLSDownloader/{rel}"
    with zipfile.ZipFile(zip_path, "r") as archive:
        matches = [
            info
            for info in archive.infolist()
            if not info.is_dir() and info.filename.replace("\\", "/") == expected_entry
        ]
        if len(matches) == 0:
            raise ValueError(f"{zip_path}: missing packaged entry {expected_entry}")
        if len(matches) > 1:
            raise ValueError(f"{zip_path}: duplicate packaged entry {expected_entry}")
        digest = hashlib.sha256()
        with archive.open(matches[0], "r") as handle:
            while True:
                chunk = handle.read(65536)
                if not chunk:
                    break
                digest.update(chunk)
        return digest.hexdigest().lower()


def load_third_party_manifest(manifest_path: Path) -> list[dict]:
    data = json.loads(manifest_path.read_text(encoding="utf-8-sig"))
    if not isinstance(data, dict) or data.get("schema") != 1:
        raise ValueError(f"{manifest_path}: unsupported third-party component schema")
    items = data.get("components")
    if not isinstance(items, list) or not items:
        raise ValueError(f"{manifest_path}: missing bundled third-party components")
    for item in items:
        if not isinstance(item, dict) or not all(
            isinstance(item.get(key), str) and item[key].strip()
            for key in ("type", "ecosystem", "name", "version")
        ):
            raise ValueError(f"{manifest_path}: malformed bundled third-party component")
    return items


def _find_ffmpeg_spec(manifest_path: Path) -> dict:
    for item in load_third_party_manifest(manifest_path):
        if item.get("id") == "ffmpeg" or item.get("name") == "ffmpeg":
            return item
    raise ValueError(f"{manifest_path}: missing ffmpeg component specification")


def resolve_ffmpeg_identity(
    manifest_path: Path,
    *,
    artifact_manifest_path: Path | None = None,
    portable_zip_path: Path | None = None,
    ffmpeg_version: str | None = None,
    ffmpeg_sha256: str | None = None,
    ffmpeg_raw_version: str | None = None,
) -> dict[str, str]:
    spec = _find_ffmpeg_spec(manifest_path)
    expected_version = spec["version"].strip()
    packaged_paths = spec.get("packaged_paths")
    if not isinstance(packaged_paths, list) or not packaged_paths or not isinstance(packaged_paths[0], str):
        raise ValueError(f"{manifest_path}: ffmpeg.packaged_paths must declare the packaged binary path")
    expected_path = packaged_paths[0].replace("\\", "/").lstrip("/")
    expected_binary_sha256 = (
        normalize_sha256(spec["binary_sha256"], f"{manifest_path}: ffmpeg.binary_sha256")
        if isinstance(spec.get("binary_sha256"), str) and spec["binary_sha256"].strip()
        else None
    )

    manifest_version: str | None = None
    manifest_raw_version: str | None = None
    manifest_sha256: str | None = None

    if artifact_manifest_path is not None:
        artifact_data = json.loads(artifact_manifest_path.read_text(encoding="utf-8-sig"))
        if not isinstance(artifact_data, dict):
            raise ValueError(f"{artifact_manifest_path}: malformed ARTIFACT-MANIFEST.json")
        third_party = artifact_data.get("third_party")
        ffmpeg_entry = third_party.get("ffmpeg") if isinstance(third_party, dict) else None
        if not isinstance(ffmpeg_entry, dict):
            raise ValueError(f"{artifact_manifest_path}: missing third_party.ffmpeg identity")
        entry_path = ffmpeg_entry.get("path")
        if not isinstance(entry_path, str) or entry_path.replace("\\", "/").lstrip("/") != expected_path:
            raise ValueError(
                f"{artifact_manifest_path}: third_party.ffmpeg.path {entry_path!r} != {expected_path!r}"
            )
        entry_version = ffmpeg_entry.get("version")
        if not isinstance(entry_version, str) or not entry_version.strip():
            raise ValueError(f"{artifact_manifest_path}: missing third_party.ffmpeg.version")
        manifest_version, _ = parse_ffmpeg_version(entry_version)
        manifest_sha256 = normalize_sha256(
            ffmpeg_entry.get("sha256"), f"{artifact_manifest_path}: third_party.ffmpeg.sha256"
        )
        entry_raw = ffmpeg_entry.get("raw_version")
        if entry_raw is not None:
            if not isinstance(entry_raw, str) or not entry_raw.strip():
                raise ValueError(f"{artifact_manifest_path}: invalid third_party.ffmpeg.raw_version")
            raw_parsed_version, manifest_raw_version = parse_ffmpeg_version(entry_raw)
            if raw_parsed_version != manifest_version:
                raise ValueError(
                    f"{artifact_manifest_path}: third_party.ffmpeg.raw_version {entry_raw!r} "
                    f"resolves to {raw_parsed_version!r}, conflicting with version {manifest_version!r}"
                )

    cli_version: str | None = None
    cli_raw_version: str | None = None
    cli_sha256: str | None = None
    if ffmpeg_version is not None:
        cli_version, parsed_token = parse_ffmpeg_version(ffmpeg_version)
        if ffmpeg_raw_version is None and parsed_token != cli_version:
            cli_raw_version = parsed_token
    if ffmpeg_raw_version is not None:
        raw_parsed_version, cli_raw_version = parse_ffmpeg_version(ffmpeg_raw_version)
        if cli_version is not None and raw_parsed_version != cli_version:
            raise ValueError(
                f"--ffmpeg-raw-version {ffmpeg_raw_version!r} resolves to {raw_parsed_version!r}, "
                f"conflicting with --ffmpeg-version {cli_version!r}"
            )
        if cli_version is None:
            cli_version = raw_parsed_version
    if ffmpeg_sha256 is not None:
        cli_sha256 = normalize_sha256(ffmpeg_sha256, "--ffmpeg-sha256")

    if manifest_version is not None and cli_version is not None and manifest_version != cli_version:
        raise ValueError(
            f"FFmpeg version conflict between artifact manifest ({manifest_version}) and CLI ({cli_version})"
        )
    if manifest_sha256 is not None and cli_sha256 is not None and manifest_sha256 != cli_sha256:
        raise ValueError(
            f"FFmpeg SHA-256 conflict between artifact manifest ({manifest_sha256}) and CLI ({cli_sha256})"
        )
    if (
        manifest_raw_version is not None
        and cli_raw_version is not None
        and manifest_raw_version != cli_raw_version
    ):
        raise ValueError(
            f"FFmpeg raw_version conflict between artifact manifest ({manifest_raw_version}) "
            f"and CLI ({cli_raw_version})"
        )

    resolved_version = manifest_version if manifest_version is not None else cli_version
    resolved_sha256 = manifest_sha256 if manifest_sha256 is not None else cli_sha256
    resolved_raw_version = (
        manifest_raw_version if manifest_raw_version is not None else cli_raw_version
    )

    if resolved_version is None or resolved_sha256 is None:
        raise ValueError(
            "FFmpeg binary identity is required: pass --artifact-manifest (with --portable-zip) "
            "or both --ffmpeg-version and --ffmpeg-sha256."
        )

    if resolved_version != expected_version:
        raise ValueError(
            f"Packaged FFmpeg version mismatch: got {resolved_version!r}, "
            f"expected {expected_version!r} per {manifest_path}"
        )

    if expected_binary_sha256 is not None and resolved_sha256 != expected_binary_sha256:
        raise ValueError(
            f"Packaged FFmpeg SHA-256 mismatch: got {resolved_sha256}, "
            f"expected {expected_binary_sha256} per {manifest_path}"
        )

    if portable_zip_path is not None:
        actual_zip_sha256 = sha256_from_portable_zip(portable_zip_path, expected_path)
        if actual_zip_sha256 != resolved_sha256:
            raise ValueError(
                f"Portable ZIP {expected_path} SHA-256 mismatch: archive has {actual_zip_sha256}, "
                f"expected {resolved_sha256}"
            )

    result = {
        "version": resolved_version,
        "sha256": resolved_sha256,
        "path": expected_path,
    }
    if resolved_raw_version:
        result["raw_version"] = resolved_raw_version
    return result


def cargo_components(lock_path: Path) -> list[dict]:
    import tomllib

    lock = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    packages = lock.get("package")
    if not isinstance(packages, list) or not packages:
        raise ValueError(f"{lock_path}: missing Cargo packages")
    values = []
    for item in packages:
        if not isinstance(item, dict) or not all(
            isinstance(item.get(key), str) and item[key].strip() for key in ("name", "version")
        ):
            raise ValueError(f"{lock_path}: malformed Cargo package")
        values.append(component("library", "cargo", item["name"], item["version"]))
    return values


def npm_components(lock_path: Path) -> list[dict]:
    import yaml

    lock = yaml.safe_load(lock_path.read_text(encoding="utf-8"))
    packages = lock.get("packages") if isinstance(lock, dict) else None
    if not isinstance(packages, dict) or not packages:
        raise ValueError(f"{lock_path}: missing pnpm packages")
    values = []
    for key in packages:
        if not isinstance(key, str):
            raise ValueError(f"{lock_path}: invalid pnpm package key {key!r}")
        name, _, version = key.partition("(")[0].rpartition("@")
        if not name.strip() or not version.strip():
            raise ValueError(f"{lock_path}: invalid pnpm package key {key!r}")
        values.append(component("library", "npm", name, version))
    return values


def bundled_third_party_components(
    manifest_path: Path,
    ffmpeg_identity: dict[str, str] | None = None,
) -> list[dict]:
    if not isinstance(ffmpeg_identity, dict):
        raise ValueError(
            "FFmpeg binary identity (version and SHA-256) is required to bind bundled third-party components."
        )
    items = load_third_party_manifest(manifest_path)
    values = []
    ffmpeg_bound = False
    for item in items:
        if item.get("id") == "ffmpeg" or item.get("name") == "ffmpeg":
            expected_version = item["version"].strip()
            bound_version, _ = parse_ffmpeg_version(ffmpeg_identity.get("version", ""))
            if bound_version != expected_version:
                raise ValueError(
                    f"Bound FFmpeg version mismatch: got {bound_version!r}, "
                    f"expected {expected_version!r} per {manifest_path}"
                )
            bound_sha256 = normalize_sha256(ffmpeg_identity.get("sha256", ""), "ffmpeg sha256")
            if isinstance(item.get("binary_sha256"), str) and item["binary_sha256"].strip():
                expected_sha = normalize_sha256(
                    item["binary_sha256"], f"{manifest_path}: ffmpeg.binary_sha256"
                )
                if bound_sha256 != expected_sha:
                    raise ValueError(
                        f"Bound FFmpeg SHA-256 mismatch: got {bound_sha256}, "
                        f"expected {expected_sha} per {manifest_path}"
                    )
            packaged_paths = item.get("packaged_paths") or []
            packaged_path = (
                ffmpeg_identity.get("path")
                or (packaged_paths[0] if packaged_paths else "app/resources/ffmpeg.exe")
            ).replace("\\", "/").lstrip("/")
            props = [{"name": "hls-downloader:packaged-path", "value": packaged_path}]
            raw_ver = ffmpeg_identity.get("raw_version")
            if isinstance(raw_ver, str) and raw_ver.strip():
                parsed_raw_ver, clean_raw = parse_ffmpeg_version(raw_ver)
                if parsed_raw_ver != expected_version:
                    raise ValueError(
                        f"Bound FFmpeg raw_version {raw_ver!r} resolves to {parsed_raw_ver!r}, "
                        f"expected {expected_version!r} per {manifest_path}"
                    )
                props.append({"name": "hls-downloader:ffmpeg-raw-version", "value": clean_raw})
            values.append(
                component(
                    item["type"],
                    item["ecosystem"],
                    item["name"],
                    bound_version,
                    sha256=bound_sha256,
                    properties=props,
                )
            )
            ffmpeg_bound = True
        else:
            values.append(
                component(
                    item["type"],
                    item["ecosystem"],
                    item["name"],
                    item["version"],
                )
            )
    if not ffmpeg_bound:
        raise ValueError(f"{manifest_path}: missing ffmpeg component specification")
    return values


def _component_identity(item: dict) -> str:
    parts = [item["bom-ref"]]
    for digest in item.get("hashes", ()):
        parts.append(f"{digest['alg']}={digest['content']}")
    return "|".join(parts)


def build_sbom(
    version: str,
    ui_runtime: str = "native",
    *,
    ffmpeg_identity: dict[str, str],
    third_party_manifest: Path | None = None,
    portable_zip_path: Path | None = None,
) -> dict:
    manifest_path = (
        third_party_manifest
        if third_party_manifest is not None
        else ROOT / "config" / "release" / "third-party-components.json"
    )
    # The VC runtime comes from the build machine's redistributable. Its version
    # is not pinned in the dependency locks; identify the shipped file by its bytes.
    runtime_path = "app/resources/vcruntime140.dll"
    runtime = {
        "type": "file",
        "bom-ref": f"file:{runtime_path}",
        "name": "vcruntime140.dll",
        "publisher": "Microsoft Corporation",
        "properties": [{"name": "hls-downloader:packaged-path", "value": runtime_path}],
    }
    if portable_zip_path is not None:
        digest = sha256_from_portable_zip(portable_zip_path, runtime_path)
        runtime["hashes"] = [{"alg": "SHA-256", "content": digest}]
    values = [
        *cargo_components(ROOT / "Cargo.lock"),
        *npm_components(ROOT / "extension" / "pnpm-lock.yaml"),
        *bundled_third_party_components(manifest_path, ffmpeg_identity=ffmpeg_identity),
        runtime,
    ]
    unique = {item["bom-ref"]: item for item in values}
    components = [unique[key] for key in sorted(unique)]
    identity = "\n".join([version, *(_component_identity(item) for item in components)])
    return {
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "serialNumber": f"urn:uuid:{uuid.uuid5(uuid.NAMESPACE_URL, identity)}",
        "version": 1,
        "metadata": {
            "component": component("application", "github", "ciaooo55/hls-downloader", version),
            "tools": {
                "components": [component("application", "generic", "hls-downloader-sbom-generator", "1")]
            },
        },
        "components": components,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--version", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--ui-runtime", choices=("native",), default="native")
    parser.add_argument(
        "--third-party-manifest",
        type=Path,
        default=ROOT / "config" / "release" / "third-party-components.json",
    )
    parser.add_argument("--artifact-manifest", type=Path, default=None)
    parser.add_argument("--portable-zip", type=Path, default=None)
    parser.add_argument("--ffmpeg-version", default=None)
    parser.add_argument("--ffmpeg-sha256", default=None)
    parser.add_argument("--ffmpeg-raw-version", default=None)
    args = parser.parse_args()
    ffmpeg_identity = resolve_ffmpeg_identity(
        args.third_party_manifest,
        artifact_manifest_path=args.artifact_manifest,
        portable_zip_path=args.portable_zip,
        ffmpeg_version=args.ffmpeg_version,
        ffmpeg_sha256=args.ffmpeg_sha256,
        ffmpeg_raw_version=args.ffmpeg_raw_version,
    )
    payload = build_sbom(
        str(args.version).strip().lstrip("v"),
        args.ui_runtime,
        ffmpeg_identity=ffmpeg_identity,
        third_party_manifest=args.third_party_manifest,
        portable_zip_path=args.portable_zip,
    )
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(
        json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
