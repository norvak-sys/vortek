"""CA05-HF01: Persoenlicher Live-Smoke (NUR manuell, nur mit Freigabe).

Dieses Skript wird nicht automatisch gestartet. Es benoetigt `--confirm-live`,
laeuft hoechstens 300 Sekunden (harte Watchdog-Grenze) und verwendet eine
isolierte Testumgebung (Test-Registry, Test-Principal, Test-Telemetriequelle
`core-test-adapter`). Alle Telemetriewerte sind ausdruecklich synthetisch und
werden nicht als echte Sensordaten ausgegeben.

Voraussetzungen:
- lokales Ollama unter Loopback mit bereits vorhandenem Modell `ferrum-qwen:4b`
  (kein Download, kein Modellstart durch dieses Skript ohne Freigabe),
- fuer die normale Konversation ein erreichbares lokales Gateway mit Token in
  `FERRUM_GATEWAY_TOKEN` (kein Cloud-Provider, kein Runner-Neustart).

Exit-Codes:
- 0: alle Faelle bestanden
- 2: Aufruf ungueltig (Freigabe fehlt, Limit ungueltig)
- 3: Voraussetzung fehlt (Ollama/Modell/Gateway/Token)
- 4: Gesamtlaufzeit 300 Sekunden ueberschritten (Watchdog)
- 5: unerwartetes Ergebnis (Vertragspruefung fehlgeschlagen)
- 6: Cancellation-Fall fehlgeschlagen
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import threading
import time
import uuid
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.resource_coordinator import OllamaClient
from evolution_platform.vortek.activity import ActivitySink
from evolution_platform.vortek.audit import AuditLog, MemoryAuditBackend
from evolution_platform.vortek.brain_provider import OllamaLocalBrain
from evolution_platform.vortek.core_telemetry import CORE_TELEMETRY_SNAPSHOT_SCHEMA, TEST_SOURCE
from evolution_platform.vortek.engine import ActionEngine
from evolution_platform.vortek.policy import PolicyEngine
from evolution_platform.vortek.principals import TrustedPrincipalService
from evolution_platform.vortek.registry import RegistryConfig, build_default_registry
from evolution_platform.vortek.runtime import InferenceGate, LiveConversationRuntime

EXIT_OK = 0
EXIT_USAGE = 2
EXIT_PREREQ = 3
EXIT_TIMEOUT = 4
EXIT_UNEXPECTED = 5
EXIT_CANCEL = 6
# 7: alle ausfuehrbaren Faelle bestanden, mindestens ein Fall BLOCKED (Vorbedingung fehlt).
EXIT_BLOCKED = 7
MAX_SECONDS_HARD = 300
COLD_START_MAX_SECONDS = 25
GIB = 1073741824
MODEL_NAME = "ferrum-qwen:4b"
CONTEXT_SIZE = 4096
PRELOAD_PROMPT = "Antworte mit genau: OK."
PRELOAD_KEEP_ALIVE = "2m"
SYNTHETIC_TELEMETRY_LABEL = (
    "SYNTHETISCHE TEST-TELEMETRIE (core-test-adapter / ca05-smoke-synthetic-test-adapter; "
    "keine echten Sensoren)"
)


def _iso(dt: datetime) -> str:
    return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _test_snapshot() -> dict[str, Any]:
    """Frische, ausdruecklich synthetische Telemetrie fuer die Testquelle."""
    now = datetime.now(timezone.utc)
    # Der Test-Snapshot muss vor dem Pruefzeitpunkt der Action Engine liegen;
    # "jetzt" waere durch die kleine Luecke zwischen Engine-Uhr und Handler
    # millisekundenweise in der Zukunft und damit korrekt ungueltig.
    stamp = now - timedelta(milliseconds=250)
    readings = [
        ("cpu.load", 23.5, "percent", "ca05-smoke-synthetic-test-adapter"),
        ("gpu.load", 41.0, "percent", "ca05-smoke-synthetic-test-adapter"),
        ("gpu.temp", 55.0, "celsius", "ca05-smoke-synthetic-test-adapter"),
        ("gpu.memory", 12.0, "percent", "ca05-smoke-synthetic-test-adapter"),
        ("vram.used", 3 * GIB, "bytes", "ca05-smoke-synthetic-test-adapter"),
        ("vram.total", 12 * GIB, "bytes", "ca05-smoke-synthetic-test-adapter"),
        ("ram.used", 10 * GIB, "bytes", "ca05-smoke-synthetic-test-adapter"),
        ("ram.total", 32 * GIB, "bytes", "ca05-smoke-synthetic-test-adapter"),
        ("gpu.power", 80.0, "watt", "ca05-smoke-synthetic-test-adapter"),
        ("gpu.limit", 200.0, "watt", "ca05-smoke-synthetic-test-adapter"),
    ]
    core = {
        "schema": CORE_TELEMETRY_SNAPSHOT_SCHEMA,
        "source": TEST_SOURCE,
        "authorized": True,
        "live": True,
        "captured_at_utc": _iso(stamp),
        "stale_after_ms": 5000,
        "readings": [
            {
                "id": metric,
                "value": value,
                "unit": unit,
                "state": "Available",
                "age_ms": 50,
                "source": source,
                "captured_at_utc": _iso(stamp),
            }
            for metric, value, unit, source in readings
        ],
    }
    return {
        "present": True,
        "captured_at_utc": _iso(stamp),
        "source_updated_at_utc": _iso(stamp),
        "state_version": 1,
        "operating_state": {
            "power_profile": "active",
            "connectivity_mode": "local",
            "conversation_state": "idle",
            "device_state": {"gaming_detected": False},
            "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
        },
        "core_telemetry": core,
    }


def _gateway_chat_handler(gateway_port: int, token: str) -> Callable[[str, dict[str, Any]], Any]:
    """Normale Konversation ueber den bestehenden lokalen Gateway-Pfad."""

    def handler(utterance: str, context: dict[str, Any]) -> Any:
        # Spraechlicher Import: der Smoke bleibt offline importierbar/testbar.
        from evolution_platform.server import _gateway_post_ask

        if not token:
            return 503, {"ok": False, "error": "gateway_unavailable"}
        base = f"http://127.0.0.1:{int(gateway_port)}"
        payload = {"text": utterance, "stream": False, "sessionId": "ca05-smoke"}
        st, body, err = _gateway_post_ask(
            f"{base}/v1/jarvis/ask",
            payload,
            token=token,
            timeout=25.0,
        )
        if st == 200 and isinstance(body, dict):
            data = body.get("data") or {}
            reply = str(data.get("text") or data.get("reply") or "").strip()
            if reply:
                spoken = str(
                    data.get("spokenText")
                    or data.get("spokenReply")
                    or data.get("spoken")
                    or reply
                )
                return 200, {
                    "ok": True,
                    "reply": reply,
                    "spoken_reply": spoken,
                    "route": data.get("route") or data.get("kind") or data.get("source"),
                    "model": data.get("model") or data.get("provider"),
                    "elapsed_ms": data.get("elapsedMs") or data.get("elapsed_ms"),
                }
        return 503, {"ok": False, "error": err or f"gateway_http_{st}"}

    return handler


def smoke_cases() -> list[dict[str, Any]]:
    return [
        {
            "name": "cpu_load_fast_path",
            "query": "Wie hoch ist die CPU-Auslastung?",
            "expect": {
                "status": "completed",
                "route": "cognitive_fast_path",
                "intent": "cpu_load",
                "executed": True,
                "grounded": True,
                "text_contains": ["23,5"],
                "spoken_equals_text": True,
                "presence_last": "completed",
                "presence_no_speaking": True,
            },
        },
        {
            "name": "local_brain_gpu_temperature",
            "query": "Wie warm ist die Karte, die den Monitor ansteuert?",
            "requires_brain_call": True,
            "expect": {
                "status": "completed",
                "route": "local_brain",
                "intent": "gpu_temperature",
                "executed": True,
                "grounded": True,
                "text_contains": ["55,0"],
                "spoken_equals_text": True,
                "presence_last": "completed",
                "presence_no_speaking": True,
            },
        },
        {
            "name": "context_followup_gpu_load",
            "query": "Und wie stark ist sie ausgelastet?",
            "expect": {
                "status": "completed",
                "route": "cognitive_fast_path",
                "intent": "gpu_load",
                "executed": True,
                "text_contains": ["41,0"],
                "spoken_equals_text": True,
                "presence_last": "completed",
                "presence_no_speaking": True,
            },
        },
        {
            "name": "vram_free_calculated",
            "query": "Wie viel Grafikspeicher ist noch frei?",
            "expect": {
                "status": "completed",
                "route": "cognitive_fast_path",
                "intent": "vram_free",
                "executed": True,
                "text_contains": ["9,00 GiB frei"],
                "spoken_equals_text": True,
                "presence_last": "completed",
                "presence_no_speaking": True,
            },
        },
        {
            "name": "cpu_temperature_unsupported",
            "query": "Wie heiß ist meine CPU?",
            "expect": {
                "status": "completed",
                "route": "cognitive_fast_path",
                "intent": "cpu_temperature",
                "text_contains": ["nicht unterstützt"],
                "spoken_equals_text": True,
                "presence_last": "completed",
                "presence_no_speaking": True,
            },
        },
        {
            "name": "normal_conversation",
            "query": "Erzähl mir einen Witz",
            "prerequisite_on_error": "conversation_unavailable",
            "expect": {
                "status": "completed",
                "route": "conversation_brain",
                "executed": False,
                "text_nonempty": True,
                "presence_last": "completed",
                "presence_no_speaking": True,
            },
        },
        {
            "name": "cancellation_before_turn",
            "query": "Wie hoch ist die CPU-Auslastung?",
            "cancel_before": True,
            "expect": {
                "status": "cancelled",
                "route": "action_engine",
                "error_code": "user_cancel",
                "executed": False,
                "presence_last": "cancelled",
                "presence_no_speaking": True,
            },
        },
    ]


def validate_limits(max_seconds: Any) -> int | None:
    if not isinstance(max_seconds, int) or isinstance(max_seconds, bool):
        return None
    if not (1 <= max_seconds <= MAX_SECONDS_HARD):
        return None
    return max_seconds


def check_prerequisites(
    client: Any,
    model: str = MODEL_NAME,
    *,
    gateway_token: str | None,
) -> tuple[bool, str]:
    if not gateway_token:
        return False, "FERRUM_GATEWAY_TOKEN fehlt (normale Konversation nicht pruefbar)."
    list_installed = getattr(client, "list_installed", None)
    if not callable(list_installed):
        return False, "Ollama-Client stellt keine Modellpruefung bereit."
    ok, models, err = list_installed()
    if not ok:
        return False, f"Ollama nicht erreichbar: {err or 'unbekannter Fehler'}"
    names = {str(m.get("name") or "").strip() for m in models if isinstance(m, dict)}
    if model not in names:
        return False, f"Modell {model} ist nicht vorhanden; es wird kein Modell geladen oder heruntergeladen."
    return True, "ok"


def verify_result(
    case: dict[str, Any],
    result: Any,
    *,
    brain: Any | None = None,
    brain_calls_before: int | None = None,
) -> list[str]:
    errors: list[str] = []
    if not isinstance(result, dict):
        return ["Ergebnis ist kein Objekt"]
    expect = case.get("expect") or {}
    for key in ("status", "route", "intent", "executed", "grounded", "error_code"):
        if key in expect and result.get(key) != expect[key]:
            errors.append(f"{key}: erwartet {expect[key]!r}, erhalten {result.get(key)!r}")
    text = result.get("text")
    if not isinstance(text, str):
        errors.append("text fehlt")
        text = ""
    if expect.get("text_nonempty") and not text.strip():
        errors.append("text ist leer")
    for needle in expect.get("text_contains") or []:
        if needle not in text:
            errors.append(f"text enthaelt {needle!r} nicht")
    if expect.get("spoken_equals_text") and result.get("spoken_text") != text:
        errors.append("spoken_text ist nicht deterministisch gleich text")
    if expect.get("text_nonempty") and not str(result.get("spoken_text") or "").strip():
        errors.append("spoken_text ist leer")
    presence_events = result.get("presence_events")
    if not isinstance(presence_events, list) or not presence_events:
        errors.append("presence_events fehlen")
        states: list[str] = []
    else:
        states = [ev.get("state") for ev in presence_events if isinstance(ev, dict)]
    if expect.get("presence_no_speaking") and "speaking" in states:
        errors.append("unerfundener speaking-Zustand ohne Audio-Event")
    if "presence_last" in expect and (not states or states[-1] != expect["presence_last"]):
        errors.append(
            f"letzter Presence-Zustand: erwartet {expect['presence_last']!r}, erhalten {states[-1] if states else None!r}"
        )
    if case.get("requires_brain_call"):
        if brain is None or brain_calls_before is None:
            errors.append("Brain-Aufruf nicht nachweisbar")
        else:
            calls_now = int(getattr(brain, "calls", 0) or 0)
            if calls_now <= brain_calls_before:
                errors.append("kein echter Brain-Aufruf erfolgt")
            brain_info = result.get("brain") if isinstance(result.get("brain"), dict) else {}
            if brain_info.get("used") is not True:
                errors.append("Brain-Aufruf nicht als used markiert")
            model = brain_info.get("model")
            if model != MODEL_NAME:
                errors.append(f"Brain-Modell: erwartet {MODEL_NAME!r}, erhalten {model!r}")
            opts = getattr(brain, "last_request_options", None)
            if not isinstance(opts, dict):
                errors.append("Request-Parameter nicht nachweisbar")
            else:
                if opts.get("think") is not False:
                    errors.append(f"think: erwartet False, erhalten {opts.get('think')!r}")
                if opts.get("num_ctx") != CONTEXT_SIZE:
                    errors.append(f"num_ctx: erwartet {CONTEXT_SIZE}, erhalten {opts.get('num_ctx')!r}")
                if opts.get("num_predict") != 128:
                    errors.append(f"num_predict: erwartet 128, erhalten {opts.get('num_predict')!r}")
    if case.get("cancel_before"):
        if result.get("executed") is not False:
            errors.append("Cancellation hat eine Aktion ausgefuehrt")
        activity_events = result.get("activity_events") or []
        if any(
            isinstance(ev, dict) and str(ev.get("event_type") or "").startswith("action.")
            for ev in activity_events
        ):
            errors.append("Cancellation hat Action-Events erzeugt")
    return errors


def preload_model(
    client: Any,
    model: str = MODEL_NAME,
    *,
    num_ctx: int = CONTEXT_SIZE,
    max_seconds: int = COLD_START_MAX_SECONDS,
    clock: Callable[[], float] = time.monotonic,
    emit: Callable[[str], None] = print,
) -> tuple[bool, dict[str, Any]]:
    """Laedt das Modell gezielt vor und weist Bereitschaft ueber /api/ps nach."""
    generate = getattr(client, "generate_text", None)
    if not callable(generate):
        return False, {"ok": False, "ready": False, "error": "client_no_generate"}
    t0 = float(clock())
    try:
        ok, raw, err = generate(
            model,
            PRELOAD_PROMPT,
            timeout=float(max_seconds),
            keep_alive=PRELOAD_KEEP_ALIVE,
            num_ctx=num_ctx,
            think=False,
        )
    except TypeError:
        try:
            ok, raw, err = generate(
                model,
                PRELOAD_PROMPT,
                timeout=float(max_seconds),
                keep_alive=PRELOAD_KEEP_ALIVE,
            )
        except TypeError:
            ok, raw, err = generate(model, PRELOAD_PROMPT, timeout=float(max_seconds))
    except Exception as exc:
        ok, raw, err = False, None, str(exc)[:200]
    elapsed = round(float(clock()) - t0, 3)
    loaded_models: list[str] = []
    ready = False
    if ok:
        list_loaded = getattr(client, "list_loaded", None)
        if callable(list_loaded):
            try:
                lok, loaded, _lerr = list_loaded()
                if lok:
                    loaded_models = [
                        str(m.get("name")) for m in loaded if isinstance(m, dict)
                    ]
                    ready = model in loaded_models
            except Exception:
                ready = False
        else:
            ready = True
    error = None if ok else (str(err) if err else "preload_failed")
    if ok and elapsed > float(max_seconds):
        ready = False
        error = "cold_start_exceeded"
    info = {
        "ok": bool(ok),
        "ready": bool(ready),
        "elapsed_seconds": elapsed,
        "max_seconds": int(max_seconds),
        "num_ctx": int(num_ctx),
        "keep_alive": PRELOAD_KEEP_ALIVE,
        "response": (str(raw)[:80] if isinstance(raw, str) else None),
        "error": error,
        "loaded_models": loaded_models,
    }
    if ok and ready:
        emit(
            f"VORLADEN: Modell {model} bereit in {elapsed:.3f}s "
            f"(Grenze {max_seconds}s, num_ctx={num_ctx}, keep_alive={PRELOAD_KEEP_ALIVE}, /api/ps={loaded_models})"
        )
    else:
        emit(f"VORLADEN FEHLGESCHLAGEN: {error or 'Bereitschaft nicht nachgewiesen'} nach {elapsed:.3f}s")
    return bool(ok and ready), info


def run_smoke(
    runtime: Any,
    principal: Any,
    cases: list[dict[str, Any]],
    *,
    max_seconds: int,
    brain: Any | None = None,
    clock: Callable[[], float] = time.monotonic,
    emit: Callable[[str], None] = print,
) -> tuple[int, list[dict[str, Any]]]:
    """Fuehrt Faelle mit verbindlicher Ergebnispruefung und Zeitgrenze aus."""
    start = float(clock())
    deadline = start + float(max_seconds)
    summary: list[dict[str, Any]] = []
    blocked = 0
    for case in cases:
        if float(clock()) >= deadline:
            emit(f"ABBRUCH: 300-Sekunden-Limit erreicht (vor {case.get('name')}).")
            return EXIT_TIMEOUT, summary
        case_start = float(clock())
        brain_before = int(getattr(brain, "calls", 0) or 0) if brain is not None else None
        cancel_event = threading.Event()
        if case.get("cancel_before"):
            cancel_event.set()
        try:
            result = runtime.run_turn(
                principal,
                str(case["query"]),
                cancel_event=cancel_event,
                voice_output=True,
                session_key="ca05-smoke",
            )
        except Exception as exc:  # unerwarteter Laufzeitfehler, nie still weiterlaufen
            emit(f"ABBRUCH: unerwarteter Fehler in {case.get('name')}: {exc}")
            summary.append({"name": case.get("name"), "status": "failed", "errors": [str(exc)]})
            return EXIT_UNEXPECTED, summary
        if float(clock()) >= deadline:
            emit(f"ABBRUCH: 300-Sekunden-Limit erreicht (nach {case.get('name')}).")
            return EXIT_TIMEOUT, summary
        case_elapsed = round(float(clock()) - case_start, 3)
        prerequisite_error = case.get("prerequisite_on_error")
        if prerequisite_error and result.get("error_code") == prerequisite_error:
            emit(f"\nFALL: {case.get('name')}")
            emit(f"ANFRAGE: {case['query']}")
            emit(
                f"STATUS: blocked | ROUTE: {result.get('route')} | "
                f"INTENT: {result.get('intent')} | ERROR: {result.get('error_code')}"
            )
            emit(f"ERGEBNIS: BLOCKED - Vorbedingung fehlt ({prerequisite_error})")
            emit(f"DAUER: {case_elapsed:.3f}s")
            summary.append(
                {
                    "name": case.get("name"),
                    "status": "blocked",
                    "errors": [str(prerequisite_error)],
                    "duration_seconds": case_elapsed,
                }
            )
            blocked += 1
            continue
        errors = verify_result(
            case,
            result,
            brain=brain,
            brain_calls_before=brain_before,
        )
        states = " -> ".join(
            str(ev.get("state")) for ev in (result.get("presence_events") or []) if isinstance(ev, dict)
        )
        emit(f"\nFALL: {case.get('name')}")
        emit(f"ANFRAGE: {case['query']}")
        emit(
            f"STATUS: {result.get('status')} | ROUTE: {result.get('route')} | "
            f"INTENT: {result.get('intent')} | ERROR: {result.get('error_code')}"
        )
        emit(f"ANTWORT: {result.get('text')}")
        emit(f"SPOKEN: {result.get('spoken_text')}")
        emit(f"PRESENCE: {states}")
        emit(f"DAUER: {case_elapsed:.3f}s")
        if case.get("requires_brain_call"):
            opts = getattr(brain, "last_request_options", None)
            if isinstance(opts, dict):
                emit(f"MODELL-OPTIONEN: {json.dumps(opts, ensure_ascii=False, sort_keys=True)}")
        if errors:
            emit("ERGEBNIS: FEHLER - " + "; ".join(errors))
            code = EXIT_CANCEL if case.get("cancel_before") else EXIT_UNEXPECTED
            summary.append(
                {
                    "name": case.get("name"),
                    "status": "failed",
                    "errors": errors,
                    "duration_seconds": case_elapsed,
                }
            )
            return code, summary
        emit("ERGEBNIS: OK")
        summary.append(
            {"name": case.get("name"), "status": "passed", "errors": [], "duration_seconds": case_elapsed}
        )
    if blocked:
        return EXIT_BLOCKED, summary
    return EXIT_OK, summary


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="CA05-HF01 manueller Live-Smoke (max. 5 Minuten)")
    parser.add_argument("--confirm-live", action="store_true", help="Bestaetigt die ausdrueckliche Freigabe")
    parser.add_argument("--max-seconds", type=int, default=MAX_SECONDS_HARD, help="Zeitlimit, maximal 300 Sekunden")
    parser.add_argument("--gateway-port", type=int, default=19987, help="Lokaler Gateway-Port")
    args = parser.parse_args(argv)
    if not args.confirm_live:
        print("ABBRUCH: --confirm-live fehlt. Ausfuehrung nur mit ausdruecklicher Freigabe.")
        return EXIT_USAGE
    limit = validate_limits(args.max_seconds)
    if limit is None:
        print("ABBRUCH: --max-seconds muss zwischen 1 und 300 liegen.")
        return EXIT_USAGE
    gateway_token = os.environ.get("FERRUM_GATEWAY_TOKEN") or ""
    client = OllamaClient()
    ok, reason = check_prerequisites(client, MODEL_NAME, gateway_token=gateway_token)
    if not ok:
        print(f"ABBRUCH: Voraussetzung fehlt: {reason}")
        return EXIT_PREREQ

    now = datetime.now(timezone.utc)
    auth = TrustedPrincipalService()
    reg = build_default_registry(
        integrity_mode="development_unsigned",
        config=RegistryConfig(source_state="available", allow_test_telemetry_source=True),
    )
    activity = ActivitySink()
    audit = AuditLog(MemoryAuditBackend(max_records=500))
    engine = ActionEngine(
        registry=reg,
        policy=PolicyEngine(),
        snapshot_provider=_test_snapshot,
        activity_sink=activity,
        auth_service=auth,
        audit_log=audit,
    )
    # Kontextgroesse 4096 wird nur pro Anfrage (options.num_ctx) gesetzt.
    brain = OllamaLocalBrain(model=MODEL_NAME, timeout_ms=8000, client=client, num_ctx=CONTEXT_SIZE)
    runtime = LiveConversationRuntime(
        engine=engine,
        registry=reg,
        provider=brain,
        chat_handler=_gateway_chat_handler(args.gateway_port, gateway_token),
        activity_sink=activity,
        turn_budget_ms=25000,
        brain_timeout_ms=8000,
        auth_service=auth,
        inference_gate=InferenceGate(max_workers=1),
    )
    _secret, principal = auth.issue_credential(
        actor="owner-smoke",
        role="owner",
        session_id="ses_" + uuid.uuid4().hex[:16],
        device_id="local-desktop",
        ttl_seconds=600,
    )
    print("CA05-HF01 ISOLIERTE TESTUMGEBUNG - nur manueller Smoke, keine Produktionsdaten")
    print(SYNTHETIC_TELEMETRY_LABEL)
    print(
        f"Modell: {MODEL_NAME} (Loopback, echter Modellaufruf, kein Download), "
        f"num_ctx={CONTEXT_SIZE} pro Anfrage, Limit: {limit}s, Kaltstart-Grenze: {COLD_START_MAX_SECONDS}s"
    )
    print(
        "Thinking: think=false wird pro CA05-Brain-Anfrage explizit gesetzt "
        "(kein globaler Ollama-Eingriff); num_predict=128, num_ctx=4096 pro Anfrage."
    )

    hard_exit = {"fired": False}

    def _hard_timeout() -> None:
        hard_exit["fired"] = True
        print("\nABBRUCH: harte 300-Sekunden-Grenze ueberschritten (Watchdog).", flush=True)
        os._exit(EXIT_TIMEOUT)

    watchdog = threading.Timer(float(limit), _hard_timeout)
    watchdog.daemon = True
    watchdog.start()
    try:
        preloaded, preload_info = preload_model(client)
        if not preloaded:
            code = EXIT_PREREQ
            summary = [
                {
                    "name": "preload_model",
                    "status": "failed",
                    "errors": [str(preload_info.get("error") or "preload_failed")],
                    "duration_seconds": preload_info.get("elapsed_seconds"),
                }
            ]
        else:
            code, summary = run_smoke(
                runtime,
                principal,
                smoke_cases(),
                max_seconds=limit,
                brain=brain,
            )
    finally:
        watchdog.cancel()
    passed = sum(1 for item in summary if item.get("status") == "passed")
    blocked = sum(1 for item in summary if item.get("status") == "blocked")
    failed = sum(1 for item in summary if item.get("status") == "failed")
    print(
        f"\nGESAMT: {passed}/{len(smoke_cases())} Faelle bestanden, "
        f"{blocked} BLOCKED, {failed} FEHLER, Exit-Code {code}"
    )
    return code


if __name__ == "__main__":
    raise SystemExit(main())
