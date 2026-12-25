# rtdi-perception (RTDI-01 / RTDI-02)

VORTEK desktop intelligence foundation: read-only UI Automation snapshots of a
window, event-driven adaptive sampling, selective desktop context for cognitive
consumers, explicit opt-in single-frame Windows Graphics Capture metadata and
controlled semantic UI actions with fail-closed policy.

```text
rtdi-probe snapshot [--allow-capture] [--max-elements N] [--max-depth N] [--include-offscreen] [--metrics]
rtdi-probe watch    [--seconds N] [--min-ms N] [--max-ms N] [--max-elements N] [--allow-capture] [--metrics]
rtdi-probe capture  --allow-capture
rtdi-probe context  [--hwnd N] [--budget N] [--stale-ms N] [--metrics]
rtdi-probe ask      --question "..." [--hwnd N] [--budget N]
rtdi-probe act      --action invoke|set-value [--hwnd N] [--name N | --automation-id ID | --role R]
                    [--value V] --allow-process NAME [--dry-run | --confirm]
                    [--abort-hotkey "ctrl+alt+shift+f12"] [--metrics]
rtdi-probe serve    --port N [--hwnd N] [--budget N] [--stale-ms N]
                    [--enable-actions --allow-process NAME]... [--max-connections N]
rtdi-probe demo-interaction
rtdi-probe policy
```

Rules:

- Capture is off unless `--allow-capture` is passed. Frames are never stored.
- Desktop context is local-only (`cloud_allowed=false`), bounded by element budget
  and byte budget, and excludes password and off-screen elements.
- Monitor topology and DPI scaling (per-monitor-v2) are collected by the Windows
  backend; pure geometry/validation lives in `monitors` and is tested with mock
  multi-monitor/mixed-DPI layouts.
- Actions (`invoke`, `set_value`) are denied unless the target process is in the
  explicit allowlist. Without `--confirm` the CLI runs a dry-run; state changes
  need `--confirm`. Password, disabled, off-screen, stale or ambiguous targets
  are blocked. Physical user input, a cancelled token or a registered abort
  hotkey aborts before execution.
- Invoke is verified at element level: the pre/post snapshots are diffed by
  stable identity and semantic content (name/enabled/offscreen), ignoring
  layout, index and focus. The result names the changed elements (no password
  elements). SetValue is verified by exact value read-back.
- `serve` runs a loopback-only JSONL adapter (`127.0.0.1`) for a local cognitive
  runtime. Token from environment `RTDI_ADAPTER_TOKEN` (at least 16 characters).
  Read-only by default (`ping`, `context`, `ask`, `resolve`); `act` is refused with
  `action_not_allowed` unless `--enable-actions` and a non-empty `--allow-process`
  allowlist are given. Requests/responses are `vortek.rtdi.adapter-request.v1`,
  `vortek.rtdi.adapter-reply.v1`, `vortek.rtdi.adapter-error.v1`.
- `resolve` (`params: {"ui_ref": {...}}`) revalidates a `vortek.rtdi.ui-ref.v1`
  reference against a fresh UI Automation tree walk of the referenced window and
  returns `vortek.rtdi.reference-check.v1` (`valid`, optional `reason` such as
  `window_gone`, `element_gone`, `element_changed`, `element_disabled`,
  `sensitive_element`). A closed window is reported as `no_foreground`, never as
  a stale window descriptor.
- RTDI-03 cognitive-runtime bridge: `evolution_platform/vortek/desktop.py`
  (VORTEK development branch `freebuff/rtdi-03`) uses `context` and `resolve` on
  demand and `act` only with explicit user approval; see
  `Research/RTDI-03/INTEGRATION.md`.
- `--abort-hotkey` registers a global Win32 hotkey only when requested (at least
  two modifiers, e.g. `ctrl+alt+shift+f12`); when it fires, the action's
  CancelToken is cancelled and the registration is removed afterwards.
- No click, type, focus or other desktop action exists outside the controlled
  test application demo, the explicitly allowlisted `act` call and the adapter
  with `--enable-actions`.

Build and test (offline, local Cargo cache):

```text
cd rtdi
cargo test --offline          # unit + regression + monitors + hotkey + adapter + live testapp e2e
cargo build --offline --release --bins
```

Contracts: `vortek.rtdi.snapshot.v1`, `vortek.rtdi.capture.v1`,
`vortek.rtdi.desktop-context.v1`, `vortek.rtdi.ui-ref.v1`,
`vortek.rtdi.context-packet.v1`, `vortek.rtdi.adapter-response.v1`,
`vortek.rtdi.action-request.v1`, `vortek.rtdi.action-result.v1`,
`vortek.rtdi.vision-request.v1`, `vortek.rtdi.session.v1`, `vortek.rtdi.metrics.v1`,
`vortek.rtdi.adapter-listen.v1`, `vortek.rtdi.adapter-request.v1`,
`vortek.rtdi.adapter-reply.v1`, `vortek.rtdi.adapter-error.v1`,
`vortek.rtdi.reference-check.v1`.

Reports: `Research/RTDI-01/RTDI_01_REPORT.md`, `Research/RTDI-02/RTDI_02_REPORT.md`
(outside this repo).
