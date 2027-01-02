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
from collections import deque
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
        "write",
        "writeSync",
        "writev",
        "writevSync",
    }
)
# File-descriptor open/close alone do not prove a write (`fs.open(path, "r")`
# opens read-only, `close` only releases a handle). They are tracked separately
# and never counted as fs write evidence.
FS_HANDLE_APIS: frozenset[str] = frozenset(
    {"open", "openSync", "close", "closeSync"}
)
# Only `readFileSync` is wired by Week 12's minimal read-only subset (§5 of
# docs/permission-contract.md). `stat`/`watch`/`readdir` etc. stay out of scope.
WEEK12_FS_MINIMAL_APIS: frozenset[str] = frozenset({"readFileSync"})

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
    # Track whether each open `(` belongs to an `if/while/for/with` condition;
    # after such a `)` a statement begins, so `/re/` is a regex literal rather
    # than division (`if (cond) /window|process/.test(s)`). Plain call/grouping
    # `)` (e.g. `f(x) / 2`) still means division.
    open_paren_is_control: list[bool] = []
    last_closed_paren_control = False

    def regex_allowed() -> bool:
        if not tokens:
            return True
        kind, text, _ = tokens[-1]
        if kind == "punct":
            if text == ")":
                return last_closed_paren_control
            return text not in ("]", "}", "++", "--")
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
                if c == "(":
                    prev_tok = tokens[-1] if tokens else None
                    is_ctrl = bool(
                        prev_tok
                        and prev_tok[0] == "ident"
                        and prev_tok[1] in ("if", "while", "for", "with")
                    )
                    open_paren_is_control.append(is_ctrl)
                elif c == ")":
                    last_closed_paren_control = (
                        open_paren_is_control.pop()
                        if open_paren_is_control
                        else False
                    )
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


def resolve_pattern_map(
    mapping: dict[str, Any], key: str, conditions: set[str]
) -> str | None:
    """Resolve a Node `exports`/`imports` subpath map (exact then `*` longest prefix)."""
    if key in mapping:
        return pick_export_target(mapping[key], conditions)
    best: tuple[int, str, Any] | None = None
    for pat, value in mapping.items():
        if not isinstance(pat, str) or "*" not in pat:
            continue
        prefix, suffix = pat.split("*", 1)
        if key.startswith(prefix) and key.endswith(suffix) and len(key) >= len(prefix) + len(suffix):
            matched = key[len(prefix) : len(key) - len(suffix)]
            if best is None or len(prefix) > best[0]:
                best = (len(prefix), matched, value)
    if best is not None:
        target = pick_export_target(best[2], conditions)
        if target:
            return target.replace("*", best[1])
    return None


def resolve_existing_target(pkg_dir: Path, target: str) -> str | None:
    """Map an in-package `./...` target to an existing source file, if any."""
    if not target.startswith("./"):
        return None
    rel = normalize_rel_path(target)
    if rel is None:
        return None
    candidates = [rel] + [rel + ext for ext in SOURCE_EXTENSIONS]
    if not any(rel.endswith(ext) for ext in SOURCE_EXTENSIONS):
        candidates += [f"{rel}/index{ext}" for ext in SOURCE_EXTENSIONS]
    for candidate in candidates:
        if (pkg_dir / candidate).is_file():
            return candidate
    return None


def resolve_self_reference(
    pkg_dir: Path, package_json: dict[str, Any], specifier: str
) -> str | None:
    """Resolve an npm package self-reference (`zustand`, `zustand/react`) via `exports`.

    Sinter's loader (LibJS + oxc_resolver) follows self-referencing package
    subpaths through `exports`; failing to follow them made `zustand` look like
    a 2-line `clean` package when its `esm/index.mjs` re-exports `zustand/react`.
    """
    name = package_json.get("name")
    if not isinstance(name, str) or not name:
        return None
    if specifier == name:
        subpath = "."
    elif specifier.startswith(name + "/"):
        subpath = "./" + specifier[len(name) + 1 :]
    else:
        return None
    conditions = {"node", "import", "default"}
    exports = package_json.get("exports")
    target: str | None = None
    if isinstance(exports, dict) and any(
        isinstance(key, str) and key.startswith(".") for key in exports
    ):
        target = resolve_pattern_map(exports, subpath, conditions)
    elif subpath == ".":
        target = pick_export_target(exports, conditions)
    if target:
        resolved = resolve_existing_target(pkg_dir, target)
        if resolved:
            return resolved
        return None
    # Legacy fallback without exports: main / direct subpath lookup.
    if subpath == ".":
        for field in ("module", "main"):
            value = package_json.get(field)
            if isinstance(value, str) and value:
                found = resolve_existing_target(pkg_dir, value)
                if found:
                    return found
        return None
    return resolve_existing_target(pkg_dir, subpath)


def collect_external_bare_deps(
    deps_by_file: dict[str, list[dict[str, Any]]], package_name: str
) -> list[str]:
    """Non-builtin external bare package roots seen in scanned files.

    Informational only: npm packages imported from `node_modules` (e.g. peer
    dependency `react` of `zustand`) are not Sinter builtin-surface gaps, but
    callers need to know a `clean` static scan still needs those dependencies
    installed. Package self-references (`zustand/react`) are excluded.
    """
    externals: set[str] = set()
    for deps in deps_by_file.values():
        for dep in deps:
            spec = dep.get("specifier")
            if not spec or not isinstance(spec, str):
                continue
            if spec.startswith((".", "/", "#", "node:")):
                continue
            if base_builtin_name(spec) in BARE_NODE_BUILTINS:
                continue
            if spec.startswith("@"):
                parts = spec.split("/")
                root = "/".join(parts[:2]) if len(parts) >= 2 else spec
            else:
                root = spec.split("/", 1)[0]
            if root != package_name:
                externals.add(root)
    return sorted(externals)


def collect_scan_files(
    pkg_dir: Path, package_json: dict[str, Any]
) -> tuple[list[str], dict[str, list[str]], list[str]]:
    """Entry closure (main/module/exports import/default) with relative, `#imports`
    and package self-referencing imports.

    Falls back to every non-test source file when no entry resolves. Also
    returns the relative-dependency graph (cycle detection) and the resolved
    entry files.
    """
    entries = entry_candidates(pkg_dir, package_json)
    imports_map = package_json.get("imports")

    scanned: set[str] = set()
    graph: dict[str, list[str]] = {}
    queue: deque[str] = deque(entries)
    while queue:
        rel = queue.popleft()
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
                    resolved = resolve_existing_target(pkg_dir, target)
            else:
                resolved = resolve_self_reference(pkg_dir, package_json, spec)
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


CONTROL_PAREN_KEYWORDS = frozenset(
    {"if", "for", "while", "switch", "catch", "with"}
)


def build_bracket_map(
    tokens: list[tuple[str, str, int]]
) -> dict[int, int]:
    """One-pass O(N) matching bracket map (both open -> close and close -> open)."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    closers = {v: k for k, v in pairs.items()}
    stack: list[tuple[str, int]] = []
    result: dict[int, int] = {}
    for idx, (kind, text, _) in enumerate(tokens):
        if kind != "punct":
            continue
        if text in pairs:
            stack.append((text, idx))
        elif text in closers:
            if stack and stack[-1][0] == closers[text]:
                _, open_idx = stack.pop()
                result[open_idx] = idx
                result[idx] = open_idx
            # Unmatched closer: ignore, keep outer stack intact.
    return result


def _extract_pattern_names(
    tokens: list[tuple[str, str, int]], start: int, end: int
) -> set[str]:
    """Binding names in one parameter/destructuring segment (before top-level `=`)."""
    names: set[str] = set()
    p = start
    paren = brace = bracket = 0
    while p < end:
        kind, text, _ = tokens[p]
        if kind == "punct":
            if text == "(":
                paren += 1
            elif text == "[":
                bracket += 1
            elif text == "{":
                brace += 1
            elif text == ")":
                paren = max(0, paren - 1)
            elif text == "]":
                bracket = max(0, bracket - 1)
            elif text == "}":
                brace = max(0, brace - 1)
            elif text == "=" and paren == 0 and brace == 0 and bracket == 0:
                break
            p += 1
            continue
        if kind == "ident":
            is_colon_next = (
                p + 1 < end
                and tokens[p + 1][0] == "punct"
                and tokens[p + 1][1] == ":"
            )
            if is_colon_next and brace == 0 and bracket == 0 and paren == 0:
                # TS parameter type annotation `(process: Window)`: bind the
                # parameter name and skip the type expression up to `=` / end.
                names.add(text)
                q = p + 2
                while q < end:
                    qk, qt, _ = tokens[q]
                    if qk == "punct" and qt == "=":
                        break
                    q += 1
                return names
            if not is_colon_next:
                names.add(text)
            if is_colon_next:
                p += 2
                continue
        p += 1
    return names


def _pattern_list_names(
    tokens: list[tuple[str, str, int]],
    open_idx: int,
    close_idx: int,
    match: dict[int, int],
) -> set[str]:
    """Split a comma-separated binding list on top-level commas."""
    names: set[str] = set()
    seg_start = open_idx + 1
    p = open_idx + 1
    while p < close_idx:
        kind, text, _ = tokens[p]
        if kind == "punct" and text in ("(", "[", "{") and p in match:
            p = match[p] + 1
            continue
        if kind == "punct" and text == ",":
            names |= _extract_pattern_names(tokens, seg_start, p)
            seg_start = p + 1
        p += 1
    if close_idx > seg_start:
        names |= _extract_pattern_names(tokens, seg_start, close_idx)
    return names


def _arrow_expr_end(
    tokens: list[tuple[str, str, int]],
    start: int,
    match: dict[int, int],
) -> int:
    """Exclusive end index of a concise arrow-function body expression."""
    total = len(tokens)
    p = start
    while p < total:
        kind, text, _ = tokens[p]
        if kind == "punct":
            if text in ("(", "[", "{") and p in match:
                p = match[p] + 1
                continue
            if text in (",", ";", ")", "]", "}"):
                return p
        p += 1
    return total


def _iter_param_lists(
    tokens: list[tuple[str, str, int]], match: dict[int, int]
) -> list[tuple[int, int, bool]]:
    """Return `(open_paren, close_paren, is_arrow)` for parameter lists only.

    Uses precomputed `match` in O(1) per `(` so deeply nested call expressions
    like `f(f(...))` stay O(N) overall instead of O(N^2).
    """
    result: list[tuple[int, int, bool]] = []
    total = len(tokens)
    for i, (kind, text, _) in enumerate(tokens):
        if kind != "punct" or text != "(" or i not in match:
            continue
        j = match[i]
        after = tokens[j + 1] if j + 1 < total else None
        prev = tokens[i - 1] if i > 0 else None
        prev2 = tokens[i - 2] if i > 1 else None
        is_params = False
        is_arrow = bool(after and after[0] == "punct" and after[1] == "=>")
        if is_arrow:
            is_params = True
        elif after and after[0] == "punct" and after[1] == "{":
            is_control = bool(
                prev
                and prev[0] == "ident"
                and prev[1] in CONTROL_PAREN_KEYWORDS
            )
            is_func_kw = bool(
                prev and prev[0] == "ident" and prev[1] == "function"
            ) or bool(
                prev2 and prev2[0] == "ident" and prev2[1] == "function"
            ) or bool(prev and prev[0] == "punct" and prev[1] == "*")
            is_method = bool(prev and prev[0] == "ident")
            if not is_control and (is_func_kw or is_method):
                is_params = True
        elif prev and prev[0] == "ident" and prev[1] == "function":
            is_params = True
        if is_params:
            result.append((i, j, is_arrow))
    return result


def collect_param_bindings(tokens: list[tuple[str, str, int]]) -> set[str]:
    """Collect parameter names of functions/arrow functions/methods (O(N)).

    Flat union used for quick lookups; `compute_shadowed_tokens` below keeps
    these bindings scoped to their own function bodies so one function's
    parameter named `process` does not hide a real global `process` elsewhere.
    """
    match = build_bracket_map(tokens)
    params: set[str] = set()
    total = len(tokens)
    for i, j, _ in _iter_param_lists(tokens, match):
        params |= _pattern_list_names(tokens, i, j, match)
    for i, (kind, text, _) in enumerate(tokens):
        if (
            kind == "ident"
            and i + 1 < total
            and tokens[i + 1][0] == "punct"
            and tokens[i + 1][1] == "=>"
            and not (i > 0 and tokens[i - 1][0] == "punct" and tokens[i - 1][1] in (".", "?."))
        ):
            params.add(text)
    return params


def _add_interval(
    starts: dict[int, list[set[str]]],
    ends: dict[int, list[set[str]]],
    start: int,
    end: int,
    names: set[str],
) -> None:
    if not names or end < start:
        return
    starts.setdefault(start, []).append(names)
    ends.setdefault(end, []).append(names)


def compute_shadowed_tokens(tokens: list[tuple[str, str, int]]) -> set[int]:
    """Token indices of `GLOBAL_TABLE` identifiers shadowed by an in-scope binding.

    Scope model (lightweight lexical scope, not a full JS/TS parser):
    * function/method parameters shadow only inside their own function body
      (or concise arrow expression), never the whole file;
    * `const`/`let`/`var`/`function`/`class` declarations shadow within their
      enclosing `{ ... }` block (file top-level when outside any block);
    * `import` local bindings shadow at module top level (so
      `import process from 'node:process'` is not reported as a missing global).

    A single linear sweep with start/end events keeps this O(N + bindings).
    """
    total = len(tokens)
    match = build_bracket_map(tokens)
    starts: dict[int, list[set[str]]] = {}
    ends: dict[int, list[set[str]]] = {}

    # 1. Function parameters scoped to their body.
    for i, j, is_arrow in _iter_param_lists(tokens, match):
        names = _pattern_list_names(tokens, i, j, match)
        body_start = j + 2 if is_arrow else j + 1
        if body_start >= total:
            continue
        bkind, btext, _ = tokens[body_start]
        if bkind == "punct" and btext == "{" and body_start in match:
            _add_interval(starts, ends, i, match[body_start], names)
        elif is_arrow:
            expr_end = _arrow_expr_end(tokens, body_start, match)
            _add_interval(starts, ends, i, expr_end - 1, names)

    # 2. Single-parameter arrows `name => body`.
    for i, (kind, text, _) in enumerate(tokens):
        if (
            kind == "ident"
            and i + 1 < total
            and tokens[i + 1][0] == "punct"
            and tokens[i + 1][1] == "=>"
            and not (
                i > 0
                and tokens[i - 1][0] == "punct"
                and tokens[i - 1][1] in (".", "?.")
            )
        ):
            body_start = i + 2
            if body_start >= total:
                continue
            if tokens[body_start][0] == "punct" and tokens[body_start][1] == "{" and body_start in match:
                _add_interval(starts, ends, i, match[body_start], {text})
            else:
                expr_end = _arrow_expr_end(tokens, body_start, match)
                _add_interval(starts, ends, i, expr_end - 1, {text})

    # 3. Local declarations & import bindings, mapped to enclosing brace block.
    brace_stack: list[int] = []
    for idx, (kind, text, _) in enumerate(tokens):
        if kind == "punct":
            if text == "{":
                brace_stack.append(idx)
            elif text == "}" and brace_stack:
                brace_stack.pop()
            continue
        if kind != "ident":
            continue
        prev = tokens[idx - 1] if idx > 0 else None
        if prev and prev[0] == "punct" and prev[1] in (".", "?."):
            continue
        if text in ("var", "let", "const", "function", "class"):
            j = idx + 1
            if j < total and tokens[j][0] == "punct" and tokens[j][1] == "*":
                j += 1
            if j >= total:
                continue
            tkind, ttext, _ = tokens[j]
            names: set[str] = set()
            if tkind == "ident":
                names = {ttext}
            elif tkind == "punct" and ttext in ("{", "[") and j in match:
                names = _pattern_list_names(tokens, j, match[j], match)
            block_open = brace_stack[-1] if brace_stack else None
            b_start = block_open if block_open is not None else 0
            b_end = match.get(block_open, total - 1) if block_open is not None else total - 1
            _add_interval(starts, ends, b_start, b_end, names)
        elif (
            text == "import"
            and idx + 1 < total
            and not (tokens[idx + 1][0] == "punct" and tokens[idx + 1][1] == "(")
            and tokens[idx + 1][0] != "string"
            and not (tokens[idx + 1][0] == "ident" and tokens[idx + 1][1] == "type")
        ):
            # Collect local names from `import ... from "spec"`.
            p = idx + 1
            names = set()
            while p < total and not (tokens[p][0] == "ident" and tokens[p][1] == "from"):
                tk, tt, _ = tokens[p]
                if tk == "string" or (tk == "punct" and tt == ";"):
                    names = set()
                    break
                if tk == "ident" and tt != "as":
                    nxt = tokens[p + 1] if p + 1 < total else None
                    if not (nxt and nxt[0] == "ident" and nxt[1] == "as"):
                        names.add(tt)
                p += 1
            _add_interval(starts, ends, 0, total - 1, names)

    shadowed: set[int] = set()
    active: dict[str, int] = {}
    for i in range(total):
        for names in starts.get(i, ()):
            for name in names:
                active[name] = active.get(name, 0) + 1
        if tokens[i][0] == "ident" and tokens[i][1] in GLOBAL_TABLE and active.get(tokens[i][1], 0) > 0:
            shadowed.add(i)
        for names in ends.get(i, ()):
            for name in names:
                remaining = active.get(name, 0) - 1
                if remaining <= 0:
                    active.pop(name, None)
                else:
                    active[name] = remaining
    return shadowed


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

    # Bindings shadow globals only in their own lexical scope (function
    # parameters in their body, local declarations in their block). This is a
    # lexical approximation — e.g. it does not model every TDZ/hoisting edge.
    shadowed_tokens = compute_shadowed_tokens(tokens)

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
            if idx in shadowed_tokens:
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

    Only counts calls/references that are actually bound to an fs module:
    * namespace/default imports or `require` handles (`fs.readFileSync(...)`,
      `fs.promises.readFile(...)`, including local names like `import * as f`),
      or
    * named imports / destructured `require` bindings of specific fs APIs
      (`import { readFileSync as rf } ...` -> `rf(...)`, or bare `readFileSync`
      only when it is an imported local binding — never an arbitrary `.write`,
      method definition `read() {`, `process.stdout.write`, or `stream.write`).

    Aliases are strictly per-file. `open`/`close` live in `FS_HANDLE_APIS` and
    are never counted as write evidence.
    """
    read_used: dict[str, tuple[str, int]] = {}
    write_used: dict[str, tuple[str, int]] = {}
    fs_specifiers = {"node:fs", "fs", "node:fs/promises", "fs/promises"}
    all_fs_apis = FS_READ_APIS | FS_WRITE_APIS | FS_HANDLE_APIS

    for rel in sorted(file_tokens):
        tokens = file_tokens[rel]
        total = len(tokens)
        namespaces: set[str] = set()
        named_aliases: dict[str, str] = {}
        decl_indices: set[int] = set()
        bmap = build_bracket_map(tokens)

        # Pass 1: collect fs namespace handles and named API bindings in this file.
        for idx, (kind, text, _) in enumerate(tokens):
            if kind != "ident":
                continue
            if text == "import":
                # Find `from "fs"` ahead, skipping `{ ... }` named bindings.
                j = idx + 1
                end = None
                while j < total:
                    tj = tokens[j]
                    if tj[0] == "punct" and tj[1] == "{" and j in bmap:
                        j = bmap[j] + 1
                        continue
                    if tj[0] == "string":
                        if tj[1] in fs_specifiers:
                            end = j
                        break
                    if tj[0] == "punct" and tj[1] == ";":
                        break
                    j += 1
                if end is None or end == idx + 1:
                    continue
                k = idx + 1
                while k < end:
                    tk, tt, _ = tokens[k]
                    decl_indices.add(k)
                    if tk == "punct" and tt == "{":
                        # Named imports inside `{ ... }`.
                        close = bmap.get(k, end)
                        if close > end:
                            close = end
                        p = k + 1
                        while p < close:
                            pk, pt, _ = tokens[p]
                            if pk == "ident" and pt in all_fs_apis:
                                # `api` or `api as alias`
                                if p + 2 < close and tokens[p + 1][0] == "ident" and tokens[p + 1][1] == "as" and tokens[p + 2][0] == "ident":
                                    named_aliases[tokens[p + 2][1]] = pt
                                    decl_indices.update((p + 1, p + 2))
                                    p += 3
                                    continue
                                named_aliases[pt] = pt
                            p += 1
                        k = close
                    elif tk == "ident" and tt not in ("as", "from", "type"):
                        # Default import (`import fs from 'node:fs'`).
                        nxt = tokens[k + 1] if k + 1 < end else None
                        if not (nxt and nxt[0] == "ident" and nxt[1] == "as"):
                            namespaces.add(tt)
                    elif tk == "ident" and tt == "as" and k + 1 < end:
                        # `import * as fs from ...`
                        namespaces.add(tokens[k + 1][1])
                        decl_indices.add(k + 1)
                        k += 1
                    k += 1

        # Pass 1b: `const fs = require("fs")` / `const { readFileSync: rf } = require("fs")`.
        for idx, (kind, text, _) in enumerate(tokens):
            if kind != "ident" or text != "require":
                continue
            if (
                idx + 3 >= total
                or tokens[idx + 1][0] != "punct"
                or tokens[idx + 1][1] != "("
            ):
                continue
            arg = tokens[idx + 2]
            close_tok = tokens[idx + 3]
            if (
                arg[0] != "string"
                or arg[1] not in fs_specifiers
                or close_tok[0] != "punct"
                or close_tok[1] != ")"
            ):
                continue
            eq = idx - 1
            if eq < 0 or tokens[eq][0] != "punct" or tokens[eq][1] != "=":
                continue
            lhs = eq - 1
            if lhs < 0:
                continue
            lkind, ltext, _ = tokens[lhs]
            if lkind == "ident":
                namespaces.add(ltext)
                decl_indices.update(range(max(0, idx - 4), idx + 4))
            elif lkind == "punct" and ltext == "{":
                # Find opening brace backwards.
                depth = 1
                p = lhs - 1
                while p >= 0 and depth > 0:
                    if tokens[p][0] == "punct" and tokens[p][1] == "{":
                        depth -= 1
                    elif tokens[p][0] == "punct" and tokens[p][1] == "}":
                        depth += 1
                    p -= 1
                if depth == 0:
                    block_start = p + 1
                    for b in range(block_start, lhs + 1):
                        decl_indices.add(b)
                    for b in range(block_start, lhs):
                        if tokens[b][0] == "ident" and tokens[b][1] in all_fs_apis:
                            api_name = tokens[b][1]
                            nxt = tokens[b + 1]
                            if (
                                nxt[0] == "punct"
                                and nxt[1] == ":"
                                and b + 2 < lhs
                                and tokens[b + 2][0] == "ident"
                            ):
                                named_aliases[tokens[b + 2][1]] = api_name
                            elif (
                                nxt[0] == "punct" and nxt[1] == ","
                            ) or b + 1 == lhs:
                                named_aliases[api_name] = api_name

        # Pass 2: count only genuine uses (outside import/require binding sites).
        for idx, (kind, text, _) in enumerate(tokens):
            if kind != "ident" or idx in decl_indices:
                continue
            api: str | None = None
            prev = tokens[idx - 1] if idx > 0 else None
            prev2 = tokens[idx - 2] if idx > 1 else None
            prev3 = tokens[idx - 3] if idx > 2 else None
            prev4 = tokens[idx - 4] if idx > 3 else None
            is_member_pos = bool(
                prev and prev[0] == "punct" and prev[1] in (".", "?.")
            )
            if text in all_fs_apis and is_member_pos:
                # `fs.<api>` (ns in namespaces) or `fs.promises.<api>`.
                if prev2 and prev2[0] == "ident" and prev2[1] in namespaces:
                    api = text
                elif (
                    prev2
                    and prev2[0] == "ident"
                    and prev2[1] == "promises"
                    and prev3
                    and prev3[0] == "punct"
                    and prev3[1] in (".", "?.")
                    and prev4
                    and prev4[0] == "ident"
                    and prev4[1] in namespaces
                ):
                    api = text
            elif not is_member_pos and text in named_aliases:
                api = named_aliases[text]
            if api is None or api in FS_HANDLE_APIS:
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
    read_used: dict[str, tuple[str, int]] = {}
    write_used: dict[str, tuple[str, int]] = {}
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

    records = evidence.to_dict()
    # A Week 12 package candidate must statically depend ONLY on
    # `node:fs.readFileSync` (no write APIs, no other fs read helpers like `stat`
    # or `existsSync` that Week 12 does not implement), with no CJS `require` /
    # `module.exports` blocker and no other blocked builtin besides `node:fs`.
    other_blocked_builtins = sorted(
        {
            row["detail"]
            for row in records
            if row["rule"] in ("disallowed-node-builtin", "bare-node-builtin")
            and row["detail"] != "node:fs"
        }
    )
    cjs_blockers = sorted(
        tags & {"cjs-require", "cjs-module-syntax", "require-only-exports"}
    )
    candidate_exclusions: list[str] = []
    if "fs-import" in bindings:
        used_apis = set(read_used) | set(write_used)
        if write_used:
            candidate_exclusions.append("uses fs write APIs")
        non_minimal = sorted(used_apis - WEEK12_FS_MINIMAL_APIS)
        if non_minimal:
            candidate_exclusions.append(
                "uses fs APIs outside Week 12 readFileSync subset: "
                + ", ".join(non_minimal)
            )
        if not read_used:
            candidate_exclusions.append("no confirmed fs read API usage")
        if cjs_blockers:
            candidate_exclusions.append(
                "CJS blockers (" + ", ".join(cjs_blockers) + ")"
            )
        if other_blocked_builtins:
            candidate_exclusions.append(
                "other non-allow-listed builtins ("
                + ", ".join(other_blocked_builtins)
                + ")"
            )
        if not candidate_exclusions:
            tags.add("week12-read-candidate")
    candidate_exclusions.sort()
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
        "week12_candidate_exclusions": candidate_exclusions,
        "fs_read_apis": sorted(read_used),
        "fs_write_apis": sorted(write_used),
        "external_dependencies": collect_external_bare_deps(
            deps_by_file, str(entry["name"])
        ),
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
            "fs_handle_apis": sorted(FS_HANDLE_APIS),
            "week12_fs_minimal_apis": sorted(WEEK12_FS_MINIMAL_APIS),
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

    lines.append(
        "## Week 12 package candidates (strict `readFileSync`-only, ESM, fs-only)"
    )
    lines.append("")
    lines.append(
        "Criteria: only `node:fs` APIs used in the entry closure are "
        "`readFileSync` (no write APIs, no `stat`/`existsSync`/`watch` etc.), "
        "no CJS `require`/`module.exports`/`require`-only `exports`, and no "
        "other non-allow-listed builtin besides `node:fs`. `open`/`close` and "
        "non-fs calls like `process.stdout.write` or `stream.write` never count "
        "as fs write usage. Week 12 acceptance itself is driven by the "
        "`fs-read-sync` fixture (see Week 12 priorities)."
    )
    lines.append("")
    if summary["week12_read_candidates"]:
        lines.append("| Package | fs read APIs |")
        lines.append("|---|---|")
        for record in packages:
            if not record["week12_read_candidate"]:
                continue
            read_apis = record["fs_read_apis"]
            lines.append(
                f"| `{record['name']}@{record['version']}` | "
                f"{', '.join(f'`{api}`' for api in read_apis)} |"
            )
    else:
        lines.append(
            "No package in this corpus batch meets all strict Week 12 criteria. "
            "Validate Week 12 with `compat/fixtures/missing_io/fs-read-sync`."
        )
    lines.append("")

    fs_records = [
        record
        for record in packages
        if "fs-import" in record["tags"]
    ]
    if fs_records:
        lines.append("### `node:fs`-touching packages and candidate exclusions")
        lines.append("")
        lines.append(
            "| Package | fs read APIs | fs write APIs | Primary bucket | Exclusion reasons |"
        )
        lines.append("|---|---|---|---|---|")
        for record in fs_records:
            reasons = record["week12_candidate_exclusions"]
            lines.append(
                f"| `{record['name']}@{record['version']}` | "
                f"{', '.join(f'`{a}`' for a in record['fs_read_apis']) or '—'} | "
                f"{', '.join(f'`{a}`' for a in record['fs_write_apis']) or '—'} | "
                f"`{record['primary_bucket']}` | "
                f"{'Candidate' if not reasons else '; '.join(reasons)} |"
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
    lines.append("## Clean packages (no static missing-surface hits)")
    lines.append("")
    lines.append(
        "`clean` only means the entry closure matched no rule in this lexical "
        "scanner's tables (globals / non-allow-listed builtins / CJS / cycles). "
        "It does **not** prove the package runs end-to-end: external npm "
        "dependencies (listed below when present) and unexercised export calls "
        "are not resolved/executed by the scanner."
    )
    lines.append("")
    if clean:
        for record in packages:
            if record["primary_bucket"] != "clean":
                continue
            deps = record.get("external_dependencies", [])
            suffix = (
                " — external bare dependencies (need `node_modules`): "
                + ", ".join(f"`{d}`" for d in deps)
                if deps
                else ""
            )
            lines.append(f"- `{record['name']}@{record['version']}`{suffix}")
    else:
        lines.append("None in this corpus batch.")
    lines.append("")

    lines.append("## Week 12 priorities (derived from the buckets)")
    lines.append("")
    lines.append(
        "1. **`node:fs` read-only subset + `--allow-read`/`--deny-read`**: "
        "validate first with the `compat/fixtures/missing_io/fs-read-sync` "
        "fixture — run from its directory via a POSIX shell as "
        "`sinter run --workers 1 --allow-read=\"$PWD/**\" entry.mjs` (absolute "
        "rule with `/**` subtree suffix; a bare directory rule is `Exact`) and "
        "expect exit 0, plus run without a grant and expect `PermissionDenied`."
    )
    read_candidates = summary["week12_read_candidates"]
    if read_candidates:
        lines.append(
            "   Supplemental corpus candidates meeting strict `readFileSync`-only "
            "criteria (still re-check `external_dependencies`): "
            + ", ".join(f"`{item}`" for item in read_candidates)
            + "."
        )
    else:
        lines.append(
            "   None of the npm packages in this batch are `readFileSync`-only "
            "without CJS or other non-allow-listed builtins (see exclusion "
            "reasons above); do not treat CJS packages like `dotenv` as Week 12 "
            "pass targets."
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
        "4. **Clean static-surface packages** have no entry-closure hits in this "
        "lexical scan; before using one as a runtime smoke target, install its "
        "`external_dependencies` and exercise the specific exported functions "
        "you rely on."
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
