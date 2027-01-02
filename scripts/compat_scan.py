#!/usr/bin/env python3
"""Offline static bucket scanner for the Week 11 npm compatibility corpus.

Track B contract (`docs/handoff-week11.md` §8.4):

* **Never touches the network**, never installs or executes package code. It
  reads `compat/corpus/manifest.json` plus already-unpacked package snapshots
  (`--sources <dir>`), tokenises their JS/TS sources, and emits two
  deterministic artifacts:
  - `--out` (default `compat/buckets.json`): machine-readable per-package hits
    with evidence (rule, file, line, count, symbol);
  - `--report` (default `<out dir>/report.md`): human-readable summary, bucket
    interaction matrix, typical packages and Week 12 priorities.
* The `node:*` allow list is read from the production single source of truth
  `crates/sinter-ts/src/node_allow.rs` at scan time (`NODE_BUILTIN_ALLOW_LIST`
  is parsed, never hand-copied), so a future allow-list change cannot drift
  from this report.
* Re-running on the same inputs is byte-for-byte deterministic: package/files/
  evidence are sorted, no timestamps or absolute host paths are emitted.

Usage (fixed by the handoff):

    python3 scripts/compat_scan.py \
        --manifest compat/corpus/manifest.json \
        --sources compat/corpus/unpacked \
        --out compat/buckets.json

The script is standard library only. Fetching/unpacking sources (which does
need the network) is a separate, explicit step: `compat/fetch_corpus.py`.
"""

from __future__ import annotations

import argparse
import json
import posixpath
import re
import sys
from pathlib import Path, PurePosixPath
from typing import Any

# ---------------------------------------------------------------------------
# Static analysis tables (kept in this script so reviewers can audit them in
# one place; all are derived from Sinter's current supported surface:
# `docs/compat-tables.md` table 1 and `crates/sinter-ts/src/node_allow.rs`).
# ---------------------------------------------------------------------------

SCHEMA_BUCKETS = "sinter-compat-buckets-v1"
SCHEMA_MANIFEST = "sinter-compat-manifest-v1"
PRIMARY_ORDER = ("missing_module_resolution", "missing_global", "missing_io")
ALL_BUCKETS = (*PRIMARY_ORDER,)
ALLOWED_CATEGORIES = ("pure-esm", "conditional-exports", "node-builtins-control")

# Globals the current runtime does NOT provide, grouped by the secondary tag
# they contribute. Verified surface: standard ECMAScript builtins plus
# crypto/URL/URLSearchParams/Headers/Request/Response/fetch/AbortController/
# AbortSignal/ReadableStream/console/globalThis (see docs/compat-tables.md
# table 1 and the runtime probe recorded in compat/README.md).
GLOBAL_TABLE: dict[str, str] = {
    # Node core globals (CJS/Node wrapper surface)
    "process": "node-global",
    "Buffer": "node-global",
    "global": "node-global",
    "__dirname": "node-global",
    "__filename": "node-global",
    # Host timer / microtask scheduling globals (gap #17)
    "setTimeout": "timer-global",
    "clearTimeout": "timer-global",
    "setInterval": "timer-global",
    "clearInterval": "timer-global",
    "setImmediate": "timer-global",
    "clearImmediate": "timer-global",
    "queueMicrotask": "timer-global",
    # Web APIs absent from the Week 11 Web subset (gap #12)
    "performance": "web-global",
    "TextEncoder": "web-global",
    "TextDecoder": "web-global",
    "structuredClone": "web-global",
    "atob": "web-global",
    "btoa": "web-global",
    "FormData": "web-global",
    "Blob": "web-global",
    "File": "web-global",
    "EventTarget": "web-global",
    "Event": "web-global",
    "CustomEvent": "web-global",
    "WritableStream": "web-global",
    "TransformStream": "web-global",
    "CompressionStream": "web-global",
    "DecompressionStream": "web-global",
    "WebSocket": "web-global",
    "EventSource": "web-global",
    "BroadcastChannel": "web-global",
    "MessageChannel": "web-global",
    "Worker": "web-global",
    # Browser DOM globals (never provided in a server-side runtime)
    "window": "browser-global",
    "document": "browser-global",
    "navigator": "browser-global",
    "location": "browser-global",
    "localStorage": "browser-global",
    "sessionStorage": "browser-global",
    "self": "browser-global",
    "XMLHttpRequest": "browser-global",
    "DOMParser": "browser-global",
    "HTMLElement": "browser-global",
    "requestAnimationFrame": "browser-global",
    "cancelAnimationFrame": "browser-global",
}

# Node builtin module base names (both bare and `node:` forms resolve to the
# builtin in Node; only exact entries in NODE_BUILTIN_ALLOW_LIST pass Sinter's
# gate). Used only to classify bare specifiers such as `fs` / `path`.
BARE_NODE_BUILTINS: frozenset[str] = frozenset(
    {
        "assert",
        "async_hooks",
        "buffer",
        "child_process",
        "cluster",
        "console",
        "constants",
        "crypto",
        "dgram",
        "diagnostics_channel",
        "dns",
        "domain",
        "events",
        "fs",
        "http",
        "http2",
        "https",
        "inspector",
        "module",
        "net",
        "os",
        "path",
        "perf_hooks",
        "process",
        "punycode",
        "querystring",
        "readline",
        "repl",
        "stream",
        "string_decoder",
        "sys",
        "timers",
        "tls",
        "trace_events",
        "tty",
        "url",
        "util",
        "v8",
        "vm",
        "wasi",
        "worker_threads",
        "zlib",
    }
)

# Builtin base name -> I/O group tag. A `node:*` builtin outside the allow
# list always hits `missing_module_resolution`; I/O builtins additionally hit
# `missing_io` and carry an `io:<group>` tag.
IO_BUILTIN_GROUPS: dict[str, str] = {
    "fs": "fs",
    "net": "net",
    "tls": "net",
    "dgram": "net",
    "dns": "net",
    "http": "http",
    "https": "http",
    "http2": "http",
    "child_process": "child_process",
    "cluster": "child_process",
    "worker_threads": "worker_threads",
    "os": "os",
    "process": "process",
    "stream": "stream",
    "zlib": "stream",
    "readline": "stream",
    "tty": "stream",
    "timers": "timers",
    "perf_hooks": "perf_hooks",
}

# `node:fs` read/write API split. Read APIs drive the `week12-read-candidate`
# tag (only when the package does not also use write APIs).
FS_READ_APIS: frozenset[str] = frozenset(
    {
        "readFile",
        "readFileSync",
        "readdir",
        "readdirSync",
        "stat",
        "statSync",
        "lstat",
        "lstatSync",
        "statfs",
        "statfsSync",
        "access",
        "accessSync",
        "existsSync",
        "createReadStream",
        "realpath",
        "realpathSync",
        "readlink",
        "readlinkSync",
        "opendir",
        "opendirSync",
        "read",
        "readSync",
        "readv",
        "readvSync",
        "watch",
        "watchFile",
        "unwatchFile",
    }
)
FS_WRITE_APIS: frozenset[str] = frozenset(
    {
        "writeFile",
        "writeFileSync",
        "appendFile",
        "appendFileSync",
        "mkdir",
        "mkdirSync",
        "mkdtemp",
        "mkdtempSync",
        "rm",
        "rmSync",
        "rmdir",
        "rmdirSync",
        "unlink",
        "unlinkSync",
        "rename",
        "renameSync",
        "copyFile",
        "copyFileSync",
        "cp",
        "cpSync",
        "truncate",
        "truncateSync",
        "chmod",
        "chmodSync",
        "chown",
        "chownSync",
        "lchown",
        "lchownSync",
        "utimes",
        "utimesSync",
        "createWriteStream",
        "link",
        "linkSync",
        "symlink",
        "symlinkSync",
        "open",
        "openSync",
        "close",
        "closeSync",
        "write",
        "writeSync",
        "writev",
        "writevSync",
    }
)

SOURCE_EXTENSIONS = (".js", ".mjs", ".cjs", ".jsx", ".ts", ".tsx", ".mts", ".cts")
TS_JS_REWRITES = (
    (".js", (".ts", ".tsx", ".d.ts")),
    (".jsx", (".tsx", ".ts")),
    (".mjs", (".mts",)),
    (".cjs", (".cts",)),
)
SKIP_SCAN_DIRS = frozenset(
    {
        "node_modules",
        ".git",
        "test",
        "tests",
        "__tests__",
        "__mocks__",
        "spec",
        "specs",
        "benchmark",
        "benchmarks",
        "example",
        "examples",
        "doc",
        "docs",
        "coverage",
        ".github",
    }
)
MULTI_PUNCT = (
    ">>>=",
    "===",
    "!==",
    "**=",
    "<<=",
    ">>=",
    "&&=",
    "||=",
    "??=",
    "...",
    "=>",
    "==",
    "!=",
    "<=",
    ">=",
    "&&",
    "||",
    "??",
    "?.",
    "++",
    "--",
    "+=",
    "-=",
    "*=",
    "/=",
    "%=",
    "&=",
    "|=",
    "^=",
    "<<",
    ">>",
    "**",
)
REGEX_KEYWORDS = frozenset(
    {
        "return",
        "throw",
        "case",
        "delete",
        "void",
        "typeof",
        "instanceof",
        "in",
        "of",
        "new",
        "yield",
        "await",
        "else",
        "do",
    }
)


class ScanError(Exception):
    """Fatal input/contract error (manifest or sources)."""


# ---------------------------------------------------------------------------
# Manifest and allow-list loading
# ---------------------------------------------------------------------------


def load_manifest(path: Path) -> list[dict[str, Any]]:
    """Read and strictly validate the corpus manifest."""
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise ScanError(f"cannot read manifest {path}: {exc}") from exc
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ScanError(f"manifest {path} is not valid JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise ScanError("manifest must be a JSON object")
    if data.get("schema") != SCHEMA_MANIFEST:
        raise ScanError(
            f"manifest schema must be {SCHEMA_MANIFEST!r}, got {data.get('schema')!r}"
        )
    packages = data.get("packages")
    if not isinstance(packages, list) or not packages:
        raise ScanError("manifest must contain a non-empty 'packages' array")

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
    validated: list[dict[str, Any]] = []
    for index, entry in enumerate(packages):
        where = f"packages[{index}]"
        if not isinstance(entry, dict):
            raise ScanError(f"{where} must be an object")
        for field in required:
            if field not in entry:
                raise ScanError(f"{where} is missing required field {field!r}")
        name = entry["name"]
        version = entry["version"]
        if not isinstance(name, str) or not name or name.strip() != name:
            raise ScanError(f"{where}.name must be a non-empty string")
        if not isinstance(version, str) or not version:
            raise ScanError(f"{where}.version must be a non-empty string")
        if not isinstance(entry["license"], str) or not entry["license"]:
            raise ScanError(f"{where}.license must be a non-empty string")
        if not isinstance(entry["type"], str) or not entry["type"]:
            raise ScanError(f"{where}.type must be a non-empty string")
        conditions = entry["exports_conditions"]
        if not isinstance(conditions, list) or not all(
            isinstance(item, str) and item for item in conditions
        ):
            raise ScanError(f"{where}.exports_conditions must be a list of strings")
        sha = entry["tarball_sha256"]
        if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{64}", sha):
            raise ScanError(f"{where}.tarball_sha256 must be 64 lowercase hex chars")
        category = entry["category"]
        if category not in ALLOWED_CATEGORIES:
            raise ScanError(
                f"{where}.category must be one of {list(ALLOWED_CATEGORIES)}, got {category!r}"
            )
        key = (name, version)
        if key in seen:
            raise ScanError(f"duplicate package entry {name}@{version}")
        seen.add(key)
        if "tarball_url" in entry and not isinstance(entry["tarball_url"], str):
            raise ScanError(f"{where}.tarball_url must be a string when present")
        validated.append(entry)
    return validated


def locate_package_dir(sources: Path, name: str, version: str) -> Path:
    """Find the unpacked package directory for a manifest entry.

    Layout convention: `<sources>/<name>@<version>/` (scoped names nest
    naturally, e.g. `@scope/pkg@1.0.0`). `<sources>/<name>/<version>/` and a
    flat `<sources>/<name>/` are accepted as convenience fallbacks.
    """
    candidates = (
        sources / f"{name}@{version}",
        sources / name / version,
        sources / name,
    )
    for candidate in candidates:
        if (candidate / "package.json").is_file():
            return candidate
    raise ScanError(
        f"missing unpacked sources for {name}@{version}; expected "
        f"{sources / (name + '@' + version)} (run compat/fetch_corpus.py to prepare)"
    )


# ---------------------------------------------------------------------------
# Tokenizer
# ---------------------------------------------------------------------------


def tokenize(source: str) -> list[tuple[str, str, int]]:
    """Lightweight JS/TS tokenizer: strips comments, preserves strings/idents.

    Produces `(kind, text, line)` for kinds: ident, string, template, regex,
    number, punct. Template `${...}` expressions are tokenized as normal code
    so globals/specifiers inside them are still seen. This is deliberately a
    lexical scanner (not a full parser) — good enough for static bucketing and
    immune to comment/string false positives.
    """
    tokens: list[tuple[str, str, int]] = []
    i = 0
    n = len(source)
    line = 1
    in_template = False
    template_expr_depths: list[int] = []

    def regex_allowed() -> bool:
        if not tokens:
            return True
        kind, text, _ = tokens[-1]
        if kind == "punct":
            return text not in (")", "]", "}", "++", "--")
        if kind == "ident":
            return text in REGEX_KEYWORDS
        return False

    while i < n:
        c = source[i]
        if in_template:
            if c == "\\":
                if i + 1 < n:
                    if source[i + 1] == "\n":
                        line += 1
                    i += 2
                else:
                    i += 1
            elif c == "`":
                in_template = False
                tokens.append(("template", "`", line))
                i += 1
            elif c == "$" and i + 1 < n and source[i + 1] == "{":
                in_template = False
                template_expr_depths.append(0)
                tokens.append(("punct", "${", line))
                i += 2
            else:
                if c == "\n":
                    line += 1
                i += 1
            continue

        if c in " \t\r\f\v":
            i += 1
        elif c == "\n":
            line += 1
            i += 1
        elif c == "/" and i + 1 < n and source[i + 1] == "/":
            i += 2
            while i < n and source[i] != "\n":
                i += 1
        elif c == "/" and i + 1 < n and source[i + 1] == "*":
            i += 2
            while i + 1 < n and not (source[i] == "*" and source[i + 1] == "/"):
                if source[i] == "\n":
                    line += 1
                i += 1
            i = min(n, i + 2)
        elif c in ("'", '"'):
            quote = c
            start_line = line
            i += 1
            buf: list[str] = []
            while i < n:
                ch = source[i]
                if ch == "\\" and i + 1 < n:
                    nxt = source[i + 1]
                    if nxt == "\n":
                        line += 1
                    elif nxt == "n":
                        buf.append("\n")
                    elif nxt == "t":
                        buf.append("\t")
                    elif nxt == "r":
                        buf.append("\r")
                    else:
                        buf.append(nxt)
                    i += 2
                elif ch == quote:
                    i += 1
                    break
                else:
                    if ch == "\n":
                        line += 1
                    buf.append(ch)
                    i += 1
            tokens.append(("string", "".join(buf), start_line))
        elif c == "`":
            in_template = True
            tokens.append(("template", "`", line))
            i += 1
        elif c == "/" and regex_allowed():
            start_line = line
            i += 1
            in_class = False
            while i < n:
                ch = source[i]
                if ch == "\\":
                    i += 2
                    continue
                if ch == "[":
                    in_class = True
                elif ch == "]":
                    in_class = False
                elif ch == "/" and not in_class:
                    i += 1
                    break
                elif ch == "\n":
                    line += 1
                i += 1
            while i < n and (source[i].isalnum() or source[i] in "_$"):
                i += 1
            tokens.append(("regex", "", start_line))
        elif c.isdigit():
            start = i
            i += 1
            while i < n and (source[i].isalnum() or source[i] in "._"):
                i += 1
            tokens.append(("number", source[start:i], line))
        elif c.isalpha() or c in "_$":
            start = i
            i += 1
            while i < n and (source[i].isalnum() or source[i] in "_$"):
                i += 1
            tokens.append(("ident", source[start:i], line))
        elif c == "{":
            if template_expr_depths:
                template_expr_depths[-1] += 1
            tokens.append(("punct", "{", line))
            i += 1
        elif c == "}":
            if template_expr_depths:
                if template_expr_depths[-1] == 0:
                    template_expr_depths.pop()
                    in_template = True
                    tokens.append(("punct", "}", line))
                    i += 1
                    continue
                template_expr_depths[-1] -= 1
            tokens.append(("punct", "}", line))
            i += 1
        else:
            matched = None
            for op in MULTI_PUNCT:
                if source.startswith(op, i):
                    matched = op
                    break
            if matched:
                tokens.append(("punct", matched, line))
                i += len(matched)
            else:
                tokens.append(("punct", c, line))
                i += 1
    return tokens


# ---------------------------------------------------------------------------
# Dependency extraction and module graph
# ---------------------------------------------------------------------------


def is_type_only_from(tokens: list[tuple[str, str, int]], idx: int) -> bool:
    """Heuristic: `from` belongs to `import type` / `export type`."""
    limit = max(0, idx - 120)
    for j in range(idx - 1, limit - 1, -1):
        kind, text, _ = tokens[j]
        if kind == "punct" and text in (";", "}"):
            continue
        if kind == "ident" and text in ("import", "export"):
            nxt = tokens[j + 1] if j + 1 < len(tokens) else None
            if nxt and nxt[0] == "ident" and nxt[1] in ("type", "typeof"):
                return True
            return False
    return False


def extract_dependencies(
    tokens: list[tuple[str, str, int]],
) -> list[dict[str, Any]]:
    """Extract static/dynamic import/export/require occurrences with lines."""
    deps: list[dict[str, Any]] = []
    total = len(tokens)
    for idx, (kind, text, line) in enumerate(tokens):
        prev = tokens[idx - 1] if idx > 0 else None
        nxt = tokens[idx + 1] if idx + 1 < total else None
        if kind == "ident" and text == "from":
            if prev and prev[0] == "punct" and prev[1] in (".", "?."):
                continue
            if nxt and nxt[0] == "string" and not is_type_only_from(tokens, idx):
                deps.append({"kind": "import", "specifier": nxt[1], "line": nxt[2]})
        elif kind == "ident" and text == "import":
            if prev and prev[0] == "punct" and prev[1] in (".", "?."):
                continue
            if nxt is None:
                continue
            if nxt[0] == "string":
                # `import "specifier"` side-effect import.
                if not (prev and prev[0] == "ident" and prev[1] == "type"):
                    deps.append(
                        {"kind": "import", "specifier": nxt[1], "line": nxt[2]}
                    )
            elif nxt[0] == "punct" and nxt[1] == "(":
                arg = tokens[idx + 2] if idx + 2 < total else None
                if arg and arg[0] == "string":
                    deps.append(
                        {"kind": "import()", "specifier": arg[1], "line": line}
                    )
                else:
                    deps.append(
                        {"kind": "dynamic-import", "specifier": None, "line": line}
                    )
        elif kind == "ident" and text == "require":
            if prev and prev[0] == "punct" and prev[1] in (".", "?."):
                continue
            if nxt and nxt[0] == "punct" and nxt[1] == "(":
                arg = tokens[idx + 2] if idx + 2 < total else None
                if arg and arg[0] == "string":
                    deps.append(
                        {"kind": "require", "specifier": arg[1], "line": line}
                    )
                else:
                    deps.append(
                        {"kind": "dynamic-require", "specifier": None, "line": line}
                    )
    return deps


def normalize_rel_path(specifier: str) -> str | None:
    """Lexically normalise a package-relative path; None if it escapes root."""
    text = specifier.replace("\\", "/")
    if text.startswith("./"):
        text = text[2:]
    elif text.startswith("/"):
        return None
    parts: list[str] = []
    for segment in text.split("/"):
        if segment in ("", "."):
            continue
        if segment == "..":
            if not parts:
                return None
            parts.pop()
        else:
            parts.append(segment)
    if not parts:
        return None
    return "/".join(parts)


def resolve_relative(
    pkg_dir: Path, importer: str, specifier: str
) -> str | None:
    """Resolve a relative specifier to an existing package-relative file."""
    clean = specifier.split("?", 1)[0].split("#", 1)[0]
    if not clean.startswith("."):
        return None
    base_dir = posixpath.dirname(importer)
    joined = posixpath.normpath(posixpath.join(base_dir, clean))
    if joined.startswith("../") or joined == "..":
        return None
    joined = normalize_rel_path(joined)
    if joined is None:
        return None
    candidates: list[str] = [joined]
    for ext in SOURCE_EXTENSIONS:
        candidates.append(joined + ext)
    for js_ext, ts_exts in TS_JS_REWRITES:
        if joined.endswith(js_ext):
            stem = joined[: -len(js_ext)]
            for ext in ts_exts:
                candidates.append(stem + ext)
    if not any(joined.endswith(ext) for ext in SOURCE_EXTENSIONS):
        for ext in SOURCE_EXTENSIONS:
            candidates.append(joined + "/index" + ext)
    for candidate in candidates:
        if (pkg_dir / candidate).is_file():
            return candidate
    return None


def pick_export_target(node: Any, conditions: set[str]) -> str | None:
    """Resolve one `exports` value under a condition set (object key order)."""
    if isinstance(node, str):
        return node
    if isinstance(node, list):
        for item in node:
            result = pick_export_target(item, conditions)
            if result:
                return result
        return None
    if isinstance(node, dict):
        for key, value in node.items():
            if key in conditions:
                result = pick_export_target(value, conditions)
                if result:
                    return result
        return None
    return None


def exports_entry_paths(exports: Any) -> list[str]:
    """Resolve the package entry from `exports` under Sinter's conditions.

    Sinter's resolver uses `condition_names = ["node", "import", "default"]`
    (`crates/sinter-ts/src/graph.rs`), so only the `"."` subpath (or a bare
    condition map/string) under those conditions is the package entry. Deep
    subpaths and the `require` branch are intentionally not entry candidates:
    the runtime never resolves them for the entry import.
    """
    conditions = {"node", "import", "default"}
    if isinstance(exports, (str, list)):
        result = pick_export_target(exports, conditions)
        return [result] if result else []
    if isinstance(exports, dict):
        if any(str(key).startswith(".") for key in exports):
            if "." in exports:
                result = pick_export_target(exports["."], conditions)
                return [result] if result else []
            return []
        result = pick_export_target(exports, conditions)
        return [result] if result else []
    return []


def resolve_imports_map(imports: Any, specifier: str) -> str | None:
    """Resolve a package-internal `#specifier` through package.json `imports`."""
    if not isinstance(imports, dict):
        return None
    conditions = {"node", "import", "default"}
    if specifier in imports:
        return pick_export_target(imports[specifier], conditions)
    # Longest-prefix wildcard match (`#foo/*`: `./src/foo/*`).
    best: tuple[int, str, Any] | None = None
    for key, value in imports.items():
        if not isinstance(key, str) or "*" not in key:
            continue
        prefix, suffix = key.split("*", 1)
        if specifier.startswith(prefix) and specifier.endswith(suffix):
            matched = specifier[len(prefix) : len(specifier) - len(suffix)]
            if best is None or len(prefix) > best[0]:
                best = (len(prefix), matched, value)
    if best is not None:
        _, matched, value = best
        target = pick_export_target(value, conditions)
        if target:
            return target.replace("*", matched)
    return None


def _contains_require_path(node: Any) -> bool:
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "require" and pick_export_target(value, {"require"}):
                return True
            if _contains_require_path(value):
                return True
    elif isinstance(node, list):
        if any(_contains_require_path(item) for item in node):
            return True
    return False


def exports_require_only(exports: Any) -> bool:
    """True when `exports` exposes only `require` targets (no import/default)."""
    if not isinstance(exports, dict):
        return False
    if not any(str(key).startswith(".") for key in exports):
        return False
    has_non_require = False
    for key in exports:
        if pick_export_target(exports[key], {"node", "import", "default"}):
            has_non_require = True
            break
    return _contains_require_path(exports) and not has_non_require


def fallback_source_files(pkg_dir: Path) -> list[str]:
    """All package JS/TS sources when no usable entry could be resolved."""
    result: list[str] = []
    for path in sorted(pkg_dir.rglob("*")):
        if not path.is_file():
            continue
        rel = path.relative_to(pkg_dir).as_posix()
        parts = rel.split("/")
        if any(part in SKIP_SCAN_DIRS for part in parts[:-1]):
            continue
        if rel.endswith((".d.ts", ".d.mts", ".d.cts")):
            continue
        if path.suffix in SOURCE_EXTENSIONS:
            result.append(rel)
    return sorted(set(result))


def entry_candidates(pkg_dir: Path, package_json: dict[str, Any]) -> list[str]:
    """Resolve the package entry the way Sinter resolves it.

    `exports` (node/import/default, `"."` subpath) wins when present;
    otherwise `module` then `main`. Unresolvable entries fall back to the
    next source (an `exports` target that is not a source file, e.g. a CJS-only
    target, does not pull in `main` noise unless no entry resolves at all).
    """
    entry_specs: list[str] = []
    exports = package_json.get("exports")
    if exports is not None:
        entry_specs.extend(exports_entry_paths(exports))
    if not entry_specs:
        for field in ("module", "main"):
            value = package_json.get(field)
            if isinstance(value, str) and value:
                entry_specs.append(value)
    entries: list[str] = []
    for spec in entry_specs:
        rel = normalize_rel_path(spec)
        if rel and rel not in entries and (pkg_dir / rel).is_file():
            entries.append(rel)
    return entries


def collect_scan_files(
    pkg_dir: Path, package_json: dict[str, Any]
) -> tuple[list[str], dict[str, list[str]], list[str]]:
    """Entry closure (main/module/exports import/default) with relative imports.

    Falls back to every non-test source file when no entry resolves. Also
    returns the relative-dependency graph (cycle detection) and the resolved
    entry files.
    """
    entries = entry_candidates(pkg_dir, package_json)
    imports_map = package_json.get("imports")

    scanned: set[str] = set()
    graph: dict[str, list[str]] = {}
    queue = list(entries)
    while queue:
        rel = queue.pop(0)
        if rel in scanned:
            continue
        scanned.add(rel)
        try:
            source = (pkg_dir / rel).read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            raise ScanError(f"cannot read {pkg_dir / rel}: {exc}") from exc
        deps = extract_dependencies(tokenize(source))
        edges: set[str] = set()
        for dep in deps:
            spec = dep["specifier"]
            if not spec:
                continue
            resolved: str | None = None
            if spec.startswith("."):
                resolved = resolve_relative(pkg_dir, rel, spec)
            elif spec.startswith("#"):
                target = resolve_imports_map(imports_map, spec)
                if target:
                    resolved = normalize_rel_path(target)
                    if resolved and not (pkg_dir / resolved).is_file():
                        resolved = None
            if resolved:
                edges.add(resolved)
                if resolved not in scanned:
                    queue.append(resolved)
        graph[rel] = sorted(edges)

    if not scanned:
        scanned = set(fallback_source_files(pkg_dir))
        for rel in sorted(scanned):
            source = (pkg_dir / rel).read_text(encoding="utf-8", errors="replace")
            edges = set()
            for dep in extract_dependencies(tokenize(source)):
                spec = dep["specifier"]
                if spec and spec.startswith("."):
                    resolved = resolve_relative(pkg_dir, rel, spec)
                    if resolved and resolved in scanned:
                        edges.add(resolved)
            graph[rel] = sorted(edges)
    else:
        for rel in scanned:
            graph.setdefault(rel, [])
    return sorted(scanned), graph, entries


def find_cycle(graph: dict[str, list[str]]) -> list[str] | None:
    """Deterministic DFS cycle finder returning the first cycle path."""
    state: dict[str, int] = {}
    stack: list[str] = []

    def visit(node: str) -> list[str] | None:
        state[node] = 1
        stack.append(node)
        for nxt in graph.get(node, []):
            if nxt not in state:
                found = visit(nxt)
                if found:
                    return found
            elif state.get(nxt) == 1:
                start = stack.index(nxt)
                return stack[start:] + [nxt]
        stack.pop()
        state[node] = 2
        return None

    for node in sorted(graph):
        if node not in state:
            found = visit(node)
            if found:
                return found
    return None


# ---------------------------------------------------------------------------
# Scanning
# ---------------------------------------------------------------------------


class Evidence:
    """Collects and deterministically sorts evidence records."""

    def __init__(self) -> None:
        self._rows: dict[tuple[str, str, str, int], int] = {}

    def add(
        self, bucket: str, rule: str, detail: str, file: str, line: int
    ) -> None:
        key = (f"{bucket}\0{rule}", detail, file, line)
        self._rows[key] = self._rows.get(key, 0) + 1

    def to_dict(self) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for (bucket_rule, detail, file, line), count in sorted(
            self._rows.items(),
            key=lambda item: (
                item[0][0],
                item[0][2],
                item[0][3],
                item[0][1],
                item[1],
            ),
        ):
            bucket, rule = bucket_rule.split("\0", 1)
            out.append(
                {
                    "bucket": bucket,
                    "rule": rule,
                    "detail": detail,
                    "file": file,
                    "line": line,
                    "count": count,
                }
            )
        return out


def base_builtin_name(specifier: str) -> str:
    text = specifier[len("node:") :] if specifier.startswith("node:") else specifier
    return text.split("/", 1)[0]


def collect_param_bindings(tokens: list[tuple[str, str, int]]) -> set[str]:
    """Collect parameter names of functions/arrow functions/methods.

    Prevents local parameters named like globals (e.g. chalk/zod use a
    parameter called `self`) from being reported as missing globals. This is
    a lightweight heuristic, not full scope analysis: it only looks at
    binding positions before any `=` default value.
    """
    params: set[str] = set()
    total = len(tokens)

    def add_pattern(start: int, end: int) -> None:
        # Binding names in one parameter pattern: simple identifier or a
        # leading destructuring pattern; skip default-value expressions.
        p = start
        depth_eq = 0
        paren = 0
        brace = 0
        bracket = 0
        while p < end:
            kind, text, _ = tokens[p]
            if kind == "punct":
                if text in ("(", "[", "{"):
                    if text == "(":
                        paren += 1
                    elif text == "[":
                        bracket += 1
                    else:
                        brace += 1
                elif text in (")", "]", "}"):
                    if text == ")":
                        paren = max(0, paren - 1)
                    elif text == "]":
                        bracket = max(0, bracket - 1)
                    else:
                        brace = max(0, brace - 1)
                elif text == "=" and paren == 0 and brace == 0 and bracket == 0:
                    # Everything after top-level `=` is a default expression.
                    break
                p += 1
                continue
            if kind == "ident":
                if depth_eq == 0 and not (
                    p + 1 < end
                    and tokens[p + 1][0] == "punct"
                    and tokens[p + 1][1] == ":"
                ):
                    params.add(text)
                # Skip computed keys / property keys followed by `:`.
                if p + 1 < end and tokens[p + 1][0] == "punct" and tokens[p + 1][1] == ":":
                    p += 2
                    continue
            p += 1

    i = 0
    while i < total:
        kind, text, _ = tokens[i]
        if kind == "punct" and text == "(":
            depth = 0
            j = i
            while j < total:
                if tokens[j][0] == "punct":
                    if tokens[j][1] == "(":
                        depth += 1
                    elif tokens[j][1] == ")":
                        depth -= 1
                        if depth == 0:
                            break
                j += 1
            if j >= total:
                break
            after = tokens[j + 1] if j + 1 < total else None
            prev = tokens[i - 1] if i > 0 else None
            prev2 = tokens[i - 2] if i > 1 else None
            is_params = False
            if after and after[0] == "punct" and after[1] == "=>":
                is_params = True
            elif after and after[0] == "punct" and after[1] == "{":
                is_control = bool(
                    prev
                    and prev[0] == "ident"
                    and prev[1] in ("if", "for", "while", "switch", "catch", "with")
                )
                is_func_kw = bool(
                    prev and prev[0] == "ident" and prev[1] == "function"
                ) or bool(
                    prev2 and prev2[0] == "ident" and prev2[1] == "function"
                ) or bool(
                    prev and prev[0] == "punct" and prev[1] == "*"
                )
                # Method shorthand: `name(...) {` at object/class level.
                is_method = bool(prev and prev[0] == "ident")
                if not is_control and (is_func_kw or is_method or after is not None):
                    is_params = True
            elif prev and prev[0] == "ident" and prev[1] == "function":
                is_params = True
            if is_params and j > i + 1:
                # Split tokens[i+1:j] on top-level commas.
                seg_start = i + 1
                d = 0
                p = i + 1
                while p <= j:
                    if p == j or (
                        tokens[p][0] == "punct"
                        and tokens[p][1] == ","
                        and d == 0
                    ):
                        add_pattern(seg_start, p)
                        seg_start = p + 1
                    elif tokens[p][0] == "punct":
                        if tokens[p][1] in ("(", "[", "{"):
                            d += 1
                        elif tokens[p][1] in (")", "]", "}"):
                            d = max(0, d - 1)
                    p += 1
            # Advance by one token (not past the group) so nested arrow
            # parameters inside call arguments are still visited.
            i += 1
            continue
        # Single-parameter arrow: `self => ...` (not `a =>` inside calls is
        # still a binding, safe to include).
        if kind == "ident" and i + 1 < total and tokens[i + 1][0] == "punct" and tokens[i + 1][1] == "=>":
            params.add(text)
        i += 1
    return params


def scan_file_semantics(
    rel: str,
    source: str,
    tokens: list[tuple[str, str, int]],
    deps: list[dict[str, Any]],
    allow_list: set[str],
    evidence: Evidence,
    tags: set[str],
    bindings: set[str],
) -> None:
    """Scan one file for globals, module-resolution and I/O hits."""
    total = len(tokens)

    # Locally declared bindings shadow runtime globals in this file
    # (e.g. lodash's `var Buffer = ...` guard). Collect `var/let/const/
    # function/class` names, including simple destructuring patterns.
    declared: set[str] = set()
    declared |= collect_param_bindings(tokens)
    for idx, (kind, text, _) in enumerate(tokens):
        if kind != "ident" or text not in ("var", "let", "const", "function", "class"):
            continue
        j = idx + 1
        if j < total and tokens[j][0] == "punct" and tokens[j][1] == "*":
            j += 1
        if j >= total:
            continue
        if tokens[j][0] == "ident":
            declared.add(tokens[j][1])
        elif tokens[j][0] == "punct" and tokens[j][1] == "{":
            depth = 0
            p = j
            while p < total:
                if tokens[p][0] == "punct" and tokens[p][1] == "{":
                    depth += 1
                elif tokens[p][0] == "punct" and tokens[p][1] == "}":
                    depth -= 1
                    if depth == 0:
                        break
                elif (
                    tokens[p][0] == "ident"
                    and tokens[p][1] != "as"
                    and not (
                        p > 0
                        and tokens[p - 1][0] == "ident"
                        and tokens[p - 1][1] == "as"
                    )
                ):
                    declared.add(tokens[p][1])
                p += 1

    source_lines = source.splitlines()

    def is_typeof_guarded(symbol: str, line: int) -> bool:
        if line < 1 or line > len(source_lines):
            return False
        return (
            re.search(rf"\btypeof\s+{re.escape(symbol)}\b", source_lines[line - 1])
            is not None
        )

    # --- CJS module wrapper syntax (`module.exports = ...`, `exports.x =`) ---
    for idx, (kind, text, line) in enumerate(tokens):
        if kind != "ident":
            continue
        prev = tokens[idx - 1] if idx > 0 else None
        if prev and prev[0] == "punct" and prev[1] in (".", "?."):
            continue
        nxt = tokens[idx + 1] if idx + 1 < total else None
        if nxt is None:
            continue
        if text == "module" and nxt[0] == "punct" and nxt[1] == ".":
            after = tokens[idx + 2] if idx + 2 < total else None
            if after and after[0] == "ident" and after[1] == "exports":
                assign = tokens[idx + 3] if idx + 3 < total else None
                is_assign = bool(
                    assign and assign[0] == "punct" and assign[1] == "="
                )
                if not is_assign and assign and assign[0] == "punct" and assign[1] == ".":
                    prop = tokens[idx + 4] if idx + 4 < total else None
                    eq = tokens[idx + 5] if idx + 5 < total else None
                    is_assign = bool(
                        prop
                        and prop[0] == "ident"
                        and eq
                        and eq[0] == "punct"
                        and eq[1] == "="
                    )
                if is_assign:
                    evidence.add(
                        "missing_module_resolution",
                        "cjs-module-syntax",
                        "module.exports",
                        rel,
                        line,
                    )
                    tags.add("cjs-module-syntax")
                    bindings.add("cjs-module-syntax")
        elif text == "exports" and nxt[0] == "punct" and nxt[1] == ".":
            prop = tokens[idx + 2] if idx + 2 < total else None
            eq = tokens[idx + 3] if idx + 3 < total else None
            if (
                prop
                and prop[0] == "ident"
                and eq
                and eq[0] == "punct"
                and eq[1] == "="
            ):
                evidence.add(
                    "missing_module_resolution",
                    "cjs-module-syntax",
                    "exports",
                    rel,
                    line,
                )
                tags.add("cjs-module-syntax")
                bindings.add("cjs-module-syntax")
        elif text == "defineProperty" and nxt[0] == "punct" and nxt[1] == "(":
            arg = tokens[idx + 2] if idx + 2 < total else None
            if arg and arg[0] == "ident" and arg[1] == "exports":
                evidence.add(
                    "missing_module_resolution",
                    "cjs-module-syntax",
                    "Object.defineProperty(exports, ...)",
                    rel,
                    line,
                )
                tags.add("cjs-module-syntax")
                bindings.add("cjs-module-syntax")

        if text in GLOBAL_TABLE:
            if text in declared:
                continue
            # Property access (`x.process`, `x?.process`) is not a global.
            if prev and prev[0] == "punct" and prev[1] in (".", "?."):
                continue
            # `typeof process` and same-line guarded probes are feature checks.
            if prev and prev[0] == "ident" and prev[1] == "typeof":
                continue
            if is_typeof_guarded(text, line):
                continue
            # Object-literal key / label (`{ process: ... }`) is not a use.
            if (
                nxt
                and nxt[0] == "punct"
                and nxt[1] == ":"
                and (
                    prev is None
                    or (prev[0] == "punct" and prev[1] in ("{", ",", ";"))
                )
            ):
                continue
            tag = GLOBAL_TABLE[text]
            evidence.add("missing_global", "missing-global", text, rel, line)
            tags.add(tag)

    # --- Module resolution / I/O builtins ---
    for dep in deps:
        kind = dep["kind"]
        spec = dep["specifier"]
        line = dep["line"]
        if kind in ("dynamic-import", "dynamic-require"):
            rule = "dynamic-import" if kind == "dynamic-import" else "dynamic-require"
            evidence.add(
                "missing_module_resolution",
                rule,
                "non-literal specifier",
                rel,
                line,
            )
            tags.add(rule)
            continue
        assert isinstance(spec, str)
        if kind == "require":
            evidence.add("missing_module_resolution", "cjs-require", spec, rel, line)
            tags.add("cjs-require")
        if spec.endswith(".node"):
            evidence.add(
                "missing_module_resolution", "native-addon", spec, rel, line
            )
            tags.add("native-addon")
            continue
        if spec.startswith("node:"):
            if spec not in allow_list:
                evidence.add(
                    "missing_module_resolution",
                    "disallowed-node-builtin",
                    spec,
                    rel,
                    line,
                )
                tags.add("disallowed-node-builtin")
                base = base_builtin_name(spec)
                group = IO_BUILTIN_GROUPS.get(base)
                if group is not None:
                    evidence.add("missing_io", "io-builtin", spec, rel, line)
                    tags.add(f"io:{group}")
                    if group == "fs":
                        tags.add("fs-import")
                        bindings.add("fs-import")
            continue
        if spec.startswith(".") or spec.startswith("/"):
            continue
        # Bare specifier: Node builtins resolve implicitly in Node but fail
        # Sinter's explicit `node:` allow-list / node_modules resolution.
        base = base_builtin_name(spec)
        if base in BARE_NODE_BUILTINS:
            evidence.add(
                "missing_module_resolution",
                "bare-node-builtin",
                spec,
                rel,
                line,
            )
            tags.add("bare-node-builtin")
            group = IO_BUILTIN_GROUPS.get(base)
            if group is not None:
                evidence.add("missing_io", "io-builtin", spec, rel, line)
                tags.add(f"io:{group}")
                if group == "fs":
                    tags.add("fs-import")
                    bindings.add("fs-import")


def collect_fs_api_usage(
    file_tokens: dict[str, list[tuple[str, str, int]]],
) -> tuple[dict[str, tuple[str, int]], dict[str, tuple[str, int]]]:
    """Return first `(file, line)` per used fs read/write API.

    Detects both namespace/member usage (`fs.readFileSync(...)`,
    `fs.promises.readFile(...)`) and named imports (including `as` aliases).
    A token counts when it is a member access, a call, or an identifier
    imported directly from an fs specifier.
    """
    read_used: dict[str, tuple[str, int]] = {}
    write_used: dict[str, tuple[str, int]] = {}
    aliases: dict[str, str] = {}
    fs_specifiers = {"node:fs", "fs", "node:fs/promises", "fs/promises"}

    # Collect named imports / aliases from `import ... from "<fs>"`.
    for rel in sorted(file_tokens):
        tokens = file_tokens[rel]
        for idx, (kind, text, _) in enumerate(tokens):
            if kind != "ident" or text != "from":
                continue
            nxt = tokens[idx + 1] if idx + 1 < len(tokens) else None
            if not (nxt and nxt[0] == "string" and nxt[1] in fs_specifiers):
                continue
            j = idx - 1
            while j >= 0:
                if tokens[j][0] == "ident" and tokens[j][1] == "import":
                    break
                if tokens[j][0] == "punct" and tokens[j][1] == ";":
                    j = -1
                    break
                j -= 1
            if j < 0:
                continue
            k = j + 1
            while k < idx:
                if (
                    tokens[k][0] == "ident"
                    and tokens[k][1] in (FS_READ_APIS | FS_WRITE_APIS)
                    and k + 2 < idx
                    and tokens[k + 1][0] == "ident"
                    and tokens[k + 1][1] == "as"
                    and tokens[k + 2][0] == "ident"
                ):
                    aliases[tokens[k + 2][1]] = tokens[k][1]
                    k += 3
                    continue
                k += 1

    for rel in sorted(file_tokens):
        tokens = file_tokens[rel]
        total = len(tokens)
        for idx, (kind, text, _) in enumerate(tokens):
            if kind != "ident":
                continue
            api: str | None = None
            if text in FS_READ_APIS or text in FS_WRITE_APIS:
                prev = tokens[idx - 1] if idx > 0 else None
                nxt = tokens[idx + 1] if idx + 1 < total else None
                is_member = bool(
                    prev and prev[0] == "punct" and prev[1] in (".", "?.")
                )
                is_call = bool(nxt and nxt[0] == "punct" and nxt[1] == "(")
                is_alias_source = bool(
                    prev and prev[0] == "ident" and prev[1] == "in"
                ) or bool(
                    nxt and nxt[0] == "ident" and nxt[1] == "as"
                )
                if is_member or is_call or is_alias_source:
                    api = text
            elif text in aliases:
                prev = tokens[idx - 1] if idx > 0 else None
                if not (prev and prev[0] == "punct" and prev[1] in (".", "?.")):
                    api = aliases[text]
            if api is None:
                continue
            if api in FS_READ_APIS:
                read_used.setdefault(api, (rel, tokens[idx][2]))
            if api in FS_WRITE_APIS:
                write_used.setdefault(api, (rel, tokens[idx][2]))
    return read_used, write_used


def scan_package(
    entry: dict[str, Any], pkg_dir: Path, allow_list: list[str]
) -> dict[str, Any]:
    """Scan one package and return its deterministic bucket record."""
    package_json_path = pkg_dir / "package.json"
    try:
        package_json_text = package_json_path.read_text(encoding="utf-8")
        package_json = json.loads(package_json_text)
    except (OSError, json.JSONDecodeError) as exc:
        raise ScanError(f"invalid package.json in {pkg_dir}: {exc}") from exc
    if not isinstance(package_json, dict):
        raise ScanError(f"package.json in {pkg_dir} is not an object")
    if package_json.get("name") != entry["name"] or package_json.get(
        "version"
    ) != entry["version"]:
        raise ScanError(
            f"source mismatch for {entry['name']}@{entry['version']}: "
            f"{pkg_dir}/package.json is {package_json.get('name')}@{package_json.get('version')}"
        )

    files, graph, entries = collect_scan_files(pkg_dir, package_json)
    evidence = Evidence()
    tags: set[str] = set()
    bindings: set[str] = set()
    allow_set = set(allow_list)

    package_json_lines = package_json_text.splitlines()

    def find_package_json_line(needle: str) -> int:
        for number, text in enumerate(package_json_lines, start=1):
            if needle in text:
                return number
        return 1

    # Package-level `exports` checks.
    exports = package_json.get("exports")
    if exports_require_only(exports):
        evidence.add(
            "missing_module_resolution",
            "require-only-exports",
            "exports exposes only require targets",
            "package.json",
            find_package_json_line('"require"'),
        )
        tags.add("require-only-exports")

    # Per-file scanning.
    file_tokens: dict[str, list[tuple[str, str, int]]] = {}
    deps_by_file: dict[str, list[dict[str, Any]]] = {}
    for rel in files:
        try:
            source = (pkg_dir / rel).read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            raise ScanError(f"cannot read {pkg_dir / rel}: {exc}") from exc
        tokens = tokenize(source)
        deps = extract_dependencies(tokens)
        file_tokens[rel] = tokens
        deps_by_file[rel] = deps
        scan_file_semantics(
            rel, source, tokens, deps, allow_set, evidence, tags, bindings
        )

    cycle = find_cycle(graph)
    if cycle:
        evidence.add(
            "missing_module_resolution",
            "dependency-cycle",
            " -> ".join(cycle),
            cycle[0],
            1,
        )
        tags.add("dependency-cycle")

    # `node:fs` API usage split (read vs write) for Week 12 candidates.
    if "fs-import" in bindings:
        read_used, write_used = collect_fs_api_usage(file_tokens)
        for api in sorted(read_used):
            rel, line = read_used[api]
            evidence.add("missing_io", "fs-read-api", api, rel, line)
            tags.add("fs-read")
        for api in sorted(write_used):
            rel, line = write_used[api]
            evidence.add("missing_io", "fs-write-api", api, rel, line)
            tags.add("fs-write")
        if read_used and not write_used:
            tags.add("week12-read-candidate")
        if not read_used and not write_used:
            tags.add("fs-usage-unclassified")

    records = evidence.to_dict()
    by_bucket: dict[str, list[dict[str, Any]]] = {bucket: [] for bucket in ALL_BUCKETS}
    for record in records:
        bucket = record.pop("bucket")
        by_bucket[bucket].append(record)

    bucket_hit = {
        bucket: bool(by_bucket[bucket]) for bucket in ALL_BUCKETS
    }
    primary = "clean"
    for bucket in PRIMARY_ORDER:
        if bucket_hit[bucket]:
            primary = bucket
            break

    summary: dict[str, Any] = {}
    for bucket in ALL_BUCKETS:
        rows = by_bucket[bucket]
        summary[bucket] = {
            "hit": len(rows) > 0,
            "evidence_entries": len(rows),
            "occurrences": sum(row["count"] for row in rows),
        }

    return {
        "name": entry["name"],
        "version": entry["version"],
        "category": entry["category"],
        "primary_bucket": primary,
        "buckets": bucket_hit,
        "tags": sorted(tags),
        "week12_read_candidate": "week12-read-candidate" in tags,
        "scanned_files": len(files),
        "entry_files": entries,
        "summary": summary,
        "evidence": {
            bucket: by_bucket[bucket] for bucket in ALL_BUCKETS if by_bucket[bucket]
        },
    }


# ---------------------------------------------------------------------------
# Aggregation, JSON and Markdown output
# ---------------------------------------------------------------------------


def build_report(packages: list[dict[str, Any]], allow_list: list[str]) -> dict[str, Any]:
    """Aggregate per-package records into the stable buckets document."""
    by_primary = {name: 0 for name in ("clean", *PRIMARY_ORDER)}
    bucket_hits = {bucket: 0 for bucket in ALL_BUCKETS}
    interaction: dict[str, int] = {}
    by_category: dict[str, dict[str, Any]] = {}

    for record in packages:
        primary = record["primary_bucket"]
        by_primary[primary] = by_primary.get(primary, 0) + 1
        hit_key = "+".join(
            bucket for bucket in ALL_BUCKETS if record["buckets"][bucket]
        ) or "clean"
        interaction[hit_key] = interaction.get(hit_key, 0) + 1
        for bucket in ALL_BUCKETS:
            if record["buckets"][bucket]:
                bucket_hits[bucket] += 1
        category = record["category"]
        cat = by_category.setdefault(
            category,
            {
                "packages": 0,
                "primary": {name: 0 for name in ("clean", *PRIMARY_ORDER)},
                "bucket_hits": {bucket: 0 for bucket in ALL_BUCKETS},
            },
        )
        cat["packages"] += 1
        cat["primary"][primary] = cat["primary"].get(primary, 0) + 1
        for bucket in ALL_BUCKETS:
            if record["buckets"][bucket]:
                cat["bucket_hits"][bucket] += 1

    read_candidates = sorted(
        f"{record['name']}@{record['version']}"
        for record in packages
        if record["week12_read_candidate"]
    )
    clean_packages = sorted(
        f"{record['name']}@{record['version']}"
        for record in packages
        if record["primary_bucket"] == "clean"
    )
    return {
        "schema": SCHEMA_BUCKETS,
        "manifest_schema": SCHEMA_MANIFEST,
        "scanner": {
            "mode": "offline-static-lexical",
            "network": False,
            "primary_order": list(PRIMARY_ORDER),
            "node_allow_list_source": "crates/sinter-ts/src/node_allow.rs",
            "allow_list": sorted(allow_list),
            "global_table": sorted(GLOBAL_TABLE),
            "fs_read_apis": sorted(FS_READ_APIS),
            "fs_write_apis": sorted(FS_WRITE_APIS),
            "io_builtin_groups": dict(sorted(IO_BUILTIN_GROUPS.items())),
            "skip_scan_dirs": sorted(SKIP_SCAN_DIRS),
        },
        "summary": {
            "packages": len(packages),
            "by_primary_bucket": by_primary,
            "bucket_hits": bucket_hits,
            "interaction_matrix": dict(sorted(interaction.items())),
            "by_category": dict(sorted(by_category.items())),
            "week12_read_candidates": read_candidates,
            "clean_packages": clean_packages,
        },
        "packages": packages,
    }


def write_json(path: Path, data: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(data, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


def markdown_report(buckets: dict[str, Any]) -> str:
    """Render the deterministic human-readable report from buckets data."""
    summary = buckets["summary"]
    packages = buckets["packages"]
    lines: list[str] = []
    lines.append("# Sinter npm corpus — static bucket report")
    lines.append("")
    lines.append(
        "Generated offline by `scripts/compat_scan.py` from "
        "`compat/corpus/manifest.json` + unpacked source snapshots. "
        "Deterministic: re-running on the same inputs is byte-for-byte identical; "
        "no network access, no package code executed."
    )
    lines.append("")
    lines.append("## Corpus")
    lines.append("")
    lines.append(f"- Packages: **{summary['packages']}**")
    lines.append(
        "- Categories: "
        + ", ".join(
            f"`{cat}` ({info['packages']})"
            for cat, info in summary["by_category"].items()
        )
    )
    allow_list = buckets["scanner"]["allow_list"]
    lines.append(
        "- Current `NODE_BUILTIN_ALLOW_LIST` (read from `node_allow.rs`): "
        + ", ".join(f"`{spec}`" for spec in allow_list)
    )
    lines.append(
        "- Primary bucket order: `missing_module_resolution` > "
        "`missing_global` > `missing_io`; a package with no hits is `clean`."
    )
    lines.append("")

    lines.append("## Primary bucket counts")
    lines.append("")
    lines.append("| Primary bucket | Packages |")
    lines.append("|---|---:|")
    for name in ("missing_module_resolution", "missing_global", "missing_io", "clean"):
        lines.append(f"| `{name}` | {summary['by_primary_bucket'].get(name, 0)} |")
    lines.append("")

    lines.append("## Bucket hit counts (co-occurring hits included)")
    lines.append("")
    lines.append("| Bucket | Packages hitting it |")
    lines.append("|---|---:|")
    for bucket in ALL_BUCKETS:
        lines.append(f"| `{bucket}` | {summary['bucket_hits'][bucket]} |")
    lines.append("")
    lines.append(
        "Note: every `node:*` builtin outside the allow list hits "
        "`missing_module_resolution`; I/O builtins (`node:fs`, `node:net`, "
        "`node:http`, `node:child_process`, `node:worker_threads`, `node:os`, ...) "
        "additionally hit `missing_io`. This overlap is intentional and visible "
        "in the interaction matrix below."
    )
    lines.append("")

    lines.append("## Bucket interaction matrix")
    lines.append("")
    lines.append("| Bucket combination | Packages |")
    lines.append("|---|---:|")
    for combo, count in summary["interaction_matrix"].items():
        label = "`clean`" if combo == "clean" else " + ".join(
            f"`{part}`" for part in combo.split("+")
        )
        lines.append(f"| {label} | {count} |")
    lines.append("")

    lines.append("## Category × primary bucket")
    lines.append("")
    lines.append(
        "| Category | Packages | `missing_module_resolution` | `missing_global` | `missing_io` | `clean` |"
    )
    lines.append("|---|---:|---:|---:|---:|---:|")
    for cat, info in summary["by_category"].items():
        primary = info["primary"]
        lines.append(
            f"| `{cat}` | {info['packages']} | "
            f"{primary.get('missing_module_resolution', 0)} | "
            f"{primary.get('missing_global', 0)} | "
            f"{primary.get('missing_io', 0)} | "
            f"{primary.get('clean', 0)} |"
        )
    lines.append("")

    lines.append("## Week 12 read candidates (`node:fs` read APIs, no write APIs)")
    lines.append("")
    if summary["week12_read_candidates"]:
        lines.append("| Package | fs read APIs | fs write APIs |")
        lines.append("|---|---|---|")
        for record in packages:
            if not record["week12_read_candidate"]:
                continue
            read_apis = sorted(
                {
                    item["detail"]
                    for item in record["evidence"].get("missing_io", [])
                    if item["rule"] == "fs-read-api"
                }
            )
            write_apis = sorted(
                {
                    item["detail"]
                    for item in record["evidence"].get("missing_io", [])
                    if item["rule"] == "fs-write-api"
                }
            )
            lines.append(
                f"| `{record['name']}@{record['version']}` | "
                f"{', '.join(f'`{api}`' for api in read_apis) or '—'} | "
                f"{', '.join(f'`{api}`' for api in write_apis) or '—'} |"
            )
    else:
        lines.append("No pure-read `node:fs` candidates in this corpus batch.")
    lines.append("")

    fs_records = [
        record
        for record in packages
        if any(tag.startswith("fs") for tag in record["tags"])
    ]
    if fs_records:
        lines.append("### Other `node:fs`-touching packages")
        lines.append("")
        lines.append("| Package | fs tags | Primary bucket |")
        lines.append("|---|---|---|")
        for record in fs_records:
            if record["week12_read_candidate"]:
                continue
            fs_tags = [tag for tag in record["tags"] if tag.startswith("fs")]
            lines.append(
                f"| `{record['name']}@{record['version']}` | "
                f"{', '.join(f'`{tag}`' for tag in fs_tags)} | "
                f"`{record['primary_bucket']}` |"
            )
        lines.append("")

    lines.append("## Packages")
    lines.append("")
    lines.append(
        "| Package | Category | Primary | Hits | Tags | Scanned files |"
    )
    lines.append("|---|---|---|---|---|---:|")
    for record in packages:
        hits = [
            bucket
            for bucket in ALL_BUCKETS
            if record["buckets"][bucket]
        ]
        lines.append(
            f"| `{record['name']}@{record['version']}` | `{record['category']}` | "
            f"`{record['primary_bucket']}` | "
            f"{', '.join(f'`{h}`' for h in hits) or '—'} | "
            f"{', '.join(f'`{t}`' for t in record['tags']) or '—'} | "
            f"{record['scanned_files']} |"
        )
    lines.append("")

    lines.append("## Typical evidence per primary bucket")
    lines.append("")
    for bucket in ("missing_module_resolution", "missing_global", "missing_io"):
        examples = [
            record for record in packages if record["primary_bucket"] == bucket
        ]
        lines.append(f"### `{bucket}` ({len(examples)} packages)")
        lines.append("")
        if not examples:
            lines.append("No packages in this bucket.")
            lines.append("")
            continue
        for record in examples[:5]:
            evidence = record["evidence"].get(bucket, [])
            rules: dict[str, int] = {}
            for item in evidence:
                rules[item["rule"]] = rules.get(item["rule"], 0) + item["count"]
            rule_text = ", ".join(
                f"`{rule}`×{count}" for rule, count in sorted(rules.items())
            )
            detail = record["evidence"][bucket][0]
            lines.append(
                f"- `{record['name']}@{record['version']}` — {rule_text}; "
                f"e.g. `{detail['rule']}` `{detail['detail']}` at "
                f"`{detail['file']}:{detail['line']}`"
            )
        if len(examples) > 5:
            lines.append(f"- ... and {len(examples) - 5} more (see `buckets.json`).")
        lines.append("")

    clean = summary["clean_packages"]
    lines.append("## Clean packages (no missing surface detected)")
    lines.append("")
    if clean:
        for item in clean:
            lines.append(f"- `{item}`")
    else:
        lines.append("None in this corpus batch.")
    lines.append("")

    lines.append("## Week 12 priorities (derived from the buckets)")
    lines.append("")
    read_candidates = summary["week12_read_candidates"]
    if read_candidates:
        lines.append(
            "1. **`node:fs` read-only subset + `--allow-read`/`--deny-read`**: "
            "start with pure-read candidates "
            + ", ".join(f"`{item}`" for item in read_candidates)
            + " (read APIs only, no write APIs). Validate against the fixtures "
            "under `compat/fixtures/missing_io/`."
        )
    else:
        lines.append(
            "1. **`node:fs` read-only subset**: no pure-read candidates in this "
            "batch; re-run after extending the corpus."
        )
    resolution = summary["by_primary_bucket"].get("missing_module_resolution", 0)
    lines.append(
        f"2. **Module resolution / CJS**: {resolution} package(s) primarily hit "
        "`missing_module_resolution` (CJS `require()`, `require`-only "
        "`exports`, `node:*` outside the allow list, cycles, native addons). "
        "Fixtures under `compat/fixtures/missing_module_resolution/` pin the "
        "current error signatures."
    )
    globals_count = summary["by_primary_bucket"].get("missing_global", 0)
    lines.append(
        f"3. **Globals**: {globals_count} package(s) primarily hit "
        "`missing_global` (`process`, `Buffer`, timers, Web APIs). Timer/"
        "microtask globals stay gap `#17`; `process`/`Buffer` need a separate "
        "design decision and are not part of Week 12 `node:fs`."
    )
    lines.append(
        "4. **Clean pure-ESM packages** are the immediate runtime target; the "
        "fixtures under `compat/fixtures/` lock the failure signatures that "
        "must turn green as the buckets close."
    )
    lines.append("")
    lines.append("## Reproduce")
    lines.append("")
    lines.append("```sh")
    lines.append("# one-time source preparation (network; separate script)")
    lines.append(
        "python3 compat/fetch_corpus.py --manifest compat/corpus/manifest.json "
        "--sources compat/corpus/unpacked"
    )
    lines.append("# offline deterministic scan (this report)")
    lines.append(
        "python3 scripts/compat_scan.py --manifest compat/corpus/manifest.json "
        "--sources compat/corpus/unpacked --out compat/buckets.json"
    )
    lines.append("```")
    lines.append("")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Offline static bucket scanner for the Sinter npm corpus "
            "(no network, no package execution)."
        )
    )
    parser.add_argument(
        "--manifest",
        required=True,
        type=Path,
        help="corpus manifest JSON (schema sinter-compat-manifest-v1)",
    )
    parser.add_argument(
        "--sources",
        required=True,
        type=Path,
        help="directory containing unpacked package snapshots (<name>@<version>/)",
    )
    parser.add_argument(
        "--out",
        required=True,
        type=Path,
        help="output path for machine-readable buckets JSON",
    )
    parser.add_argument(
        "--report",
        type=Path,
        default=None,
        help="output path for human-readable Markdown report (default: report.md next to --out)",
    )
    parser.add_argument(
        "--node-allow-file",
        type=Path,
        default=None,
        help="override path to node_allow.rs (default: <repo>/crates/sinter-ts/src/node_allow.rs)",
    )
    args = parser.parse_args(argv)

    repo_root = Path(__file__).resolve().parent.parent
    allow_path = (
        args.node_allow_file
        if args.node_allow_file is not None
        else repo_root / "crates" / "sinter-ts" / "src" / "node_allow.rs"
    )
    try:
        if not args.sources.is_dir():
            raise ScanError(f"sources directory does not exist: {args.sources}")
        allow_list = load_allow_list_from_path(allow_path)
        manifest = load_manifest(args.manifest)
        packages = []
        for entry in manifest:
            pkg_dir = locate_package_dir(args.sources, entry["name"], entry["version"])
            packages.append(scan_package(entry, pkg_dir, allow_list))
        packages.sort(key=lambda record: (record["name"], record["version"]))
        buckets = build_report(packages, allow_list)
    except ScanError as exc:
        print(f"compat_scan: error: {exc}", file=sys.stderr)
        return 2

    report_path = (
        args.report if args.report is not None else args.out.parent / "report.md"
    )
    write_json(args.out, buckets)
    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text(markdown_report(buckets), encoding="utf-8")
    print(
        f"compat_scan: scanned {len(packages)} packages -> {args.out} and {report_path}"
    )
    return 0


def load_allow_list_from_path(path: Path) -> list[str]:
    """Parse NODE_BUILTIN_ALLOW_LIST from an explicit node_allow.rs path."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise ScanError(f"cannot read node allow-list source {path}: {exc}") from exc
    match = re.search(
        r"NODE_BUILTIN_ALLOW_LIST\s*:\s*&\[&str\]\s*=\s*&\[(.*?)\]\s*;",
        text,
        re.DOTALL,
    )
    if not match:
        raise ScanError(f"cannot locate NODE_BUILTIN_ALLOW_LIST in {path}")
    specs = re.findall(r'"([^"]*)"', match.group(1))
    if not specs:
        raise ScanError(f"NODE_BUILTIN_ALLOW_LIST in {path} is empty")
    for spec in specs:
        if not spec.startswith("node:"):
            raise ScanError(f"non node:* entry {spec!r} in NODE_BUILTIN_ALLOW_LIST")
    return specs


if __name__ == "__main__":
    raise SystemExit(main())
