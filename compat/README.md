# Compat corpus & failure fixtures (Week 11 Track B)

Offline, reproducible compatibility triage assets for the Week 12 `node:fs`
read-only subset. Nothing here is wired into the runtime, `scripts/gate.sh`, or
Cargo tests, and no production Rust/CLI/allow-list file was changed.

## Layout

| Path | Role |
|---|---|
| `corpus/manifest.json` | First-batch npm metadata (23 packages: `pure-esm` 8, `conditional-exports` 7, `node-builtins-control` 8). Metadata only (`name`/`version`/`license`/`type`/`exports_conditions`/`tarball_sha256`/`category`/`tarball_url`); no tarballs committed. |
| `fetch_corpus.py` | Only network step: download manifest tarballs, verify SHA-256, safely unpack into `corpus/unpacked/<name>@<version>/` (gitignored). Stdlib only. |
| `buckets.json` | Machine-readable static buckets per package with evidence (rule, detail, file, line, count). Deterministic/sorted. |
| `report.md` | Human-readable bucket counts, intersection matrix, category × primary table, Week 12 priorities. |
| `fixtures/` | 10 minimal failure fixtures (3 `missing_global`, 3 `missing_module_resolution`, 4 `missing_io`), each with `package.json`, `entry.mjs`, and `cases.json`; see [`fixtures/README.md`](fixtures/README.md). |

The scanner itself lives at `scripts/compat_scan.py` (stdlib only, no network,
never executes package code) and reads `NODE_BUILTIN_ALLOW_LIST` from
`crates/sinter-ts/src/node_allow.rs` at scan time.

## Commands

```sh
# 1. Prepare local sources (network; skipped when already unpacked)
python3 compat/fetch_corpus.py --manifest compat/corpus/manifest.json --sources compat/corpus/unpacked

# 2. Offline deterministic scan
python3 scripts/compat_scan.py --manifest compat/corpus/manifest.json --sources compat/corpus/unpacked --out compat/buckets.json
```

`--out` also writes `report.md` next to it (override with `--report`).
Re-running on the same manifest + snapshots is byte-for-byte identical.
Missing/malformed manifest, missing sources or missing allow-list file exit 2;
empty bucket counts are not errors.

## Headline results (23 packages)

- Primary buckets: `missing_module_resolution` **15**, `missing_global` **4**,
  `missing_io` **0**, `clean` **4** (`clsx@2.1.1`, `date-fns@4.4.0`,
  `marked@18.4.5`, `zustand@5.1.1`).
- Hit counts (including co-occurring buckets): `missing_module_resolution` 15,
  `missing_global` 17, `missing_io` 11. (`missing_global` dropped from 18 after
  fixing local scope shadowing: `rimraf`'s only global hit was
  `import { setTimeout } from 'timers/promises'`, a real binding rather than a
  missing global; the specifier itself stays tracked under `timers/promises`.)
  `missing_io` has no primary packages because every I/O builtin outside
  the allow-list also hits `missing_module_resolution`, and the agreed primary
  order is `missing_module_resolution` > `missing_global` > `missing_io`).
- `clean` means *no static hits in the entry closure*, not "guaranteed to run":
  the scanner follows package self-references (`zustand` -> 3 files:
  `esm/index.mjs`, `esm/react.mjs`, `esm/vanilla.mjs`) and reports
  `external_dependencies` (`zustand` needs external `react` in `node_modules`).
- Strict Week 12 package candidates (only `readFileSync` fs usage, ESM, no other
  blocked builtin): **0**. `dotenv@18.0.10` is CJS-only (`cjs-require` and
  `fs`/`os`/`path`/`url`) and is **not** a Week 12 target; use the
  `compat/fixtures/missing_io/fs-read-sync` fixture for acceptance, with an
  absolute subtree grant `sinter run --workers 1 --allow-read="$PWD/**" entry.mjs`
  (rules must start with `/`; a bare `/dir` rule is `Exact` only).

## Notes

- The scan is lexical: comments/strings are stripped, template `${...}`
  expressions are scanned, and bindings shadow globals **in their own lexical
  scope** (function parameters in their body, local declarations in their
  block, `import` bindings at module top level — so `import process from
  'node:process'` is tracked as a `node:process` builtin gap rather than a
  missing `process` global). `process.stdout.write` / `stream.write` do not
  count as fs writes. It is a triage signal, not a type checker.
- Corpus snapshots are not committed; only manifest metadata is tracked.
  `fetch_corpus.py` re-creates them for a reviewer with network access, and the
  recorded `buckets.json`/`report.md` can be diffed byte-for-byte.
- `node:fs` is intentionally **not** wired: every `node:fs` fixture currently
  fails with the loader's allow-list error and carries a `week12_target`
  marker describing the expected Week 12 behavior.
