# Third-party notices

This repository contains source code only. It bundles no third-party binaries, models or voice data. Anyone who builds or redistributes a binary is responsible for the license obligations of everything linked or shipped with it. This list is informational and not legal advice.

## Project licenses

Own code is MIT, except the crates in `ferrum-core/`, `voice-engine/` and `rtdi/`, which are Apache-2.0 as declared in their manifests (`LICENSE-APACHE`).

## Rust dependencies

Resolved from the `Cargo.lock` files. All declare permissive licenses (mostly MIT and/or Apache-2.0; also Unicode-3.0, ISC, Zlib, BSD, BSL-1.0 and CDLA-Permissive-2.0). A complete notice bundle for binary distribution has not been prepared.

## Python packages (installed by you)

| Package | License |
| --- | --- |
| cryptography | Apache-2.0 OR BSD-3-Clause |
| rfc8785 | Apache-2.0 |
| numpy | BSD-3-Clause |
| sherpa-onnx | Apache-2.0 |
| piper-tts | **GPL-3.0**; only needed for that speech backend. `voice-engine/sidecars/` imports it: distributing the two together must meet GPL-3.0 terms |

## Models and speech runtime (not included)

Each model and runtime has its own terms, some non-commercial (for example certain wake word and TTS weights). Check the publisher's model card before use. Voice cloning requires the consent of the person whose voice is used.

## Native interfaces

The speech sidecars and the brain call external runtimes (for example audio.cpp, llama.cpp) that are not part of this repository.
