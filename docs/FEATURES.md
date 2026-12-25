# Features and maturity

**Levels:** *Used live* = run by the maintainer on their own PC with the signed build. *Tested* = covered by automated tests, not necessarily exercised live. *Experimental* = present, off by default. *Planned* = not implemented.

"Used live" means one machine and one person. It refers to the maintainer's signed build, not to a build of this repository, whose source differs from it. It is not a production approval.

| Feature | Level | Notes |
| --- | --- | --- |
| Local inference through Ollama | Used live | Expects a local model alias `ferrum-qwen:4b` |
| Optional cloud inference (NVIDIA NIM, Nemotron) | Used live | Needs your own API key and per-request consent; not web search |
| German speech in and out, interruption | Used live | Speech models are not included |
| Qwen3-TTS 1.7B with windowed decoder | Used live | Runs through a separate local speech runtime |
| Signed hardware telemetry answers (GPU, CPU, VRAM) | Used live | Needs the NORVAK Core export; without it VORTEK says the values are unavailable |
| Signed runtime with release approval | Used live | Separate publisher and reviewer keys that you create; who holds them decides how independent a review is |
| GPU memory admission for LLM and speech | Tested, used live | Reserve under playback not yet measured continuously |
| Confirmation and audit for actions | Tested | |
| Desktop perception and actions (RTDI) | Experimental | Disabled by default |
| Persistent long-term memory | Not included | See roadmap (MEM-01) |
| Gaming mode | Not released | |
