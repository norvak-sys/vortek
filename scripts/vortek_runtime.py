#!/usr/bin/env python3
"""VORTEK Runtime-Supervisor: Gateway -> Plattform -> Voice als eine Sitzung.

  preflight  nur lesende Pruefung aller Startvoraussetzungen
  start      Vordergrund-Supervisor (Strg+C oder `stop` beendet geordnet)
  status     Erreichbarkeit und (mit Operator-Token) Lifecycle-Zustand
  stop       bittet den laufenden Supervisor um das Ende
  release    Operator-Freigabe einer Quarantaene (nur mit --confirm)

Ollama wird weder gestartet noch beendet. Tokens werden je Sitzung erzeugt, nur
per Environment an die Kinder gegeben und nie ausgegeben.
"""

from __future__ import annotations

import argparse
import importlib.util
import hashlib
import json
import os
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True   # a signed release must stay byte-identical
ROOT = Path(__file__).resolve().parents[1]
WORKSPACE = ROOT.parents[1]
DEFAULT_LOCAL_BRAIN_MODEL = "ferrum-qwen:4b"  # = brain_provider.DEFAULT_LOCAL_BRAIN_MODEL
OPERATOR_ENV = "NORVAK_LIFECYCLE_OPERATOR_TOKEN"
# tests/fixtures/ad04: oeffentlich bekannter Signierschluessel, niemals produktiv.
_TEST_KEY_ID = "kid_fK_5Pq8n8klJZq5mqBmIeTwLrqaRsR5vvjVKPBKAdrI"
# Die Ausnahme ohne Signaturpruefung gilt nur fuer die lokale Entwicklungsabnahme (Entscheidung Owner).
DEV_UNSIGNED_IDENTITIES = ("legacy",)
_HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def _default_run_dir() -> Path:
    return Path(os.environ.get("LOCALAPPDATA") or Path.home()) / "NORVAK" / "Runtime"


def _request(url: str, token: str | None = None, body: dict | None = None, timeout: float = 2.0) -> tuple[int, dict]:
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    try:
        with _HTTP.open(urllib.request.Request(url, data=data, headers=headers), timeout=timeout) as resp:
            status, raw = resp.status, resp.read()
    except urllib.error.HTTPError as exc:
        status, raw = exc.code, exc.read()
    except (OSError, ValueError):
        return 0, {}
    try:
        parsed = json.loads(raw.decode("utf-8", errors="replace"))
    except ValueError:
        return status, {}
    return status, parsed if isinstance(parsed, dict) else {}


def _port_free(port: int) -> bool:
    with socket.socket() as sock:
        try:
            sock.bind(("127.0.0.1", port))
            return True
        except OSError:
            return False


def _voice_token_file() -> Path:
    base = os.environ.get("FERRUM_RUNTIME_DIR") or (Path.home() / ".ferrum")
    return Path(base) / "gateway-token"


def _mock_providers(config: Path) -> tuple[list[str], str]:
    """(Namen der Mock-Provider, Lesefehler). Eine Konfiguration ohne Provider zaehlt als Fehler."""
    try:
        providers = tomllib.loads(config.read_text(encoding="utf-8-sig")).get("providers") or []
        if not providers:
            return [], f"keine Provider in {config}"
        return [str(p.get("name")) for p in providers if str(p.get("kind", "")).strip().lower() == "mock"], ""
    except (OSError, ValueError, AttributeError) as exc:
        return [], f"Konfiguration nicht lesbar ({type(exc).__name__}): {config}"


def render_gateway_config(source: Path, model: str, ollama_url: str, run_dir: Path) -> tuple[Path, str]:
    """(Konfiguration fuer diesen Start, Fehler). `--model` ist die einzige Quelle: `default_model` und der
    lokale Ollama-Provider werden in einer Kopie im Laufzeitordner gesetzt; die Quelldatei bleibt unveraendert."""
    try:
        text = source.read_text(encoding="utf-8-sig")
        port = urllib.parse.urlsplit(ollama_url).port

        def is_local(provider: dict) -> bool:
            url = urllib.parse.urlsplit(str(provider.get("base_url", "")))
            return url.hostname in ("127.0.0.1", "localhost") and url.port == port

        if not any(is_local(p) for p in tomllib.loads(text).get("providers") or []):
            return source, f"kein lokaler Ollama-Provider in {source}"
        value = json.dumps(model)   # gueltiger TOML-Basic-String
        head, *blocks = re.split(r"(?m)^(?=\[\[providers\]\])", text)
        head = re.sub(r"(?m)^default_model\s*=[^\r\n]*", lambda _m: f"default_model = {value}", head)
        for i, block in enumerate(blocks):
            if is_local(tomllib.loads(block)["providers"][0]):
                blocks[i] = re.sub(r"(?m)^model\s*=[^\r\n]*", lambda _m: f"model = {value}", block)
        rendered = head + "".join(blocks)
        data = tomllib.loads(rendered)
        local = [p for p in data["providers"] if is_local(p)]
        if data.get("server", {}).get("default_model") != model or any(p.get("model") != model for p in local):
            return source, f"Modell {model} laesst sich nicht in {source} eintragen"
        run_dir.mkdir(parents=True, exist_ok=True)
        target = run_dir / "ferrum-gateway.rendered.toml"
        target.write_text(rendered, encoding="utf-8")
        return target, ""
    except (OSError, ValueError, KeyError, IndexError, AttributeError) as exc:
        return source, f"Konfiguration nicht lesbar ({type(exc).__name__}): {source}"


def _gateway_model_mismatch(gateway_url: str, token: str, model: str) -> str:
    """Leer = das Gateway meldet genau das konfigurierte Standardmodell (es weicht sonst still aus)."""
    code, body = _request(gateway_url + "/v1/diagnostics", token, None, 5.0)
    reported = (((body.get("data") or {}).get("gateway") or {}).get("defaultModel")) if code == 200 else None
    return "" if reported == model else f"Gateway-Standardmodell ist {reported or 'unbekannt'} statt {model}"


def _vram_budget_known(model: str) -> bool:
    if str(ROOT) not in sys.path:
        sys.path.insert(0, str(ROOT))
    try:
        from evolution_platform.vortek.gpu_residency import ResidencyPolicy
        return model in ResidencyPolicy.from_env().model_vram_mb
    except (ImportError, ValueError):
        return False


def _set_local_mode(gateway_url: str, token: str) -> bool:
    """JARVIS startet in ECO und sperrt dort jedes lokale Modell (`mode_blocked`)."""
    code, body = _request(gateway_url + "/v1/jarvis/mode", token, {"mode": "LOCAL"}, 15.0)
    return code == 200 and ((body.get("data") or {}).get("fields") or {}).get("mode") == "LOCAL"


def _jarvis_instance(gateway_url: str, token: str) -> str | None:
    code, body = _request(gateway_url + "/v1/jarvis/status", token)
    return (body.get("data") or {}).get("jarvisInstanceId") if code == 200 else None


_PROBE_HINTS = {
    "mode_blocked": "JARVIS steht nicht in LOCAL",
    "jarvis_error": "JARVIS/Ollama konnte nicht antworten; meist fehlt RAM oder Grafikspeicher",
    "jarvis_timeout": "Modell nicht rechtzeitig geladen",
}


def _probe_model(gateway_url: str, token: str, model: str, timeout: float = 120.0) -> str:
    """Eine echte lokale Testfrage ueber denselben JARVIS-Pfad wie die Sprache. Leer = Antwort des
    gewaehlten Modells erhalten (ein Ersatzmodell zaehlt als Fehler)."""
    code, body = _request(gateway_url + "/v1/jarvis/ask", token,
                          {"text": "Sag kurz Hallo.", "stream": False, "requestId": "trc-" + secrets.token_hex(8)},
                          timeout)
    data = body.get("data") or {}
    if code == 200 and data.get("kind") == "local_chat":
        if data.get("model") != model:
            return f"falsches_modell: {data.get('model')} statt {model}"
        return _discard_probe_turn(gateway_url, token)
    reason = str(data.get("code") or data.get("kind") or (f"HTTP {code}" if code else "keine Antwort"))
    # Die Meldung von JARVIS nennt die Ursache; der Code allein ist oft nur `jarvis_error`.
    detail = data.get("message") or _PROBE_HINTS.get(reason)
    return f"{reason}: {detail}" if detail else reason


def _discard_probe_turn(gateway_url: str, token: str) -> str:
    """Die Probe gehoert nicht zum Gespraech: den JARVIS-Gespraechszustand wieder leeren (`/neu`; gemerkte
    Angaben bleiben erhalten). Ohne bestaetigtes Leeren gilt die Sitzung nicht als bereit. Leer = verworfen."""
    code, body = _request(gateway_url + "/v1/jarvis/ask", token,
                          {"text": "/neu", "stream": False, "requestId": "trc-" + secrets.token_hex(8)}, 15.0)
    if code == 200 and (body.get("data") or {}).get("kind") == "reset":
        return ""
    return f"probe_nicht_verworfen: HTTP {code}" if code else "probe_nicht_verworfen: keine Antwort"


def _select_session(gateway_url: str, token: str, mode: str, consent: bool) -> str:
    """Modus und (nur auf ausdrueckliche Option) Freigabe fuer diese Sitzung. Leer = uebernommen."""
    code, status = _request(gateway_url + "/v1/status", token, timeout=5.0)
    providers = status.get("providers") or [] if code == 200 else []
    if not any(p.get("provider_class") == "cloud" and p.get("key_present") for p in providers):
        return "kein Cloud-Provider mit gespeichertem Schluessel"
    body = {"mode": mode, **({"cloud_consent": True} if consent else {})}
    code, view = _request(gateway_url + "/v1/voice/session", token, body, 5.0)
    if code != 200 or view.get("mode") != mode or view.get("cloud_opt_in") is not True:
        return f"Gateway hat den Modus nicht uebernommen (HTTP {code})"
    return ""


def _resource_note(model: str, decoder_profile: str) -> str:
    """Nur Anzeige. Zuteilung und Verdraengung sind Sache der GPU-Ressourcenkoordination."""
    if str(ROOT) not in sys.path:
        sys.path.insert(0, str(ROOT))
    from evolution_platform.resource_coordinator import query_gpu_telemetry, sample_host_memory

    gpu = query_gpu_telemetry()
    if not gpu.get("available"):
        return "Ressourcen: GPU nicht lesbar."
    note = (f"Ressourcen: {gpu.get('vram_free_mb')} MiB Grafikspeicher frei, "
            f"{(sample_host_memory().get('available_mb') or 0)} MiB RAM frei; Modell {model}, dazu die Sprachausgabe.")
    short = _reserve_shortfall(model, gpu.get("vram_free_mb"), decoder_profile)
    if short:
        note += (f" Achtung: Die Reserve ist damit rechnerisch nicht haltbar, es fehlen rund {short} MiB "
                 "(andere Programme belegen Grafikspeicher).")
    return note


def _reserve_shortfall(model: str, free_mb: object, decoder_profile: str = "cuda_perf") -> int:
    """MiB, die der Reserve fehlen, wenn Modell und Sprachausgabe samt Spitze geladen sind. Schaetzung."""
    from evolution_platform.vortek.gpu_residency import ResidencyPolicy

    policy = ResidencyPolicy.from_env({**os.environ, "VORTEK_VRAM_TTS_DECODER_PROFILE": decoder_profile})
    llm = policy.model_vram_mb.get(model)
    if llm is None or not isinstance(free_mb, (int, float)):
        return 0
    need = llm + policy.tts_speaking_mb() + policy.safety_reserve_mb
    return max(0, int(need - free_mb))


# With --release these come from the signed release only.
_RELEASE_FIXED = ("gateway_exe", "gateway_config", "jarvis_exe", "voice_root", "identity", "model",
                  "voice_profile", "voice_performance", "ollama_url", "voice_config",
                  "allow_mock_providers", "dev_unsigned_acceptance")
_RELEASE_KEEP_ENV = ("FERRUM_RUNTIME_DIR", "FERRUM_FORBID_LIVE_AUDIO", OPERATOR_ENV)


def _drop_ambient_settings() -> None:
    """Ambient settings must not steer a signed session: import and trust paths, unsigned mode, budgets,
    and the folder of the lifecycle journal (an empty one would forget a quarantine)."""
    for name in list(os.environ):
        upper = name.upper()
        if upper.startswith(("PYTHON", "VORTEK_", "FERRUM_", "NORVAK_")) and upper not in _RELEASE_KEEP_ENV:
            del os.environ[name]


def _given_fixed_options(argv: list[str] | None) -> list[str]:
    """Which release-fixed options stood on the command line, also with their default value."""
    probe = build_parser()
    probe.set_defaults(**dict.fromkeys(_RELEASE_FIXED))
    given = probe.parse_args(argv)
    return [name for name in _RELEASE_FIXED if getattr(given, name) is not None]


def apply_release(args: argparse.Namespace, argv: list[str] | None = None) -> str:
    """Verify the release this launcher belongs to and take every artifact and setting from it.
    Empty = applied. There is no fallback: a failure never continues in another mode."""
    if str(ROOT) not in sys.path:
        sys.path.insert(0, str(ROOT))
    from evolution_platform.vortek.integrity import IntegrityError
    from evolution_platform.vortek.release import diagnose, verify_release

    overrides = _given_fixed_options(argv)
    if overrides:
        return "Im signierten Betrieb nicht erlaubt: " + ", ".join("--" + n.replace("_", "-") for n in overrides)
    _drop_ambient_settings()
    try:
        release = verify_release(args.release, trust_dir=args.trust_dir, pin=True)
    except IntegrityError as exc:
        return diagnose(exc)
    if (release.path("platform_root")).resolve() != ROOT:
        release.close()
        return f"Dieser Launcher gehoert nicht zu {args.release}; aus dem Release starten."
    settings = release.doc["settings"]
    trust = Path(args.trust_dir) if args.trust_dir else release_trust_dir()
    os.environ.update(
        VORTEK_TRUST_STORE_PATH=str(trust / "trust-store.v1.json"),
        VORTEK_TRUST_STATE_PATH=str(trust / "trust-state.v1.json"),
        VORTEK_SIGNATURE_ENVELOPE_PATH=str(release.path("registry_signature")),
        PYTHONDONTWRITEBYTECODE="1",
    )
    if settings["vram_model_catalog"] is not None:
        os.environ["VORTEK_VRAM_MODEL_CATALOG"] = json.dumps(settings["vram_model_catalog"])
    for key, name in (("rtdi_adapter_addr", "VORTEK_RTDI_ADAPTER_ADDR"),
                      ("rtdi_semantic_model", "VORTEK_RTDI_SEMANTIC_MODEL")):
        if settings[key] is not None:
            os.environ[name] = settings[key]
    args.gateway_exe = release.path("gateway_exe")
    args.gateway_config = release.path("gateway_config")
    args.jarvis_exe = release.path("jarvis_exe")
    if release.path("voice_root") is None:
        args.no_voice = True
    else:
        args.voice_root = release.path("voice_root")
    for name in ("identity", "model", "voice_profile", "voice_performance"):
        setattr(args, name, settings[name])
    args.verified = release
    return ""


_WINDOWED_NAMES = ("windowed", "cuda_perf+windowed", "cuda_perf_windowed")


def decoder_budget_profile(voice_root: Path, requested: str | None) -> str:
    """VRAM budget profile for the platform. "windowed" only if the voice tree that is started really
    uses that decoder; an explicitly more cautious request is kept."""
    if str(ROOT) not in sys.path:
        sys.path.insert(0, str(ROOT))
    from evolution_platform.vortek.release import voice_decoder_profile

    wanted = (requested or "").strip()
    if wanted and wanted.lower() not in _WINDOWED_NAMES:
        return wanted
    return voice_decoder_profile(voice_root)


def release_trust_dir() -> Path:
    return Path(os.environ.get("LOCALAPPDATA", "")) / "NORVAK" / "Trust"


def preflight(args: argparse.Namespace) -> list[tuple[str, bool, str]]:
    """(Pruefung, bestanden, Hinweis). Liest nur."""
    out: list[tuple[str, bool, str]] = []

    def check(name: str, ok: bool, hint: str = "") -> None:
        out.append((name, bool(ok), "" if ok else hint))

    check("gateway-binary", args.gateway_exe.is_file(), f"fehlt: {args.gateway_exe} (Controlled Build)")
    check("gateway-config", args.gateway_config.is_file(), f"fehlt: {args.gateway_config}")
    check("jarvis-binary", args.jarvis_exe.is_file(), f"fehlt: {args.jarvis_exe}")
    if args.mode != "local":
        check("cloud-nur-legacy", args.identity == "legacy", "HYBRID/CLOUD gibt es nur mit --identity legacy")
    if args.cloud_consent:
        check("freigabe-braucht-cloud-modus", args.mode != "local", "--cloud-consent nur mit --mode hybrid oder cloud")
    if not args.allow_mock_providers:
        # Plattform und Live-Konfiguration verwenden diesen Endpunkt fest; ein anderer waere nur teilweise wirksam.
        check("ollama-endpunkt", args.ollama_url.rstrip("/") == "http://127.0.0.1:11434",
              "Live-Betrieb nutzt fest http://127.0.0.1:11434")
    if args.gateway_config.is_file() and not args.allow_mock_providers:
        mocks, error = _mock_providers(args.gateway_config)
        check("keine-mock-provider", not mocks and not error,
              error or f"Mock-Provider in {args.gateway_config}: {', '.join(mocks)} (keine echte Inferenz)")
    if args.gateway_config.is_file() and not args.allow_mock_providers:
        with tempfile.TemporaryDirectory() as folder:   # nur Pruefung, preflight schreibt nichts Bleibendes
            _path, error = render_gateway_config(args.gateway_config, args.model, args.ollama_url, Path(folder))
        check("gateway-modell", not error, error)
    if not args.allow_mock_providers:
        # Ohne Budget wuerde der GPU-Koordinator still mit seinem eigenen Standardmodell rechnen.
        check("modell-im-vram-budget", _vram_budget_known(args.model),
              f"Fuer {args.model} gibt es kein VRAM-Budget (VORTEK_VRAM_MODEL_CATALOG)")
    ports = [("gateway", args.gateway_port), ("platform", args.platform_port)]
    if not args.no_voice:
        ports += [("voice-engine", args.voice_port), ("voice-manager", args.voice_manager_port)]
    for name, port in ports:
        check(f"port-{name}", _port_free(port), f"127.0.0.1:{port} ist belegt")
    for module in ("cryptography",):
        check(f"python-{module}", importlib.util.find_spec(module) is not None,
              f"Modul {module} fehlt in {sys.executable}")

    status, tags = _request(args.ollama_url.rstrip("/") + "/api/tags", timeout=3.0)
    names = [str(m.get("name", "")) for m in tags.get("models", []) if isinstance(m, dict)]
    check("ollama", status == 200, f"{args.ollama_url} antwortet nicht (bitte Ollama selbst starten)")
    if status == 200:
        # Ein Modell fuer Gateway, JARVIS, Plattform-Brain und GPU-Koordinator.
        check(f"ollama-model-{args.model}", args.model in names,
              f"Modell {args.model} fehlt (vorhanden: {', '.join(names) or '-'})")
        verified = getattr(args, "verified", None)
        digest = verified.doc["settings"]["model_digest"] if verified else None
        if digest:
            actual = next((str(m.get("digest", "")) for m in tags.get("models", [])
                           if isinstance(m, dict) and m.get("name") == args.model), "")
            check("modell-unveraendert", actual.removeprefix("sha256:") == digest,
                  f"{args.model} hat einen anderen Inhalt als im signierten Release")

    requested = os.environ.get("VORTEK_VRAM_TTS_DECODER_PROFILE", "").strip()
    shipped = decoder_budget_profile(args.voice_root, None)
    signed = verified.doc["settings"]["tts_decoder_profile"] if (verified := getattr(args, "verified", None)) else None
    check("tts-decoder-kopplung",
          (requested.lower() not in _WINDOWED_NAMES or shipped == "windowed") and signed in (None, shipped),
          f"Voice-Stand startet {shipped}; VRAM-Profil {signed or requested} passt nicht dazu")

    ambient = os.environ.get("VORTEK_INTEGRITY_MODE") == "development_unsigned"
    check("integritaet-nicht-dauerhaft", not ambient,
          "VORTEK_INTEGRITY_MODE ist in der Umgebung gesetzt; entfernen und nur --dev-unsigned-acceptance verwenden")
    if not args.no_voice and not args.voice_input_wav:
        check("mikrofon-nicht-gesperrt", os.environ.get("FERRUM_FORBID_LIVE_AUDIO", "").strip() in ("", "0"),
              "FERRUM_FORBID_LIVE_AUDIO ist gesetzt; die Voice-Engine koennte das Mikrofon nicht oeffnen")
    if args.dev_unsigned_acceptance:
        check("dev-unsigned-nur-legacy", args.identity in DEV_UNSIGNED_IDENTITIES,
              "--dev-unsigned-acceptance ist nur mit --identity legacy erlaubt")
        check("dev-unsigned-nur-local", args.mode == "local" and not args.cloud_consent,
              "HYBRID/CLOUD braucht die regulaere Signaturpruefung, ohne --dev-unsigned-acceptance")
    else:
        explicit = os.environ.get("VORTEK_TRUST_STATE_PATH")
        base = os.environ.get("LOCALAPPDATA", "")
        trust = Path(explicit) if explicit else Path(base) / "NORVAK" / "Trust"
        found = trust.is_file() if explicit else trust.is_dir() and any(trust.glob("*state*"))
        check("ad04-trust-state", found,
              "kein Trust-State: Betreiber fuehrt `python scripts/ad04_trust_admin.py bootstrap --confirm` aus")
        explicit = os.environ.get("VORTEK_TRUST_STORE_PATH")
        store = Path(explicit) if explicit else Path(base) / "NORVAK" / "Trust" / "trust-store.v1.json"
        check("ad04-trust-store", store.is_file(), f"kein Trust-Store mit Herausgeberschluessel: {store}")
        if store.is_file():
            check("ad04-kein-testschluessel", _TEST_KEY_ID not in store.read_text(encoding="utf-8", errors="replace"),
                  "der Store vertraut dem Testschluessel, dessen privater Teil im Repo liegt")
        if found and store.is_file():
            error = _integrity_error(_operator_envelope())
            check("ad04-signatur", not error,
                  f"Manifest/Katalog nicht verifiziert ({error}); Betreiber: `python scripts/ad04_trust_admin.py sign --confirm`")

    if args.identity == "strict":
        token = os.environ.get(OPERATOR_ENV, "")
        check("operator-token", len(token) >= 24 and " " not in token,
              f"{OPERATOR_ENV} (>= 24 Zeichen) setzen; ohne ihn ist keine Freigabe moeglich")

    if not args.no_voice:
        engine = args.voice_root / "voice-engine"
        exe = engine / "target/release/ferrum-voice.exe"
        check("voice-engine", exe.is_file(), f"Voice-Engine unter {args.voice_root} nicht gebaut")
        if exe.is_file():
            newer = [p.name for p in (engine / "src").rglob("*.rs") if p.stat().st_mtime > exe.stat().st_mtime]
            check("voice-engine-aktuell", not newer,
                  f"{len(newer)} Quelldateien sind neuer als das Binary (Controlled Build)")
        check("voice-launcher", (args.voice_root / "v06b/start-v06b.ps1").is_file(), "start-v06b.ps1 fehlt")
        if args.voice_profile.startswith("vs_"):   # imported voice: without its reference the engine would fall back
            reference = _voice_token_file().parent / "v06b/voice_library/refs" / (args.voice_profile.rsplit("_", 1)[0] + "_ref.wav")
            check("voice-profil", reference.is_file(), f"Referenz fuer {args.voice_profile} fehlt: {reference}")
        venvs = [_voice_token_file().parent / name / "Scripts/python.exe" for name in ("voice-venv-v05", "voice-venv")]
        check("voice-python", any(v.is_file() for v in venvs), "Voice-venv fehlt (~/.ferrum/voice-venv-v05)")
        check("pwsh", shutil.which("pwsh") is not None, "PowerShell 7 (pwsh) nicht gefunden")
    return out


def _print_checks(checks: list[tuple[str, bool, str]]) -> bool:
    for name, ok, hint in checks:
        print(f"  [{'OK' if ok else 'FEHLT'}] {name}{'' if ok else ': ' + hint}")
    return all(ok for _, ok, _ in checks)


def cmd_preflight(args: argparse.Namespace) -> int:
    ready = _print_checks(preflight(args))
    print("Startbereit." if ready else "Nicht startbereit.")
    return 0 if ready else 1


def _spawn(command: list[str], env: dict[str, str], cwd: Path, log: Path) -> subprocess.Popen:
    flags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    with open(log, "w", encoding="utf-8") as handle:
        return subprocess.Popen(command, env=env, cwd=str(cwd), stdout=handle,
                                stderr=subprocess.STDOUT, creationflags=flags)


# CA08 JARVIS build (VORTEK identity). Provenance confirmed independently
# (Research/VORTEK-CA08/BESTAETIGUNG.md, SHA-256 e8f0865b...df30, 1.994.240 B).
# The previous build 26ef2982... stays with its own binary. Any rebuild needs a new approval.
JARVIS_REFERENCE_SHA256: str | None = "e8f0865b40803c2603a6afbeefbe18f6ac68dc1b8e54fff79aa3e5d0c9e4df30"


def _operator_envelope() -> Path | None:
    """Der mit dem Betreiberschluessel signierte Umschlag: ausdruecklich gesetzt oder neben dem Trust-Store."""
    explicit = os.environ.get("VORTEK_SIGNATURE_ENVELOPE_PATH")
    if explicit:
        return Path(explicit)
    store = os.environ.get("VORTEK_TRUST_STORE_PATH")
    folder = Path(store).parent if store else Path(os.environ.get("LOCALAPPDATA", "")) / "NORVAK" / "Trust"
    envelope = folder / "vortek.signature-envelope.v1.json"
    return envelope if envelope.is_file() else None


def _integrity_error(envelope: Path | None) -> str:
    """Dieselbe Pruefung wie beim Plattformstart, ohne den Trust-State fortzuschreiben. Leer = in Ordnung."""
    if str(ROOT) not in sys.path:
        sys.path.insert(0, str(ROOT))
    from evolution_platform.vortek.integrity import IntegrityError, verify_registry_bundle

    try:
        verify_registry_bundle(envelope_path=envelope, mode="production", commit_state=False)
    except IntegrityError as exc:
        return f"{exc.code}: {exc.detail}"
    return ""


def _jarvis_reference_env(binary: Path) -> dict[str, str]:
    """The expected hash is fixed here. Nothing next to the binary is read or trusted; the
    gateway compares it against the file it actually starts."""
    reference = JARVIS_REFERENCE_SHA256
    try:
        matches = bool(reference) and hashlib.sha256(Path(binary).read_bytes()).hexdigest() == reference
    except OSError:
        matches = False
    if not matches:
        print("Hinweis: JARVIS entspricht keiner Referenz; abgelehnte Anfragen gelten als unbestaetigt und sperren.")
    return {"FERRUM_JARVIS_SHA256": reference} if reference else {}


def _wait_health(url: str, process: subprocess.Popen, token: str | None, seconds: float) -> bool:
    end = time.monotonic() + seconds
    while time.monotonic() < end and process.poll() is None:
        if _request(url, token)[0] == 200:
            return True
        time.sleep(0.25)
    return False


def _stop_platform(process: subprocess.Popen) -> bool:
    """Geordnetes Ende (Lifecycle schreibt den sauberen Stopp); True = sauber."""
    if process.poll() is not None:
        return process.returncode == 0
    try:
        os.kill(process.pid, getattr(signal, "CTRL_BREAK_EVENT", signal.SIGTERM))
        return process.wait(timeout=45) == 0
    except (OSError, subprocess.TimeoutExpired):
        process.kill()
        process.wait(timeout=10)
        return False


def _run_voice_script(args: argparse.Namespace, script: str, env: dict[str, str], extra: list[str], log: Path) -> int:
    command = ["pwsh", "-NoProfile", "-NonInteractive", "-File", str(args.voice_root / "v06b" / script), *extra]
    with open(log, "w", encoding="utf-8") as handle:
        try:
            return subprocess.run(command, env=env, stdout=handle, stderr=subprocess.STDOUT, timeout=240).returncode
        except subprocess.TimeoutExpired:
            return 124


def _drop_stale_session(args: argparse.Namespace) -> None:
    """Eintrag einer nicht geordnet beendeten Sitzung: kein Supervisor mehr, beide Ports frei."""
    state_file = args.run_dir / "session.json"
    try:
        session = json.loads(state_file.read_text(encoding="utf-8"))
        ports = (int(session["gatewayPort"]), int(session["platformPort"]))
    except (OSError, ValueError, KeyError, TypeError):
        return
    if all(_port_free(port) for port in ports):
        state_file.unlink(missing_ok=True)
        print("Veralteter Sitzungseintrag entfernt (Ports frei).")


def cmd_start(args: argparse.Namespace) -> int:
    _drop_stale_session(args)
    if not _print_checks(preflight(args)):
        print("Start abgebrochen (fail-closed).")
        return 1
    release = getattr(args, "verified", None)
    if release is not None:
        from evolution_platform.vortek.integrity import IntegrityError
        from evolution_platform.vortek.release import accept_release, diagnose
        try:   # only now, after every check passed, older releases stop being acceptable
            accept_release(release, trust_dir=args.trust_dir, log=print)
        except IntegrityError as exc:
            print(f"Start abgebrochen (fail-closed): {diagnose(exc)}")
            return 1
        print(f"Signierter Betrieb: Release {release.doc['release_sequence']} "
              f"({release.doc['release_label']}), Schluessel {release.key_id[:16]}...")
    if args.dev_unsigned_acceptance:
        print("WARNUNG: Entwicklungsabnahme ohne Pruefung der Manifest-Signaturen. Nicht fuer den Betrieb.")
    if args.allow_mock_providers:
        print("SYNTHETISCH: Mock-Provider erlaubt. Das ist keine Abnahme mit echter Inferenz.")
    run_dir: Path = args.run_dir
    logs = run_dir / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    stop_file, state_file = run_dir / "stop.request", run_dir / "session.json"
    stop_file.unlink(missing_ok=True)

    token_file = _voice_token_file()
    if not args.no_voice and not token_file.is_file():
        token_file.parent.mkdir(parents=True, exist_ok=True)
        token_file.write_text(secrets.token_urlsafe(32), encoding="ascii")
    voice_token = token_file.read_text(encoding="ascii").strip() if token_file.is_file() else secrets.token_urlsafe(32)
    gateway_token, channel_token = secrets.token_urlsafe(32), secrets.token_urlsafe(32)

    # FERRUM_RUNTIME_DIR bleibt: Launcher und Voice muessen dasselbe Token-Verzeichnis sehen.
    keep = ("FERRUM_RUNTIME_DIR", "FERRUM_FORBID_LIVE_AUDIO")
    base = {k: v for k, v in os.environ.items() if not k.startswith("FERRUM_") or k in keep}
    base.pop("VORTEK_INTEGRITY_MODE", None)
    base.pop("VORTEK_VOICE_ALLOW_CLOUD_CONTEXT", None)   # Freigabe nur ueber --cloud-consent oder die Oberflaeche
    nvidia_key = base.pop("NVIDIA_API_KEY", None)        # nur das Gateway bekommt ihn
    operator_token = base.pop(OPERATOR_ENV, "")
    ollama_port = args.ollama_url.rstrip("/").rsplit(":", 1)[-1]
    gateway_env = dict(
        base,
        FERRUM_GATEWAY_BIND="127.0.0.1", FERRUM_GATEWAY_PORT=str(args.gateway_port),
        FERRUM_GATEWAY_TOKEN=gateway_token,
        FERRUM_GATEWAY_ALLOWED_ORIGIN=f"http://127.0.0.1:{args.gateway_port}",
        FERRUM_GATEWAY_AUDIT_LOG=(run_dir / "gateway-audit.jsonl").as_posix(),
        FERRUM_GATEWAY_USAGE_FILE=str(run_dir / "gateway-usage.json"),
        FERRUM_JARVIS_ENABLED="1", FERRUM_JARVIS_BIN=str(args.jarvis_exe),
        FERRUM_JARVIS_IDENTITY_MODE=args.identity,
        FERRUM_JARVIS_PERSONAL="0", FERRUM_JARVIS_ALLOW_FCC="0",
        # wie der bestehende V06B-Begleit-Gateway-Start:
        FERRUM_BRAIN_ENTRY=secrets.token_hex(32), FERRUM_BRAIN_LAB="5", FERRUM_BRAIN_MEMORY_WRITE="0",
        FERRUM_GPU_ENABLED="1", FERRUM_GPU_MODEL=args.model, FERRUM_OLLAMA_PORT=ollama_port,
    )
    gateway_env.pop("NORVAK_VOICE_CHANNEL_TOKEN", None)
    if nvidia_key:
        gateway_env["NVIDIA_API_KEY"] = nvidia_key
    gateway_env.update(_jarvis_reference_env(args.jarvis_exe) if release is None
                       else {"FERRUM_JARVIS_SHA256": release.sha256_of("jarvis_exe")})
    platform_env = dict(
        base,
        PYTHONPATH=os.pathsep.join(p for p in (str(ROOT), base.get("PYTHONPATH", "")) if p),
        EVOLUTION_PLATFORM_TOKEN=secrets.token_urlsafe(32),
        FERRUM_GATEWAY_TOKEN=gateway_token, FERRUM_VOICE_TOKEN=voice_token,
        NORVAK_VOICE_CHANNEL_TOKEN=channel_token, VORTEK_LOCAL_MODEL=args.model,
        VORTEK_VRAM_TTS_DECODER_PROFILE=decoder_budget_profile(
            args.voice_root, base.get("VORTEK_VRAM_TTS_DECODER_PROFILE")),
        VORTEK_RESIDENCY_LOG="1",   # admission decisions (redacted) in platform.log
    )
    if not args.no_voice:
        # GPU residency (RD01): the platform may ask this loopback voice engine to release its TTS model.
        platform_env["VORTEK_VOICE_RESIDENCY_URL"] = f"http://127.0.0.1:{args.voice_port}"
        platform_env["VORTEK_VOICE_RESIDENCY_TOKEN"] = voice_token
        platform_env["VORTEK_VOICE_PROFILE"] = args.voice_profile   # nur fuer die Selbstauskunft
    if operator_token:
        platform_env[OPERATOR_ENV] = operator_token
    if args.dev_unsigned_acceptance:
        platform_env["VORTEK_INTEGRITY_MODE"] = "development_unsigned"  # nur dieser Kindprozess
    elif (envelope := _operator_envelope()) is not None:
        platform_env["VORTEK_SIGNATURE_ENVELOPE_PATH"] = str(envelope)
    if not platform_env.get("VORTEK_AUDIT_PATH"):
        audit_dir = run_dir.parent / "Audit"
        audit_dir.mkdir(parents=True, exist_ok=True)
        platform_env["VORTEK_AUDIT_PATH"] = str(audit_dir / "vortek-audit.jsonl")

    gateway = platform = None
    voice_started = False
    clean = True
    try:
        gateway_url = f"http://127.0.0.1:{args.gateway_port}"
        gateway_config, error = render_gateway_config(args.gateway_config, args.model, args.ollama_url, run_dir)
        if error and not args.allow_mock_providers:
            print(f"Gateway-Konfiguration: {error}")
            return 1
        gateway = _spawn([str(args.gateway_exe), "--config", str(gateway_config)],
                         gateway_env, run_dir, logs / "gateway.log")
        if not _wait_health(gateway_url + "/health", gateway, gateway_token, 20):
            print(f"Gateway wurde nicht bereit: {logs / 'gateway.log'}")
            return 1
        if not args.allow_mock_providers:
            mismatch = _gateway_model_mismatch(gateway_url, gateway_token, args.model)
            if mismatch:
                print(f"{mismatch}. Sitzung wird nicht gestartet.")
                return 1
        _, status_body = _request(gateway_url + "/v1/jarvis/status?probe=1", gateway_token)
        reported = (status_body.get("data") or {}).get("identityMode")
        if args.identity == "strict" and reported != "strict":
            print(f"Gateway meldet identityMode={reported!r} statt strict (falsches Binary?).")
            return 1
        print(f"Gateway bereit ({gateway_url}, identityMode={reported or 'unbekannt'}).")

        platform_command = [
            sys.executable, *(["-B", "-s", "-P"] if release else []), "-m", "evolution_platform.cli", "serve",
            "--port", str(args.platform_port), "--gateway-port", str(args.gateway_port),
            "--identity-mode", args.identity,
            "--voice-port", str(args.voice_port),
        ]
        if not args.no_voice:
            platform_command += ["--voice-events-url", f"http://127.0.0.1:{args.voice_port}/v1/voice/events"]
        # A signed release stays byte-identical: the platform does not run inside it.
        platform = _spawn(platform_command, platform_env, run_dir if release else ROOT, logs / "platform.log")
        platform_url = f"http://127.0.0.1:{args.platform_port}"
        if not _wait_health(platform_url + "/health", platform, None, 60):
            print(f"Plattform wurde nicht bereit: {logs / 'platform.log'}")
            return 1
        print(f"Plattform bereit ({platform_url}, {args.identity}).")

        if not _set_local_mode(gateway_url, gateway_token):
            print(f"JARVIS hat den Modus LOCAL nicht bestaetigt: {logs / 'gateway.log'}")
            return 1

        if not args.no_voice:
            voice_env = dict(base, NORVAK_VOICE_CHANNEL_TOKEN=channel_token)
            voice_args = [
                "-Brain", "cognitive", "-PlatformUrl", platform_url, "-NoTray", "-NoBrowser",
                "-Port", str(args.voice_port), "-ManagerPort", str(args.voice_manager_port),
                "-VoiceProfile", args.voice_profile, "-Mode", args.voice_performance,
            ]
            if args.voice_config:
                voice_args += ["-Config", str(args.voice_config.resolve())]
            if args.voice_input_wav:
                voice_args += ["-InputWav", str(args.voice_input_wav.resolve())]
            if args.voice_null_output:
                voice_args.append("-NullOutput")
            code = _run_voice_script(args, "start-v06b.ps1", voice_env, voice_args, logs / "voice-start.log")
            if code != 0:
                print(f"Voice-Start fehlgeschlagen (Exit {code}): {logs / 'voice-start.log'}")
                return 1
            voice_started = True
            print(f"Voice bereit (UI http://127.0.0.1:{args.voice_manager_port}/).")

        # Nach dem Voice-Start: so zaehlt auch der Speicher der Sprachausgabe.
        # strict: eine Probe am Lifecycle-Journal der Plattform vorbei ist nicht zulaessig.
        if args.identity == "legacy":
            print(_resource_note(args.model, decoder_budget_profile(
                args.voice_root, os.environ.get("VORTEK_VRAM_TTS_DECODER_PROFILE"))))
            print("Modellprobe laeuft (lokale Inferenz, Kaltstart bis 2 Minuten) ...", flush=True)
            failure = _probe_model(gateway_url, gateway_token, args.model)
            if failure:
                print(f"Modellprobe fehlgeschlagen: {failure}. Sitzung wird nicht als bereit gemeldet.")
                return 1
            print(f"Modellprobe OK (JARVIS, {args.model}).")
        jarvis_instance = _jarvis_instance(gateway_url, gateway_token)
        if args.mode != "local":
            failure = _select_session(gateway_url, gateway_token, args.mode, args.cloud_consent)
            if failure:
                print(f"Modus {args.mode.upper()} nicht moeglich: {failure}.")
                return 1
        consent = "erteilt" if args.cloud_consent else "keine (in der Oberflaeche erteilbar)"
        print(f"Modus {args.mode.upper()}, Cloud-Freigabe {consent}, lokales Modell {args.model}.")
        print(f"Oberflaeche: {platform_url}/client/")

        state_file.write_text(json.dumps({
            "supervisorPid": os.getpid(), "gatewayPid": gateway.pid, "platformPid": platform.pid,
            "gatewayPort": args.gateway_port, "platformPort": args.platform_port,
            "voicePort": None if args.no_voice else args.voice_port, "identity": args.identity,
        }), encoding="utf-8")
        print(f"VORTEK laeuft. Ende: Strg+C oder `vortek_runtime.py stop`. Logs: {logs}")
        if args.identity == "strict":
            print("Erststart oder Abbruch waehrend einer Antwort sperrt die Inferenz bis zum `release`.")
        sys.stdout.flush()
        ticks = 0
        while not stop_file.exists():
            ticks += 1
            if ticks % 10 == 0:  # alle 5 s: ein neu gestartetes JARVIS steht wieder in ECO
                current = _jarvis_instance(gateway_url, gateway_token)
                if current and current != jarvis_instance and _set_local_mode(gateway_url, gateway_token):
                    jarvis_instance = current
                    print("JARVIS neu gestartet; Modus LOCAL erneut gesetzt.", flush=True)
            for name, process in (("Gateway", gateway), ("Plattform", platform)):
                if process.poll() is not None:
                    print(f"{name} wurde unerwartet beendet (Exit {process.returncode}); beende die Sitzung.")
                    return 1
            time.sleep(0.5)
        return 0
    except KeyboardInterrupt:
        return 0
    finally:
        if voice_started:
            voice_env = {k: v for k, v in base.items()}
            if _run_voice_script(args, "stop-v06b.ps1", voice_env, [], logs / "voice-stop.log") != 0:
                print(f"Voice-Stopp unvollstaendig: {logs / 'voice-stop.log'}")
                clean = False
        if platform is not None and not _stop_platform(platform):
            print("Plattform nicht sauber beendet; der naechste strict-Start bleibt gesperrt bis zum `release`.")
            clean = False
        if gateway is not None and gateway.poll() is None:
            gateway.terminate()
            gateway.wait(timeout=10)
        state_file.unlink(missing_ok=True)
        stop_file.unlink(missing_ok=True)
        print("Beendet." if clean else "Beendet (mit Warnungen).")


def cmd_status(args: argparse.Namespace) -> int:
    state_file = args.run_dir / "session.json"
    session = json.loads(state_file.read_text(encoding="utf-8")) if state_file.is_file() else {}
    print("Sitzung: " + (f"eingetragen (identity={session.get('identity')}, gatewayPid={session.get('gatewayPid')}, "
                       f"platformPid={session.get('platformPid')})" if session else "keine eingetragen"))
    gateway_port = session.get("gatewayPort", args.gateway_port)
    platform_port = session.get("platformPort", args.platform_port)
    gateway_up = _request(f"http://127.0.0.1:{gateway_port}/health")[0] != 0
    platform_up = _request(f"http://127.0.0.1:{platform_port}/health")[0] == 200
    voice_up = not _port_free(args.voice_port)
    print(f"Gateway  :{gateway_port}  {'erreichbar' if gateway_up else 'aus'}")
    print(f"Plattform:{platform_port}  {'erreichbar' if platform_up else 'aus'}")
    print(f"Voice    :{args.voice_port}  {'Port belegt' if voice_up else 'aus'}")
    token = os.environ.get(OPERATOR_ENV)
    if platform_up and token:
        code, body = _request(f"http://127.0.0.1:{platform_port}/v1/lifecycle/status", token)
        if code == 200:
            print(f"Lifecycle: gesperrt={body.get('quarantined')} Gruende={body.get('reasons')} "
                  f"blocked={body.get('blocked')}")
        else:
            print(f"Lifecycle: nicht lesbar (HTTP {code})")
    return 0 if gateway_up and platform_up else 1


def _stop_leftover_voice(args: argparse.Namespace) -> int | None:
    """Ein hart geschlossenes Startfenster laesst den Sprachmonitor laufen; er belegt dann den naechsten Start.
    `None` = nichts uebrig."""
    if _port_free(args.voice_port) and _port_free(args.voice_manager_port):
        return None
    print("Rest einer nicht geordnet beendeten Sitzung gefunden; beende die Sprachprozesse (stop-v06b.ps1).")
    logs = args.run_dir / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    if _run_voice_script(args, "stop-v06b.ps1", dict(os.environ), [], logs / "voice-stop.log") != 0:
        print(f"Voice-Stopp unvollstaendig: {logs / 'voice-stop.log'}")
        return 1
    print("Sprachprozesse beendet.")
    return 0


def cmd_stop(args: argparse.Namespace) -> int:
    _drop_stale_session(args)
    state_file = args.run_dir / "session.json"
    if not state_file.is_file():
        leftover = _stop_leftover_voice(args)
        if leftover is None:
            print("Keine laufende Sitzung eingetragen.")
        return leftover or 0
    (args.run_dir / "stop.request").write_text("stop", encoding="utf-8")
    end = time.monotonic() + 120
    while state_file.is_file() and time.monotonic() < end:
        time.sleep(0.5)
    if state_file.is_file():
        print(f"Supervisor reagiert nicht. Eintrag bleibt zur Diagnose: {state_file}")
        return 1
    print("Sitzung beendet.")
    return 0


def cmd_release(args: argparse.Namespace) -> int:
    token = os.environ.get(OPERATOR_ENV)
    if not token:
        print(f"{OPERATOR_ENV} ist nicht gesetzt.")
        return 1
    url = f"http://127.0.0.1:{args.platform_port}/v1/lifecycle/"
    code, status = _request(url + "status", token)
    if code != 200:
        print(f"Status nicht lesbar (HTTP {code}).")
        return 1
    if not status.get("quarantined"):
        print("Keine Sperre aktiv.")
        return 0
    print(f"Sperre aktiv: {status.get('reasons')}")
    if not args.confirm:
        print("Erst sicherstellen, dass keine fruehere Antwort mehr erzeugt wird, dann mit --confirm wiederholen.")
        return 1
    code, challenge = _request(url + "challenge", token, {"purpose": "release"}, 10.0)
    if code != 200:
        print(f"Challenge abgelehnt: {challenge.get('error', code)}")
        return 1
    code, result = _request(url + "release", token,
                            {key: challenge[key] for key in ("challengeId", "epoch", "digest")}, 10.0)
    print("Freigegeben." if code == 200 else f"Freigabe abgelehnt: {result.get('error', code)}")
    return 0 if code == 200 else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    builds = WORKSPACE / "target-vortek-unified"   # ferrum-core/scripts/build-hybrid-release.ps1
    jarvis_candidate = WORKSPACE / "Research/VORTEK-CA08/rc/bin/ferrum-jarvis.exe"   # unabhaengig bestaetigt, e8f0865b...df30
    parser.add_argument("command", choices=("preflight", "start", "status", "stop", "release"))
    parser.add_argument("--release", type=Path, help="signiertes Release; Artefakte kommen nur von dort")
    parser.add_argument("--trust-dir", type=Path, help="Trust-Ordner (Standard %%LOCALAPPDATA%%\\NORVAK\\Trust)")
    parser.add_argument("--identity", choices=("strict", "legacy"), default="strict")
    parser.add_argument("--gateway-exe", type=Path, default=builds / "gateway/release/ferrum-gateway.exe")
    parser.add_argument("--gateway-config", type=Path, default=ROOT / "ferrum-core/config/ferrum-gateway.live.toml")
    parser.add_argument("--mode", choices=("local", "hybrid", "cloud"), default="local",
                        help="Modus, in dem die Sitzung beginnt")
    parser.add_argument("--cloud-consent", action="store_true",
                        help="Gesprochenes darf in dieser Sitzung an den Cloud-Anbieter")
    parser.add_argument("--jarvis-exe", type=Path,
                        default=jarvis_candidate)
    # CA08 Voice 95771d0 + RTDI-07 (Aktionsstatus im Monitor); im Kandidaten-Worktree gebaut.
    parser.add_argument("--voice-root", type=Path, default=ROOT)
    parser.add_argument("--no-voice", action="store_true", help="nur Gateway und Plattform (Diagnose)")
    parser.add_argument("--gateway-port", type=int, default=19987)
    parser.add_argument("--platform-port", type=int, default=19890)
    parser.add_argument("--voice-profile", default="vs_jarvis_qwen17", help="bestaetigte Stimme (Qwen3-TTS 1.7B)")
    parser.add_argument("--voice-performance", default="quality", choices=("quality", "balanced", "gaming", "eco"))
    parser.add_argument("--voice-port", type=int, default=8788)
    parser.add_argument("--voice-manager-port", type=int, default=8791)
    parser.add_argument("--ollama-url", default="http://127.0.0.1:11434")
    parser.add_argument("--model", default=DEFAULT_LOCAL_BRAIN_MODEL)
    parser.add_argument("--run-dir", type=Path, default=_default_run_dir())
    parser.add_argument("--allow-mock-providers", action="store_true",
                        help="nur fuer synthetische Tests; keine Abnahme mit echter Inferenz")
    parser.add_argument("--dev-unsigned-acceptance", action="store_true",
                        help="nur legacy: diese Sitzung ohne Signaturpruefung (Entwicklungsabnahme)")
    parser.add_argument("--voice-config", type=Path, help="Diagnose: andere Voice-TOML")
    parser.add_argument("--voice-input-wav", type=Path, help="Diagnose: WAV statt Mikrofon")
    parser.add_argument("--voice-null-output", action="store_true", help="Diagnose: keine Audioausgabe")
    parser.add_argument("--confirm", action="store_true", help="nur fuer release")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    args.run_dir = args.run_dir.resolve()
    args.verified = None
    if args.release is not None:
        error = apply_release(args, argv)
        if error:
            print(f"Release abgelehnt: {error}")
            if args.command == "stop" and (args.run_dir / "session.json").is_file():
                # Stopping must always work; nothing from the rejected folder is executed for it.
                (args.run_dir / "stop.request").write_text("stop", encoding="utf-8")
                print("Stopp an die laufende Sitzung gemeldet.")
            if args.command != "status":
                return 1
    try:
        return {"preflight": cmd_preflight, "start": cmd_start, "status": cmd_status,
                "stop": cmd_stop, "release": cmd_release}[args.command](args)
    finally:
        if args.verified is not None:
            args.verified.close()


if __name__ == "__main__":
    raise SystemExit(main())
