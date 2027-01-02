# Sinter npm corpus — static bucket report

Generated offline by `scripts/compat_scan.py` from `compat/corpus/manifest.json` + unpacked source snapshots. Deterministic: re-running on the same inputs is byte-for-byte identical; no network access, no package code executed.

## Corpus

- Packages: **23**
- Categories: `conditional-exports` (7), `node-builtins-control` (8), `pure-esm` (8)
- Current `NODE_BUILTIN_ALLOW_LIST` (read from `node_allow.rs`): `node:events`, `node:path`
- Primary bucket order: `missing_module_resolution` > `missing_global` > `missing_io`; a package with no hits is `clean`.

## Primary bucket counts

| Primary bucket | Packages |
|---|---:|
| `missing_module_resolution` | 15 |
| `missing_global` | 4 |
| `missing_io` | 0 |
| `clean` | 4 |

## Bucket hit counts (co-occurring hits included)

| Bucket | Packages hitting it |
|---|---:|
| `missing_module_resolution` | 15 |
| `missing_global` | 18 |
| `missing_io` | 11 |

Note: every `node:*` builtin outside the allow list hits `missing_module_resolution`; I/O builtins (`node:fs`, `node:net`, `node:http`, `node:child_process`, `node:worker_threads`, `node:os`, ...) additionally hit `missing_io`. This overlap is intentional and visible in the interaction matrix below.

## Bucket interaction matrix

| Bucket combination | Packages |
|---|---:|
| `clean` | 4 |
| `missing_global` | 4 |
| `missing_module_resolution` | 1 |
| `missing_module_resolution` + `missing_global` | 3 |
| `missing_module_resolution` + `missing_global` + `missing_io` | 11 |

## Category × primary bucket

| Category | Packages | `missing_module_resolution` | `missing_global` | `missing_io` | `clean` |
|---|---:|---:|---:|---:|---:|
| `conditional-exports` | 7 | 6 | 0 | 0 | 1 |
| `node-builtins-control` | 8 | 8 | 0 | 0 | 0 |
| `pure-esm` | 8 | 1 | 4 | 0 | 3 |

## Week 12 read candidates (`node:fs` read APIs, no write APIs)

| Package | fs read APIs | fs write APIs |
|---|---|---|
| `dotenv@18.0.10` | `readFileSync` | — |

### Other `node:fs`-touching packages

| Package | fs tags | Primary bucket |
|---|---|---|
| `chokidar@6.0.1` | `fs-import`, `fs-read`, `fs-write` | `missing_module_resolution` |
| `commander@15.1.0` | `fs-import`, `fs-read`, `fs-write` | `missing_module_resolution` |
| `execa@10.2.1` | `fs-import`, `fs-read`, `fs-write` | `missing_module_resolution` |
| `fast-glob@3.3.3` | `fs-import`, `fs-read`, `fs-write` | `missing_module_resolution` |
| `globby@17.0.0` | `fs-import`, `fs-read`, `fs-write` | `missing_module_resolution` |
| `rimraf@6.1.7` | `fs-import`, `fs-read`, `fs-write` | `missing_module_resolution` |

## Packages

| Package | Category | Primary | Hits | Tags | Scanned files |
|---|---|---|---|---|---:|
| `chalk@6.0.1` | `conditional-exports` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `disallowed-node-builtin`, `io:os`, `io:process`, `io:stream`, `node-global` | 4 |
| `chokidar@6.0.1` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `disallowed-node-builtin`, `fs-import`, `fs-read`, `fs-write`, `io:fs`, `io:os`, `io:timers`, `node-global`, `timer-global`, `web-global` | 6 |
| `clsx@2.1.1` | `pure-esm` | `clean` | — | — | 1 |
| `commander@15.1.0` | `conditional-exports` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `disallowed-node-builtin`, `fs-import`, `fs-read`, `fs-write`, `io:child_process`, `io:fs`, `io:process`, `node-global` | 7 |
| `csv-parse@7.0.3` | `conditional-exports` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `bare-node-builtin`, `dependency-cycle`, `io:stream`, `node-global`, `timer-global` | 10 |
| `date-fns@4.4.0` | `pure-esm` | `clean` | — | — | 304 |
| `debug@4.4.3` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `bare-node-builtin`, `browser-global`, `cjs-module-syntax`, `cjs-require`, `io:stream`, `node-global` | 4 |
| `dotenv@18.0.10` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `bare-node-builtin`, `cjs-module-syntax`, `cjs-require`, `fs-import`, `fs-read`, `io:fs`, `io:os`, `node-global`, `week12-read-candidate` | 1 |
| `execa@10.2.1` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `dependency-cycle`, `disallowed-node-builtin`, `fs-import`, `fs-read`, `fs-write`, `io:child_process`, `io:fs`, `io:os`, `io:process`, `io:stream`, `io:timers`, `node-global`, `timer-global`, `web-global` | 111 |
| `fast-glob@3.3.3` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `bare-node-builtin`, `cjs-module-syntax`, `cjs-require`, `fs-import`, `fs-read`, `fs-write`, `io:fs`, `io:os`, `io:stream`, `node-global` | 25 |
| `fs-extra@11.4.1` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global` | `bare-node-builtin`, `cjs-module-syntax`, `cjs-require`, `node-global` | 28 |
| `globby@17.0.0` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `disallowed-node-builtin`, `fs-import`, `fs-read`, `fs-write`, `io:fs`, `io:os`, `io:process`, `io:stream`, `node-global`, `timer-global` | 3 |
| `immer@11.2.26` | `pure-esm` | `missing_global` | `missing_global` | `node-global` | 1 |
| `lodash-es@4.18.1` | `pure-esm` | `missing_global` | `missing_global` | `timer-global` | 640 |
| `marked@18.4.5` | `pure-esm` | `clean` | — | — | 1 |
| `nanoid@6.0.2` | `pure-esm` | `missing_global` | `missing_global` | `node-global` | 2 |
| `preact@11.3.0` | `pure-esm` | `missing_global` | `missing_global` | `browser-global`, `timer-global` | 1 |
| `rimraf@6.1.7` | `node-builtins-control` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `bare-node-builtin`, `fs-import`, `fs-read`, `fs-write`, `io:fs`, `io:os`, `io:timers`, `node-global`, `timer-global` | 17 |
| `tslib@2.9.1` | `conditional-exports` | `missing_module_resolution` | `missing_module_resolution` | `cjs-module-syntax` | 2 |
| `uuid@14.0.3` | `conditional-exports` | `missing_module_resolution` | `missing_module_resolution`, `missing_global` | `disallowed-node-builtin`, `node-global` | 20 |
| `yaml@2.9.1` | `conditional-exports` | `missing_module_resolution` | `missing_module_resolution`, `missing_global`, `missing_io` | `bare-node-builtin`, `browser-global`, `cjs-module-syntax`, `cjs-require`, `io:process`, `web-global` | 72 |
| `zod@4.6.7` | `pure-esm` | `missing_module_resolution` | `missing_module_resolution`, `missing_global` | `dependency-cycle`, `node-global`, `web-global` | 95 |
| `zustand@5.1.1` | `conditional-exports` | `clean` | — | — | 1 |

## Typical evidence per primary bucket

### `missing_module_resolution` (15 packages)

- `chalk@6.0.1` — `disallowed-node-builtin`×3; e.g. `disallowed-node-builtin` `node:process` at `source/vendor/supports-color/index.js:1`
- `chokidar@6.0.1` — `disallowed-node-builtin`×8; e.g. `disallowed-node-builtin` `node:fs` at `backend.js:1`
- `commander@15.1.0` — `disallowed-node-builtin`×5; e.g. `disallowed-node-builtin` `node:child_process` at `lib/command.js:2`
- `csv-parse@7.0.3` — `bare-node-builtin`×1, `dependency-cycle`×1; e.g. `bare-node-builtin` `stream` at `lib/index.js:8`
- `debug@4.4.3` — `bare-node-builtin`×2, `cjs-module-syntax`×23, `cjs-require`×8; e.g. `bare-node-builtin` `tty` at `src/node.js:5`
- ... and 10 more (see `buckets.json`).

### `missing_global` (4 packages)

- `immer@11.2.26` — `missing-global`×5; e.g. `missing-global` `process` at `dist/immer.mjs:7`
- `lodash-es@4.18.1` — `missing-global`×7; e.g. `missing-global` `setTimeout` at `_baseDelay.js:18`
- `nanoid@6.0.2` — `missing-global`×3; e.g. `missing-global` `Buffer` at `index.js:19`
- `preact@11.3.0` — `missing-global`×3; e.g. `missing-global` `document` at `dist/preact.mjs:1`

### `missing_io` (0 packages)

No packages in this bucket.

## Clean packages (no missing surface detected)

- `clsx@2.1.1`
- `date-fns@4.4.0`
- `marked@18.4.5`
- `zustand@5.1.1`

## Week 12 priorities (derived from the buckets)

1. **`node:fs` read-only subset + `--allow-read`/`--deny-read`**: start with pure-read candidates `dotenv@18.0.10` (read APIs only, no write APIs). Validate against the fixtures under `compat/fixtures/missing_io/`.
2. **Module resolution / CJS**: 15 package(s) primarily hit `missing_module_resolution` (CJS `require()`, `require`-only `exports`, `node:*` outside the allow list, cycles, native addons). Fixtures under `compat/fixtures/missing_module_resolution/` pin the current error signatures.
3. **Globals**: 4 package(s) primarily hit `missing_global` (`process`, `Buffer`, timers, Web APIs). Timer/microtask globals stay gap `#17`; `process`/`Buffer` need a separate design decision and are not part of Week 12 `node:fs`.
4. **Clean pure-ESM packages** are the immediate runtime target; the fixtures under `compat/fixtures/` lock the failure signatures that must turn green as the buckets close.

## Reproduce

```sh
# one-time source preparation (network; separate script)
python3 compat/fetch_corpus.py --manifest compat/corpus/manifest.json --sources compat/corpus/unpacked
# offline deterministic scan (this report)
python3 scripts/compat_scan.py --manifest compat/corpus/manifest.json --sources compat/corpus/unpacked --out compat/buckets.json
```
