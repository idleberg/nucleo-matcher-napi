# nucleo-matcher-napi

[![License](https://img.shields.io/github/license/idleberg/nucleo-matcher-napi?style=for-the-badge)](LICENSE)
[![Version](https://img.shields.io/npm/v/nucleo-matcher-napi?style=for-the-badge)](https://www.npmjs.org/package/nucleo-matcher-napi)
[![CI](https://img.shields.io/github/actions/workflow/status/idleberg/nucleo-matcher-napi/ci.yml?logo=nodedotjs&logoColor=white&style=for-the-badge)](https://github.com/idleberg/nucleo-matcher-napi/actions/workflows/ci.yml)

N-API bindings for [`nucleo-matcher`](https://crates.io/crates/nucleo-matcher), the fuzzy
matcher behind [Helix](https://helix-editor.com/). Built for Node and Electron.

> [!TIP]
> If you need to run in a browser, use [`nucleo-matcher-wasm`](https://www.npmjs.com/package/nucleo-matcher-wasm) instead.

## Installation

```sh
npm install nucleo-matcher-napi
```

Prebuilt binaries ship as `optionalDependencies`, one per triple. No compiler, no
`node-gyp`, no postinstall script. Electron is covered by the same binaries — N-API is ABI-stable across Node and Electron, so
there is no separate `electron.napi.*` artifact.

## Usage

```ts
import { NucleoMatcher } from "nucleo-matcher-napi";

const paths = ["src/index.ts", "src/lib/parser.ts", "test/parser.test.ts"];
const matcher = new NucleoMatcher(paths, { matchPaths: true });

// Indices + scores as typed arrays. No strings cross the boundary.
const { indices, scores } = matcher.matchIndexed("parser", { maxResults: 50 });
indices; // Uint32Array [1, 2]
scores; // Uint32Array [159, 159]  <- tied; order is deterministic, see Design notes

// Off the JS thread, sharded across cores. Never blocks the event loop.
const hits = await matcher.matchIndexedAsync("parser", { maxResults: 50 });

// With highlight offsets, when you need to render them.
matcher.matchItems("parser");
// [{ item: "src/lib/parser.ts", score: 159, indices: [8, 9, 10, 11, 12, 13] }, ...]
```

Indices are UTF-16 positions, so they work directly with JS string methods such as `item[i]` and `item.slice(i)`.

### Query syntax

By default the query is parsed with nucleo's fzf-like syntax:

| syntax    | meaning                    |
| --------- | -------------------------- |
| `foo bar` | two atoms; both must match |
| `^src`    | must start with `src`      |
| `ts$`     | must end with `ts`         |
| `'exact`  | contiguous substring       |
| `!test`   | must _not_ match           |

Pass `{ literal: true }` to disable all of it and treat the query as one needle. Spaces are
part of the needle and `\` is not an escape character, so `"foo bar"` is not split into two
words. Combine with `{ kind: "prefix" | "substring" | "exact" | "postfix" }`
for a non-fuzzy literal match.

> [!NOTE]
> Do not try to escape the metacharacters yourself. nucleo only treats `^ $ ' !` as special
> at atom boundaries, so `a\^b` matches a literal backslash, not a caret. Use `literal: true`.

### Async and threads

Each `matchIndexedAsync` call takes one slot in libuv's threadpool. From there it shards the
haystack across its own threads, started for that query: `availableParallelism()` of them by
default, never more. Three caveats:

- libuv's pool is **4 threads** by default, so it only limits how many async queries run at
  once. Set `UV_THREADPOOL_SIZE` before requiring the module only if you run more than 4
  at the same time. The `threads` option does not need it.
- Below 4,096 items the parallel path is skipped; dispatch costs more than it saves.
- A query sees the haystack as it was when you called it. If you call `setItems` before the
  promise resolves, the returned indices refer to the old list, while `itemAt` reads the new
  one. Drop results that resolve after a `setItems`.

Sync and async return byte-identical results for every thread count. That is asserted in
the test suite, not assumed.

## Benchmarks

Run `pnpm bench` to compare nucleo-matcher-napi against `zadeh` and `nucleo-matcher-wasm` on 95k Linux
kernel file paths. See [DEVELOPMENT.md](DEVELOPMENT.md) for methodology and caveats.

## Contributing

See [DEVELOPMENT.md](DEVELOPMENT.md) for setup, project structure, and design notes.

## License

This work is licensed under [Mozilla Public License 2.0](LICENSE).
