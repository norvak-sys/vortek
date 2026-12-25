"""Local model catalog for V06A-HF02.

Paths point at the isolated model cache under ``~/.ferrum/v06a_hf02/models``
(or ``FERRUM_V06A_HF02_ROOT``). No personal voice reference lives in Git.
"""

from __future__ import annotations

import os
from pathlib import Path
from typing import Iterable

from .contracts import ModelDescriptor


def runtime_root() -> Path:
    env = os.environ.get("FERRUM_V06A_HF02_ROOT")
    if env:
        return Path(env)
    return Path.home() / ".ferrum" / "v06a_hf02"


def default_models_root() -> Path:
    env = os.environ.get("FERRUM_V06A_HF02_MODELS")
    if env:
        return Path(env)
    return runtime_root() / "models"


def default_bin_root() -> Path:
    env = os.environ.get("FERRUM_V06A_HF02_BIN")
    if env:
        return Path(env)
    return runtime_root() / "bin"


def upstream_root() -> Path:
    env = os.environ.get("FERRUM_V06A_HF02_UPSTREAM")
    if env:
        return Path(env)
    return runtime_root() / "upstream" / "audio.cpp"


def build_catalog(models_root: Path | None = None) -> dict[str, ModelDescriptor]:
    root = models_root or default_models_root()
    models: dict[str, ModelDescriptor] = {}

    def add(m: ModelDescriptor) -> None:
        models[m.model_id] = m

    add(ModelDescriptor(
        model_id="qwen17-base",
        family="qwen3_tts",
        task="clon",
        mode="streaming",
        path=str(root / "Qwen3-TTS-12Hz-1.7B-Base-GGUF" / "qwen3-tts-12hz-1.7b-base-q8_0_v2.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=24000,
        quantization="Q8_0",
        license="Apache-2.0 (code & weights)",
        commercial_use="yes",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="native_codec_frame_streaming",
        languages=["de", "en", "zh", "fr", "it", "ja", "ko", "pt", "ru", "es"],
        session_options={"qwen3_tts.perf_mode": "cuda_perf", "qwen3_tts.stream_decoder": "windowed"},
        estimate_vram_mb=3600,
        estimate_ram_mb=2200,
        notes="Base voice-clone path; requires reference audio and reference transcript (or x_vector_only_mode).",
    ))
    add(ModelDescriptor(
        model_id="qwen06-base",
        family="qwen3_tts",
        task="clon",
        mode="streaming",
        path=str(root / "Qwen3-TTS-12Hz-0.6B-Base-GGUF" / "qwen3-tts-12hz-0.6b-base-q8_0.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=24000,
        quantization="Q8_0",
        license="Apache-2.0 (code & weights)",
        commercial_use="yes",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="native_codec_frame_streaming",
        languages=["de", "en", "zh", "fr", "it", "ja", "ko", "pt", "ru", "es"],
        session_options={"qwen3_tts.perf_mode": "cuda_perf", "qwen3_tts.stream_decoder": "windowed"},
        estimate_vram_mb=2200,
        estimate_ram_mb=1500,
        notes="Smaller Qwen3-TTS Base checkpoint; reference cloning.",
    ))
    add(ModelDescriptor(
        model_id="omni-q8",
        family="omnivoice",
        task="clon",
        mode="streaming",
        path=str(root / "OmniVoice-GGUF" / "omnivoice-q8_0.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=24000,
        quantization="Q8_0",
        license="CC-BY-NC (weights); audio tokenizer Boson Higgs Audio 2 Community License",
        commercial_use="no (research/personal tests only)",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="chunked_pseudo_streaming",
        languages=["de", "en", "600+ languages"],
        estimate_vram_mb=1200,
        estimate_ram_mb=1500,
        notes="Chunked pseudo-streaming: one audio event per generated text chunk; not native frame streaming.",
    ))
    add(ModelDescriptor(
        model_id="omni-q4",
        family="omnivoice",
        task="clon",
        mode="streaming",
        path=str(root / "OmniVoice-GGUF" / "omnivoice-q4_k.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=24000,
        quantization="Q4_K",
        license="CC-BY-NC (weights); audio tokenizer Boson Higgs Audio 2 Community License",
        commercial_use="no (research/personal tests only)",
        source="local conversion from k2-fsa/OmniVoice safetensors with audiocpp_gguf --type q4_k",
        streaming_kind="chunked_pseudo_streaming",
        languages=["de", "en", "600+ languages"],
        estimate_vram_mb=1000,
        estimate_ram_mb=1500,
        notes="Audio.cpp converter supports q4_k, not q4_k_m; closest native low-bit OmniVoice package.",
    ))
    add(ModelDescriptor(
        model_id="chatterbox-multi",
        family="chatterbox",
        task="clon",
        mode="offline",
        path=str(root / "Chatterbox-GGUF" / "chatterbox-q8_0.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=24000,
        quantization="Q8_0",
        license="MIT (code & weights; tokenizer partly unclear)",
        commercial_use="yes",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="offline_only",
        languages=["de", "en", "ar", "da", "el", "es", "fi", "fr", "hi", "it", "ja", "ko", "ms", "nl", "no", "pl", "pt", "sv", "sw", "tr", "zh"],
        session_options={"chatterbox.multilingual_t3": "v2"},
        estimate_vram_mb=2400,
        estimate_ram_mb=1800,
        notes="Multilingual T3 (v2/v3). Offline only in audio.cpp integration; cancellation needs worker restart.",
    ))
    add(ModelDescriptor(
        model_id="pocket-de",
        family="pocket_tts",
        task="clon",
        mode="offline",
        path=str(root / "PocketTTS-GGUF" / "german" / "pocket-tts-german-q8_0.gguf"),
        backend_support=["cpu", "cuda", "vulkan"],
        sample_rate=24000,
        quantization="Q8_0",
        license="CC-BY-4.0 (weights), MIT (code)",
        commercial_use="yes (attribution)",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="offline_or_streaming_session",
        languages=["de"],
        request_defaults={"language": "german"},
        estimate_vram_mb=300,
        estimate_ram_mb=700,
        notes="Small CPU fallback candidate; built-in voices; German checkpoint with embeddings beside the GGUF if required.",
    ))
    add(ModelDescriptor(
        model_id="kokoro",
        family="kokoro_tts",
        task="tts",
        mode="offline",
        path=str(root / "Kokoro-82M-GGUF" / "kokoro-82m-q8_0.gguf"),
        backend_support=["cpu", "cuda", "vulkan"],
        sample_rate=24000,
        quantization="Q8_0",
        license="Apache-2.0 (weights)",
        commercial_use="yes (G2P path unclear)",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="offline_or_streaming_session",
        languages=["en-us", "en-gb", "es", "fr-fr", "hi", "it", "ja", "pt-br", "zh"],
        default_voice_preset={"voice_id": "af_heart"},
        estimate_vram_mb=200,
        estimate_ram_mb=600,
        notes="English/multilingual fixed voices; no German in catalog. Resource fallback only.",
    ))
    add(ModelDescriptor(
        model_id="parakeet",
        family="parakeet_tdt",
        task="asr",
        mode="offline",
        path=str(root / "Parakeet-TDT-0.6B-v3-GGUF" / "parakeet-tdt-0.6b-v3-q8_0.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=16000,
        quantization="Q8_0",
        license="CC-BY-4.0 (weights), NeMo Apache-2.0",
        commercial_use="yes (attribution)",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="buffered_streaming_supported",
        languages=["de", "en", "bg", "cs", "da", "el", "es", "et", "fi", "fr", "hr", "hu", "it", "lt", "lv", "mt", "nl", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "uk"],
        estimate_vram_mb=1100,
        estimate_ram_mb=1200,
        notes="Best German result on the reference sample in screening; supports streaming mode.",
    ))
    add(ModelDescriptor(
        model_id="qwen3-asr",
        family="qwen3_asr",
        task="asr",
        mode="offline",
        path=str(root / "Qwen3-ASR-0.6B-GGUF" / "qwen3-asr-0.6b-q8_0.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=16000,
        quantization="Q8_0",
        license="Apache-2.0 (code & weights)",
        commercial_use="yes",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="streaming_supported",
        languages=["de", "en", "zh", "ar", "fr", "es", "pt", "id", "it", "ko", "ru", "th", "vi", "ja", "tr", "hi", "ms", "nl", "sv", "da", "fi", "pl", "cs", "fil", "fa", "el", "hu", "mk", "ro"],
        estimate_vram_mb=1300,
        estimate_ram_mb=1400,
    ))
    add(ModelDescriptor(
        model_id="whisper-turbo",
        family="crisperwhisper",
        task="asr",
        mode="offline",
        path=str(root / "whisper-large-v3-turbo-GGUF" / "whisper-large-v3-turbo-q8_0.gguf"),
        backend_support=["cuda", "vulkan", "cpu"],
        sample_rate=16000,
        quantization="Q8_0",
        license="unclear: CrisperWhisper 2.0 / Whisper large-v3-turbo derivative; review before redistribution",
        commercial_use="unclear (treat as non-commercial until verified)",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2 (family crisperwhisper)",
        streaming_kind="buffered_streaming_supported",
        languages=["de", "en", "multi"],
        estimate_vram_mb=1200,
        estimate_ram_mb=1600,
        notes="Screening only: returned English on German reference without language hint.",
    ))
    add(ModelDescriptor(
        model_id="silero-vad",
        family="silero_vad",
        task="vad",
        mode="offline",
        path=str(upstream_root() / "assets" / "framework" / "models" / "silero_vad"),
        backend_support=["cpu", "cuda", "vulkan"],
        sample_rate=16000,
        quantization="bundled f32/safetensors",
        license="MIT",
        commercial_use="yes",
        source="bundled in audio.cpp v0.9.8",
        streaming_kind="streaming_supported_512_samples",
        languages=["lang-agnostic"],
        estimate_vram_mb=0,
        estimate_ram_mb=100,
    ))
    add(ModelDescriptor(
        model_id="micro-wake",
        family="micro_wake_word",
        task="wake",
        mode="offline",
        path=str(root / "MicroWakeWord-GGUF" / "micro-wake-word-okay-nabu-f32.gguf"),
        backend_support=["cpu"],
        sample_rate=16000,
        quantization="F32",
        license="Apache-2.0 (code, weights, manifests)",
        commercial_use="yes (license + NOTICE)",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="streaming_supported",
        languages=["model-dependent"],
        estimate_vram_mb=0,
        estimate_ram_mb=80,
        notes="Default phrase 'Okay Nabu'; not 'Jarvis'. Requires 16 kHz mono PCM.",
    ))
    add(ModelDescriptor(
        model_id="open-wake",
        family="open_wake_word",
        task="wake",
        mode="offline",
        path=str(root / "OpenWakeWord-GGUF" / "open-wake-word-alexa-f32.gguf"),
        backend_support=["cpu"],
        sample_rate=16000,
        quantization="F32",
        license="CC-BY-NC-SA-4.0 (pretrained models)",
        commercial_use="no",
        source="audio-cpp/audio.cpp-gguf via model_manager_v2",
        streaming_kind="streaming_supported",
        languages=["en"],
        estimate_vram_mb=0,
        estimate_ram_mb=80,
        notes="Default phrase 'Alexa'; research only.",
    ))
    return models


def model_ids(catalog: dict[str, ModelDescriptor]) -> Iterable[str]:
    return catalog.keys()
