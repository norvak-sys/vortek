# Changelog

## Initial public source snapshot

Based on the maintainer's signed build `unified-hf03-2026.12.25`, with the removals and placeholder replacements described in the README. The browser client in `prototype/` is newer than the one in that build (added voice profile settings and a consent checkbox for voice enrolment) and was not part of its live use. The legacy online provider route (`external` requests, `allow_fcc`) is removed: the gateway refuses it and the brain contains no client for it. This source is not byte identical to any signed release.

Included work, by internal identifier:

- **CA06 to CA09:** cognitive runtime, voice convergence, system awareness, signed telemetry answers
- **AD04:** signed runtime manifest, independent release review, trust administration
- **RD01 to RD03:** GPU memory coordination for language and speech models, windowed speech decoder
- **NVIDIA provider:** optional cloud inference with consent
- **RTDI-01 to RTDI-07:** experimental desktop intelligence, off by default

Persistent memory (E07 series) is not included; only its Windows key protection helper, which the signed runtime uses.
