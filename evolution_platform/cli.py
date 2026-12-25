"""CLI für die Operation-Evolution Platform Foundation (E06A).

Beispiele:
  python -m evolution_platform.cli validate-contracts
  python -m evolution_platform.cli status --gateway-port 19887
  python -m evolution_platform.cli conflicts --json
  python -m evolution_platform.cli resources --json
  python -m evolution_platform.cli unload-models
  python -m evolution_platform.cli restore-model --model qwen3:8b
  python -m evolution_platform.cli serve --port 19890 --gateway-port 19887
"""

from __future__ import annotations

import argparse
import json
import os
import signal
import sys
from pathlib import Path
from typing import Any

from .contracts import (
    CONTRACTS_DIR,
    compact_nexus_projection,
    load_json,
    validate_brand_config,
    validate_contract_type,
)
from .resource_coordinator import DEFAULT_GPU_MODEL, ResourceCoordinator
from .runtime_manager import UnifiedRuntimeManager
from .server import create_platform_server


def _print_json(data: Any) -> None:
    print(json.dumps(data, ensure_ascii=False, indent=2))


def cmd_validate_contracts(as_json: bool) -> int:
    examples_path = CONTRACTS_DIR / "examples.v1.json"
    brand_path = CONTRACTS_DIR / "brand.v1.json"
    tech_path = CONTRACTS_DIR / "technical-identity.v1.json"

    examples = load_json(examples_path)
    brand = load_json(brand_path)
    tech = load_json(tech_path)

    results: list[dict[str, Any]] = []
    failed = 0

    for case_name, obj in examples["valid_examples"].items():
        type_name = case_name.split("_", 1)[0]
        errs = validate_contract_type(type_name, obj)
        ok = len(errs) == 0
        if not ok:
            failed += 1
        results.append({"case": f"valid:{case_name}", "ok": ok, "errors": errs})

    for neg in examples["invalid_examples"]:
        errs = validate_contract_type(neg["type"], neg["data"])
        ok = neg["expected_error"] in errs
        if not ok:
            failed += 1
        results.append(
            {
                "case": f"invalid:{neg['name']}",
                "ok": ok,
                "expected": neg["expected_error"],
                "actual": errs,
            }
        )

    b_errs = validate_brand_config(brand)
    if b_errs:
        failed += 1
    results.append({"case": "manifest:brand.v1.json", "ok": len(b_errs) == 0, "errors": b_errs})

    # Kompakte Nexus-Budgetprüfung (< 1024 Bytes)
    compact = compact_nexus_projection(examples["valid_examples"]["SharedUIState"])
    compact_bytes = len(json.dumps(compact, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
    compact_ok = compact_bytes < 1024
    if not compact_ok:
        failed += 1
    results.append(
        {
            "case": "budget:shared_ui_compact_lt_1024",
            "ok": compact_ok,
            "bytes": compact_bytes,
        }
    )

    tech_ok = tech.get("schema") == "ecosystem.technical.v1" and "ports" in tech
    if not tech_ok:
        failed += 1
    results.append({"case": "manifest:technical-identity.v1.json", "ok": tech_ok})

    summary = {
        "ok": failed == 0,
        "total_checks": len(results),
        "failed_checks": failed,
        "results": results,
    }
    if as_json:
        _print_json(summary)
    else:
        print(f"[E06A Contracts] {len(results) - failed}/{len(results)} Prüfungen bestanden.")
        for r in results:
            mark = "OK" if r["ok"] else "FAIL"
            print(f"  [{mark}] {r['case']}")
    return 0 if failed == 0 else 1


def _build_runtime(args: argparse.Namespace) -> tuple[ResourceCoordinator, UnifiedRuntimeManager]:
    rc = ResourceCoordinator(default_gpu_model=getattr(args, "gpu_model", DEFAULT_GPU_MODEL))
    rt = UnifiedRuntimeManager(
        resource_coordinator=rc,
        gateway_port=getattr(args, "gateway_port", 19987),
        gateway_token=getattr(args, "gateway_token", None) or os.environ.get("FERRUM_GATEWAY_TOKEN"),
        voice_port=getattr(args, "voice_port", 9988),
        voice_token=getattr(args, "voice_token", None) or os.environ.get("FERRUM_VOICE_TOKEN"),
        platform_port=getattr(args, "port", 19890),
    )
    return rc, rt


def cmd_status(args: argparse.Namespace) -> int:
    _, rt = _build_runtime(args)
    snap = rt.inspect_system()
    if args.json:
        _print_json(snap)
        return 0
    print(f"=== Platform Foundation Status ({snap['proto']} v{snap['platform_version']}) ===")
    for c in snap["components"]:
        port_s = f":{c['port']}" if c.get("port") else ""
        pid_s = f" pid={c['pid']}" if c.get("pid") else ""
        print(
            f"  - {c['component_id']:<18} mode={c['mode']:<8} health={c['health']:<8} {port_s:<6}{pid_s} | {c.get('detail', '')}"
        )
    res = snap["resources"]
    gpu = res["gpu"]
    ram = res["ram"]
    print(
        f"  Ressourcen: CPU={res['cpu_pct']}% | RAM={ram.get('used_mb')}/{ram.get('total_mb')} MB ({ram.get('load_pct')}%) | "
        f"GPU={gpu.get('name')} VRAM={gpu.get('vram_used_mb')}/{gpu.get('vram_total_mb')} MB | "
        f"Ollama geladen={len(res['ollama']['loaded_models'])} ({res['ollama']['ai_vram_mb']} MB KI-VRAM)"
    )
    print(f"  Konflikte: {snap['conflict_count']}")
    for conf in snap["conflicts"]:
        print(f"    [{conf['severity'].upper()}] {conf['code']}: {conf['message']}")
    return 0


def cmd_conflicts(args: argparse.Namespace) -> int:
    _, rt = _build_runtime(args)
    snap = rt.inspect_system()
    out = {"conflict_count": snap["conflict_count"], "conflicts": snap["conflicts"]}
    if args.json:
        _print_json(out)
    else:
        if not snap["conflicts"]:
            print("Keine Laufzeitkonflikte erkannt.")
        for conf in snap["conflicts"]:
            print(f"[{conf['severity'].upper()}] {conf['code']}: {conf['message']} -> {conf['remediation']}")
    return 0 if snap["conflict_count"] == 0 else 2


def cmd_resources(args: argparse.Namespace) -> int:
    rc, rt = _build_runtime(args)
    ports = rt._port_probe()
    fcc_up = any(p["port"] == 8082 and p["listening"] for p in ports)
    snap = rc.snapshot(fcc_reachable=fcc_up)
    _print_json(snap)
    return 0


def cmd_unload_models(args: argparse.Namespace) -> int:
    rc, _ = _build_runtime(args)
    res = rc.unload_local_models()
    _print_json(res)
    return 0 if res["ok"] else 1


def cmd_restore_model(args: argparse.Namespace) -> int:
    rc, _ = _build_runtime(args)
    res = rc.restore_local_model(args.model)
    _print_json(res)
    return 0 if res["ok"] else 1


def cmd_serve(args: argparse.Namespace) -> int:
    token = args.token or os.environ.get("EVOLUTION_PLATFORM_TOKEN")
    gw_token = args.gateway_token or os.environ.get("FERRUM_GATEWAY_TOKEN")
    voice_token = args.voice_token or os.environ.get("FERRUM_VOICE_TOKEN")
    server, actual_token = create_platform_server(
        port=args.port,
        auth_token=token,
        gateway_port=args.gateway_port,
        gateway_token=gw_token,
        voice_port=args.voice_port,
        voice_token=voice_token,
        voice_channel_token=args.voice_channel_token or os.environ.get("NORVAK_VOICE_CHANNEL_TOKEN"),
        voice_events_url=args.voice_events_url,
        identity_mode=args.identity_mode,
    )
    consumer = server.state_store.voice_event_consumer
    if consumer is not None:
        consumer.start()  # nur wenn --voice-events-url ausdruecklich gesetzt wurde

    if args.token_file:
        Path(args.token_file).write_text(actual_token, encoding="utf-8")

    def _handle_sig(_signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt()

    signal.signal(signal.SIGINT, _handle_sig)
    if hasattr(signal, "SIGBREAK"):  # Windows: geordnetes Ende durch den Runtime-Supervisor
        signal.signal(signal.SIGBREAK, _handle_sig)
    if hasattr(signal, "SIGTERM"):
        signal.signal(signal.SIGTERM, _handle_sig)

    print(
        f"[PlatformRuntime] http://127.0.0.1:{args.port}/client/ "
        f"(Gateway=:{args.gateway_port}, Voice=:{args.voice_port})",
        flush=True,
    )
    try:
        server.serve_forever(poll_interval=0.5)
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="evolution-platform")
    sub = parser.add_subparsers(dest="command", required=True)

    p_val = sub.add_parser("validate-contracts", help="Prüft alle 11 Platform-Contract-v1-Typen & Invarianten")
    p_val.add_argument("--json", action="store_true")

    for name, help_txt in (
        ("status", "Zeigt Unified Runtime Status, Komponenten, Ports, Ressourcen & Konflikte"),
        ("conflicts", "Prüft gezielt auf die 7 bekannten Betriebskonflikte"),
        ("resources", "Zeigt Resource Coordinator Snapshot (CPU, RAM, VRAM, Modelle, Leases, Budgets)"),
    ):
        p = sub.add_parser(name, help=help_txt)
        p.add_argument("--gateway-port", type=int, default=19987)
        p.add_argument("--gateway-token", type=str, default=None)
        p.add_argument("--voice-port", type=int, default=9988)
        p.add_argument("--voice-token", type=str, default=None)
        p.add_argument("--port", type=int, default=19890)
        p.add_argument("--gpu-model", type=str, default=DEFAULT_GPU_MODEL)
        p.add_argument("--json", action="store_true")

    p_un = sub.add_parser("unload-models", help="Entlädt alle geladenen Ollama-Modelle (keep_alive=0)")
    p_un.add_argument("--gpu-model", type=str, default=DEFAULT_GPU_MODEL)

    p_re = sub.add_parser("restore-model", help="Lädt ein lokales GPU-Modell über ResourceLease wieder nach")
    p_re.add_argument("--model", type=str, default=DEFAULT_GPU_MODEL)
    p_re.add_argument("--gpu-model", type=str, default=DEFAULT_GPU_MODEL)

    p_srv = sub.add_parser("serve", help="Startet den gehärteten Loopback-Platform-Server inkl. Multi-Device-Client")
    p_srv.add_argument("--port", type=int, default=19890)
    p_srv.add_argument("--token", type=str, default=None)
    p_srv.add_argument("--token-file", type=str, default=None)
    p_srv.add_argument("--gateway-port", type=int, default=19987)
    p_srv.add_argument("--gateway-token", type=str, default=None)
    p_srv.add_argument("--voice-channel-token", type=str, default=None, help="Dediziertes Token fuer /v1/jarvis/ask (Voice-Kanal); sonst env NORVAK_VOICE_CHANNEL_TOKEN")
    p_srv.add_argument("--voice-events-url", type=str, default=None, help="Opt-in: Voice-SSE (z. B. http://127.0.0.1:8788/v1/voice/events); Auth mit --voice-token/FERRUM_VOICE_TOKEN")
    p_srv.add_argument("--voice-port", type=int, default=9988)
    p_srv.add_argument("--voice-token", type=str, default=None)
    p_srv.add_argument("--identity-mode", choices=("legacy", "strict"), default=None,
                       help="CA07-G1-C; sonst env NORVAK_IDENTITY_MODE, Standard legacy")

    args = parser.parse_args(argv)
    if args.command == "validate-contracts":
        return cmd_validate_contracts(args.json)
    if args.command == "status":
        return cmd_status(args)
    if args.command == "conflicts":
        return cmd_conflicts(args)
    if args.command == "resources":
        return cmd_resources(args)
    if args.command == "unload-models":
        return cmd_unload_models(args)
    if args.command == "restore-model":
        return cmd_restore_model(args)
    if args.command == "serve":
        return cmd_serve(args)
    return 1


if __name__ == "__main__":
    sys.exit(main())
