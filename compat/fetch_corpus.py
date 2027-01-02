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
import re
import shutil
import sys
import tarfile
import urllib.parse
import urllib.request
from pathlib import Path, PurePosixPath

SCHEMA_MANIFEST = "sinter-compat-manifest-v1"

# Strict allow-lists so manifest-controlled `name`/`version` can never inject
# path separators or `..` segments into `<sources>/<name>@<version>`.
# Scoped names like `@scope/pkg` have exactly one `/`; the scope and package
# parts are plain npm-safe characters and never start with `.` or contain `..`.
NAME_RE = re.compile(r"^(?:@[a-z0-9-][a-z0-9._-]*/)?[a-z0-9-][a-z0-9._-]*$")
VERSION_RE = re.compile(r"^[0-9A-Za-z][0-9A-Za-z.+-]*$")
MAX_NAME_LEN = 214
MAX_VERSION_LEN = 128
MAX_TARBALL_BYTES = 64 * 1024 * 1024
MAX_UNPACKED_BYTES = 512 * 1024 * 1024


class FetchError(RuntimeError):
    """Raised for manifest, network, checksum or archive problems."""


def validate_package_coords(name: str, version: str) -> None:
    """Reject path traversal / separator characters in name or version."""
    if (
        len(name) > MAX_NAME_LEN
        or not NAME_RE.fullmatch(name)
        or ".." in name
    ):
        raise FetchError(f"unsafe package name {name!r}")
    if (
        len(version) > MAX_VERSION_LEN
        or not VERSION_RE.fullmatch(version)
        or ".." in version
    ):
        raise FetchError(f"unsafe package version {version!r} for {name}")


def ensure_within_sources(sources_root: Path, target: Path) -> Path:
    """Return `target.resolve()`, asserting it stays strictly inside sources_root."""
    root = sources_root.resolve()
    resolved = target.resolve()
    if resolved == root or root not in resolved.parents:
        raise FetchError(
            f"refusing to write outside sources root: {target} resolves to {resolved}"
        )
    return resolved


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
        if not isinstance(entry["name"], str) or not isinstance(
            entry["version"], str
        ):
            raise FetchError(f"manifest package #{idx} name/version must be strings")
        key = (entry["name"], entry["version"])
        validate_package_coords(key[0], key[1])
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
        if "tarball_url" in entry and entry["tarball_url"] is not None:
            if not isinstance(entry["tarball_url"], str):
                raise FetchError(f"invalid tarball_url for {key[0]}@{key[1]}")
            validate_https_url(entry["tarball_url"])
    return packages


def validate_https_url(url: str) -> None:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme != "https" or not parsed.hostname:
        raise FetchError(f"tarball URL must use https: {url!r}")


def tarball_url(entry: dict[str, object]) -> str:
    url = entry.get("tarball_url")
    if isinstance(url, str) and url:
        validate_https_url(url)
        return url
    name = str(entry["name"]).replace("/", "%2f")
    version = str(entry["version"])
    return f"https://registry.npmjs.org/{name}/-/{name.rsplit('/', 1)[-1]}-{version}.tgz"


def download(url: str, max_bytes: int = MAX_TARBALL_BYTES) -> bytes:
    validate_https_url(url)
    req = urllib.request.Request(
        url, headers={"User-Agent": "sinter-compat-corpus/1"}
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as response:
            chunks: list[bytes] = []
            total = 0
            while True:
                chunk = response.read(min(1024 * 1024, max_bytes - total + 1))
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise FetchError(
                        f"download exceeds {max_bytes} byte limit: {url}"
                    )
                chunks.append(chunk)
            return b"".join(chunks)
    except OSError as exc:
        raise FetchError(f"download failed for {url}: {exc}") from exc


def _remove_tree(path: Path) -> None:
    """Remove a staging/dest directory without following symlinks."""
    if path.is_symlink() or not path.exists():
        if path.is_symlink():
            path.unlink()
        return
    shutil.rmtree(path)


def extract_sources(
    raw: bytes,
    entry: dict[str, object],
    dest: Path,
    sources_root: Path | None = None,
) -> None:
    name = str(entry["name"])
    version = str(entry["version"])
    validate_package_coords(name, version)
    # When called directly in tests/callers pass sources_root; default to the
    # parent directory of dest (for scoped names @scope/pkg@ver, pass it in).
    root = sources_root if sources_root is not None else dest.parent
    dest_resolved = ensure_within_sources(root, dest)
    if dest_resolved.relative_to(root.resolve()).as_posix() != f"{name}@{version}":
        raise FetchError(f"destination {dest} does not match {name}@{version}")

    expected = str(entry["tarball_sha256"])
    actual = hashlib.sha256(raw).hexdigest()
    if actual != expected:
        raise FetchError(
            f"sha256 mismatch for {name}@{version}: expected {expected}, got {actual}"
        )

    staging = dest.with_name(dest.name + ".tmp")
    ensure_within_sources(root, staging)
    _remove_tree(staging)
    staging.mkdir(parents=True)
    try:
        unpacked_bytes = 0
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as archive:
            for member in archive.getmembers():
                parts = PurePosixPath(member.name).parts
                if len(parts) <= 1:
                    continue
                if member.isdir() or member.isfile():
                    rel = PurePosixPath(*parts[1:])
                else:
                    # Skip symlinks, hardlinks and special files entirely.
                    continue
                if rel.is_absolute() or ".." in rel.parts or not rel.parts:
                    raise FetchError(
                        f"unsafe archive path {member.name!r} in {name}@{version}"
                    )
                target = staging.joinpath(*rel.parts)
                if member.isdir():
                    target.mkdir(parents=True, exist_ok=True)
                elif member.isfile():
                    unpacked_bytes += member.size
                    if unpacked_bytes > MAX_UNPACKED_BYTES:
                        raise FetchError(
                            f"{name}@{version} unpacked size exceeds limit"
                        )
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
        # Re-check both resolved destinations right before destructive replace
        # to guard against pre-existing symlinks swapped into `sources`.
        ensure_within_sources(root, staging)
        ensure_within_sources(root, dest)
        if os.path.lexists(dest):
            _remove_tree(dest)
        staging.rename(dest)
        if dest.resolve() != dest_resolved:
            raise FetchError(f"destination moved during extraction: {dest}")
    except Exception:
        if staging.is_symlink():
            staging.unlink()
        elif staging.exists():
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
            ensure_within_sources(args.sources, dest)
            if (dest / "package.json").is_file() and not dest.is_symlink():
                print(f"skip {name}@{version} (already unpacked)")
                continue
            raw = download(tarball_url(entry))
            extract_sources(raw, entry, dest, sources_root=args.sources)
            print(f"ok   {name}@{version} ({len(raw)} bytes)")
    except FetchError as exc:
        print(f"fetch_corpus: error: {exc}", file=sys.stderr)
        return 1
    print(f"fetch_corpus: {len(packages)} packages in {args.sources}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
