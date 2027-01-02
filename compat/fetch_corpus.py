#!/usr/bin/env python3
"""Prepare the unpacked local source snapshots for the npm compat corpus.

This is the *only* network step of Track B and is deliberately separate from
`scripts/compat_scan.py` (which is offline and never downloads package code).
It reads `compat/corpus/manifest.json`, downloads each recorded tarball into
memory, verifies its SHA-256 against `tarball_sha256`, and extracts the
package sources into `<sources>/<name>@<version>/` (tarball member paths are
validated; the leading `package/` component is stripped).

Tarballs are never written to the repository and no package code is executed.
Standard library only.
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import shutil
import sys
import tarfile
import urllib.request
from pathlib import Path, PurePosixPath

SCHEMA_MANIFEST = "sinter-compat-manifest-v1"


class FetchError(RuntimeError):
    """Raised for manifest, network, checksum or archive problems."""


def load_manifest(path: Path) -> list[dict[str, object]]:
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise FetchError(f"cannot read manifest {path}: {exc}") from exc
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise FetchError(f"manifest {path} is not valid JSON: {exc}") from exc
    if not isinstance(data, dict) or data.get("schema") != SCHEMA_MANIFEST:
        raise FetchError(f"manifest {path} must use schema {SCHEMA_MANIFEST}")
    packages = data.get("packages")
    if not isinstance(packages, list) or not packages:
        raise FetchError(f"manifest {path} has no packages")
    required = (
        "name",
        "version",
        "license",
        "type",
        "exports_conditions",
        "tarball_sha256",
        "category",
    )
    seen: set[tuple[str, str]] = set()
    for idx, entry in enumerate(packages):
        if not isinstance(entry, dict):
            raise FetchError(f"manifest package #{idx} must be an object")
        for key in required:
            if key not in entry:
                raise FetchError(f"manifest package #{idx} missing key {key!r}")
        key = (str(entry["name"]), str(entry["version"]))
        if key in seen:
            raise FetchError(f"duplicate manifest entry {key[0]}@{key[1]}")
        seen.add(key)
        sha = entry["tarball_sha256"]
        if not isinstance(sha, str) or len(sha) != 64:
            raise FetchError(f"invalid tarball_sha256 for {key[0]}@{key[1]}")
        try:
            int(sha, 16)
        except ValueError as exc:
            raise FetchError(
                f"invalid tarball_sha256 for {key[0]}@{key[1]}"
            ) from exc
        if key[0].startswith("/") or ".." in PurePosixPath(key[0]).parts:
            raise FetchError(f"unsafe package name {key[0]!r}")
    return packages


def tarball_url(entry: dict[str, object]) -> str:
    url = entry.get("tarball_url")
    if isinstance(url, str) and url:
        return url
    name = str(entry["name"]).replace("/", "%2f")
    version = str(entry["version"])
    return f"https://registry.npmjs.org/{name}/-/{name.rsplit('/', 1)[-1]}-{version}.tgz"


def download(url: str) -> bytes:
    req = urllib.request.Request(
        url, headers={"User-Agent": "sinter-compat-corpus/1"}
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as response:
            return response.read()
    except OSError as exc:
        raise FetchError(f"download failed for {url}: {exc}") from exc


def extract_sources(
    raw: bytes,
    entry: dict[str, object],
    dest: Path,
) -> None:
    name = str(entry["name"])
    version = str(entry["version"])
    expected = str(entry["tarball_sha256"])
    actual = hashlib.sha256(raw).hexdigest()
    if actual != expected:
        raise FetchError(
            f"sha256 mismatch for {name}@{version}: expected {expected}, got {actual}"
        )

    staging = dest.with_name(dest.name + ".tmp")
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(parents=True)
    try:
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as archive:
            for member in archive.getmembers():
                parts = PurePosixPath(member.name).parts
                if len(parts) <= 1:
                    continue
                rel = PurePosixPath(*parts[1:])
                if rel.is_absolute() or ".." in rel.parts:
                    raise FetchError(
                        f"unsafe archive path {member.name!r} in {name}@{version}"
                    )
                target = staging / rel
                if member.isdir():
                    target.mkdir(parents=True, exist_ok=True)
                elif member.isfile():
                    target.parent.mkdir(parents=True, exist_ok=True)
                    with archive.extractfile(member) as src, open(target, "wb") as out:
                        assert src is not None
                        shutil.copyfileobj(src, out)
                    os.chmod(target, member.mode & 0o777 or 0o644)
        pkg_json_path = staging / "package.json"
        if not pkg_json_path.is_file():
            raise FetchError(f"{name}@{version} tarball has no package.json")
        pkg_json = json.loads(pkg_json_path.read_text(encoding="utf-8"))
        if pkg_json.get("name") != name or pkg_json.get("version") != version:
            raise FetchError(
                f"{name}@{version} package.json reports "
                f"{pkg_json.get('name')}@{pkg_json.get('version')}"
            )
        if dest.exists():
            shutil.rmtree(dest)
        staging.rename(dest)
    except Exception:
        if staging.exists():
            shutil.rmtree(staging, ignore_errors=True)
        raise


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Download, verify and unpack the manifest's npm packages into "
            "local source snapshots (network; does not execute package code)."
        )
    )
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--sources", required=True, type=Path)
    args = parser.parse_args(argv)

    try:
        packages = load_manifest(args.manifest)
        args.sources.mkdir(parents=True, exist_ok=True)
        for entry in packages:
            name = str(entry["name"])
            version = str(entry["version"])
            dest = args.sources / f"{name}@{version}"
            if (dest / "package.json").is_file():
                print(f"skip {name}@{version} (already unpacked)")
                continue
            raw = download(tarball_url(entry))
            extract_sources(raw, entry, dest)
            print(f"ok   {name}@{version} ({len(raw)} bytes)")
    except FetchError as exc:
        print(f"fetch_corpus: error: {exc}", file=sys.stderr)
        return 1
    print(f"fetch_corpus: {len(packages)} packages in {args.sources}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
