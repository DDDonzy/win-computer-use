use serde_json::json;
use std::path::PathBuf;
use win_computer_use::capabilities::{init_dpi_awareness, try_switch_to_default_desktop};
use win_computer_use::config::{MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, RuntimeConfig};
use win_computer_use::mcp::{LiveMcpBackend, McpServer};

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Run(RuntimeConfig),
    PrintConfig(String),
    PreviewOverlay(u64),
    Help,
    Version,
}

fn usage_text() -> &'static str {
    concat!(
        "win-computer-use ",
        env!("CARGO_PKG_VERSION"),
        "\n\nUSAGE:\n  win-computer-use [OPTIONS]\n\nOPTIONS:\n",
        "  --read-only               Reject side-effecting desktop actions\n",
        "  --no-foreground           Reject Tier 3 foreground focus/takeover actions\n",
        "  --no-screen-fallback      Disable screen_bitblt capture fallback\n",
        "  --max-turn-ms <MS>        Clamp per-turn compute cap (100..=300000, default 2000)\n",
        "  --export-dir <PATH>       Allow explicit PNG exports inside <PATH> (repeatable)\n",
        "  --print-config [CLIENT]   Print ready-to-use MCP config (generic|claude|codex|cursor|vscode|omp)\n",
        "  --preview-overlay [SECS]  Display the desktop status overlay banner live (default 3s per state)\n",
        "  -h, --help                Print help information and exit 0\n",
        "  -V, --version             Print version information and exit 0\n"
    )
}

fn render_client_config(client: &str, exe_path: &str) -> Result<String, String> {
    match client.to_ascii_lowercase().as_str() {
        "generic" | "claude" | "claude-desktop" | "claude-code" | "cursor" | "windsurf"
        | "gemini" | "omp" => {
            let cfg = json!({
                "mcpServers": {
                    "win-computer-use": {
                        "command": exe_path,
                        "args": []
                    }
                }
            });
            Ok(serde_json::to_string_pretty(&cfg).unwrap_or_default())
        }
        "vscode" => {
            let cfg = json!({
                "servers": {
                    "win-computer-use": {
                        "type": "stdio",
                        "command": exe_path,
                        "args": []
                    }
                }
            });
            Ok(serde_json::to_string_pretty(&cfg).unwrap_or_default())
        }
        "codex" => {
            let escaped = exe_path.replace('\\', "\\\\");
            Ok(format!(
                "[mcp_servers.win-computer-use]\ncommand = \"{escaped}\"\nargs = []"
            ))
        }
        other => Err(format!(
            "Unknown client '{other}' for --print-config (expected generic|claude|codex|cursor|vscode|omp)"
        )),
    }
}

fn parse_cli_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cfg = RuntimeConfig::default();
    let mut iter = args.into_iter().map(|s| s.as_ref().to_string()).peekable();
    // Skip argv[0]
    let _ = iter.next();

    while let Some(arg) = iter.next() {
        if arg == "--help" || arg == "-h" {
            return Ok(CliAction::Help);
        }
        if arg == "--version" || arg == "-V" {
            return Ok(CliAction::Version);
        }
        if arg == "--print-config" {
            let client = match iter.peek() {
                Some(next) if !next.starts_with('-') => iter.next().unwrap(),
                _ => "generic".to_string(),
            };
            return Ok(CliAction::PrintConfig(client));
        }
        if let Some(val) = arg.strip_prefix("--print-config=") {
            if val.trim().is_empty() {
                return Err("--print-config client cannot be empty".to_string());
            }
            return Ok(CliAction::PrintConfig(val.to_string()));
        }
        if arg == "--preview-overlay" {
            let secs = match iter.peek() {
                Some(next) if !next.starts_with('-') => {
                    let raw = iter.next().unwrap();
                    raw.parse::<u64>()
                        .map_err(|_| format!("Invalid integer for --preview-overlay: '{raw}'"))?
                }
                _ => 3,
            };
            return Ok(CliAction::PreviewOverlay(secs.clamp(1, 15)));
        }
        if let Some(val) = arg.strip_prefix("--preview-overlay=") {
            let secs = val
                .parse::<u64>()
                .map_err(|_| format!("Invalid integer for --preview-overlay: '{val}'"))?;
            return Ok(CliAction::PreviewOverlay(secs.clamp(1, 15)));
        }
        if arg == "--read-only" {
            cfg.read_only = true;
            continue;
        }
        if arg == "--no-foreground" {
            cfg.no_foreground = true;
            continue;
        }
        if arg == "--no-screen-fallback" {
            cfg.allow_screen_fallback = false;
            continue;
        }
        if arg == "--max-turn-ms" {
            let val = iter
                .next()
                .ok_or_else(|| "Missing value for --max-turn-ms".to_string())?;
            let parsed = val
                .parse::<u64>()
                .map_err(|_| format!("Invalid integer for --max-turn-ms: '{val}'"))?;
            cfg.max_turn_ms = parsed.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
            continue;
        }
        if let Some(val) = arg.strip_prefix("--max-turn-ms=") {
            let parsed = val
                .parse::<u64>()
                .map_err(|_| format!("Invalid integer for --max-turn-ms: '{val}'"))?;
            cfg.max_turn_ms = parsed.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
            continue;
        }
        if arg == "--export-dir" {
            let val = iter
                .next()
                .ok_or_else(|| "Missing path for --export-dir".to_string())?;
            if val.trim().is_empty() {
                return Err("--export-dir path cannot be empty".to_string());
            }
            cfg.export_dirs.push(PathBuf::from(val));
            continue;
        }
        if let Some(val) = arg.strip_prefix("--export-dir=") {
            if val.trim().is_empty() {
                return Err("--export-dir path cannot be empty".to_string());
            }
            cfg.export_dirs.push(PathBuf::from(val));
            continue;
        }
        return Err(format!("Unknown CLI argument: '{arg}'"));
    }

    Ok(CliAction::Run(cfg))
}

fn main() {
    let config = match parse_cli_args(std::env::args()) {
        Ok(CliAction::Help) => {
            println!("{}", usage_text());
            return;
        }
        Ok(CliAction::Version) => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return;
        }
        Ok(CliAction::PrintConfig(client)) => {
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "win-computer-use.exe".to_string());
            match render_client_config(&client, &exe) {
                Ok(text) => {
                    println!("{text}");
                    return;
                }
                Err(msg) => {
                    eprintln!("[win-computer-use] {msg}");
                    std::process::exit(2);
                }
            }
        }
        Ok(CliAction::PreviewOverlay(secs)) => {
            init_dpi_awareness();
            let _ = try_switch_to_default_desktop();
            win_computer_use::platform::overlay::preview_overlay_demo(secs);
            return;
        }
        Ok(CliAction::Run(cfg)) => cfg,
        Err(msg) => {
            eprintln!("[win-computer-use] {msg}");
            std::process::exit(2);
        }
    };

    init_dpi_awareness();
    let _ = try_switch_to_default_desktop();

    let backend = match LiveMcpBackend::with_config(config) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("[win-computer-use] failed to initialize sandbox backend: {err}");
            std::process::exit(1);
        }
    };

    let mut server = McpServer::new(backend);
    if let Err(err) = server.run_stdio() {
        eprintln!("[win-computer-use] stdio loop error: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_runtime_flags_and_clamps_turn_ms() {
        let action = parse_cli_args([
            "win-computer-use",
            "--read-only",
            "--no-foreground",
            "--no-screen-fallback",
            "--max-turn-ms",
            "50",
            "--export-dir",
            "C:\\exports_a",
            "--export-dir=C:\\exports_b",
        ])
        .unwrap();

        let CliAction::Run(cfg) = action else {
            panic!("expected Run action");
        };
        assert!(cfg.read_only);
        assert!(cfg.no_foreground);
        assert!(!cfg.allow_screen_fallback);
        assert_eq!(cfg.max_turn_ms, MIN_TIMEOUT_MS);
        assert_eq!(
            cfg.export_dirs,
            vec![
                PathBuf::from("C:\\exports_a"),
                PathBuf::from("C:\\exports_b")
            ]
        );

        let high = parse_cli_args(["win-computer-use", "--max-turn-ms=999999"]).unwrap();
        let CliAction::Run(high_cfg) = high else {
            panic!("expected Run action");
        };
        assert_eq!(high_cfg.max_turn_ms, MAX_TIMEOUT_MS);
    }

    #[test]
    fn cli_handles_help_version_print_config_and_rejects_unknown_flags() {
        assert_eq!(
            parse_cli_args(["win-computer-use", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "-h"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "--version"]).unwrap(),
            CliAction::Version
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "-V"]).unwrap(),
            CliAction::Version
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "--print-config"]).unwrap(),
            CliAction::PrintConfig("generic".to_string())
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "--print-config", "codex"]).unwrap(),
            CliAction::PrintConfig("codex".to_string())
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "--print-config=vscode"]).unwrap(),
            CliAction::PrintConfig("vscode".to_string())
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "--preview-overlay"]).unwrap(),
            CliAction::PreviewOverlay(3)
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "--preview-overlay", "5"]).unwrap(),
            CliAction::PreviewOverlay(5)
        );
        assert_eq!(
            parse_cli_args(["win-computer-use", "--preview-overlay=99"]).unwrap(),
            CliAction::PreviewOverlay(15)
        );
        assert!(parse_cli_args(["win-computer-use", "--preview-overlay=abc"]).is_err());

        let generic = render_client_config("generic", "C:\\bin\\win-computer-use.exe").unwrap();
        assert!(generic.contains("win-computer-use"));
        let codex = render_client_config("codex", "C:\\bin\\win-computer-use.exe").unwrap();
        assert!(codex.contains("[mcp_servers.win-computer-use]"));
        let vscode = render_client_config("vscode", "C:\\bin\\win-computer-use.exe").unwrap();
        assert!(vscode.contains("\"type\": \"stdio\""));
        assert!(render_client_config("unknown", "x.exe").is_err());

        assert!(parse_cli_args(["win-computer-use", "--unknown-flag"]).is_err());
        assert!(parse_cli_args(["win-computer-use", "--max-turn-ms"]).is_err());
        assert!(parse_cli_args(["win-computer-use", "--max-turn-ms", "abc"]).is_err());
        assert!(parse_cli_args(["win-computer-use", "--export-dir"]).is_err());
    }
}
