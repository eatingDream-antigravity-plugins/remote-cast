use crate::config::{Config, APP_VERSION};
use crate::kit::html_boot::HtmlLoader;
use crate::local_io::{read_bounded_line, socket_parent};
#[cfg(not(test))]
use crate::mcp::swr::KEEP_FRESH_INTERVAL;
use crate::mcp::swr::{clear_boot_frame, now_epoch_ms, BootSnapshot};
pub use crate::mcp::swr::{stage_status_from_snapshot, SwrBootCache};
#[cfg(test)]
use crate::mcp::tools::dispatch_tool_with_cache;
use crate::mcp::tools::{
    attach_settings_snapshot, dispatch_tool_reply, is_app_only_tool, tool_definitions,
    McpToolReply, APP_MIME, STAGE_URI,
};
use crate::relay::ipc::{RelayBackend, RelayClient};
use crate::settings::SettingsStore;
use crate::stream::dedup::is_safe_base64_data_url;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];
const APPS_EXTENSION: &str = "io.modelcontextprotocol/ui";
const MAX_CONCURRENT_REQUESTS: usize = 16;
pub const MAX_MCP_REQUEST_BYTES: usize = 1024 * 1024;
const BOOT_MARKER: &str = "/*__CHROME_STREAM_BOOT__*/";

pub enum McpReply {
    Value(Value),
    ToolWithImage {
        id: Value,
        body: Value,
        image_data_url: Arc<str>,
    },
}

impl McpReply {
    pub fn into_value(self) -> Value {
        match self {
            Self::Value(v) => v,
            Self::ToolWithImage {
                id,
                body,
                image_data_url,
            } => {
                let res = McpToolReply {
                    body,
                    image_data_url: Some(image_data_url),
                }
                .into_value();
                json!({ "jsonrpc": "2.0", "id": id, "result": res })
            }
        }
    }
}

pub struct McpServer {
    relay: Arc<dyn RelayBackend>,
    html_loader: Arc<HtmlLoader>,
    swr_cache: Arc<SwrBootCache>,
    settings: Option<Arc<SettingsStore>>,
    client_supports_apps: OnceLock<bool>,
}

fn supports_apps(capabilities: &Value) -> bool {
    capabilities["extensions"][APPS_EXTENSION]["mimeTypes"]
        .as_array()
        .is_some_and(|types| types.iter().any(|mime| mime == APP_MIME))
}

fn valid_request(msg: &Value) -> bool {
    msg.is_object()
        && msg["jsonrpc"] == "2.0"
        && msg["method"].is_string()
        && msg
            .get("id")
            .is_none_or(|id| id.is_null() || id.is_string() || id.is_number())
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

impl McpServer {
    pub fn new(relay: Arc<dyn RelayBackend>, panel_html_path: PathBuf) -> Arc<Self> {
        Self::with_settings(relay, panel_html_path, None)
    }

    pub fn with_settings(
        relay: Arc<dyn RelayBackend>,
        panel_html_path: PathBuf,
        settings: Option<Arc<SettingsStore>>,
    ) -> Arc<Self> {
        let swr_cache = SwrBootCache::new(Arc::clone(&relay));
        let html_loader = Arc::new(HtmlLoader::new("", BOOT_MARKER, vec![panel_html_path]));
        Arc::new(Self {
            relay,
            html_loader,
            swr_cache,
            settings,
            client_supports_apps: OnceLock::new(),
        })
    }

    pub fn prewarm_startup(&self) {
        let html_loader = Arc::clone(&self.html_loader);
        let swr = Arc::clone(&self.swr_cache);
        let _ = thread::Builder::new()
            .name("chrome-stream-html".to_string())
            .spawn(move || html_loader.prewarm());
        swr.prewarm_async(true);
    }

    fn apps_capable(&self) -> bool {
        self.client_supports_apps.get().copied().unwrap_or(false)
    }

    pub fn handle_message(&self, msg: &Value) -> Option<Value> {
        self.handle_message_reply(msg).map(McpReply::into_value)
    }

    pub fn handle_message_reply(&self, msg: &Value) -> Option<McpReply> {
        if !valid_request(msg) {
            return Some(McpReply::Value(error_response(
                Value::Null,
                -32600,
                "Invalid Request",
            )));
        }
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let req_id = msg.get("id")?.clone();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "tools/call" {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            if is_app_only_tool(name) && !self.apps_capable() {
                return Some(McpReply::Value(error_response(
                    req_id,
                    -32602,
                    &format!("Tool {name} requires MCP Apps UI capability"),
                )));
            }
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let tool_reply = dispatch_tool_reply(
                &self.relay,
                Some(&self.swr_cache),
                self.settings.as_ref(),
                name,
                args,
            );
            return Some(match tool_reply.image_data_url {
                Some(image_data_url) => McpReply::ToolWithImage {
                    id: req_id,
                    body: tool_reply.body,
                    image_data_url,
                },
                None => McpReply::Value(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": tool_reply.body
                })),
            });
        }

        let result = match method {
            "initialize" => {
                let ver = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(LATEST_PROTOCOL_VERSION);
                let client_supports_apps = *self
                    .client_supports_apps
                    .get_or_init(|| supports_apps(&params["capabilities"]));
                let mut capabilities = json!({ "tools": {}, "resources": {} });
                if client_supports_apps {
                    capabilities["extensions"] = json!({ (APPS_EXTENSION): {} });
                }
                Ok(json!({
                    "protocolVersion": ver,
                    "capabilities": capabilities,
                    "serverInfo": { "name": "chrome-stream-mcp", "version": APP_VERSION }
                }))
            }
            "ping" => Ok(json!({})),
            "resources/list" => Ok(json!({
                "resources": [{
                    "uri": STAGE_URI,
                    "name": "Remote Cast",
                    "title": "Remote Cast",
                    "description": "Low-bandwidth adaptive screencast viewer and interactive controller for local Google Chrome tabs.",
                    "mimeType": APP_MIME,
                    "_meta": { "ui": { "prefersBorder": false } }
                }]
            })),
            "resources/read" => self.handle_read_resource(&params),
            "tools/list" => Ok(json!({ "tools": tool_definitions(self.apps_capable()) })),
            _ => Err((-32601, format!("Method not found: {method}"))),
        };

        Some(McpReply::Value(match result {
            Ok(res) => json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
            Err((code, message)) => error_response(req_id, code, &message),
        }))
    }

    fn handle_read_resource(&self, params: &Value) -> Result<Value, (i64, String)> {
        let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
        if uri != STAGE_URI {
            return Err((-32602, format!("Unknown resource URI: {uri}")));
        }

        let mut boot_meta = self
            .apps_capable()
            .then(|| self.swr_cache.get_swr(Duration::from_millis(1200)))
            .flatten()
            .map(|bd| bd.metadata);
        if let Some(meta) = boot_meta.as_mut() {
            clear_boot_frame(meta);
            if let Some(obj) = meta.as_object_mut() {
                obj.remove("imageDataUrl");
                if obj.get("bootTs").and_then(Value::as_u64).is_none() {
                    obj.insert("bootTs".to_string(), json!(now_epoch_ms()));
                }
            }
            if let Some(store) = self.settings.as_ref() {
                attach_settings_snapshot(meta, Some(store));
            }
        } else if self.apps_capable() {
            if let Some(store) = self.settings.as_ref() {
                let mut meta = json!({ "connected": false });
                attach_settings_snapshot(&mut meta, Some(store));
                boot_meta = BootSnapshot::from_relay(meta).map(|bd| bd.metadata);
            }
        }
        let tpl = self.html_loader.load();
        if !tpl.has_placeholder() && tpl.render_with_boot("").is_empty() {
            return Err((-32603, "Failed reading panel HTML".to_string()));
        }
        let raw_html = match boot_meta.as_ref() {
            Some(meta) => tpl.render_with_global_json("__CHROME_STREAM_BOOT__", meta),
            None => tpl.render_with_boot(BOOT_MARKER),
        };
        let eff_light = self.settings.as_ref().is_some_and(|store| {
            let cfg = store.current();
            let eff = if cfg.theme == "system" {
                cfg.last_host_theme.as_str()
            } else {
                cfg.theme.as_str()
            };
            eff == "light"
        });
        let html = if eff_light {
            raw_html
                .replacen(
                    "style=\"background:#0B0D12;color-scheme:dark\"",
                    "data-theme=\"light\" style=\"background:#F8FAFD;color-scheme:light\"",
                    1,
                )
                .replacen(
                    "<meta name=\"color-scheme\" content=\"dark\">",
                    "<meta name=\"color-scheme\" content=\"light\">",
                    1,
                )
                .replacen(
                    "<body style=\"background:#0B0D12\">",
                    "<body style=\"background:#F8FAFD\">",
                    1,
                )
        } else {
            raw_html
        };

        Ok(json!({
            "contents": [{
                "uri": STAGE_URI,
                "mimeType": APP_MIME,
                "text": html,
                "_meta": { "ui": { "prefersBorder": false } }
            }]
        }))
    }
}

pub fn run_stdio_server(cfg: &Config) -> Result<(), String> {
    let relay_client = RelayClient::from_config(cfg);
    let settings_dir = if cfg.relay_sock_from_env {
        socket_parent(&cfg.relay_sock).to_path_buf()
    } else {
        cfg.data_dir.clone()
    };
    let settings = Some(SettingsStore::new(settings_dir));
    let server = McpServer::with_settings(
        relay_client as Arc<dyn RelayBackend>,
        cfg.panel_html.clone(),
        settings,
    );
    server.prewarm_startup();

    #[cfg(not(test))]
    let keep_fresh = {
        let swr = Arc::clone(&server.swr_cache);
        thread::Builder::new()
            .name("chrome-stream-keepfresh".to_string())
            .spawn(move || {
                while !swr.wait_stop(KEEP_FRESH_INTERVAL) {
                    swr.refresh_keep_fresh();
                }
            })
            .ok()
    };

    let stdin = io::stdin();
    let res = run_stdio_loop(
        Arc::clone(&server),
        BufReader::new(stdin.lock()),
        BufWriter::with_capacity(256 * 1024, io::stdout()),
    );

    #[cfg(not(test))]
    {
        server.swr_cache.stop_keep_fresh();
        if let Some(handle) = keep_fresh {
            let _ = handle.join();
        }
    }
    res
}

fn write_mcp_reply<W: Write>(writer: &Mutex<W>, reply: McpReply) {
    match reply {
        McpReply::ToolWithImage {
            id,
            body,
            image_data_url,
        } if is_safe_base64_data_url(&image_data_url)
            && body.as_object().is_some_and(|o| {
                o.len() == 2
                    && o.contains_key("content")
                    && o["structuredContent"]
                        .as_object()
                        .is_some_and(|sc| !sc.contains_key("imageDataUrl"))
            }) =>
        {
            let mut sc_buf = Vec::with_capacity(1024);
            if serde_json::to_writer(&mut sc_buf, &body["structuredContent"]).is_ok()
                && sc_buf.starts_with(b"{")
                && sc_buf.ends_with(b"}")
            {
                sc_buf.pop();
                let mut output = writer.lock().unwrap_or_else(|e| e.into_inner());
                let _ = output
                    .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":")
                    .and_then(|_| {
                        serde_json::to_writer(&mut *output, &id).map_err(io::Error::other)
                    })
                    .and_then(|_| output.write_all(b",\"result\":{\"content\":"))
                    .and_then(|_| {
                        serde_json::to_writer(&mut *output, &body["content"])
                            .map_err(io::Error::other)
                    })
                    .and_then(|_| output.write_all(b",\"structuredContent\":"))
                    .and_then(|_| output.write_all(&sc_buf))
                    .and_then(|_| {
                        if sc_buf.len() > 1 {
                            output.write_all(b",")
                        } else {
                            Ok(())
                        }
                    })
                    .and_then(|_| output.write_all(b"\"imageDataUrl\":\""))
                    .and_then(|_| output.write_all(image_data_url.as_bytes()))
                    .and_then(|_| output.write_all(b"\"}}}\n"))
                    .and_then(|_| output.flush());
                return;
            }
            let val = McpReply::ToolWithImage {
                id,
                body,
                image_data_url,
            }
            .into_value();
            write_mcp_reply(writer, McpReply::Value(val));
        }
        other => {
            let val = other.into_value();
            let mut output = writer.lock().unwrap_or_else(|e| e.into_inner());
            let _ = serde_json::to_writer(&mut *output, &val)
                .map_err(io::Error::other)
                .and_then(|_| output.write_all(b"\n"))
                .and_then(|_| output.flush());
        }
    }
}

pub fn run_stdio_loop<R: BufRead, W: Write + Send + 'static>(
    server: Arc<McpServer>,
    mut reader: R,
    writer: W,
) -> Result<(), String> {
    let writer = Arc::new(Mutex::new(writer));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let mut handles: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut line = Vec::new();

    let outcome = loop {
        match read_bounded_line(&mut reader, &mut line, MAX_MCP_REQUEST_BYTES) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(err) => {
                if err.kind() == io::ErrorKind::InvalidData {
                    write_mcp_reply(
                        &writer,
                        McpReply::Value(error_response(Value::Null, -32700, &err.to_string())),
                    );
                }
                break Err(format!("MCP stdio read error: {err}"));
            }
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
            write_mcp_reply(
                &writer,
                McpReply::Value(error_response(Value::Null, -32700, "Parse error")),
            );
            continue;
        };

        if !valid_request(&msg)
            || !matches!(
                msg["method"].as_str(),
                Some("resources/read" | "tools/call")
            )
        {
            if let Some(resp) = server.handle_message_reply(&msg) {
                write_mcp_reply(&writer, resp);
            }
            continue;
        }
        let Some(id) = msg.get("id") else { continue };
        if in_flight.load(Ordering::SeqCst) >= MAX_CONCURRENT_REQUESTS {
            write_mcp_reply(
                &writer,
                McpReply::Value(error_response(id.clone(), -32000, "Server busy")),
            );
            continue;
        }
        if handles.len() >= MAX_CONCURRENT_REQUESTS {
            handles.retain(|h| !h.is_finished());
        }
        in_flight.fetch_add(1, Ordering::SeqCst);
        let srv = Arc::clone(&server);
        let wr = Arc::clone(&writer);
        let count = Arc::clone(&in_flight);
        let spawn = thread::Builder::new().spawn(move || {
            if let Some(resp) = srv.handle_message_reply(&msg) {
                write_mcp_reply(&wr, resp);
            }
            count.fetch_sub(1, Ordering::SeqCst);
        });
        match spawn {
            Ok(handle) => handles.push(handle),
            Err(_) => {
                in_flight.fetch_sub(1, Ordering::SeqCst);
                break Err("Unable to start MCP request worker".into());
            }
        }
    };

    for h in handles {
        let _ = h.join();
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use std::sync::mpsc;
    use std::time::{Instant, SystemTime};

    #[derive(Clone, Default)]
    struct SharedOutput(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedOutput {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedOutput {
        fn responses(&self) -> Vec<Value> {
            std::str::from_utf8(&self.0.lock().unwrap())
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        }
    }

    fn dummy_relay() -> Arc<dyn RelayBackend> {
        Arc::new(DummyRelay {
            delay_ms: 0,
            poll_attempts: AtomicUsize::new(0),
        })
    }

    fn initialize(server: &McpServer, capabilities: Value) -> Value {
        server
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "capabilities": capabilities },
            }))
            .unwrap()
    }

    fn apps_capabilities() -> Value {
        json!({ "extensions": { (APPS_EXTENSION): { "mimeTypes": [APP_MIME] } } })
    }

    struct DummyRelay {
        delay_ms: u64,
        poll_attempts: AtomicUsize,
    }

    impl RelayBackend for DummyRelay {
        fn call(&self, method: &str, params: Value, _timeout: Duration) -> Result<Value, String> {
            if self.delay_ms > 0 && matches!(method, "boot_snapshot" | "status") {
                thread::sleep(Duration::from_millis(self.delay_ms));
            }
            match method {
                "boot_snapshot" => Ok(json!({
                    "connected": true,
                    "hostname": "private-laptop.local",
                    "portFile": {
                        "exists": true,
                        "valid": true,
                        "port": 9222,
                        "path": "/var/tmp/private/DevToolsActivePort",
                        "wsUrl": "ws://127.0.0.1:9222/devtools/browser/secret-uuid"
                    },
                    "activeTargetId": "t1",
                    "tabs": [{ "targetId": "t1", "title": "Safe </script><script>alert(1)</script>", "url": "https://example.com" }],
                    "page": { "title": "Example", "url": "https://example.com", "viewportWidth": 1280, "viewportHeight": 800 },
                    "changed": false,
                    "unchanged": true,
                    "seq": 0,
                    "imageDataUrl": "",
                    "imageBytes": 0
                })),
                "status" => Ok(json!({
                    "connected": true,
                    "hostname": "private-laptop.local",
                    "portFile": { "exists": true, "valid": true, "port": 9222 },
                    "activeTargetId": "t2"
                })),
                "launch_remote" => Ok(json!({
                    "ok": true,
                    "connected": true,
                    "connectionMode": "remote",
                    "paused": false,
                    "activeTargetId": "t1",
                    "changed": true,
                    "seq": 1,
                    "frameHash": "still",
                    "imageDataUrl": "data:image/webp;base64,QUFB",
                    "imageBytes": 3,
                    "crisp": true,
                    "format": "webp",
                    "qualityApplied": params["qualityPreset"],
                })),
                "pause" => Ok(json!({
                    "ok": true,
                    "connected": true,
                    "connectionMode": "remote",
                    "paused": true,
                    "standby": true,
                    "mode": "standby",
                    "pauseEpoch": 1,
                })),
                "disconnect" => Ok(json!({ "ok": true, "connected": false })),
                "poll_frame" => {
                    assert_eq!(params["qualityPreset"], "auto");
                    let rtt_ms = params["rttMs"].as_f64().unwrap();
                    if self.poll_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err("No target with given id found".into())
                    } else {
                        Ok(json!({
                            "connected": true,
                            "activeTargetId": "t2",
                            "tabs": [{ "targetId": "t2", "title": "Live", "url": "https://live.test" }],
                            "page": { "title": "Live", "url": "https://live.test", "viewportWidth": 1280, "viewportHeight": 800 },
                            "changed": true,
                            "seq": 4,
                            "imageDataUrl": "data:image/jpeg;base64,QUFB",
                            "imageBytes": 3,
                            "qualityApplied": crate::stream::profiles::resolve_profile("auto", rtt_ms).name,
                        }))
                    }
                }
                "input" if params["targetEpoch"] == 7 => Ok(json!({
                    "ok": false,
                    "staleTarget": true,
                    "needsRefresh": true,
                    "recoverable": true,
                    "connected": true,
                    "error": "The tab epoch changed. Refresh the panel before sending input again.",
                    "epoch": 8,
                })),
                _ => Ok(json!({ "ok": true, "connected": true })),
            }
        }
    }

    #[test]
    fn mcp_negotiates_only_supported_protocol_versions() {
        let server = McpServer::new(dummy_relay(), PathBuf::new());
        for (requested, expected) in [
            ("2025-11-25", "2025-11-25"),
            ("2025-06-18", "2025-06-18"),
            ("2025-03-26", "2025-11-25"),
            ("2024-11-05", "2025-11-25"),
            ("2099-01-01", "2025-11-25"),
            ("", "2025-11-25"),
        ] {
            let reply = server
                .handle_message(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": { "protocolVersion": requested },
                }))
                .unwrap();
            assert_eq!(reply["result"]["protocolVersion"], expected);
        }
    }

    #[test]
    fn mcp_lists_app_only_tools_for_clients_that_advertise_apps() {
        let server = McpServer::new(dummy_relay(), PathBuf::new());
        let list_tools = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        assert_eq!(
            server.handle_message(&list_tools).unwrap()["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            3
        );

        for (capabilities, apps) in [
            (
                json!({ "extensions": { (APPS_EXTENSION): { "mimeTypes": [APP_MIME, "text/plain"] } } }),
                true,
            ),
            (
                json!({ "experimental": { (APPS_EXTENSION): { "mimeTypes": [APP_MIME] } } }),
                false,
            ),
            (
                json!({ "extensions": { "com.google.antigravity/ui": {} } }),
                false,
            ),
            (json!({ "ui": {} }), false),
            (json!({}), false),
            (json!({ "extensions": { (APPS_EXTENSION): {} } }), false),
            (json!({ "experimental": { (APPS_EXTENSION): {} } }), false),
            (json!({ "extensions": { (APPS_EXTENSION): null } }), false),
            (
                json!({ "ui": {}, "extensions": { (APPS_EXTENSION): { "mimeTypes": ["text/html"] }, "com.google.antigravity/ui": true } }),
                false,
            ),
        ] {
            let server = McpServer::new(dummy_relay(), PathBuf::new());
            let reply = server
                .handle_message(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": { "protocolVersion": "2025-11-25", "capabilities": capabilities },
                }))
                .unwrap();
            let extension = reply["result"]["capabilities"]["extensions"].get(APPS_EXTENSION);
            assert_eq!(extension, apps.then(|| json!({})).as_ref());

            let listing = server.handle_message(&list_tools).unwrap();
            let tools = listing["result"]["tools"].as_array().unwrap();
            let names: Vec<_> = tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            if apps {
                assert_eq!(
                    names,
                    [
                        "chrome_stream_stage",
                        "chrome_stream_connect",
                        "chrome_stream_frame",
                        "chrome_stream_input",
                        "chrome_stream_disconnect",
                        "chrome_stream_launch",
                        "chrome_stream_config",
                    ]
                );
                assert_eq!(
                    tools[3]["inputSchema"]["properties"]["targetEpoch"]["type"],
                    "integer"
                );
                assert_eq!(tools[3]["inputSchema"]["required"], json!(["events"]));
                assert_eq!(tools[5]["_meta"]["ui"]["visibility"], json!(["app"]));
                assert_eq!(
                    tools[1]["inputSchema"]["properties"]["mode"]["enum"],
                    json!(["auto", "personal", "remote"])
                );
                assert_eq!(
                    tools[4]["inputSchema"]["properties"]["mode"]["default"],
                    "revoke"
                );
            } else {
                assert_eq!(
                    names,
                    [
                        "chrome_stream_stage",
                        "chrome_stream_connect",
                        "chrome_stream_disconnect"
                    ]
                );
            }
        }

        for blocked in [
            "chrome_stream_frame",
            "chrome_stream_input",
            "chrome_stream_launch",
            "chrome_stream_launch_remote",
        ] {
            let err_reply = server
                .handle_message(&json!({
                    "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": { "name": blocked, "arguments": {} },
                }))
                .unwrap();
            assert_eq!(err_reply["error"]["code"], -32602);
        }

        initialize(&server, json!({}));
        let repeat = initialize(&server, apps_capabilities());
        assert!(repeat["result"]["capabilities"]["extensions"].is_null());
        assert_eq!(
            server.handle_message(&list_tools).unwrap()["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        let server = McpServer::new(dummy_relay(), PathBuf::new());
        initialize(&server, apps_capabilities());
        let repeat = initialize(&server, json!({}));
        assert!(repeat["result"]["capabilities"]["extensions"][APPS_EXTENSION].is_object());
        let input_reply = server
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "chrome_stream_input",
                    "arguments": { "targetId": "t1", "targetEpoch": 7, "events": [{ "action": "click" }] },
                },
            }))
            .unwrap();
        let result = &input_reply["result"]["structuredContent"];
        assert_eq!(result["ok"], false);
        assert_eq!(result["staleTarget"], true);
        assert_eq!(result["epoch"], 8);
        assert_eq!(input_reply["result"]["content"][0]["text"], result["error"]);
    }

    #[test]
    fn mcp_stdio_initialize_resources_and_tools_end_to_end() {
        let dir =
            std::env::temp_dir().join(format!("chrome-stream-mcp-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let html_path = dir.join("panel.html");
        fs::write(
            &html_path,
            "<!doctype html><script>/*__CHROME_STREAM_BOOT__*/</script><div>Remote Cast</div>",
        )
        .unwrap();

        let srv = McpServer::new(dummy_relay(), html_path);
        let input = [
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": { "extensions": { (APPS_EXTENSION): { "mimeTypes": [APP_MIME] } } }
            } }).to_string(),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": { "uri": STAGE_URI } }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "chrome_stream_stage", "arguments": {} } }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "chrome_stream_frame", "arguments": { "targetId": "t-closed", "qualityPreset": "auto", "rttMs": 820 } } }).to_string(),
        ]
        .join("\n")
            + "\n";

        let output = SharedOutput::default();
        run_stdio_loop(srv, Cursor::new(input.into_bytes()), output.clone()).unwrap();
        let responses = output.responses();
        assert_eq!(responses.len(), 6);

        let r1 = responses.iter().find(|r| r["id"] == 1).unwrap();
        assert_eq!(r1["result"]["serverInfo"]["name"], "chrome-stream-mcp");

        let r3 = responses.iter().find(|r| r["id"] == 3).unwrap();
        let html = r3["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(html.contains("window.__CHROME_STREAM_BOOT__="));
        assert!(html.contains(&format!("\"appVersion\":\"{APP_VERSION}\"")));
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(html.contains("\\u003c/script\\u003e"));
        assert!(!html.contains("private-laptop.local"));
        assert!(!html.contains("/var/tmp/private"));
        assert!(!html.contains("secret-uuid"));

        let r4 = responses.iter().find(|r| r["id"] == 4).unwrap();
        let tools = r4["result"]["tools"].as_array().unwrap();
        let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            tool_names,
            vec![
                "chrome_stream_stage",
                "chrome_stream_connect",
                "chrome_stream_frame",
                "chrome_stream_input",
                "chrome_stream_disconnect",
                "chrome_stream_launch",
                "chrome_stream_config",
            ]
        );
        for tool in tools {
            let desc = tool["description"].as_str().unwrap();
            assert!(desc.is_ascii());
        }

        let r5 = responses.iter().find(|r| r["id"] == 5).unwrap();
        assert_eq!(r5["result"]["structuredContent"]["connected"], true);
        assert_eq!(r5["result"]["structuredContent"]["hostname"], "localhost");
        assert!(r5["result"]["structuredContent"]["portFile"]
            .get("path")
            .is_none());
        assert!(r5["result"]["structuredContent"]["portFile"]
            .get("wsUrl")
            .is_none());
        assert!(!r5["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("private-laptop"));

        let r6 = responses.iter().find(|r| r["id"] == 6).unwrap();
        let fsc = &r6["result"]["structuredContent"];
        assert_eq!(fsc["connected"], true);
        assert_eq!(fsc["recovered"], true);
        assert_eq!(fsc["activeTargetId"], "t2");
        assert_eq!(fsc["qualityApplied"], "ultra");

        let in_resp = dispatch_tool_with_cache(
            &dummy_relay(),
            None,
            "chrome_stream_input",
            json!({ "events": [{ "action": "click", "x": 10, "y": 20 }] }),
        );
        assert!(in_resp["structuredContent"]["serverMs"].as_u64().is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn advertised_tool_names_fit_antigravity_64_char_limit_and_launch_alias_works() {
        let tools = tool_definitions(true);
        let list = tools.as_array().unwrap();
        assert!(!list.is_empty());
        for tool in list {
            let name = tool["name"].as_str().unwrap();
            let full = format!("mcp_chrome-stream-mcp_chrome-stream-mcp_{name}");
            assert!(!full.is_empty() && full.len() <= 64);
            assert!(full
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        }
        assert!(!list
            .iter()
            .any(|tool| tool["name"] == "chrome_stream_launch_remote"));

        let relay = dummy_relay();
        for name in ["chrome_stream_launch", "chrome_stream_launch_remote"] {
            let resp = dispatch_tool_with_cache(
                &relay,
                None,
                name,
                json!({ "qualityPreset": "high", "rttMs": 700 }),
            );
            assert_eq!(resp["structuredContent"]["connectionMode"], "remote");
        }
    }

    #[test]
    fn swr_preserves_remote_metadata_and_crisp_pixels_through_standby() {
        let relay = dummy_relay();
        let cache = SwrBootCache::new(Arc::clone(&relay));
        let launched = dispatch_tool_with_cache(
            &relay,
            Some(&cache),
            "chrome_stream_launch",
            json!({ "qualityPreset": "high", "rttMs": 700 }),
        );
        assert_eq!(launched["structuredContent"]["connectionMode"], "remote");
        assert_eq!(
            cache.get_swr(Duration::ZERO).unwrap().metadata["qualityApplied"],
            "high"
        );

        let initial = cache.get_swr(Duration::ZERO).unwrap();
        cache.update_from_tool_result(
            cache.generation(),
            &json!({
                "connected": true, "connectionMode": "remote", "activeTargetId": "t1",
                "unchanged": true, "changed": false, "crisp": true, "format": "webp",
                "seq": 1, "frameHash": "still", "imageBytes": 0, "imageDataUrl": "",
                "page": { "title": "Example", "url": "https://example.test" },
            }),
        );
        let standby = dispatch_tool_with_cache(
            &relay,
            Some(&cache),
            "chrome_stream_disconnect",
            json!({ "mode": "standby" }),
        );
        assert_eq!(standby["structuredContent"]["connected"], true);
        let snapshot = cache.get_swr(Duration::ZERO).unwrap();
        assert_eq!(snapshot.metadata["connectionMode"], "remote");
        assert_eq!(snapshot.metadata["paused"], true);
        assert_eq!(snapshot.metadata["pauseEpoch"], 1);
        assert_eq!(snapshot.metadata["crisp"], true);
        assert_eq!(snapshot.metadata["format"], "webp");
        assert_eq!(snapshot.image.as_ref(), "data:image/webp;base64,QUFB");
        assert!(Arc::ptr_eq(&snapshot.image, &initial.image));

        let before_revoke = cache.generation();
        let revoke = dispatch_tool_with_cache(
            &relay,
            Some(&cache),
            "chrome_stream_disconnect",
            json!({ "mode": "revoke" }),
        );
        assert_eq!(revoke["structuredContent"]["connected"], false);
        cache.update_from_tool_result(
            before_revoke,
            &json!({
                "connected": true, "activeTargetId": "t1", "changed": true,
                "page": { "title": "Old page", "url": "https://example.test" },
                "imageDataUrl": "data:image/webp;base64,QUFB",
            }),
        );
        let snapshot = cache.get_swr(Duration::ZERO).unwrap();
        assert!(snapshot.metadata["connectionMode"].is_null());
        assert!(snapshot.metadata["format"].is_null());
        assert_eq!(snapshot.metadata["connected"], false);
        assert_eq!(snapshot.metadata["crisp"], false);
        assert_eq!(snapshot.metadata["page"]["title"], "");
        assert_eq!(snapshot.metadata["page"]["url"], "");
        assert!(snapshot.image.is_empty());
    }

    #[test]
    fn swr_prewarm_returns_resources_read_and_stage_sub_millisecond() {
        let dir =
            std::env::temp_dir().join(format!("chrome-stream-swr-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let html_path = dir.join("panel.html");
        fs::write(
            &html_path,
            "<!doctype html><script>/*__CHROME_STREAM_BOOT__*/</script><div>Remote Cast</div>",
        )
        .unwrap();

        let srv = McpServer::new(
            Arc::new(DummyRelay {
                delay_ms: 60,
                poll_attempts: AtomicUsize::new(0),
            }),
            html_path,
        );
        initialize(&srv, apps_capabilities());
        srv.prewarm_startup();

        for _ in 0..40 {
            if srv.swr_cache.is_warm() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(srv.swr_cache.is_warm());

        let t0 = Instant::now();
        let r_res = srv
            .handle_message(&json!({ "jsonrpc": "2.0", "id": 10, "method": "resources/read", "params": { "uri": STAGE_URI } }))
            .unwrap();
        let read_us = t0.elapsed().as_micros();

        let t1 = Instant::now();
        let s_res = srv
            .handle_message(&json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": { "name": "chrome_stream_stage", "arguments": {} } }))
            .unwrap();
        let stage_us = t1.elapsed().as_micros();

        assert!(r_res["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("window.__CHROME_STREAM_BOOT__="));
        assert_eq!(s_res["result"]["structuredContent"]["connected"], true);
        assert!(read_us < 10_000, "warm resources/read took {read_us}us");
        assert!(
            stage_us < 10_000,
            "warm chrome_stream_stage took {stage_us}us"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn swr_expired_cache_revalidates_synchronously_on_reopen() {
        struct CountingRelay {
            calls: AtomicUsize,
            connected: std::sync::atomic::AtomicBool,
        }
        impl RelayBackend for CountingRelay {
            fn call(
                &self,
                _method: &str,
                _args: Value,
                _timeout: Duration,
            ) -> Result<Value, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.connected.load(Ordering::SeqCst) {
                    Ok(json!({
                        "connected": true,
                        "activeTargetId": "t-old",
                        "tabs": [{ "targetId": "t-old", "title": "Stale Private Tab", "url": "https://private.test" }],
                        "page": { "title": "Stale Private Tab", "url": "https://private.test" },
                        "changed": true,
                        "imageDataUrl": "data:image/webp;base64,U1RBTEU=",
                    }))
                } else {
                    Ok(json!({
                        "connected": false,
                        "tabs": [],
                        "tabsHash": "empty",
                        "activeTargetId": Value::Null,
                        "page": { "title": "", "url": "" },
                        "changed": false,
                        "unchanged": true,
                        "imageDataUrl": "",
                    }))
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "chrome-stream-swr-expire-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let html_path = dir.join("panel.html");
        fs::write(&html_path, "<script>/*__CHROME_STREAM_BOOT__*/</script>").unwrap();

        let relay = Arc::new(CountingRelay {
            calls: AtomicUsize::new(0),
            connected: std::sync::atomic::AtomicBool::new(true),
        });
        let srv = McpServer::new(Arc::clone(&relay) as Arc<dyn RelayBackend>, html_path);
        initialize(&srv, apps_capabilities());

        let initial = srv.swr_cache.get_swr(Duration::from_millis(500)).unwrap();
        assert_eq!(initial.metadata["connected"], true);
        assert_eq!(relay.calls.load(Ordering::SeqCst), 1);
        relay.connected.store(false, Ordering::SeqCst);

        let burst = srv.swr_cache.get_swr(Duration::from_millis(500)).unwrap();
        assert_eq!(burst.metadata["connected"], true);
        assert_eq!(relay.calls.load(Ordering::SeqCst), 1);

        srv.swr_cache
            .backdate_updated_at(Duration::from_millis(2600));
        let read_res = srv
            .handle_message(&json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "resources/read",
                "params": { "uri": STAGE_URI }
            }))
            .unwrap();
        let html = read_res["result"]["contents"][0]["text"].as_str().unwrap();
        assert_eq!(relay.calls.load(Ordering::SeqCst), 2);
        assert!(html.contains("\"connected\":false"));
        assert!(!html.contains("Stale Private Tab"));
        assert!(!html.contains("U1RBTEU="));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_apps_resources_are_static_and_stage_exposes_only_status() {
        let dir = std::env::temp_dir().join(format!("csm-static-panel-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("panel.html");
        let static_html = "<script>/*__CHROME_STREAM_BOOT__*/</script>";
        fs::write(&path, static_html).unwrap();
        let server = McpServer::new(dummy_relay(), path);
        initialize(&server, json!({ "ui": {} }));
        server.swr_cache.update_from_tool_result(server.swr_cache.generation(), &json!({
            "connected": true, "activeTargetId": "demo", "tabs": [{"title": "Example"}],
            "page": {"title": "Example", "url": "https://example.test"}, "dialog": {"message": "Example"},
            "changed": true, "imageDataUrl": "data:image/webp;base64,QUFB",
        }));
        let result = server.handle_message(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": { "uri": STAGE_URI },
        })).unwrap();
        assert_eq!(result["result"]["contents"][0]["text"], static_html);
        let stage = server.handle_message(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "chrome_stream_stage" },
        })).unwrap();
        let status = &stage["result"]["structuredContent"];
        assert_eq!(status["connected"], true);
        for key in ["tabs", "activeTargetId", "page", "dialog", "imageDataUrl"] {
            assert!(status.get(key).is_none());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn panel_read_errors_omit_absolute_paths() {
        let path = PathBuf::from("/missing-fixture/panel.html");
        let server = McpServer::new(dummy_relay(), path.clone());
        let result = server.handle_message(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": { "uri": STAGE_URI },
        })).unwrap();
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("Failed reading panel HTML"));
        assert!(!message.contains(path.to_str().unwrap()));
    }

    #[test]
    fn stdio_distinguishes_parse_errors_invalid_requests_and_notifications() {
        let input = concat!(
            "{\n",
            "{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}\n",
            "null\n",
            "[]\n",
            "{\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":1}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
        );
        let output = SharedOutput::default();
        let server = McpServer::new(dummy_relay(), PathBuf::new());
        run_stdio_loop(server, Cursor::new(input), output.clone()).unwrap();
        let responses = output.responses();
        assert_eq!(responses.len(), 7);
        assert_eq!(
            responses[0],
            error_response(Value::Null, -32700, "Parse error")
        );
        for response in &responses[1..6] {
            assert_eq!(
                *response,
                error_response(Value::Null, -32600, "Invalid Request")
            );
        }
        assert_eq!(responses[6]["id"], 2);
        assert_eq!(responses[6]["result"], json!({}));
    }

    #[test]
    fn stdio_rejects_an_oversized_request_line() {
        let input = vec![b' '; MAX_MCP_REQUEST_BYTES + 1];
        let output = SharedOutput::default();
        let server = McpServer::new(dummy_relay(), PathBuf::new());
        let err = run_stdio_loop(server, Cursor::new(input), output.clone()).unwrap_err();
        assert!(err.contains("1048576-byte limit"));
        assert_eq!(output.responses()[0]["error"]["code"], -32700);
    }

    #[test]
    fn saturated_workers_return_busy_and_keep_stdin_controls_readable() {
        struct BlockingRelay(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
        impl RelayBackend for BlockingRelay {
            fn call(
                &self,
                _method: &str,
                _args: Value,
                _timeout: Duration,
            ) -> Result<Value, String> {
                self.0.send(()).unwrap();
                self.1
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
                Ok(json!({ "connected": true }))
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = McpServer::new(
            Arc::new(BlockingRelay(entered_tx, Mutex::new(release_rx))),
            PathBuf::new(),
        );
        let mut input = String::new();
        for id in 0..=MAX_CONCURRENT_REQUESTS {
            input.push_str(&format!("{}\n", json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "chrome_stream_connect" },
            })));
        }
        input.push_str(&format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "id": "ping", "method": "ping" })
        ));
        let output = SharedOutput::default();
        let worker_output = output.clone();
        let worker =
            thread::spawn(move || run_stdio_loop(server, Cursor::new(input), worker_output));
        for _ in 0..MAX_CONCURRENT_REQUESTS {
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let (busy, ping) = loop {
            let responses = output.responses();
            let busy = responses
                .iter()
                .find(|reply| reply["id"] == MAX_CONCURRENT_REQUESTS);
            let ping = responses.iter().find(|reply| reply["id"] == "ping");
            if let (Some(busy), Some(ping)) = (busy, ping) {
                break (busy.clone(), ping.clone());
            }
            assert!(
                Instant::now() < deadline,
                "stdio blocked behind its workers"
            );
            thread::yield_now();
        };
        assert_eq!(busy["error"]["code"], -32000);
        assert_eq!(ping["result"], json!({}));
        for _ in 0..MAX_CONCURRENT_REQUESTS {
            release_tx.send(()).unwrap();
        }
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn resources_read_injects_boot_ts_and_disconnected_settings_fallback_without_auto_dialing() {
        struct FailingRelay {
            calls: AtomicUsize,
        }
        impl RelayBackend for FailingRelay {
            fn call(
                &self,
                method: &str,
                _params: Value,
                _timeout: Duration,
            ) -> Result<Value, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                assert!(matches!(method, "boot_snapshot" | "status"));
                Err("relay down".into())
            }
        }

        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "chrome-stream-boot-ts-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let html_path = dir.join("panel.html");
        fs::write(&html_path, "<script>/*__CHROME_STREAM_BOOT__*/</script>").unwrap();

        let srv_warm = McpServer::new(dummy_relay(), html_path.clone());
        initialize(&srv_warm, apps_capabilities());
        let warm_read = srv_warm
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": { "uri": STAGE_URI }
            }))
            .unwrap();
        assert!(warm_read["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"bootTs\":"));

        let store = SettingsStore::new(dir.clone());
        store
            .update_patch(json!({ "lang": "zh-CN", "defaultQuality": "high" }))
            .unwrap();
        let relay = Arc::new(FailingRelay {
            calls: AtomicUsize::new(0),
        });
        let srv_fallback = McpServer::with_settings(
            Arc::clone(&relay) as Arc<dyn RelayBackend>,
            html_path,
            Some(store),
        );
        initialize(&srv_fallback, apps_capabilities());
        let fb_read = srv_fallback
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": { "uri": STAGE_URI }
            }))
            .unwrap();
        let fb_html = fb_read["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(fb_html.contains("\"connected\":false"));
        assert!(fb_html.contains("\"bootTs\":"));
        assert!(fb_html.contains("\"lang\":\"zh-CN\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resources_read_strips_image_data_url_and_stage_refreshes_stale_swr() {
        struct CountingStageRelay {
            calls: AtomicUsize,
            port: std::sync::atomic::AtomicU16,
        }
        impl RelayBackend for CountingStageRelay {
            fn call(
                &self,
                _method: &str,
                _args: Value,
                _timeout: Duration,
            ) -> Result<Value, String> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                let port = self.port.load(Ordering::SeqCst);
                let huge_img = format!("data:image/webp;base64,{}", "A".repeat(100_000));
                Ok(json!({
                    "connected": true,
                    "connectionMode": "remote",
                    "remotePort": port,
                    "activeTargetId": "t1",
                    "tabs": [{ "targetId": "t1", "title": format!("Tab {n}"), "url": "https://example.test" }],
                    "page": { "title": format!("Tab {n}"), "url": "https://example.test" },
                    "changed": true,
                    "seq": n,
                    "frameHash": format!("fh-{n}"),
                    "imageBytes": 75_000,
                    "imageDataUrl": huge_img,
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "chrome-stream-strip-img-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let html_path = dir.join("panel.html");
        fs::write(&html_path, "<script>/*__CHROME_STREAM_BOOT__*/</script>").unwrap();

        let relay = Arc::new(CountingStageRelay {
            calls: AtomicUsize::new(0),
            port: std::sync::atomic::AtomicU16::new(9222),
        });
        let srv = McpServer::new(Arc::clone(&relay) as Arc<dyn RelayBackend>, html_path);
        initialize(&srv, apps_capabilities());

        let r1 = srv
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": { "uri": STAGE_URI }
            }))
            .unwrap();
        let html = r1["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(html.len() < 4096);
        assert!(!html.contains("imageDataUrl"));
        assert!(html.contains("\"changed\":false"));
        assert!(html.contains("\"seq\":0"));
        assert!(html.contains("\"frameHash\":\"\""));
        assert_eq!(
            srv.swr_cache.get_swr(Duration::ZERO).unwrap().image.len(),
            100_023
        );

        relay.port.store(9333, Ordering::SeqCst);
        srv.swr_cache
            .backdate_updated_at(Duration::from_millis(600));
        let stage = srv
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "chrome_stream_stage", "arguments": {} }
            }))
            .unwrap();
        assert_eq!(stage["result"]["structuredContent"]["remotePort"], 9333);
        assert_eq!(relay.calls.load(Ordering::SeqCst), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resources_read_rewrites_byte0_ssr_theme() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("chrome-stream-ssr-theme-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let html_path = dir.join("panel.html");
        fs::write(
            &html_path,
            "<!doctype html><html lang=\"en\" style=\"background:#0B0D12;color-scheme:dark\"><head><meta name=\"color-scheme\" content=\"dark\"></head><body style=\"background:#0B0D12\"><script type=\"module\">/*__CHROME_STREAM_BOOT__*/</script></body></html>",
        )
        .unwrap();

        let settings = Some(SettingsStore::new(dir.clone()));
        let srv = McpServer::with_settings(dummy_relay(), html_path, settings);
        initialize(&srv, apps_capabilities());

        let cfg = srv
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "chrome_stream_config", "arguments": { "action": "update", "patch": { "theme": "system", "lastHostTheme": "light" } } }
            }))
            .unwrap();
        assert_eq!(
            cfg["result"]["structuredContent"]["settings"]["lastHostTheme"],
            "light"
        );

        let light_res = srv
            .handle_message(&json!({
                "jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": { "uri": STAGE_URI }
            }))
            .unwrap();
        let light_html = light_res["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(light_html
            .contains("data-theme=\"light\" style=\"background:#F8FAFD;color-scheme:light\""));
        assert!(light_html.contains("<meta name=\"color-scheme\" content=\"light\">"));
        assert!(light_html.contains("<body style=\"background:#F8FAFD\">"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdio_streams_tool_reply_with_out_of_band_image_as_valid_json_rpc() {
        use crate::relay::ipc::RelayReply;

        struct ZeroCopyFrameRelay;
        impl RelayBackend for ZeroCopyFrameRelay {
            fn call(&self, _m: &str, _p: Value, _t: Duration) -> Result<Value, String> {
                Ok(json!({ "connected": true }))
            }
            fn call_reply(
                &self,
                method: &str,
                _p: Value,
                _t: Duration,
            ) -> Result<RelayReply, String> {
                assert_eq!(method, "poll_frame");
                Ok(RelayReply::WithImage {
                    meta: json!({
                        "connected": true,
                        "activeTargetId": "t1",
                        "changed": true,
                        "unchanged": false,
                        "seq": 3,
                        "frameHash": "hash-3",
                        "imageBytes": 3,
                        "tabsHash": "th",
                    }),
                    image_data_url: Arc::from("data:image/jpeg;base64,QUFB"),
                })
            }
        }

        let srv = McpServer::new(Arc::new(ZeroCopyFrameRelay), PathBuf::new());
        let input = [
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": apps_capabilities()
            } })
            .to_string(),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "chrome_stream_frame", "arguments": {}
            } })
            .to_string(),
        ]
        .join("\n")
            + "\n";
        let output = SharedOutput::default();
        run_stdio_loop(srv, Cursor::new(input.into_bytes()), output.clone()).unwrap();
        let responses = output.responses();
        let r2 = responses.iter().find(|r| r["id"] == 2).unwrap();
        assert_eq!(
            r2["result"]["structuredContent"]["imageDataUrl"],
            "data:image/jpeg;base64,QUFB"
        );
        assert_eq!(r2["result"]["structuredContent"]["seq"], 3);
        assert_eq!(r2["result"]["content"][0]["text"], "Frame #3");
    }
}
