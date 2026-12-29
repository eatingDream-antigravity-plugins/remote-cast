use chrome_stream_mcp::cdp::discovery::{
    discover_port_file, probe_debug_port_ws_url, PortFileStatus,
};
use chrome_stream_mcp::cdp::launcher::discover_managed_remote_ws_url;
use chrome_stream_mcp::config::{Config, APP_VERSION};
use chrome_stream_mcp::i18n::{current_lang, Lang};
use chrome_stream_mcp::mcp::server::{run_stdio_server, stage_status_from_snapshot};
use chrome_stream_mcp::relay::daemon::run_relay_daemon;
use chrome_stream_mcp::relay::ipc::{probe_relay_ping, RelayBackend, RelayClient};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;
use std::time::Duration;

fn print_usage() {
    match current_lang() {
        Lang::En => println!(
            "Remote Cast {APP_VERSION} — Native Rust Chrome screencast relay & MCP App server\n\
             \n\
             USAGE:\n\
               chrome-stream-mcp serve            Start the MCP stdio JSON-RPC server\n\
               chrome-stream-mcp relay            Start the persistent 0600 Unix-socket relay daemon\n\
               chrome-stream-mcp doctor [--json]  Inspect Chrome debugging readiness and relay status\n\
               chrome-stream-mcp --version        Print version\n\
               chrome-stream-mcp --help           Show this help message"
        ),
        Lang::ZhCn => println!(
            "Remote Cast {APP_VERSION} — 本机 Chrome 投屏中继与 MCP App 服务\n\
             \n\
             用法:\n\
               chrome-stream-mcp serve            启动 MCP stdio JSON-RPC 服务\n\
               chrome-stream-mcp relay            启动持久化 0600 Unix 套接字中继服务\n\
               chrome-stream-mcp doctor [--json]  检查本机 Chrome 调试与中继状态\n\
               chrome-stream-mcp --version        打印版本号\n\
               chrome-stream-mcp --help           显示此帮助信息"
        ),
    }
}

fn format_chrome_doctor_lines(
    lang: Lang,
    chrome_ok: bool,
    port_file: &PortFileStatus,
    managed_remote: Option<u16>,
    debug_port: u16,
    fallback_ws_ready: bool,
) -> Vec<String> {
    match lang {
        Lang::En => {
            let permission_note = if port_file.permission_denied {
                ", permissionDenied=true"
            } else {
                ""
            };
            let mut lines = vec![format!(
                "  Chrome     : {} (DevToolsActivePort valid={}, stale={}{permission_note}, port={:?}, separate={:?}, fallback :{}={})",
                if chrome_ok { "READY" } else { "NOT FOUND" },
                port_file.valid,
                port_file.stale,
                port_file.port,
                managed_remote,
                debug_port,
                fallback_ws_ready
            )];
            if port_file.permission_denied {
                lines.push(
                    "  WARNING    : Permission denied reading DevToolsActivePort (check OS app-data/file permissions or launch Chrome with an explicit debug port)"
                        .to_string(),
                );
            }
            lines
        }
        Lang::ZhCn => {
            let permission_note = if port_file.permission_denied {
                ", 权限被拒=true"
            } else {
                ""
            };
            let mut lines = vec![format!(
                "  Chrome 调试: {} (DevToolsActivePort 有效={}, 过期={}{permission_note}, 端口={:?}, 独立端口={:?}, 备用 :{}={})",
                if chrome_ok { "已就绪" } else { "未检测到" },
                port_file.valid,
                port_file.stale,
                port_file.port,
                managed_remote,
                debug_port,
                fallback_ws_ready
            )];
            if port_file.permission_denied {
                lines.push(
                    "  警告       : 读取 DevToolsActivePort 时权限被拒（请检查系统应用数据/文件访问权限，或使用显式调试端口启动 Chrome）"
                        .to_string(),
                );
            }
            lines
        }
    }
}

fn run_doctor(cfg: &Config, as_json: bool) -> ExitCode {
    let lang = current_lang();
    let port_file = discover_port_file(&cfg.port_files);
    let managed_remote = cfg
        .remote_port
        .and_then(|port| probe_debug_port_ws_url(port).map(|_| port))
        .or_else(|| discover_managed_remote_ws_url(&cfg.data_dir).map(|(port, _)| port));
    let debug_port_ws = if port_file.valid || managed_remote.is_some() {
        None
    } else {
        probe_debug_port_ws_url(cfg.debug_port)
    };

    let relay_ping = probe_relay_ping(&cfg.relay_sock).ok();
    let relay_status = relay_ping.as_ref().and_then(|_| {
        RelayClient::connect_only(cfg.relay_sock.clone())
            .call("status", json!({}), Duration::from_secs(2))
            .ok()
    });
    let report = doctor_report(
        cfg,
        &port_file,
        managed_remote.is_some() || debug_port_ws.is_some(),
        relay_ping.as_ref(),
        relay_status.as_ref(),
    );

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
        );
        return ExitCode::SUCCESS;
    }

    let chrome_ok = report["chrome"]["reachable"].as_bool().unwrap_or(false);
    let relay_ok = report["relay"]["alive"].as_bool().unwrap_or(false);
    let panel_ok = report["panel"]["exists"].as_bool().unwrap_or(false);
    let panel_kib = report["panel"]["bytes"].as_u64().unwrap_or(0) as f64 / 1024.0;
    let relay_ver = relay_ping
        .as_ref()
        .and_then(|p| p["version"].as_str())
        .unwrap_or("-");
    let relay_pid = relay_ping
        .as_ref()
        .and_then(|p| p["pid"].as_u64())
        .map_or_else(|| "-".to_string(), |pid| pid.to_string());
    let sock_mode = report["relay"]["socketMode"].as_str().unwrap_or("-");

    match lang {
        Lang::En => {
            println!("Remote Cast Doctor (v{APP_VERSION})");
            for line in format_chrome_doctor_lines(
                lang,
                chrome_ok,
                &port_file,
                managed_remote,
                cfg.debug_port,
                debug_port_ws.is_some(),
            ) {
                println!("{line}");
            }
            println!(
                "  Relay Sock : {} ({}, mode={sock_mode}, version={relay_ver}, pid={relay_pid})",
                if relay_ok { "ALIVE" } else { "STOPPED" },
                cfg.relay_sock.display()
            );
            if relay_ok && relay_ver != APP_VERSION {
                println!(
                    "  WARNING    : Running relay version ({relay_ver}) differs from {APP_VERSION}; idle relay will recycle on next connection"
                );
            }
            if let Some(st) = &relay_status {
                println!(
                    "  Session    : connected={}, activeTargetId={}",
                    st["connected"].as_bool().unwrap_or(false),
                    st["activeTargetId"].as_str().unwrap_or("-")
                );
            }
            println!(
                "  Panel HTML : {} ({}, {panel_kib:.1} KiB)",
                if panel_ok { "READY" } else { "MISSING" },
                cfg.panel_html.display()
            );
        }
        Lang::ZhCn => {
            println!("Remote Cast 诊断报告 (v{APP_VERSION})");
            for line in format_chrome_doctor_lines(
                lang,
                chrome_ok,
                &port_file,
                managed_remote,
                cfg.debug_port,
                debug_port_ws.is_some(),
            ) {
                println!("{line}");
            }
            println!(
                "  本地中继   : {} ({}, 权限={sock_mode}, 版本={relay_ver}, pid={relay_pid})",
                if relay_ok { "运行中" } else { "未运行" },
                cfg.relay_sock.display()
            );
            if relay_ok && relay_ver != APP_VERSION {
                println!(
                    "  警告       : 运行中的中继版本 ({relay_ver}) 与当前版本 ({APP_VERSION}) 不一致；空闲中继将在下次连接时自动更新"
                );
            }
            if let Some(st) = &relay_status {
                println!(
                    "  当前会话   : 已连接={}, 当前标签页={}",
                    st["connected"].as_bool().unwrap_or(false),
                    st["activeTargetId"].as_str().unwrap_or("-")
                );
            }
            println!(
                "  面板文件   : {} ({}, {panel_kib:.1} KiB)",
                if panel_ok { "已就绪" } else { "缺失" },
                cfg.panel_html.display()
            );
        }
    }
    ExitCode::SUCCESS
}

fn doctor_report(
    cfg: &Config,
    port_file: &PortFileStatus,
    fallback_ready: bool,
    relay_ping: Option<&Value>,
    relay_status: Option<&Value>,
) -> Value {
    let socket = fs::symlink_metadata(&cfg.relay_sock).ok();
    let panel = fs::metadata(&cfg.panel_html).ok();
    let ping = relay_ping.map(|value| {
        json!({
            "ok": value["ok"].as_bool(),
            "pid": value["pid"].as_u64(),
            "version": value["version"].as_str(),
            "connected": value["connected"].as_bool(),
        })
    });
    let version_mismatch = relay_ping.is_some_and(|value| {
        value["version"]
            .as_str()
            .is_none_or(|ver| ver != APP_VERSION)
    });
    json!({
        "version": APP_VERSION,
        "locale": current_lang().as_str(),
        "chrome": {
            "portFile": port_file.public_summary(),
            "candidatesChecked": cfg.port_files.len(),
            "fallbackDebugPort": cfg.debug_port,
            "fallbackReady": fallback_ready,
            "reachable": port_file.valid || fallback_ready,
        },
        "relay": {
            "socketExists": socket.is_some(),
            "socketMode": socket.map(|m| format!("{:04o}", m.permissions().mode() & 0o777)),
            "alive": relay_ping.is_some(),
            "versionMismatch": version_mismatch,
            "ping": ping,
            "status": relay_status.map(stage_status_from_snapshot),
        },
        "panel": {
            "exists": panel.is_some(),
            "bytes": panel.map(|m| m.len()).unwrap_or(0),
        }
    })
}

fn apply_cli_overrides(cfg: &mut Config, args: &[String]) {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" if i + 1 < args.len() => {
                let d = std::path::PathBuf::from(&args[i + 1]);
                if !d.as_os_str().is_empty() && !args[i + 1].contains("${") {
                    cfg.data_dir = d.clone();
                    if !cfg.relay_sock_from_env {
                        cfg.relay_sock = d.join("relay.sock");
                    }
                    cfg.relay_pid_file = cfg.relay_sock.with_file_name("relay.pid");
                }
                i += 2;
            }
            "--panel-html" if i + 1 < args.len() => {
                let p = std::path::PathBuf::from(&args[i + 1]);
                if !p.as_os_str().is_empty() && !args[i + 1].contains("${") {
                    cfg.panel_html = p;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut cfg = Config::load();
    if args.len() > 1 {
        apply_cli_overrides(&mut cfg, &args[1..]);
    }

    match args.first().map(String::as_str) {
        Some("serve") => match run_stdio_server(&cfg) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("[chrome-stream-mcp serve] fatal: {err}");
                ExitCode::FAILURE
            }
        },
        Some("relay") => match run_relay_daemon(&cfg) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("[chrome-stream-mcp relay] fatal: {err}");
                ExitCode::FAILURE
            }
        },
        Some("doctor") => run_doctor(&cfg, args.iter().any(|a| a == "--json")),
        Some("--version") | Some("-V") => {
            println!("chrome-stream-mcp {APP_VERSION}");
            ExitCode::SUCCESS
        }
        Some("--help") | Some("-h") | None => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("Unknown command: {other}\n");
            print_usage();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_json_uses_public_diagnostics_without_paths_or_websocket_urls() {
        let mut cfg = Config::load();
        cfg.relay_sock = "/diagnostic-fixture/relay.sock".into();
        cfg.panel_html = "/diagnostic-fixture/panel.html".into();
        let status = PortFileStatus {
            exists: true,
            valid: true,
            stale: false,
            permission_denied: false,
            port: Some(9222),
            ws_url: Some("ws://127.0.0.1:9222/devtools/browser/fixture".into()),
            updated_at: None,
            path: "/diagnostic-fixture/DevToolsActivePort".into(),
        };
        let report = doctor_report(
            &cfg,
            &status,
            true,
            Some(
                &json!({ "ok": true, "pid": 123, "version": "0.5.1", "socketPath": cfg.relay_sock }),
            ),
            Some(&json!({
                "connected": true, "portFile": status,
                "page": {"url": "file:///diagnostic-fixture/page.html"},
            })),
        );
        assert_eq!(report["chrome"]["portFile"], status.public_summary());
        assert_eq!(report["relay"]["status"]["connected"], true);
        assert_eq!(report["relay"]["ping"]["pid"], 123);
        assert_eq!(report["relay"]["ping"]["version"], "0.5.1");
        assert_eq!(report["relay"]["versionMismatch"], "0.5.1" != APP_VERSION);
        let rendered = report.to_string();
        assert!(!rendered.contains("/diagnostic-fixture"));
        assert!(!rendered.contains("ws://"));
    }

    #[test]
    fn doctor_formats_permission_denied_without_leaking_local_paths() {
        let mut cfg = Config::load();
        cfg.relay_sock = "/diagnostic-fixture/relay.sock".into();
        cfg.panel_html = "/diagnostic-fixture/panel.html".into();
        let status = PortFileStatus {
            exists: true,
            valid: false,
            stale: false,
            permission_denied: true,
            port: None,
            ws_url: None,
            updated_at: None,
            path: "/diagnostic-fixture/DevToolsActivePort".into(),
        };

        let report = doctor_report(&cfg, &status, false, None, None);
        assert_eq!(report["chrome"]["portFile"]["permissionDenied"], true);
        assert!(!report.to_string().contains("/diagnostic-fixture"));

        let en = format_chrome_doctor_lines(Lang::En, false, &status, None, 9222, false).join("\n");
        assert!(en.contains("permissionDenied=true"));
        assert!(en.contains("Permission denied reading DevToolsActivePort"));
        assert!(!en.contains("/diagnostic-fixture"));

        let zh =
            format_chrome_doctor_lines(Lang::ZhCn, false, &status, None, 9222, false).join("\n");
        assert!(zh.contains("权限被拒=true"));
        assert!(zh.contains("读取 DevToolsActivePort 时权限被拒"));
        assert!(!zh.contains("/diagnostic-fixture"));
    }

    #[test]
    fn cli_data_dir_preserves_explicit_env_relay_sock() {
        let mut cfg = Config::load();
        cfg.relay_sock = std::path::PathBuf::from("/shared/chrome-stream-mcp/relay.sock");
        cfg.relay_sock_from_env = true;
        apply_cli_overrides(
            &mut cfg,
            &[
                "--data-dir".into(),
                "/isolated/agy-deck/modules/chrome".into(),
            ],
        );
        assert_eq!(
            cfg.data_dir,
            std::path::PathBuf::from("/isolated/agy-deck/modules/chrome")
        );
        assert_eq!(
            cfg.relay_sock,
            std::path::PathBuf::from("/shared/chrome-stream-mcp/relay.sock")
        );
        assert_eq!(
            cfg.relay_pid_file,
            std::path::PathBuf::from("/shared/chrome-stream-mcp/relay.pid")
        );

        let mut cfg_default = Config::load();
        cfg_default.relay_sock_from_env = false;
        apply_cli_overrides(
            &mut cfg_default,
            &["--data-dir".into(), "/custom/dir".into()],
        );
        assert_eq!(
            cfg_default.relay_sock,
            std::path::PathBuf::from("/custom/dir/relay.sock")
        );
        assert_eq!(
            cfg_default.relay_pid_file,
            std::path::PathBuf::from("/custom/dir/relay.pid")
        );
    }
}
