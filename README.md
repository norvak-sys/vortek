# VORTEK

A local-first voice assistant for Windows, developed under the NORVAK project.

**Status: source preview.** This repository holds source code only: no installers, no executables, no language or speech models, no voice samples. It is not a supported product.

## What is in here

| Folder | Contents |
| --- | --- |
| `ferrum-core/` | Loopback gateway (Rust): sessions, routing, consent checks, audit |
| `evolution_platform/` | Cognitive runtime, system awareness, GPU resource coordination, signed runtime tooling (Python) |
| `voice-engine/` | Voice pipeline (Rust) with Python speech sidecars |
| `v06b/`, `v06a_hf01/`, `v06a_hf02/` | Voice runtime, session manager and speech backends (Python) |
| `rtdi/` | Experimental desktop perception and actions (Rust), off by default |
| `prototype/` | Browser client served by the gateway |
| `contracts/` | Versioned interface contracts |
| `scripts/`, `release/` | Launcher, release assembly, release approval and trust administration |

The conversation core ("JARVIS") lives in [vortek-brain](https://github.com/norvak-sys/vortek-brain). Hardware telemetry comes from [norvak-core](https://github.com/norvak-sys/norvak-core). Technical names such as `ferrum-*` are historical and kept for compatibility.

## Documentation

- [Features and their maturity](docs/FEATURES.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Build and test](docs/BUILD.md)
- [Known limitations](docs/KNOWN_LIMITATIONS.md)
- [Roadmap](docs/ROADMAP.md)
- [Changelog](CHANGELOG.md), [Security policy](SECURITY.md), [Third-party notices](THIRD_PARTY_NOTICES.md)

## About this snapshot

**This is a development source state.** It is not byte identical to, and does not reproduce, the maintainer's signed build: the browser client in `prototype/` is newer, an older online route was removed, and names and paths were replaced.

The code is published as a curated snapshot without the private development history. Personal names and machine paths were replaced by placeholders (`Robin`, `USERNAME`). Internal evidence, lab tooling, the unreleased persistent-memory module and the legacy online provider route are not included. Comments and user-facing text are mostly German.

The release specification in `release/` records how the maintainer's signed build was composed. It names commits and binaries that are not part of this repository, so it cannot be assembled as it stands.

## License

MIT for this project's own code ([LICENSE](LICENSE)), except the Rust crates in `ferrum-core/`, `voice-engine/` and `rtdi/`, which declare Apache-2.0 in their `Cargo.toml` ([LICENSE-APACHE](LICENSE-APACHE)). Third-party software and models keep their own licenses.
