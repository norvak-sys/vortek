//! `rtdi-probe` – diagnostic and integration prototype for VORTEK RTDI-02.
//!
//! Commands:
//!   snapshot [--allow-capture] [--max-elements N] [--max-depth N] [--include-offscreen] [--metrics]
//!   watch    [--seconds N] [--min-ms N] [--max-ms N] [--max-elements N] [--allow-capture] [--metrics]
//!   capture  --allow-capture
//!   context  [--budget N] [--stale-ms N] [--metrics]
//!   ask      --question "..." [--budget N]
//!   act      --action invoke|set-value [--name N | --automation-id ID] [--value V]
//!            --allow-process NAME [--dry-run | --confirm] [--abort-hotkey SPEC] [--metrics]
//!   serve    --port N [--hwnd N] [--budget N] [--stale-ms N] [--enable-actions]
//!            [--allow-process NAME]... [--max-connections N]
//!   demo-interaction
//!   policy
//!
//! Writes structured JSON lines to stdout. Never stores screenshots, never sends data.
//! State-changing actions require an explicit process allowlist and `--confirm`.

use std::io::Write;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rtdi_perception::action::{
    ActionKind, ActionPolicy, ActionRequest, BlockReason, CancelToken,
};
use rtdi_perception::adapter::{AdapterConfig, AdapterServer, SCHEMA_ADAPTER_LISTEN};
use rtdi_perception::cognitive::IsolatedCognitiveAdapter;
use rtdi_perception::hotkey::HotkeySpec;
use rtdi_perception::monitors::{monitor_for_rect, validate_monitors};
use rtdi_perception::context::{build_context, ContextPolicy};
use rtdi_perception::platform::{
    capture_window_once, execute_action, execute_action_default, find_visible_windows_for_pid,
    foreground_handle, foreground_window, init_dpi_awareness, last_input_tick, list_monitors,
    monitor_for_window, process_metrics, take_foreground_event_count, wait_for_foreground_event,
    ForegroundWatcher, UiaSession,
};
use rtdi_perception::{
    AdaptiveScheduler, CaptureInfo, PerceptionPolicy, PerceptionSnapshot, PolicyLimits, Trigger,
    UiRef, SCHEMA_SNAPSHOT,
};

const SCHEMA_SESSION: &str = "vortek.rtdi.session.v1";
const SCHEMA_METRICS: &str = "vortek.rtdi.metrics.v1";
const SCHEMA_DEMO: &str = "vortek.rtdi.demo.v1";

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn emit<T: serde::Serialize>(value: &T) {
    match serde_json::to_string(value) {
        Ok(line) => {
            println!("{line}");
            let _ = std::io::stdout().flush();
        }
        Err(err) => eprintln!("serialize_error: {err}"),
    }
}

fn usage() -> ! {
    eprintln!(
        "rtdi-probe {}\n\
         \n\
         Commands:\n\
         \x20 snapshot [--allow-capture] [--max-elements N] [--max-depth N] [--include-offscreen] [--metrics]\n\
         \x20 watch    [--seconds N] [--min-ms N] [--max-ms N] [--max-elements N] [--allow-capture] [--metrics]\n\
         \x20 capture  --allow-capture\n\
         \x20 context  [--budget N] [--stale-ms N] [--metrics]\n\
         \x20 ask      --question \"...\" [--budget N]\n\
         \x20 act      --action invoke|set-value [--hwnd N] [--name N | --automation-id ID | --role R]\n\
         \x20          [--value V] --allow-process NAME [--dry-run | --confirm]\n\
         \x20          [--abort-hotkey SPEC] [--metrics]\n\
         \x20 serve    --port N [--hwnd N] [--budget N] [--stale-ms N] [--enable-actions]\n\
         \x20          [--allow-process NAME]... [--max-connections N]\n\
         \x20          (loopback JSONL adapter; token from RTDI_ADAPTER_TOKEN)\n\
         \x20 demo-interaction\n\
         \x20 policy\n\
         \n\
         Capture is disabled unless --allow-capture is given. Frames are never stored.\n\
         Actions are denied by default and need --allow-process plus --confirm.",
        env!("CARGO_PKG_VERSION")
    );
    std::process::exit(64);
}

#[derive(Default)]
struct Options {
    command: String,
    allow_capture: bool,
    metrics: bool,
    include_offscreen: bool,
    max_elements: Option<u32>,
    max_depth: Option<u8>,
    seconds: u64,
    min_ms: u64,
    max_ms: u64,
    budget: Option<u32>,
    stale_ms: Option<u64>,
    question: Option<String>,
    action: Option<String>,
    element_name: Option<String>,
    element_role: Option<String>,
    automation_id: Option<String>,
    window_hwnd: Option<u64>,
    value: Option<String>,
    allow_processes: Vec<String>,
    dry_run: bool,
    confirm: bool,
    abort_hotkey: Option<String>,
    port: Option<u16>,
    enable_actions: bool,
    max_connections: Option<u64>,
}

impl Options {
    fn parse() -> Result<Self, String> {
        let mut args = std::env::args().skip(1);
        let command = args.next().unwrap_or_else(|| "snapshot".into());
        if command == "--help" || command == "-h" || command == "help" {
            usage();
        }
        if command == "--version" || command == "-V" {
            println!("rtdi-probe {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        let mut opts = Options {
            command,
            seconds: 10,
            min_ms: 750,
            max_ms: 5000,
            ..Default::default()
        };
        let mut iter = args.peekable();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--allow-capture" => opts.allow_capture = true,
                "--metrics" => opts.metrics = true,
                "--include-offscreen" => opts.include_offscreen = true,
                "--dry-run" => opts.dry_run = true,
                "--confirm" => opts.confirm = true,
                "--max-elements" => opts.max_elements = Some(next_num(&mut iter, "--max-elements")?),
                "--max-depth" => opts.max_depth = Some(next_num(&mut iter, "--max-depth")?),
                "--seconds" => opts.seconds = next_num(&mut iter, "--seconds")?,
                "--min-ms" => opts.min_ms = next_num(&mut iter, "--min-ms")?,
                "--max-ms" => opts.max_ms = next_num(&mut iter, "--max-ms")?,
                "--budget" => opts.budget = Some(next_num(&mut iter, "--budget")?),
                "--stale-ms" => opts.stale_ms = Some(next_num(&mut iter, "--stale-ms")?),
                "--question" => opts.question = Some(next_str(&mut iter, "--question")?),
                "--action" => opts.action = Some(next_str(&mut iter, "--action")?),
                "--name" => opts.element_name = Some(next_str(&mut iter, "--name")?),
                "--role" => opts.element_role = Some(next_str(&mut iter, "--role")?),
                "--hwnd" => opts.window_hwnd = Some(next_num(&mut iter, "--hwnd")?),
                "--automation-id" => opts.automation_id = Some(next_str(&mut iter, "--automation-id")?),
                "--value" => opts.value = Some(next_str(&mut iter, "--value")?),
                "--allow-process" => opts
                    .allow_processes
                    .push(next_str(&mut iter, "--allow-process")?),
                "--abort-hotkey" => opts.abort_hotkey = Some(next_str(&mut iter, "--abort-hotkey")?),
                "--port" => opts.port = Some(next_num(&mut iter, "--port")?),
                "--enable-actions" => opts.enable_actions = true,
                "--max-connections" => {
                    opts.max_connections = Some(next_num(&mut iter, "--max-connections")?)
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(opts)
    }

    fn perception_policy(&self) -> PerceptionPolicy {
        let defaults = PerceptionPolicy::default();
        PerceptionPolicy {
            max_elements: self.max_elements.unwrap_or(defaults.max_elements),
            max_depth: self.max_depth.unwrap_or(defaults.max_depth),
            include_offscreen: self.include_offscreen,
            redact_passwords: true,
            capture: rtdi_perception::CapturePolicy {
                enabled: self.allow_capture,
                persist_frames: false,
            },
        }
    }

    fn context_policy(&self) -> ContextPolicy {
        let defaults = ContextPolicy::default();
        ContextPolicy {
            budget_elements: self.budget.unwrap_or(defaults.budget_elements),
            stale_after_ms: self.stale_ms.unwrap_or(defaults.stale_after_ms),
            local_only: true,
        }
    }
}

fn next_str<I: Iterator<Item = String>>(
    iter: &mut std::iter::Peekable<I>,
    flag: &str,
) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn next_num<T: std::str::FromStr, I: Iterator<Item = String>>(
    iter: &mut std::iter::Peekable<I>,
    flag: &str,
) -> Result<T, String> {
    let value = next_str(iter, flag)?;
    value
        .parse::<T>()
        .map_err(|_| format!("{flag} has invalid value: {value}"))
}

fn build_snapshot(
    session: &UiaSession,
    policy: &PerceptionPolicy,
    seq: u64,
    trigger: Trigger,
    capture_wanted: bool,
) -> PerceptionSnapshot {
    let started = Instant::now();
    let mut warnings = Vec::new();
    let (foreground, ui, elements, uia_warnings) = session.snapshot(policy);
    warnings.extend(uia_warnings);

    let capture: Option<CaptureInfo> = if capture_wanted && policy.capture.enabled {
        match foreground.as_ref() {
            Some(fg) => match capture_window_once(fg.hwnd, true) {
                Ok(info) => Some(info),
                Err(err) => {
                    warnings.push(format!("capture: {err}"));
                    None
                }
            },
            None => {
                warnings.push("capture: no_foreground_window".into());
                None
            }
        }
    } else {
        None
    };

    let mut snapshot = PerceptionSnapshot {
        schema: SCHEMA_SNAPSHOT.to_string(),
        seq,
        captured_at_unix_ms: now_unix_ms(),
        trigger: trigger.as_str().to_string(),
        phase: if capture.is_some() {
            "semantic+pixel".to_string()
        } else {
            "semantic".to_string()
        },
        elapsed_ms: started.elapsed().as_millis() as u64,
        policy: *policy,
        foreground,
        ui,
        elements,
        capture,
        semantic_digest: String::new(),
        warnings,
        ready_for_vision: true,
    };
    snapshot.refresh_digest();
    if let Err(err) = snapshot.validate() {
        snapshot
            .warnings
            .push(format!("contract_validation_failed: {err}"));
        snapshot.ready_for_vision = false;
    }
    snapshot
}

fn emit_metrics() {
    emit(&serde_json::json!({
        "schema": SCHEMA_METRICS,
        "scope": "probe_process",
        "metrics": process_metrics(),
        "gpu_measured": false,
        "note": "GPU values are not measured: RTDI-02 does not run GPU load tests."
    }));
}

/// Snapshot the requested window (or the foreground window) for context/action commands.
fn foreground_context(
    session: &UiaSession,
    opts: &Options,
    seq: u64,
    trigger: Trigger,
) -> Result<PerceptionSnapshot, String> {
    let policy = opts.perception_policy();
    rtdi_perception::policy::validate(&policy, &PolicyLimits::default())
        .map_err(|e| e.to_string())?;
    if let Some(hwnd) = opts.window_hwnd {
        let started = Instant::now();
        let (foreground, ui, elements, warnings) = session.snapshot_window(hwnd, &policy);
        let mut snapshot = PerceptionSnapshot {
            schema: SCHEMA_SNAPSHOT.to_string(),
            seq,
            captured_at_unix_ms: now_unix_ms(),
            trigger: trigger.as_str().to_string(),
            phase: "semantic".to_string(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            policy,
            foreground,
            ui,
            elements,
            capture: None,
            semantic_digest: String::new(),
            warnings,
            ready_for_vision: true,
        };
        snapshot.refresh_digest();
        if let Err(err) = snapshot.validate() {
            snapshot
                .warnings
                .push(format!("contract_validation_failed: {err}"));
            snapshot.ready_for_vision = false;
        }
        return Ok(snapshot);
    }
    Ok(build_snapshot(session, &policy, seq, trigger, false))
}

fn make_context(
    snapshot: &PerceptionSnapshot,
    opts: &Options,
    previous: Option<&PerceptionSnapshot>,
) -> rtdi_perception::DesktopContext {
    let hwnd = snapshot.foreground.as_ref().map(|f| f.hwnd).unwrap_or(0);
    let monitors = list_monitors();
    let monitor = if hwnd != 0 {
        monitor_for_window(hwnd).or_else(|| {
            snapshot
                .foreground
                .as_ref()
                .and_then(|f| f.bounds)
                .and_then(|b| monitor_for_rect(b, &monitors))
        })
    } else {
        monitors.iter().find(|m| m.primary).cloned()
    };
    let mut context = build_context(
        snapshot,
        monitors,
        monitor,
        &opts.context_policy(),
        now_unix_ms(),
        previous,
    );
    if let Err(err) = validate_monitors(&context.monitors) {
        context
            .warnings
            .push(format!("monitor_topology_invalid: {err}"));
    }
    context
}

fn run_snapshot(opts: &Options) -> Result<(), String> {
    let policy = opts.perception_policy();
    rtdi_perception::policy::validate(&policy, &PolicyLimits::default())
        .map_err(|e| e.to_string())?;
    let session = UiaSession::new()?;
    let snapshot = build_snapshot(&session, &policy, 1, Trigger::Manual, opts.allow_capture);
    emit(&snapshot);
    if opts.metrics {
        emit_metrics();
    }
    Ok(())
}

fn run_capture(opts: &Options) -> Result<(), String> {
    if !opts.allow_capture {
        return Err("capture_disabled: pass --allow-capture to opt in".into());
    }
    let hwnd = foreground_handle();
    let info = capture_window_once(hwnd, true)?;
    emit(&serde_json::json!({
        "schema": "vortek.rtdi.capture.v1",
        "capture": info,
    }));
    Ok(())
}

fn run_watch(opts: &Options) -> Result<(), String> {
    let policy = opts.perception_policy();
    rtdi_perception::policy::validate(&policy, &PolicyLimits::default())
        .map_err(|e| e.to_string())?;
    let session = UiaSession::new()?;
    let mut scheduler = AdaptiveScheduler::new(opts.min_ms, opts.max_ms);
    let started = Instant::now();
    let deadline = started + Duration::from_secs(opts.seconds);

    let mut seq = 0u64;
    let mut snapshots_emitted = 0u64;
    let mut idle_verifications = 0u64;
    let mut uia_skips = 0u64;

    let (watcher, hook_available) = match ForegroundWatcher::new() {
        Ok(watcher) => (Some(watcher), true),
        Err(err) => {
            eprintln!("foreground_hook_unavailable: {err}; using polling fallback");
            (None, false)
        }
    };

    let mut events_seen = take_foreground_event_count();
    seq += 1;
    let first = build_snapshot(&session, &policy, seq, Trigger::Startup, opts.allow_capture);
    let mut last_hwnd = first.foreground.as_ref().map(|f| f.hwnd).unwrap_or(0);
    let mut last_digest = first.semantic_digest.clone();
    let first_ctx = make_context(&first, opts, None);
    emit(&first);
    let _ = first_ctx;
    snapshots_emitted += 1;

    while Instant::now() < deadline {
        let remaining_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
        if remaining_ms == 0 {
            break;
        }
        let delay = scheduler.next_delay_ms().min(remaining_ms);
        let new_events = wait_for_foreground_event(delay, events_seen);
        let event_arrived = new_events != events_seen;
        events_seen = new_events;

        if event_arrived {
            seq += 1;
            let snap = build_snapshot(&session, &policy, seq, Trigger::ForegroundChanged, false);
            let changed = snap.semantic_digest != last_digest;
            last_digest = snap.semantic_digest.clone();
            last_hwnd = snap.foreground.as_ref().map(|f| f.hwnd).unwrap_or(0);
            scheduler.observe(changed);
            emit(&snap);
            snapshots_emitted += 1;
            continue;
        }

        if Instant::now() >= deadline {
            break;
        }
        idle_verifications += 1;
        let current_hwnd = foreground_handle();
        if current_hwnd != last_hwnd {
            seq += 1;
            let snap = build_snapshot(&session, &policy, seq, Trigger::ForegroundChanged, false);
            let changed = snap.semantic_digest != last_digest;
            last_digest = snap.semantic_digest.clone();
            last_hwnd = snap.foreground.as_ref().map(|f| f.hwnd).unwrap_or(0);
            scheduler.observe(changed);
            emit(&snap);
            snapshots_emitted += 1;
        } else {
            uia_skips += 1;
            scheduler.observe(false);
        }
    }
    drop(watcher);

    emit(&serde_json::json!({
        "schema": SCHEMA_SESSION,
        "mode": if hook_available { "event_driven" } else { "polling_fallback" },
        "snapshots": snapshots_emitted,
        "idle_verifications": idle_verifications,
        "uia_skips_while_static": uia_skips,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "final_backoff_ms": scheduler.next_delay_ms(),
        "foreground_name": foreground_window().and_then(|f| f.process_name),
    }));
    if opts.metrics {
        emit_metrics();
    }
    Ok(())
}

fn run_context(opts: &Options) -> Result<(), String> {
    let policy = opts.context_policy();
    if policy.budget_elements == 0 || policy.budget_elements > rtdi_perception::context::MAX_BUDGET_ELEMENTS {
        return Err(format!(
            "--budget must be 1..={}",
            rtdi_perception::context::MAX_BUDGET_ELEMENTS
        ));
    }
    let session = UiaSession::new()?;
    let snapshot = foreground_context(&session, opts, 1, Trigger::Manual)?;
    let context = make_context(&snapshot, opts, None);
    context.validate()?;
    emit(&context);
    if opts.metrics {
        emit_metrics();
    }
    Ok(())
}

fn run_ask(opts: &Options) -> Result<(), String> {
    let question = opts
        .question
        .clone()
        .ok_or_else(|| "--question is required".to_string())?;
    let session = UiaSession::new()?;
    let snapshot = foreground_context(&session, opts, 1, Trigger::Manual)?;
    let context = make_context(&snapshot, opts, None);
    context.validate()?;
    let budget = 1800usize;
    let response = IsolatedCognitiveAdapter::answer(&question, &context, budget);
    emit(&response);
    Ok(())
}

fn find_by_selector(
    elements: &[rtdi_perception::UiElement],
    name: Option<&str>,
    automation_id: Option<&str>,
) -> Result<rtdi_perception::UiElement, String> {
    find_by_selector_role(elements, name, automation_id, None)
}

fn find_by_selector_role(
    elements: &[rtdi_perception::UiElement],
    name: Option<&str>,
    automation_id: Option<&str>,
    role: Option<&str>,
) -> Result<rtdi_perception::UiElement, String> {
    let mut candidates: Vec<&rtdi_perception::UiElement> = elements
        .iter()
        .filter(|e| {
            name.map(|n| e.name == n).unwrap_or(true)
                && role.map(|r| e.role == r).unwrap_or(true)
                && automation_id
                    .map(|id| e.automation_id.as_deref() == Some(id))
                    .unwrap_or(true)
        })
        .collect();
    if candidates.is_empty() {
        return Err("element_not_found".into());
    }
    if candidates.len() > 1 {
        // Prefer the first enabled, non-password candidate only when unique by role+name.
        let interactive: Vec<&rtdi_perception::UiElement> = candidates
            .iter()
            .copied()
            .filter(|e| !e.is_password)
            .collect();
        if interactive.len() == 1 {
            candidates = interactive;
        } else {
            return Err(format!(
                "element_ambiguous: {} matches",
                candidates.len()
            ));
        }
    }
    Ok(candidates[0].clone())
}

fn run_act(opts: &Options) -> Result<(), String> {
    let action_name = opts
        .action
        .clone()
        .ok_or_else(|| "--action invoke|set-value is required".to_string())?;
    let action = ActionKind::parse(&action_name).ok_or_else(|| "unsupported --action".to_string())?;
    if opts.element_name.is_none() && opts.automation_id.is_none() && opts.element_role.is_none() {
        return Err("--name, --automation-id or --role is required".into());
    }
    let session = UiaSession::new()?;
    let snapshot = foreground_context(&session, opts, 1, Trigger::Manual)?;
    let fg = snapshot
        .foreground
        .clone()
        .ok_or_else(|| "no_foreground_window".to_string())?;
    let element = find_by_selector_role(
        &snapshot.elements,
        opts.element_name.as_deref(),
        opts.automation_id.as_deref(),
        opts.element_role.as_deref(),
    )?;
    let target = UiRef::from_element(&fg, &element);
    let mut policy = ActionPolicy::default();
    policy.allowed_processes = opts.allow_processes.clone();
    let request = ActionRequest::new(
        target,
        action,
        opts.value.clone(),
        opts.dry_run || !opts.confirm,
        opts.confirm,
    );
    let token = CancelToken::new();
    let hotkey_handle = match opts.abort_hotkey.as_deref() {
        Some(spec_text) => {
            let spec = HotkeySpec::parse(spec_text).map_err(|e| e.to_string())?;
            Some(register_hotkey_with_token(&spec, token.clone())?)
        }
        None => None,
    };
    let result = execute_action_default(&session, &request, &policy, &token);
    if let Some(handle) = hotkey_handle {
        handle.shutdown();
    }
    emit(&result);
    if opts.metrics {
        emit_metrics();
    }
    Ok(())
}

#[cfg(windows)]
fn register_hotkey_with_token(
    spec: &HotkeySpec,
    token: CancelToken,
) -> Result<rtdi_perception::platform::HotkeyHandle, String> {
    rtdi_perception::platform::register_abort_hotkey(spec, token)
}

#[cfg(not(windows))]
fn register_hotkey_with_token(
    _spec: &HotkeySpec,
    _token: CancelToken,
) -> Result<(), String> {
    Err("abort hotkey is only available on Windows".into())
}

fn run_serve(opts: &Options) -> Result<(), String> {
    let port = opts
        .port
        .ok_or_else(|| "serve needs --port N (0 picks a free port)".to_string())?;
    if opts.budget == Some(0)
        || opts
            .budget
            .map(|b| b > rtdi_perception::context::MAX_BUDGET_ELEMENTS)
            .unwrap_or(false)
    {
        return Err(format!(
            "--budget must be 1..={}",
            rtdi_perception::context::MAX_BUDGET_ELEMENTS
        ));
    }
    let token = std::env::var("RTDI_ADAPTER_TOKEN")
        .map_err(|_| "RTDI_ADAPTER_TOKEN environment variable is required".to_string())?;
    let mut policy = ActionPolicy::default();
    policy.allowed_processes = opts.allow_processes.clone();
    let config = AdapterConfig::new(token, opts.enable_actions, policy);
    #[cfg(not(windows))]
    {
        let _ = (opts, config);
        return Err("adapter serve is only available on Windows".into());
    }
    #[cfg(windows)]
    {
        let backend = rtdi_perception::platform::WinDesktopBackend::new(opts.window_hwnd);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let server = AdapterServer::bind(addr, config, Box::new(backend))?;
        emit(&serde_json::json!({
            "schema": SCHEMA_ADAPTER_LISTEN,
            "addr": server.local_addr()?.to_string(),
            "local_only": true,
            "read_only": !opts.enable_actions,
            "allowlist_processes": opts.allow_processes,
        }));
        server.serve(opts.max_connections)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Controlled interaction demo against rtdi-testapp.exe only.
// ---------------------------------------------------------------------------

fn run_demo_interaction(opts: &Options) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("current_exe: {e}"))?
        .parent()
        .ok_or_else(|| "no exe dir".to_string())?
        .join("rtdi-testapp.exe");
    if !exe.exists() {
        return Err(format!(
            "rtdi-testapp.exe not found next to rtdi-probe.exe ({})",
            exe.display()
        ));
    }
    let mut child = std::process::Command::new(&exe)
        .spawn()
        .map_err(|e| format!("spawn testapp: {e}"))?;
    let pid = child.id();

    // Wait for the controlled test window.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut hwnd = 0u64;
    while Instant::now() < deadline {
        let mut windows = find_visible_windows_for_pid(pid);
        if let Some(found) = windows.pop() {
            hwnd = found;
            break;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    if hwnd == 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("testapp window did not appear".into());
    }

    let result = demo_steps(&mut child, pid, hwnd, opts);

    // Cleanup: terminate the controlled test app and wait for it.
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn demo_steps(
    child: &mut std::process::Child,
    pid: u32,
    hwnd: u64,
    opts: &Options,
) -> Result<(), String> {
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut check = |step: &str, ok: bool, detail: serde_json::Value| {
        if ok {
            passed += 1;
        } else {
            failed += 1;
        }
        emit(&serde_json::json!({
            "schema": "vortek.rtdi.demo-step.v1",
            "step": step,
            "ok": ok,
            "detail": detail,
        }));
    };

    let session = UiaSession::new()?;
    let sem_policy = PerceptionPolicy {
        max_elements: 200,
        max_depth: 12,
        include_offscreen: false,
        redact_passwords: true,
        capture: Default::default(),
    };
    let started = Instant::now();
    let (fg, ui, elements, warnings) = session.snapshot_window(hwnd, &sem_policy);
    let fg = fg.ok_or_else(|| "testapp window info missing".to_string())?;
    let mut snapshot = PerceptionSnapshot {
        schema: SCHEMA_SNAPSHOT.to_string(),
        seq: 1,
        captured_at_unix_ms: now_unix_ms(),
        trigger: "manual".into(),
        phase: "semantic".into(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        policy: sem_policy,
        foreground: Some(fg.clone()),
        ui,
        elements,
        capture: None,
        semantic_digest: String::new(),
        warnings,
        ready_for_vision: true,
    };
    snapshot.refresh_digest();
    snapshot.validate()?;

    // 1. Semantic snapshot and password redaction.
    let has_button = snapshot.elements.iter().any(|e| e.name == "Aktion ausführen" && e.role == "Button");
    let pw_elements: Vec<_> = snapshot.elements.iter().filter(|e| e.is_password).collect();
    check(
        "semantic_snapshot",
        has_button && !pw_elements.is_empty() && pw_elements.iter().all(|e| e.name == "<redacted>"),
        serde_json::json!({
            "elements": snapshot.elements.len(),
            "password_elements": pw_elements.len(),
            "password_names_redacted": pw_elements.iter().all(|e| e.name == "<redacted>"),
        }),
    );

    // 2. Bounded desktop context and isolated adapter.
    let ctx_policy = ContextPolicy { budget_elements: 12, ..ContextPolicy::default() };
    let monitors = list_monitors();
    let monitor = monitor_for_window(hwnd);
    let context = build_context(
        &snapshot,
        monitors,
        monitor,
        &ctx_policy,
        now_unix_ms(),
        None,
    );
    context.validate()?;
    let context_ok = context.selected.len() <= 12
        && context.selected.iter().all(|c| !c.reference.name.contains("Passwort") || c.reference.name == "<redacted>")
        && context.monitor.is_some();
    check(
        "desktop_context",
        context_ok,
        serde_json::json!({
            "selected": context.selected.len(),
            "total": context.summary.total_elements,
            "freshness": context.freshness,
            "monitors": context.monitors.len(),
            "monitor": context.monitor.as_ref().map(|m| m.device.clone()),
            "dpi": context.monitor.as_ref().map(|m| m.dpi),
            "scale_percent": context.monitor.as_ref().map(|m| m.scale_percent),
        }),
    );

    let response = IsolatedCognitiveAdapter::answer("Welche Schaltflächen hat das Fenster?", &context, 1800);
    check(
        "isolated_adapter",
        response.answered && response.answer.contains("Aktion ausführen") && !response.cloud_used,
        serde_json::json!({
            "answer": response.answer,
            "bytes_used": response.packet.bytes_used,
            "bytes_budget": response.packet.bytes_budget,
            "omitted_elements": response.packet.omitted_elements,
            "cloud_used": response.cloud_used,
        }),
    );

    // 3. Build references from the snapshot.
    let button = find_by_selector(&snapshot.elements, Some("Aktion ausführen"), None)?;
    let button_ref = UiRef::from_element(&fg, &button);
    let edit = snapshot
        .elements
        .iter()
        .find(|e| e.role == "Edit" && !e.is_password && e.enabled)
        .cloned()
        .ok_or_else(|| "editable test field not found".to_string())?;
    let edit_ref = UiRef::from_element(&fg, &edit);
    let password_el = snapshot
        .elements
        .iter()
        .find(|e| e.is_password)
        .cloned()
        .ok_or_else(|| "password test field not found".to_string())?;
    let password_ref = UiRef::from_element(&fg, &password_el);
    let disabled = snapshot
        .elements
        .iter()
        .find(|e| e.name == "Deaktiviert")
        .cloned()
        .ok_or_else(|| "disabled test button not found".to_string())?;
    let disabled_ref = UiRef::from_element(&fg, &disabled);

    let mut policy = ActionPolicy::default();
    policy.allowed_processes = vec!["rtdi-testapp.exe".into()];
    let token = CancelToken::new();

    // 4. Dry-run validates the target but changes nothing.
    let dry_req = ActionRequest::new(button_ref.clone(), ActionKind::Invoke, None, true, false);
    let dry = execute_action_default(&session, &dry_req, &policy, &token);
    let counter_after_dry = snapshot.elements.iter().find(|e| e.name.starts_with("Zähler:")).map(|e| e.name.clone());
    let live_counter = {
        let (_, _, els, _) = session.snapshot_window(hwnd, &sem_policy);
        els.iter().find(|e| e.name.starts_with("Zähler:")).map(|e| e.name.clone())
    };
    check(
        "dry_run_invoke",
        dry.status == "dry_run" && !dry.verification.verified && live_counter == counter_after_dry,
        serde_json::json!({
            "status": dry.status,
            "block_reason": dry.block_reason,
            "counter_after": live_counter,
        }),
    );

    // 5. Unconfirmed invoke is blocked by policy.
    let unconfirmed = ActionRequest::new(button_ref.clone(), ActionKind::Invoke, None, false, false);
    let blocked = execute_action_default(&session, &unconfirmed, &policy, &token);
    check(
        "confirmation_required",
        blocked.status == "blocked" && blocked.block_reason.as_deref() == Some("confirmation_required"),
        serde_json::json!({ "status": blocked.status, "block_reason": blocked.block_reason }),
    );

    // 6. Confirmed invoke executes and is verified by a semantic change.
    let confirmed = ActionRequest::new(button_ref.clone(), ActionKind::Invoke, None, false, true);
    let executed = execute_action_default(&session, &confirmed, &policy, &token);
    check(
        "confirmed_invoke_verified",
        executed.status == "executed" && executed.verification.verified,
        serde_json::json!({
            "status": executed.status,
            "block_reason": executed.block_reason,
            "verification": executed.verification,
            "elapsed_ms": executed.elapsed_ms,
        }),
    );

    // 7. SetValue: unconfirmed blocked, confirmed executed and read back.
    let set_unconfirmed = ActionRequest::new(edit_ref.clone(), ActionKind::SetValue, Some("RTDI-02 Test".into()), false, false);
    let set_blocked = execute_action_default(&session, &set_unconfirmed, &policy, &token);
    check(
        "set_value_needs_confirmation",
        set_blocked.status == "blocked" && set_blocked.block_reason.as_deref() == Some("confirmation_required"),
        serde_json::json!({ "status": set_blocked.status, "block_reason": set_blocked.block_reason }),
    );
    let set_confirmed = ActionRequest::new(edit_ref.clone(), ActionKind::SetValue, Some("RTDI-02 Test".into()), false, true);
    let set_executed = execute_action_default(&session, &set_confirmed, &policy, &token);
    check(
        "set_value_verified",
        set_executed.status == "executed" && set_executed.verification.verified,
        serde_json::json!({
            "status": set_executed.status,
            "verification": set_executed.verification,
            "elapsed_ms": set_executed.elapsed_ms,
        }),
    );

    // 8. Password field is blocked even when confirmed.
    let pw_req = ActionRequest::new(password_ref, ActionKind::SetValue, Some("x".into()), false, true);
    let pw_blocked = execute_action_default(&session, &pw_req, &policy, &token);
    check(
        "password_field_blocked",
        pw_blocked.status == "blocked" && pw_blocked.block_reason.as_deref() == Some("sensitive_element"),
        serde_json::json!({ "status": pw_blocked.status, "block_reason": pw_blocked.block_reason }),
    );

    // 9. Disabled control is blocked.
    let disabled_req = ActionRequest::new(disabled_ref, ActionKind::Invoke, None, false, true);
    let disabled_blocked = execute_action_default(&session, &disabled_req, &policy, &token);
    check(
        "disabled_element_blocked",
        disabled_blocked.status == "blocked" && disabled_blocked.block_reason.as_deref() == Some("element_disabled"),
        serde_json::json!({ "status": disabled_blocked.status, "block_reason": disabled_blocked.block_reason }),
    );

    // 10. Process allowlist: empty allowlist denies.
    let deny_all = ActionPolicy::default();
    let denied = execute_action_default(&session, &confirmed, &deny_all, &token);
    check(
        "process_not_allowed",
        denied.status == "blocked" && denied.block_reason.as_deref() == Some("process_not_allowed"),
        serde_json::json!({ "status": denied.status, "block_reason": denied.block_reason }),
    );

    // 11. Pre-cancelled token aborts immediately.
    let cancelled_token = CancelToken::new();
    cancelled_token.cancel();
    let cancelled = execute_action_default(&session, &confirmed, &policy, &cancelled_token);
    check(
        "cancellation",
        cancelled.status == "cancelled" && cancelled.block_reason.as_deref() == Some("cancelled"),
        serde_json::json!({ "status": cancelled.status, "block_reason": cancelled.block_reason }),
    );

    // 12. User priority: physical input after baseline aborts before execution.
    let ticks = std::sync::atomic::AtomicU32::new(100);
    let changed_tick = || {
        // First call = baseline, second call = simulated user input.
        ticks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    };
    let pre_invoke_counter = {
        let (_, _, els, _) = session.snapshot_window(hwnd, &sem_policy);
        els.iter().find(|e| e.name.starts_with("Zähler:")).map(|e| e.name.clone())
    };
    let user_takeover = execute_action(&session, &confirmed, &policy, &token, &changed_tick);
    let post_invoke_counter = {
        let (_, _, els, _) = session.snapshot_window(hwnd, &sem_policy);
        els.iter().find(|e| e.name.starts_with("Zähler:")).map(|e| e.name.clone())
    };
    check(
        "user_priority_abort",
        user_takeover.status == "blocked"
            && user_takeover.block_reason.as_deref() == Some("user_took_over")
            && user_takeover.user_priority
            && pre_invoke_counter == post_invoke_counter,
        serde_json::json!({
            "status": user_takeover.status,
            "block_reason": user_takeover.block_reason,
            "user_priority": user_takeover.user_priority,
            "counter_unchanged": pre_invoke_counter == post_invoke_counter,
        }),
    );

    // 13. Stale reference after the target window closes.
    let _ = child.kill();
    let _ = child.wait();
    std::thread::sleep(Duration::from_millis(150));
    let stale = execute_action_default(&session, &confirmed, &policy, &token);
    check(
        "stale_reference_after_close",
        stale.status == "blocked"
            && matches!(stale.block_reason.as_deref(), Some("window_gone") | Some("uia_unavailable") | Some("element_gone")),
        serde_json::json!({ "status": stale.status, "block_reason": stale.block_reason, "pid": pid }),
    );

    let all_ok = failed == 0;
    emit(&serde_json::json!({
        "schema": SCHEMA_DEMO,
        "target": "rtdi-testapp.exe (controlled test application)",
        "pid": pid,
        "steps_passed": passed,
        "steps_failed": failed,
        "all_passed": all_ok,
        "duration_ms": started.elapsed().as_millis() as u64,
    }));
    if opts.metrics {
        emit_metrics();
    }
    if all_ok {
        Ok(())
    } else {
        Err(format!("{failed} demo step(s) failed"))
    }
}

fn main() {
    init_dpi_awareness();
    let opts = match Options::parse() {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("argument_error: {err}");
            std::process::exit(64);
        }
    };
    let result = match opts.command.as_str() {
        "snapshot" => run_snapshot(&opts),
        "watch" => run_watch(&opts),
        "capture" => run_capture(&opts),
        "context" => run_context(&opts),
        "ask" => run_ask(&opts),
        "act" => run_act(&opts),
        "serve" => run_serve(&opts),
        "demo-interaction" => run_demo_interaction(&opts),
        "policy" => {
            emit(&serde_json::json!({
                "perception": PerceptionPolicy::default(),
                "context": ContextPolicy::default(),
                "action": ActionPolicy::default(),
                "capture_default": "disabled",
                "note": "Actions are denied unless the process is allowlisted and the request is confirmed."
            }));
            Ok(())
        }
        other => Err(format!("unknown command: {other}")),
    };
    if let Err(err) = result {
        eprintln!("rtdi_probe_error: {err}");
        std::process::exit(2);
    }
    let _ = last_input_tick;
    let _ = BlockReason::ProcessNotAllowed;
}
