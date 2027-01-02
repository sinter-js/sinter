# Compat failure fixtures (Week 11 Track B)

Minimal, deterministic reproductions of the three missing-surface buckets found
by `compat/report.md`. They pin the **current** failure signatures of
`sinter run` so Week 12 can turn the intended subset green without loosening
parsing, the builtin allow-list, or wiring `node:fs` ahead of schedule.

- No fixture is wired into `scripts/gate.sh` or Cargo tests.
- No fixture depends on the network, wall clock, or an absolute host path.
- Everything runs from the fixture directory with a relative entry path:
  `sinter run --workers 1 entry.mjs`.
- Each fixture directory holds `package.json` (`"type": "module"`), a minimal
  `entry.mjs` (plus a local data/dependency file where needed), and a
  `cases.json` describing the entry, the current expected failure, and the
  `week12_target` marker. `compat/fixtures/cases.json` is an index of the same
  records.

## Coverage

| Bucket | Fixtures | Cases |
|---|---:|---|
| `missing_global` | 3 | `process-env`, `buffer-encode`, `settimeout-global` |
| `missing_module_resolution` | 3 | `require-cjs`, `bare-node-builtin`, `node-crypto-blocked` |
| `missing_io` | 4 | `fs-read-sync`, `fs-write-sync`, `fs-promises-read`, `child-process-exec` |
| **Total** | **10** | requirements: >= 8 total, >= 2 per bucket |

## Current failure signatures (verified against existing `sinter run`)

All fixtures exit with code `1`. Path prefixes in worker errors vary by
checkout; signatures below omit the absolute entry path axis.

| Fixture | Failing surface | Current stderr signature (`stderr_contains`) | Category |
|---|---|---|---|
| `missing_global/process-env` | Node `process` global | `ReferenceError: 'process' is not defined` | `ReferenceError` |
| `missing_global/buffer-encode` | Node `Buffer` global | `ReferenceError: 'Buffer' is not defined` | `ReferenceError` |
| `missing_global/settimeout-global` | timer global | `ReferenceError: 'setTimeout' is not defined` | `ReferenceError` |
| `missing_module_resolution/require-cjs` | CJS `require()` | `require() is not supported in this build; ESM only (specifier: ./dep.cjs)` | `require-not-supported` |
| `missing_module_resolution/bare-node-builtin` | bare `path` specifier | ``cannot resolve `path` imported from `entry.mjs`: Cannot find module 'path'`` | `module-resolution` |
| `missing_module_resolution/node-crypto-blocked` | `node:*` outside allow-list | ``builtin module `node:crypto` is not allow-listed`` | `builtin-blocked` |
| `missing_io/fs-read-sync` | `node:fs` read | ``builtin module `node:fs` is not allow-listed`` | `builtin-blocked` |
| `missing_io/fs-write-sync` | `node:fs` write | ``builtin module `node:fs` is not allow-listed`` | `builtin-blocked` |
| `missing_io/fs-promises-read` | `node:fs/promises` | ``builtin module `node:fs/promises` is not allow-listed`` | `builtin-blocked` |
| `missing_io/child-process-exec` | `node:child_process` | ``builtin module `node:child_process` is not allow-listed`` | `builtin-blocked` |

The builtin-blocked cases additionally emit the loader hints
`module chain: entry.mjs` and the `sinter-ts::node_allow` help line.
Runtime failures (`ReferenceError`, `require()`) are reported as
`worker failures: worker 0: module '<fixture>/entry.mjs' failed to evaluate: ...`;
loader failures are reported as `failed to load modules: ...`.

## Week 12 expected pass conditions

`week12_target` is either `pass-with-allow-read` or `stays-failing`:

- **`missing_io/fs-read-sync` — `pass-with-allow-read`**
  - Week 12 adds `node:fs` to `NODE_BUILTIN_ALLOW_LIST` and registers the
    minimal `readFileSync` op (see `docs/permission-contract.md` §5).
  - Pass condition: run from the fixture directory with an explicit read grant
    covering `./data.txt`, e.g.
    `sinter run --workers 1 --allow-read="$PWD/**" entry.mjs` (run through a
    POSIX shell so `$PWD` expands to the absolute fixture directory; wording
    per `docs/permission-contract.md` §1.2).
  - Rules must be absolute (`/` prefix; a relative `.` rule is rejected with
    `PermissionParseError` / exit 2). A rule without a trailing `/**` (or `/`)
    is `Exact` single-path matching and does **not** match `./data.txt`.
    The fixture exits `0` only when the returned text equals
    `sinter-fixture-read`.
  - Without a grant, it must still fail with `PermissionDenied`
    (`Requires read access to ...`) instead of reading the file, and must not
    fall back to `ENOENT`/builtin-blocked masking.
- **`missing_io/fs-write-sync` — `stays-failing`**
  - After Week 12 the import may resolve, but `writeFileSync` is not part of
    the minimal read-only API and writes remain denied/unsupported. The
    fixture must exit non-zero and **never create `out.txt`**.
- **`missing_io/fs-promises-read` — `stays-failing`**
  - `node:fs/promises` and async `readFile` are explicitly deferred beyond
    Week 12; the deep specifier stays blocked.
- **`missing_io/child-process-exec` — `stays-failing`**
  - No subprocess permission domain exists; `node:child_process` stays
    blocked and the fixture never spawns a process.
- **`missing_global/*` — `stays-failing`**
  - Week 12 does not add `process`, `Buffer`, or timer globals
    (`setTimeout`/`setInterval`/`queueMicrotask` stay gap `#17`).
  - `readFileSync` returns `Uint8Array`/utf8 strings rather than adding a
    `Buffer` global.
- **`missing_module_resolution/*` — `stays-failing`**
  - CJS `require()`, bare builtin specifiers, and non-allow-listed `node:*`
    (`node:crypto`) are unchanged by the `node:fs` read-only subset.

## Verification

Fixture failure reproduction uses the existing runtime only; no production
Rust source, allow-list, gate script, or CLI flag is modified by Track B.

```sh
# from repo root, with a `sinter` binary built from this workspace
python3 - <<'PY'
import json, pathlib, subprocess
root = pathlib.Path("compat/fixtures")
index = json.load(open(root / "cases.json"))
for case in index["cases"]:
    p = subprocess.run(
        ["sinter", "run", "--workers", "1", case["entry"]],
        cwd=root / case["id"],
        capture_output=True,
        text=True,
    )
    expected = case["expected_failure"]
    ok = p.returncode == expected["exit_code"] and expected["stderr_contains"] in p.stderr
    print(("PASS" if ok else "FAIL"), case["id"], "exit=", p.returncode)
PY
```

Recorded verification (2027-01-02, workspace debug build of `sinter`, base
`820fb06`): **10/10 PASS**, all exit code `1`, all expected stderr substrings
present, no `out.txt` created, repeated runs produced identical signatures.
