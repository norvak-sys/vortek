mod brain_ui;
use std::{
    env,
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
};

use ferrum_gateway::{
    build_router,
    keys::{self},
    usage::UsageTracker,
    Config, ProviderSpec,
};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ferrum-gateway: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("key") {
        return run_key(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("usage") {
        return run_usage(&args[1..]);
    }
    if let Some(first) = args.first() {
        if first != "--config" && first != "--help" && first != "-h" {
            return Err(input_error(format!(
                "unknown argument: {first} (try --help)"
            )));
        }
    }
    run_server(args)
}

fn run_server(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut config_path = PathBuf::from("config/ferrum-gateway.example.toml");
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                index += 1;
                let value = args.get(index).ok_or_else(|| {
                    input_error("--config needs a path")
                })?;
                config_path = PathBuf::from(value);
            }
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            other => return Err(input_error(format!("unknown argument: {other}"))),
        }
        index += 1;
    }

    let mut config = Config::load(&config_path)?;
    // Session consent for speech: only from the starting shell, never stored.
    config.voice_routing.consent_at_start = env::var("VORTEK_VOICE_ALLOW_CLOUD_CONTEXT")
        .is_ok_and(|value| value.trim() == "1");
    if config.has_mock_provider() {
        println!("Mock-Betrieb aktiv: Mock-Provider antworten ohne Anbieterschlüssel.");
    }
    let nvidia: Vec<String> = config
        .providers
        .iter()
        .filter_map(|provider| match provider {
            ProviderSpec::NvidiaNim { name, model, .. } => Some(format!("{name} ({model})")),
            _ => None,
        })
        .collect();
    if !nvidia.is_empty() {
        println!(
            "Online-Provider NVIDIA NIM aktiv: {}. Externe Inferenz nur über diese Provider; kein automatischer Cloud-Fallback.",
            nvidia.join(", ")
        );
    }
    let missing = config.missing_key_providers();
    if !missing.is_empty() {
        println!(
            "WARNUNG: Kein Schlüssel hinterlegt für: {}. Diese Provider werden übersprungen.",
            missing.join(", ")
        );
        println!(
            "Hinweis: Schlüssel verdeckt hinterlegen mit: ferrum-gateway key set <provider-name>"
        );
    }
    println!("Standardmodell: {}", config.default_model());
    if let Some(usage_file) = &config.usage_file {
        println!("Nutzungszähler: {}", usage_file.display());
    }
    let address: SocketAddr = format!("{}:{}", config.bind, config.port).parse()?;

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();
    let app = if let Ok(entry) = env::var("FERRUM_BRAIN_ENTRY") {
        brain_ui::attach(build_router(config.clone())?, &config, entry)?
    } else {
        build_router(config)?
    };
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(address).await?;
        println!("ferrum-gateway listening on http://{address}");
        println!("token required: Authorization: Bearer <FERRUM_GATEWAY_TOKEN>");
        println!(
            "health: curl -H \"Authorization: Bearer $FERRUM_GATEWAY_TOKEN\" http://{address}/health"
        );
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}

/// Make sure the German prompts and summaries of the key CLI display as UTF-8
/// in Windows consoles (cmd, Windows PowerShell 5.1, PowerShell 7) instead of
/// being interpreted with a legacy code page such as CP850. Output that is
/// already redirected stays UTF-8 (the PowerShell owner scripts set their
/// console output encoding accordingly).
#[cfg(windows)]
fn enable_utf8_console_for_key_cli() {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() && !std::io::stderr().is_terminal() {
        return;
    }
    unsafe extern "system" {
        fn SetConsoleOutputCP(code_page: u32) -> i32;
    }
    // SAFETY: SetConsoleOutputCP only changes the output code page of the
    // console attached to this process; 65001 is UTF-8.
    unsafe {
        SetConsoleOutputCP(65001);
    }
}

#[cfg(not(windows))]
fn enable_utf8_console_for_key_cli() {}

fn run_key(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    enable_utf8_console_for_key_cli();
    let Some(command) = args.first().map(String::as_str) else {
        return Err(input_error(
            "usage: ferrum-gateway key set <name> | key list | key remove <name>",
        ));
    };
    let store = keys::system_store()?;
    match command {
        "set" => {
            if args.len() != 2 {
                return Err(input_error(
                    "usage: ferrum-gateway key set <name> (the key is read hidden from the console, never as an argument)",
                ));
            }
            let name = args[1].trim();
            keys::validate_name(name)?;
            let secret = read_secret(name)?;
            validate_secret(&secret)?;
            store.set(name, secret.as_str())?;
            println!(
                "Schlüssel für {name} gespeichert ({}). {}",
                store.backend_name(),
                describe_secret(name, &secret)
            );
        }
        "list" => {
            if args.len() != 1 {
                return Err(input_error("usage: ferrum-gateway key list"));
            }
            let entries = store.list()?;
            if entries.is_empty() {
                println!("Keine Schlüssel hinterlegt ({}).", store.backend_name());
            } else {
                for entry in entries {
                    println!("{}\t****{}", entry.name, entry.last_four);
                }
            }
        }
        "remove" => {
            if args.len() != 2 {
                return Err(input_error("usage: ferrum-gateway key remove <name>"));
            }
            let name = args[1].trim();
            keys::validate_name(name)?;
            let removed = store.remove(name)?;
            if removed {
                println!("Schlüssel für {name} entfernt.");
            } else {
                println!("Kein Schlüssel für {name} hinterlegt.");
            }
        }
        other => {
            return Err(input_error(format!(
                "unknown key command: {other} (use set, list or remove)"
            )))
        }
    }
    Ok(())
}

/// Read a provider key hidden from an interactive console (twice, for
/// confirmation), or from piped stdin for scripted setup. The key is never
/// accepted as a CLI argument and is never echoed, logged, put into shell
/// history or stored in the environment by this tool.
fn read_secret(name: &str) -> Result<String, Box<dyn std::error::Error>> {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        let first = rpassword::prompt_password(format!(
            "Anbieterschlüssel für {name} (wird nicht angezeigt): "
        ))?;
        let second = rpassword::prompt_password(format!(
            "Anbieterschlüssel für {name} erneut eingeben (Bestätigung, wird nicht angezeigt): "
        ))?;
        if first != second {
            return Err(input_error(
                "the secret confirmation does not match; nothing was stored",
            ));
        }
        Ok(first)
    } else {
        let mut line = String::new();
        stdin.read_line(&mut line)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

/// Reject empty, whitespace-containing, control-character or implausibly
/// short/long secrets without echoing the value.
fn validate_secret(secret: &str) -> Result<(), Box<dyn std::error::Error>> {
    if secret.trim().is_empty() {
        return Err(input_error("the secret must not be empty"));
    }
    if secret
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(input_error(
            "the secret must not contain whitespace or control characters",
        ));
    }
    let length = secret.chars().count();
    if length < 8 {
        return Err(input_error("the secret is too short (minimum 8 characters)"));
    }
    if length > 1024 {
        return Err(input_error("the secret is too long (maximum 1024 characters)"));
    }
    Ok(())
}

/// Print only a non-secret validation summary (length and prefix shape).
fn describe_secret(name: &str, secret: &str) -> String {
    let length = secret.chars().count();
    let mut summary = format!("Länge: {length} Zeichen; keine Leer- oder Steuerzeichen");
    if name.contains("nvidia") {
        if secret.starts_with("nvapi-") {
            summary.push_str("; Format: nvapi--Präfix erkannt");
        } else {
            summary.push_str("; Format: kein nvapi--Präfix (gespeichert, bitte prüfen)");
        }
    }
    summary
}

fn run_usage(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut path = keys::default_usage_file();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--usage-file" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| input_error("--usage-file needs a path"))?;
                path = PathBuf::from(value);
            }
            "--help" | "-h" => {
                println!(
                    "Usage: ferrum-gateway usage [--usage-file <path>]\n\n\
                     Shows today's request and estimated token counters per model.\n\
                     Default file: ~/.ferrum/usage.json (or FERRUM_RUNTIME_DIR)."
                );
                return Ok(());
            }
            other => {
                return Err(input_error(format!(
                    "unknown argument for usage: {other}"
                )))
            }
        }
        index += 1;
    }

    let tracker = UsageTracker::new(Some(path.clone()), u64::MAX, u64::MAX);
    let snapshot = tracker.snapshot();
    println!("Datum: {} (UTC)", snapshot.date);
    println!("Datei: {}", path.display());
    if snapshot.models.is_empty() {
        println!("Keine Anfragen heute.");
        return Ok(());
    }
    println!(
        "{:<28} {:>10} {:>14} {:>16} {:>14}",
        "Modell", "Anfragen", "Prompt-Token", "Antwort-Token", "Token gesamt"
    );
    let mut requests = 0u64;
    let mut prompt = 0u64;
    let mut completion = 0u64;
    let mut total = 0u64;
    for (model, usage) in &snapshot.models {
        requests = requests.saturating_add(usage.requests);
        prompt = prompt.saturating_add(usage.prompt_tokens);
        completion = completion.saturating_add(usage.completion_tokens);
        total = total.saturating_add(usage.total_tokens);
        println!(
            "{:<28} {:>10} {:>14} {:>16} {:>14}",
            model,
            usage.requests,
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens
        );
    }
    println!(
        "{:<28} {:>10} {:>14} {:>16} {:>14}",
        "Gesamt", requests, prompt, completion, total
    );
    Ok(())
}

fn print_help() {
    println!(
        "ferrum-gateway\n\nUsage:\n  ferrum-gateway [--config <path>]\n  \
         ferrum-gateway key set <name>\n  ferrum-gateway key list\n  \
         ferrum-gateway key remove <name>\n  \
         ferrum-gateway usage [--usage-file <path>]\n\n\
         key set reads the provider key hidden from the console twice for\n\
         confirmation (or once from piped stdin for scripted setup). The secret\n\
         is never accepted as an argument, never echoed, never enters shell\n\
         history and is never logged. Only a non-secret summary (length/prefix\n\
         shape) is printed. On Windows it is stored in the Windows Credential\n\
         Manager (user-bound, DPAPI-protected); on Linux in ~/.ferrum/keys.json\n\
         with mode 0600 (base64 values, never plaintext). Run key set again to\n\
         update a key; key remove <name> deletes it.\n\n\
         Environment:\n  FERRUM_GATEWAY_TOKEN   required bearer token\n  \
         FERRUM_KEY_STORE=file  use ~/.ferrum/keys.json instead of the OS key store\n  \
         FERRUM_GATEWAY_BIND    must stay 127.0.0.1\n  \
         FERRUM_GATEWAY_PORT    optional port override\n  \
         FERRUM_GATEWAY_DAILY_TOKEN_LIMIT    daily token limit per model\n  \
         FERRUM_GATEWAY_DAILY_REQUEST_LIMIT  daily request limit per model\n  \
         FERRUM_GATEWAY_REQUEST_BUDGET_MS    total budget per request\n  \
         FERRUM_GATEWAY_USAGE_FILE           override usage counter file\n  \
         FERRUM_JARVIS_BIN                   path to ferrum-jarvis.exe (enables JARVIS adapter)\n  \
         FERRUM_JARVIS_ENABLED=0|1           override JARVIS adapter switch\n  \
         FERRUM_JARVIS_PERSONAL=1            pass --personal to JARVIS"
    );
}

fn input_error(message: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message.into(),
    ))
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
