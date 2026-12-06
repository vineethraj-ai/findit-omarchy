# Contributing

Findit is MIT licensed. See [LICENSE](LICENSE).

## Build

`./bin/build` configures a Release CMake build and compiles the Qt shell and the Rust engine.

## Test

`./bin/test` builds, then runs CTest with `QT_QPA_PLATFORM=offscreen`.

Rust checks, from the repository root:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

QML must pass qmllint. On Arch, qmllint is `/usr/lib/qt6/bin/qmllint`:

```bash
qmllint --unqualified disable src/*.qml
```

## Rust crates

| Crate | Role |
| --- | --- |
| `findit-core` | Query, tokenize, score, snapshot format |
| `findit-store` | On-disk content and frecency storage |
| `findit-sys` | Paths, locks, inotify, and other OS details |
| `findit-engine` | Walk, watch, and the live index |
| `findit-ffi` | C ABI used by the Qt shell |
| `findit-bins` | `findit-cli` and `findit-helper` |

## C ABI

The engine ABI is [`include/findit.h`](include/findit.h). It is append-only. Do not break it: do not reorder or resize existing fields, and add new struct fields and functions only at the end.

## Translations

Translations are JSON catalogs in [`src/i18n`](src/i18n) (`en`, `da`, `ar`). Add strings there; do not hard-code a second language in the shell.

## What is not in this tree

The private macOS repository is not part of this tree. Do not add it, and do not bring macOS-only sources here.
