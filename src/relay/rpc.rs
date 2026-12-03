use crate::cdp::client::{CdpClient, FrameReply, InputBatchParams, InputEvent, PollFrameParams};
use crate::config::RELAY_VERSION;
use crate::stream::dedup::hash_tabs;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

pub(crate) fn rpc_response(
    cdp: &Arc<CdpClient>,
    data_dir: &Path,
    method: &str,
    params: Value,
    id: Value,
) -> Value {
    match dispatch_rpc(cdp, data_dir, method, params) {
        Ok(result) => json!({ "id": id, "result": result }),
        Err(err) => json!({ "id": id, "error": err }),
    }
}

pub(crate) fn dispatch_frame_rpc(
    cdp: &Arc<CdpClient>,
    method: &str,
    params: Value,
) -> Result<FrameReply, String> {
    match method {
        "poll_frame" => {
            let parsed: PollFrameParams = serde_json::from_value(params).unwrap_or_default();
            cdp.poll_frame_reply(parsed).map_err(|e| e.message)
        }
        "input" => {
            let parsed: InputBatchParams = serde_json::from_value(params)
                .map_err(|err| format!("Invalid input batch: {err}"))?;
            cdp.dispatch_input_batch_reply(parsed)
                .map_err(|e| e.message)
        }
        other => Err(format!("Unknown relay method: {other}")),
    }
}

pub(crate) fn dispatch_rpc(
    cdp: &Arc<CdpClient>,
    data_dir: &Path,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let pid = std::process::id();
    match method {
        "ping" => Ok(json!({
            "ok": true,
            "pid": pid,
            "version": RELAY_VERSION,
            "connected": cdp.is_connected(),
            "connecting": cdp.is_connecting(),
            "handoff": true,
        })),
        "status" => Ok(cdp.status_snapshot(pid, RELAY_VERSION)),
        "boot_snapshot" => {
            let qp = params
                .get("qualityPreset")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let rtt = params.get("rttMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
            Ok(cdp.boot_snapshot(pid, RELAY_VERSION, qp, rtt))
        }
        "warm" => {
            let qp = params
                .get("qualityPreset")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
            let rtt = params.get("rttMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
            cdp.warm_in_background(qp, rtt);
            Ok(json!({ "ok": true, "connected": cdp.is_connected() }))
        }
        "connect" | "launch_remote" => {
            let qp = params
                .get("qualityPreset")
                .and_then(Value::as_str)
                .unwrap_or("low");
            let rtt = params.get("rttMs").and_then(Value::as_f64).unwrap_or(0.0);
            if method == "launch_remote" {
                cdp.launch_remote(data_dir)
            } else {
                match params.get("mode").map(|mode| mode.as_str().unwrap_or("")) {
                    None => cdp.ensure_connected(),
                    Some(mode) => cdp.ensure_connected_with_mode(mode),
                }
            }
            .map_err(|e| e.message)?;
            cdp.resume();
            let (active_tid, tabs) = cdp
                .resolve_target_id(cdp.active_target_id().as_deref(), true, true)
                .map_err(|e| e.message)?;
            if let Some(tid) = active_tid.as_deref() {
                if cdp.active_dialog().is_null() {
                    let _ = cdp.ensure_screencast(tid, qp, rtt);
                }
            }
            if method == "connect" {
                let connection_mode = cdp.connection_mode();
                return Ok(json!({
                    "ok": connection_mode.is_some(),
                    "connected": connection_mode.is_some(),
                    "connectionMode": connection_mode,
                    "remotePort": cdp.connected_remote_port(),
                    "paused": cdp.is_paused(),
                    "pauseEpoch": cdp.pause_epoch(),
                    "screencastPausedIdle": false,
                    "noTabs": active_tid.is_none(),
                    "hostname": "localhost",
                    "locale": crate::i18n::current_lang().as_str(),
                    "activeTargetId": active_tid,
                    "dialog": cdp.active_dialog(),
                    "epoch": cdp.tab_epoch(),
                    "tabs": tabs,
                    "tabsHash": hash_tabs(&tabs),
                    "portFile": cdp.public_port_file(),
                }));
            }
            let mut state = cdp.boot_snapshot(pid, RELAY_VERSION, Some(qp), rtt);
            state["ok"] = state["connected"].clone();
            Ok(state)
        }
        "tabs" => {
            let action = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("list");
            let target_id = params
                .get("targetId")
                .and_then(Value::as_str)
                .map(String::from);
            let url = params.get("url").and_then(Value::as_str).map(String::from);
            match action {
                "close" => close_requested_tab(cdp, &params),
                "switch" => cdp
                    .dispatch_input_batch(InputBatchParams {
                        target_id: target_id.clone(),
                        target_epoch: None,
                        events: vec![InputEvent {
                            action: "switch_tab".into(),
                            target_id,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                    .map_err(|e| e.message),
                "new" => cdp
                    .dispatch_input_batch(InputBatchParams {
                        target_id: None,
                        target_epoch: None,
                        events: vec![InputEvent {
                            action: "new_tab".into(),
                            url,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                    .map_err(|e| e.message),
                _ => {
                    if !cdp.is_connected() {
                        return Ok(json!({
                            "ok": false,
                            "connected": false,
                            "activeTargetId": Value::Null,
                            "epoch": cdp.tab_epoch(),
                            "tabs": [],
                            "tabsHash": "empty",
                        }));
                    }
                    let tabs = cdp.list_tabs(true).map_err(|e| e.message)?;
                    Ok(json!({
                        "ok": true,
                        "connected": cdp.is_connected(),
                        "activeTargetId": cdp.active_target_id(),
                        "epoch": cdp.tab_epoch(),
                        "tabs": tabs,
                        "tabsHash": hash_tabs(&tabs),
                    }))
                }
            }
        }
        "poll_frame" | "input" => {
            dispatch_frame_rpc(cdp, method, params).map(FrameReply::into_value)
        }
        "navigate" => {
            let nav_action = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("goto");
            let target_id = params
                .get("targetId")
                .and_then(Value::as_str)
                .map(String::from);
            let url = params.get("url").and_then(Value::as_str).map(String::from);
            let mapped = match nav_action {
                "back" => "back",
                "forward" => "forward",
                "reload" => "reload",
                _ => "navigate",
            };
            cdp.dispatch_input_batch(InputBatchParams {
                target_id: target_id.clone(),
                target_epoch: params.get("targetEpoch").and_then(Value::as_u64),
                events: vec![InputEvent {
                    action: mapped.into(),
                    target_id,
                    url,
                    ..Default::default()
                }],
                ..Default::default()
            })
            .map_err(|e| e.message)
        }
        "close_tab" => close_requested_tab(cdp, &params),
        "pause" | "resume" => {
            if method == "pause" {
                cdp.pause();
            } else {
                cdp.resume();
            }
            let (connected, paused, pause_epoch) = cdp.pause_status();
            Ok(json!({
                "ok": true,
                "connected": connected,
                "connectionMode": cdp.connection_mode(),
                "remotePort": cdp.connected_remote_port(),
                "paused": paused,
                "pauseEpoch": pause_epoch,
                "portFile": cdp.public_port_file(),
            }))
        }
        "disconnect" => {
            let mode = params
                .get("mode")
                .map_or("revoke", |mode| mode.as_str().unwrap_or(""));
            match mode {
                "standby" => cdp.pause(),
                "revoke" => cdp.disconnect(),
                _ => return Err("Invalid disconnect mode. Expected standby or revoke.".into()),
            }
            let (connected, paused, pause_epoch) = cdp.pause_status();
            Ok(json!({
                "ok": true,
                "connected": connected,
                "connectionMode": cdp.connection_mode(),
                "remotePort": cdp.connected_remote_port(),
                "paused": paused,
                "standby": mode == "standby" && paused,
                "mode": mode,
                "pauseEpoch": pause_epoch,
                "screencastPausedIdle": false,
                "portFile": cdp.public_port_file_cached(),
                "locale": crate::i18n::current_lang().as_str(),
            }))
        }
        "shutdown" => {
            let force = params.get("force").and_then(Value::as_bool) == Some(true);
            if !force && (cdp.is_connected() || cdp.is_connecting()) {
                Ok(json!({
                    "ok": false,
                    "stopping": false,
                    "connected": true,
                    "reason": "active_session",
                }))
            } else {
                Ok(json!({ "ok": true, "stopping": true }))
            }
        }
        other => Err(format!("Unknown relay method: {other}")),
    }
}

fn close_requested_tab(cdp: &Arc<CdpClient>, params: &Value) -> Result<Value, String> {
    let target_id = params["targetId"].as_str();
    let epoch = match &params["targetEpoch"] {
        Value::Null => None,
        value => Some(value.as_u64().ok_or("Invalid targetEpoch for close_tab")?),
    };
    let quality = params["qualityPreset"].as_str();
    cdp.close_tab(target_id, epoch, quality)
        .map_err(|err| err.message)
}
