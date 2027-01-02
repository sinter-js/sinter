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
  `missing_global` 18, `missing_io` 11. `missing_io` has no primary packages
  because every I/O builtin outside the allow-list also hits
  `missing_module_resolution`, and the agreed primary order is
  `missing_module_resolution` > `missing_global` > `missing_io`.
- Week 12 read candidates (`node:fs` read APIs, no write APIs):
  `dotenv@18.0.10` (`readFileSync` only).

## Notes

- The scan is lexical: comments/strings are stripped, template `${...}`
  expressions are scanned, and local declarations/function parameters are
  treated as shadows (e.g. `self` parameters in chalk/zod are not reported as
  globals). It is deliberately a triage signal, not a type checker.
- Corpus snapshots are not committed; only manifest metadata is tracked.
  `fetch_corpus.py` re-creates them for a reviewer with network access, and the
  recorded `buckets.json`/`report.md` can be diffed byte-for-byte.
- `node:fs` is intentionally **not** wired: every `node:fs` fixture currently
  fails with the loader's allow-list error and carries a `week12_target`
  marker describing the expected Week 12 behavior.
