use serde_json::{json, Value};

pub const STAGE_URI: &str = "ui://chrome-stream-mcp/stage";
pub const APP_MIME: &str = "text/html;profile=mcp-app";

const QUALITY_ENUM: &[&str] = &["auto", "ultra", "low", "medium", "high"];
const INPUT_ACTIONS: &[&str] = &[
    "click",
    "mousedown",
    "mouseup",
    "mousemove",
    "scroll",
    "type",
    "key",
    "dialog",
    "navigate",
    "back",
    "forward",
    "reload",
    "switch_tab",
    "new_tab",
    "close_tab",
    "pause",
    "resume",
    "disconnect",
];

pub fn is_app_only_tool(name: &str) -> bool {
    matches!(
        name,
        "chrome_stream_frame"
            | "chrome_stream_input"
            | "chrome_stream_launch"
            | "chrome_stream_launch_remote"
            | "chrome_stream_config"
    )
}

fn app_only_meta() -> Value {
    json!({ "ui": { "visibility": ["app"] } })
}

fn quality_schema() -> Value {
    json!({ "type": "string", "enum": QUALITY_ENUM })
}

fn nonneg_int() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn opt_str_enum(values: &[&str]) -> Value {
    let mut list: Vec<Value> = values.iter().map(|s| json!(s)).collect();
    list.push(Value::Null);
    json!({ "type": ["string", "null"], "enum": list })
}

fn opt_int_range(min: i64, max: i64) -> Value {
    json!({ "type": ["integer", "null"], "minimum": min, "maximum": max })
}

pub fn tool_definitions(include_app_only: bool) -> Value {
    let mut tools = vec![
        json!({
            "name": "chrome_stream_stage",
            "title": "Remote Cast",
            "description": "Open the Remote Cast live browser stage to view and interactively control local Google Chrome tabs without auto-connecting.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "_meta": {
                "ui": { "resourceUri": STAGE_URI },
                "com.google.antigravity/ui": {
                    "entrypoints": [
                        { "type": "global", "title": "Remote Cast" },
                        { "type": "aux_pane", "title": "Remote Cast" }
                    ]
                }
            }
        }),
        json!({
            "name": "chrome_stream_connect",
            "title": "Connect Remote Cast",
            "description": "Connect or verify the persistent local Chrome DevTools session and warm the active tab screencast.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "qualityPreset": quality_schema(),
                    "rttMs": { "type": "number", "minimum": 0 },
                    "mode": { "type": "string", "enum": ["auto", "personal", "remote"], "default": "auto" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "chrome_stream_frame",
            "title": "Poll Screencast Frame",
            "description": "App-only tool: poll the active tab screencast frame, tab state, and modal JS dialog status without auto-dialing when disconnected.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targetId": { "type": "string" },
                    "sinceSeq": nonneg_int(),
                    "lastFrameHash": { "type": "string" },
                    "if_hash": { "type": "string" },
                    "ifHash": { "type": "string" },
                    "knownTabsHash": { "type": "string" },
                    "knownSettingsGen": nonneg_int(),
                    "qualityPreset": quality_schema(),
                    "rttMs": { "type": "number", "minimum": 0 },
                    "waitMs": { "type": "integer", "minimum": 0, "maximum": 1500 },
                    "forceRefresh": { "type": "boolean" }
                },
                "additionalProperties": false
            },
            "_meta": app_only_meta()
        }),
        json!({
            "name": "chrome_stream_input",
            "title": "Dispatch Interactive Input Batch",
            "description": "App-only tool: dispatch coalesced mouse, drag, wheel, touch, keyboard, shortcut, IME, dialog, navigation, and tab events.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targetId": { "type": "string" },
                    "targetEpoch": nonneg_int(),
                    "includeFrame": { "type": "boolean" },
                    "sinceSeq": nonneg_int(),
                    "lastFrameHash": { "type": "string" },
                    "knownTabsHash": { "type": "string" },
                    "knownSettingsGen": nonneg_int(),
                    "qualityPreset": quality_schema(),
                    "rttMs": { "type": "number", "minimum": 0 },
                    "events": {
                        "type": "array",
                        "maxItems": 256,
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "enum": INPUT_ACTIONS },
                                "targetId": { "type": "string" },
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "button": { "type": "string", "enum": ["left", "right", "middle", "none"] },
                                "buttons": { "type": "integer", "minimum": 0, "maximum": 7 },
                                "clickCount": { "type": "integer", "minimum": 1, "maximum": 3 },
                                "modifiers": { "type": "integer", "minimum": 0, "maximum": 15 },
                                "deltaX": { "type": "number" },
                                "deltaY": { "type": "number" },
                                "text": { "type": "string" },
                                "pressEnter": { "type": "boolean" },
                                "key": { "type": "string" },
                                "repeat": { "type": "integer", "minimum": 1, "maximum": 20 },
                                "url": { "type": "string" },
                                "accept": { "type": "boolean" },
                                "promptText": { "type": "string" }
                            },
                            "required": ["action"]
                        }
                    }
                },
                "required": ["events"],
                "additionalProperties": false
            },
            "_meta": app_only_meta()
        }),
        json!({
            "name": "chrome_stream_disconnect",
            "title": "Disconnect Remote Cast",
            "description": "Stop screencast streaming. Use mode=\"standby\" (recommended) to drop to 0 FPS while keeping Chrome's Allow permission warm, or mode=\"revoke\" (default) to close the debugging session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["standby", "revoke"], "default": "revoke" }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "chrome_stream_launch",
            "title": "Launch Separate Chrome",
            "description": "App-only tool: open or reuse an isolated loopback Chrome profile without permission prompts and warm the active tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "qualityPreset": quality_schema(),
                    "rttMs": { "type": "number", "minimum": 0 }
                },
                "additionalProperties": false
            },
            "_meta": app_only_meta()
        }),
        json!({
            "name": "chrome_stream_config",
            "title": "Configure Remote Cast",
            "description": "App-only tool: read or atomically update Remote Cast settings.json preferences with live hot-reload.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "update"] },
                    "patch": {
                        "type": "object",
                        "properties": {
                            "lang": opt_str_enum(&["auto", "en", "zh-CN"]),
                            "defaultQuality": opt_str_enum(QUALITY_ENUM),
                            "defaultConnectMode": opt_str_enum(&["auto", "personal", "remote"]),
                            "bgPollIntervalSec": opt_int_range(-1, 300),
                            "idlePauseSec": opt_int_range(0, 300),
                            "debugPort": opt_int_range(1, 65535),
                            "remotePort": opt_int_range(1, 65535),
                            "newTabUrl": { "type": ["string", "null"] },
                            "portFile": { "type": ["string", "null"] },
                            "userDataDir": { "type": ["string", "null"] },
                            "wheelCoalesceMs": opt_int_range(20, 500),
                            "theme": opt_str_enum(&["system", "light", "dark"]),
                            "lastHostTheme": opt_str_enum(&["light", "dark"])
                        },
                        "additionalProperties": false
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            },
            "_meta": app_only_meta()
        }),
    ];
    if !include_app_only {
        tools.retain(|tool| {
            tool.pointer("/_meta/ui/visibility")
                .and_then(Value::as_array)
                .is_none_or(|v| !v.iter().any(|s| s == "app") || v.iter().any(|s| s == "model"))
        });
    }
    Value::Array(tools)
}
