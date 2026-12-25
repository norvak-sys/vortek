#!/usr/bin/env python3
"""E01-A contract check.

Validates the FERRUM integration contract (ferrum.integration.v1) and its
test vectors with the Python standard library only. Exit code 0 = all pass.

Usage:
    python scripts/e01_contract_check.py
    python scripts/e01_contract_check.py --json
"""

from __future__ import annotations

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CONTRACT_PATH = ROOT / "contracts" / "ferrum.integration.v1.json"
VECTORS_PATH = ROOT / "contracts" / "test-vectors" / "v1_vectors.json"

REQUIRED_TYPES = {
    "assistant.state", "assistant.delta", "assistant.done", "assistant.error",
    "capabilities", "component.status", "telemetry.snapshot", "diagnostics", "error",
}
REQUIRED_STATES = {
    "idle", "listening", "thinking", "tool", "speaking", "approval", "success", "error", "offline",
}
REQUIRED_CONNECTION = {"connecting", "connected", "degraded", "disconnected", "demo", "offline"}
REQUIRED_COMPONENTS = {
    "ferrum-core", "ferrum-jarvis", "evolution-gateway", "evolution-ui",
    "system-bridge", "j04-wallpaper", "nexus", "airflow-control", "free-claude-code",
}
JARVIS_OPS = {"hello", "status", "capabilities", "telemetry", "mode", "ask", "cancel"}
JARVIS_EVENTS = {"start", "delta", "done", "error"}
STATES = {"valid", "invalid"}


class DuplicateKey(ValueError):
    pass


def _no_duplicates(pairs):
    out = {}
    for key, value in pairs:
        if key in out:
            raise DuplicateKey(f"duplicate JSON key: {key}")
        out[key] = value
    return out


def load_json(path: pathlib.Path):
    with path.open("r", encoding="utf-8") as handle:
        return json.load(handle, object_pairs_hook=_no_duplicates)


def check_envelope(value, contract) -> str | None:
    """Returns an error code (contract error enum) or None when valid."""
    if not isinstance(value, dict):
        return "invalid_request"
    required = contract["envelope"]["required"]
    for field in required:
        if field not in value:
            return "invalid_request"
    proto = value.get("proto")
    if not isinstance(proto, str) or proto != contract["proto"]:
        return "contract_unsupported"
    if value.get("type") not in contract["message_types"]:
        return "invalid_request"
    if not isinstance(value.get("id"), str) or not value["id"] or len(value["id"]) > 64:
        return "invalid_request"
    if not isinstance(value.get("ts"), int) or isinstance(value.get("ts"), bool):
        return "invalid_request"
    if value.get("source") not in contract["components"]:
        return "invalid_request"
    if not isinstance(value.get("data"), dict):
        return "invalid_request"
    return None


def check_telemetry(snapshot, contract) -> str | None:
    if not isinstance(snapshot, dict):
        return "invalid_request"
    if snapshot.get("schema") != contract["telemetry"]["schema"]:
        return "contract_unsupported"
    trust = snapshot.get("trust")
    if trust not in ("demo-synthetic", "jarvis-awareness", "j04sig2-signed"):
        return "invalid_request"
    live = snapshot.get("live")
    if not isinstance(live, bool):
        return "invalid_request"
    if live and trust == "demo-synthetic":
        return "invalid_request"
    if live and snapshot.get("source") == "ferrum-core-demo":
        return "invalid_request"
    if not isinstance(snapshot.get("observedAt"), int):
        return "invalid_request"
    stale_after = snapshot.get("staleAfterMs")
    if not isinstance(stale_after, int) or stale_after <= 0:
        return "invalid_request"
    if "seq" in snapshot and not isinstance(snapshot["seq"], int):
        return "invalid_request"
    if not isinstance(snapshot.get("values"), dict):
        return "invalid_request"
    if snapshot.get("values"):
        allowed = set(contract["telemetry"]["fields"])
        unknown = set(snapshot["values"]) - allowed
        if unknown:
            return "invalid_request"
    return None


def matches_subset(actual, expected) -> bool:
    """Checks that `expected` is a recursive subset of `actual`."""
    if isinstance(expected, dict):
        if not isinstance(actual, dict):
            return False
        return all(key in actual and matches_subset(actual[key], val) for key, val in expected.items())
    if isinstance(expected, list):
        if not isinstance(actual, list) or len(actual) != len(expected):
            return False
        return all(matches_subset(a, e) for a, e in zip(actual, expected))
    return actual == expected


def main() -> int:
    results: list[tuple[str, bool, str]] = []

    def add(name: str, passed: bool, detail: str = "") -> None:
        results.append((name, bool(passed), detail))

    try:
        contract = load_json(CONTRACT_PATH)
        vectors = load_json(VECTORS_PATH)
    except Exception as exc:  # noqa: BLE001 - CLI report
        print(f"FAIL  Dateien lesbar: {exc}")
        return 1

    add("contract: dateien vorhanden", CONTRACT_PATH.is_file() and VECTORS_PATH.is_file(),
        f"{CONTRACT_PATH.name}, {VECTORS_PATH.name}")
    add("contract: proto und Version", contract.get("proto") == "ferrum.integration.v1"
        and contract.get("contract_version") == vectors.get("contract_version"),
        f"{contract.get('proto')} · {contract.get('contract_version')}")

    types = contract.get("message_types", {})
    add("contract: Pflicht-Nachrichtentypen", REQUIRED_TYPES <= set(types),
        f"{len(types)} Typen")
    add("contract: Assistentenzustände", REQUIRED_STATES <= set(contract.get("assistant_states", [])),
        f"{len(contract.get('assistant_states', []))} Zustände")
    add("contract: Verbindungszustände", REQUIRED_CONNECTION <= set(contract.get("connection_states", [])),
        f"{len(contract.get('connection_states', []))} Zustände")
    components = contract.get("components", {})
    add("contract: Komponenten", REQUIRED_COMPONENTS <= set(components), f"{len(components)} Komponenten")
    labels = contract.get("state_labels", {})
    add("contract: Zustandslabels", set(contract.get("assistant_states", [])) <= set(labels), "")

    errors = contract.get("errors", {})
    bad_errors = [name for name, spec in errors.items()
                  if not isinstance(spec, dict)
                  or not isinstance(spec.get("http"), int)
                  or not isinstance(spec.get("retryable"), bool)
                  or spec.get("component") not in components]
    add("contract: Fehlertabelle vollständig", bool(errors) and not bad_errors,
        f"{len(errors)} Fehler" + (f", ungültig: {bad_errors}" if bad_errors else ""))

    jarvis = contract.get("jarvis_adapter", {})
    routes = jarvis.get("routes", {})
    code_map = jarvis.get("jarvis_code_map", {})
    route_paths = {spec.get("path") for spec in routes.values() if isinstance(spec, dict)}
    add("contract: JARVIS-Routen", {"status", "capabilities", "telemetry", "mode", "cancel", "ask"} <= set(routes),
        f"{len(routes)} Routen")
    add("contract: JARVIS-Code-Mapping", bool(code_map)
        and all(code in errors for code in code_map.values())
        and "bridge_unavailable" in code_map,
        f"{len(code_map)} Einträge")
    add("contract: JARVIS-Antworttypen gültig",
        all(isinstance(spec, dict) and (spec.get("response_type") in types
            if "response_type" in spec else bool(spec.get("stream_response_types")))
            for spec in routes.values()),
        "")
    add("contract: JARVIS-Streamtypen gültig",
        all(t in types for t in routes.get("ask", {}).get("stream_response_types", [])), "")

    envelope_fields = contract.get("envelope", {}).get("fields", {})
    add("contract: Envelope-Felder", set(envelope_fields) == set(contract.get("envelope", {}).get("required", [])),
        ", ".join(contract.get("envelope", {}).get("required", [])))
    add("contract: Telemetrie-Regeln", contract.get("telemetry", {}).get("schema") == "ferrum.telemetry.snapshot.v1"
        and bool(contract.get("telemetry", {}).get("rules")), "")
    awareness = contract.get("telemetry", {}).get("jarvis_awareness", {})
    raw_fields = awareness.get("raw_fields", [])
    canonical_map = awareness.get("canonical_map", {})
    telemetry_fields = contract.get("telemetry", {}).get("fields", {})
    awareness_states = awareness.get("states", {})
    add("contract: JARVIS-Telemetrie-Mapping",
        len(raw_fields) == 16
        and set(canonical_map) <= set(raw_fields)
        and set(canonical_map.values()) <= set(telemetry_fields)
        and {"fresh", "stale", "missing", "invalid"} <= set(awareness_states),
        f"{len(raw_fields)} Rohfelder, {len(canonical_map)} kanonische Zuordnungen")

    # ---- vectors
    vec_list = vectors.get("vectors", [])
    add("vectors: nicht leer", len(vec_list) >= 10, f"{len(vec_list)} Vektoren")
    seen_ids: set[str] = set()

    for vector in vec_list:
        vid = vector.get("id", "?")
        kind = vector.get("kind")
        if vid in seen_ids:
            add(f"vector {vid}: eindeutige ID", False, "doppelt")
        seen_ids.add(vid)

        if kind in ("envelope", "unsupported"):
            err = check_envelope(vector.get("value"), contract)
            if vector.get("valid"):
                add(f"vector {vid}", err is None, err or "gültig")
            else:
                expected = vector.get("expected_error")
                add(f"vector {vid}", err == expected, f"erwartet {expected}, erhalten {err}")
        elif kind == "telemetry":
            err = check_telemetry(vector.get("value"), contract)
            if vector.get("valid"):
                add(f"vector {vid}", err is None, err or "gültig")
            else:
                expected = vector.get("expected_error")
                add(f"vector {vid}", err == expected, f"erwartet {expected}, erhalten {err}")
        elif kind == "jarvis_http":
            req = vector.get("request", {})
            route = next((spec for spec in routes.values() if spec.get("path") == req.get("path")), None)
            route_ok = (route is not None and route.get("method") == req.get("method")
                        and req.get("path") in route_paths)
            exchange = vector.get("e01b_exchange", [])
            ids = [item.get("in", {}).get("id") for item in exchange]
            monotonic = all(isinstance(i, int) for i in ids) and ids == sorted(ids) and len(set(ids)) == len(ids)
            ops_ok = all(item.get("in", {}).get("op") in JARVIS_OPS for item in exchange)
            outs_ok = True
            line_ok = True
            for item in exchange:
                for out in item.get("out", []):
                    if out.get("event") not in JARVIS_EVENTS:
                        outs_ok = False
                    encoded = json.dumps(out, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
                    if len(encoded) > 4096:
                        line_ok = False
            expected = vector.get("expected", {})
            expect_type = expected.get("type", "events" if "events" in expected else "?")
            type_ok = expect_type == "events" or expect_type in types
            if "events" in expected:
                ev_types_ok = all(ev.get("type") in types for ev in expected["events"])
                ev_ok = ev_types_ok and all(ev.get("type") in routes.get("ask", {}).get("stream_response_types", [])
                                            for ev in expected["events"])
                data_ok = True
                for ev in expected["events"]:
                    data = ev.get("data", {})
                    if ev["type"] == "assistant.state" and data.get("state") not in contract["assistant_states"]:
                        data_ok = False
                    if ev["type"] == "assistant.error" and data.get("code") not in errors:
                        data_ok = False
            else:
                ev_ok = True
                if expect_type == "component.status":
                    data_ok = expected.get("data", {}).get("connection") in contract["connection_states"]
                elif expect_type == "capabilities":
                    data = expected.get("data", {})
                    data_ok = data.get("contract", contract["proto"]) == contract["proto"]
                    if "capabilities" in data:
                        known = set(contract.get("capabilities", {}).get(data.get("component", ""), []))
                        data_ok = data_ok and set(data["capabilities"]) <= known
                elif expect_type == "telemetry.snapshot":
                    data_ok = check_telemetry({**expected.get("data", {}), "values": {},
                                               "observedAt": 0, "staleAfterMs": 5000, "seq": 0}, contract) is None
                else:
                    data_ok = True
                if expect_type == "component.status":
                    data = expected.get("data", {})
                    data_ok = data_ok and data.get("component") in components
            add(f"vector {vid}",
                route_ok and monotonic and ops_ok and outs_ok and line_ok and type_ok and ev_ok and data_ok,
                f"route={req.get('method')} {req.get('path')} · Austausch={len(exchange)} · Typ={expect_type}")
        elif kind == "capabilities":
            expected = vector.get("expected", {})
            ok = expected.get("type") == "capabilities" and expected.get("data", {}).get("contract") == contract["proto"]
            add(f"vector {vid}", ok, str(expected.get("type")))
        else:
            add(f"vector {vid}", False, f"unbekannter kind: {kind}")

    # ---- capabilities cross-check
    caps = contract.get("capabilities", {})
    add("contract: Fähigkeiten bekannter Komponenten",
        all(comp in components for comp in caps), ", ".join(sorted(caps)))

    failed = [r for r in results if not r[1]]
    if "--json" in sys.argv:
        print(json.dumps({
            "ok": not failed,
            "total": len(results),
            "passed": len(results) - len(failed),
            "failed": len(failed),
            "results": [{"name": n, "passed": p, "detail": d} for n, p, d in results],
        }, ensure_ascii=False, indent=2))
    else:
        for name, passed, detail in results:
            print(f"{'PASS' if passed else 'FAIL'}  {name}" + (f"  [{detail}]" if detail else ""))
        print(f"\n{len(results) - len(failed)}/{len(results)} Prüfungen bestanden.")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
