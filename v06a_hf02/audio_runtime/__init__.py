"""Unified Audio Runtime adapter for audio.cpp (V06A-HF02).

Language-neutral contracts, a resource coordinator, a controller for
TTS/STT/VAD/wake workers and an isolated loopback lab server.

No module in this package changes the productive voice-engine installation.
"""

from .contracts import (
    AudioFormat,
    ModelDescriptor,
    StreamEvent,
    VoiceProfile,
    RuntimeErrorBase,
    AudioRuntimeError,
    ResourceError,
    CancelledError,
    WorkerError,
)
from .controller import UnifiedAudioController

__all__ = [
    "AudioFormat",
    "ModelDescriptor",
    "StreamEvent",
    "VoiceProfile",
    "RuntimeErrorBase",
    "AudioRuntimeError",
    "ResourceError",
    "CancelledError",
    "WorkerError",
    "UnifiedAudioController",
]
