# Architecture

All services listen on the loopback interface.

```
 microphone / speaker
        |
  voice-engine  <-->  speech sidecars (STT, TTS, wake word)
        |
    gateway (ferrum-core)  -->  brain (vortek-brain)  -->  Ollama (local model)
        |        \                                    \
        |         \--> NVIDIA NIM (optional, consent)  \--> NORVAK Core signed telemetry (read only)
        |
  platform (evolution_platform): awareness, resource coordination, actions, audit
```

## Principles

- **Local first.** Cloud inference is an opt-in per configuration and per request.
- **Fail closed.** Missing, stale or unverifiable telemetry is reported as unavailable, never guessed.
- **Authorization is separate from understanding.** Recognizing an intent grants no device, action or cloud permission.
- **Versioned contracts.** Components talk through the files in `contracts/`.
- **Signed runtime.** A release is a manifest of hashed files, approved by a reviewer key and signed by a publisher key; the launcher verifies it before start.
