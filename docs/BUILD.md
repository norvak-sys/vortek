# Build and test

Developed and run on Windows 11 (i9-12900KF, 32 GB RAM, RTX 3080 10 GB). Other platforms are untested.

## Requirements

- Rust (tested with 1.100.1) with the MSVC toolchain
- Python 3.12
- Node.js for the browser client tests
- To run the assistant, additionally: [Ollama](https://ollama.com), speech models, a local speech runtime and microphone hardware

## Build

```powershell
cargo build --release --locked --manifest-path ferrum-core\Cargo.toml
cargo build --release --locked --manifest-path voice-engine\Cargo.toml
cargo build --release --locked --manifest-path rtdi\Cargo.toml
```

## Test

The tests need no GPU, microphone, model or cloud account. Stop any running VORTEK and Ollama first: some tests try to reach a local Ollama on port 11434.

```powershell
py -3.12 -m venv .venv
.venv\Scripts\python.exe -m pip install -r requirements-test.txt
$modules  = Get-ChildItem tests\test_*.py | ForEach-Object { "tests.$($_.BaseName)" }
$modules += "tests.vortek.test_gpu_residency"
.venv\Scripts\python.exe -m unittest $modules
.venv\Scripts\python.exe -m unittest tests.vortek.test_gateway_brain_provider   # separate process

cargo test --locked --manifest-path ferrum-core\Cargo.toml
cargo test --locked --manifest-path rtdi\Cargo.toml        # opens a small test window
$env:FERRUM_TEST_PYTHON = (Resolve-Path .venv\Scripts\python.exe).Path
$env:CARGO_PROFILE_TEST_OPT_LEVEL = '2'; cargo test --locked --manifest-path voice-engine\Cargo.toml -- --test-threads=1   # real-time tests
node --test prototype/tests/*.mjs
```

The tests under `v06b/tests` and `v06a_hf02/tests` additionally need the speech environment (`voice-engine/requirements.txt` and its models).

## Running

Running the full assistant is not yet a supported, scripted path for a fresh machine. You need in addition:

- A local Ollama model named `ferrum-qwen:4b`. The maintainer's model alias is not published; other models are untested.
- Speech models and runtime, obtained from their publishers under their licenses (see `THIRD_PARTY_NOTICES.md`).
- The brain from `vortek-brain` and, for hardware values, NORVAK Core.

Configuration examples are in `ferrum-core/config/`. Paths containing `USERNAME` must be adjusted. Keep `allow_fcc = false`: the older online route is not part of this repository, and the gateway refuses to start when it is enabled.
