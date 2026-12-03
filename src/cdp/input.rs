use crate::cdp::client::{CdpClient, CdpError, FrameReply, InputBatchParams, CMD_TIMEOUT};
use crate::cdp::targets::is_valid_target_id;
use crate::i18n::current_lang;
use crate::stream::dedup::{hash_tabs, normalize_url};
use crate::stream::profiles::TabInfo;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MAX_INPUT_BATCH_EVENTS: usize = 256;

/// Stateless input/navigation dispatcher operating on `CdpClient`'s orthogonal
/// `TabStateStore` and `FramePipeline` via explicit methods.
pub struct InputDispatcher;

impl InputDispatcher {
    pub fn dispatch_batch(
        client: &Arc<CdpClient>,
        params: InputBatchParams,
    ) -> Result<Value, CdpError> {
        Self::dispatch_batch_reply(client, params).map(FrameReply::into_value)
    }

    /// Dispatches batched input/tab/dialog events WITHOUT ever auto-dialing Chrome when disconnected.
    pub fn dispatch_batch_reply(
        client: &Arc<CdpClient>,
        params: InputBatchParams,
    ) -> Result<FrameReply, CdpError> {
        let t_start = Instant::now();
        if params.events.len() > MAX_INPUT_BATCH_EVENTS {
            return Err(CdpError::new(format!(
                "Input batch exceeds maximum of {MAX_INPUT_BATCH_EVENTS} events"
            )));
        }
        if !client.is_connected() {
            if params.events.iter().any(|ev| ev.action == "disconnect") {
                return Ok(FrameReply::meta_only(Self::disconnect(client, t_start)));
            }
            return Ok(FrameReply::meta_only(json!({
                "ok": false,
                "connected": false,
                "paused": false,
                "pauseEpoch": client.pause_epoch(),
                "screencastPausedIdle": false,
                "portFile": client.public_port_file(),
                "locale": current_lang().as_str(),
                "serverMs": t_start.elapsed().as_millis() as u64,
            })));
        }

        let has_disconnect = params.events.iter().any(|ev| ev.action == "disconnect");
        let early_before_disconnect = |mut res: Value| {
            if has_disconnect {
                res["unconfirmed"] = json!(true);
            }
            Ok(FrameReply::meta_only(res))
        };
        let pre_input_seq = {
            let mut cap = client.capture.lock().unwrap();
            if params.rtt_ms > 0.0 || params.quality_preset != "auto" {
                cap.select_profile(
                    &params.quality_preset,
                    (params.rtt_ms > 0.0).then_some(params.rtt_ms),
                );
            }
            cap.frame_seq
        };
        let mut was_idle_paused = false;
        let mut tab_mutated = false;
        let mut nav_mutated = false;
        let mut recovered = false;
        let mut latest_tabs: Option<Vec<TabInfo>> = None;
        let mut batch_epoch = params.target_epoch;
        let mut batch_target: Option<String> = None;

        for ev in &params.events {
            let action = ev.action.as_str();
            if action.is_empty() {
                continue;
            }
            if action == "disconnect" {
                return Ok(FrameReply::meta_only(Self::disconnect(client, t_start)));
            }
            if action == "pause" {
                client.capture.lock().unwrap().mark_poll();
                client.pause();
                return early_before_disconnect(json!({
                    "ok": true,
                    "connected": client.is_connected(),
                    "paused": true,
                    "pauseEpoch": client.pause_epoch(),
                    "screencastPausedIdle": false,
                    "portFile": client.public_port_file(),
                    "serverMs": t_start.elapsed().as_millis() as u64,
                }));
            }
            if matches!(action, "resume" | "new_tab" | "switch_tab") {
                was_idle_paused |= client.capture.lock().unwrap().notify_activity();
            }
            if action == "resume" {
                client.resume();
                continue;
            }
            if action == "new_tab" {
                Self::open_tab(client, ev.url.as_deref())?;
                tab_mutated = true;
                continue;
            }
            if action == "close_tab" {
                let tid = ev.target_id.as_deref().or(params.target_id.as_deref());
                let mut res = client.close_tab(tid, batch_epoch, None)?;
                if res["ok"] == false {
                    res["serverMs"] = json!(t_start.elapsed().as_millis() as u64);
                    return early_before_disconnect(res);
                }
                if let Some(parsed) = res
                    .get("tabs")
                    .and_then(|arr| serde_json::from_value::<Vec<TabInfo>>(arr.clone()).ok())
                {
                    latest_tabs = Some(parsed);
                }
                tab_mutated = true;
                continue;
            }
            if action == "switch_tab" {
                let req = ev.target_id.as_deref().or(params.target_id.as_deref());
                let (tabs_out, rec) = Self::switch_tab(client, req)?;
                if let Some(t) = tabs_out {
                    latest_tabs = Some(t);
                }
                recovered |= rec;
                tab_mutated = true;
                continue;
            }
            if !matches!(
                action,
                "click"
                    | "mousedown"
                    | "mouseup"
                    | "mousemove"
                    | "scroll"
                    | "type"
                    | "key"
                    | "dialog"
                    | "navigate"
                    | "back"
                    | "forward"
                    | "reload"
            ) {
                continue;
            }

            let current_epoch = client.tab_epoch();
            let expected_epoch = *batch_epoch.get_or_insert(current_epoch);
            if expected_epoch != current_epoch {
                return early_before_disconnect(Self::stale_target(
                    client,
                    "The tab epoch changed",
                    t_start,
                ));
            }
            let bound_target = params.target_id.as_deref().or(batch_target.as_deref());
            if let (Some(et), Some(bt)) = (ev.target_id.as_deref(), bound_target) {
                if et != bt {
                    return early_before_disconnect(Self::stale_target(
                        client,
                        "The event target differs from the batch target",
                        t_start,
                    ));
                }
            }
            client.list_tabs(batch_target.is_none())?;
            let ask_tid = ev.target_id.as_deref().or(bound_target);
            let target = client
                .tabs
                .lock()
                .unwrap()
                .validate_input_target(ask_tid, expected_epoch);
            let tid = match target {
                Ok(Some(tid)) => tid,
                Ok(None) if action == "navigate" => {
                    was_idle_paused |= client.capture.lock().unwrap().notify_activity();
                    Self::open_tab(client, ev.url.as_deref())?;
                    tab_mutated = true;
                    continue;
                }
                Ok(None) => {
                    return early_before_disconnect(Self::stale_target(
                        client,
                        "No active tab",
                        t_start,
                    ));
                }
                Err(reason) => {
                    return early_before_disconnect(Self::stale_target(client, reason, t_start));
                }
            };
            batch_target.get_or_insert_with(|| tid.clone());
            let sid = match client.attach(&tid) {
                Ok(sid) => sid,
                Err(err) if err.is_target_gone() && client.is_connected() => {
                    client.handle_target_gone(&tid, true);
                    return early_before_disconnect(Self::stale_target(
                        client,
                        "The input target closed",
                        t_start,
                    ));
                }
                Err(err) => return Err(err),
            };
            let check = {
                let mut tabs = client.tabs.lock().unwrap();
                let check = tabs.validate_input_target(Some(&tid), expected_epoch);
                if check.is_ok()
                    && matches!(
                        action,
                        "click" | "mousedown" | "mouseup" | "key" | "type" | "navigate"
                    )
                {
                    tabs.mark_popup_trigger();
                }
                check
            };
            if let Err(reason) = check {
                return early_before_disconnect(Self::stale_target(client, reason, t_start));
            }
            was_idle_paused |= client.capture.lock().unwrap().begin_input();
            let step_res = Self::dispatch_page_event(client, &tid, &sid, ev, &mut nav_mutated);
            {
                let tabs = client.tabs.lock().unwrap();
                let still_active = tabs.tab_epoch == expected_epoch
                    && tabs.active_target_id.as_deref() == Some(&tid);
                client
                    .capture
                    .lock()
                    .unwrap()
                    .finish_input(still_active && step_res.is_ok());
            }
            client.notify_frame_waiters();

            if let Err(err) = step_res {
                if err.is_target_gone() && client.is_connected() {
                    client.handle_target_gone(&tid, true);
                    return early_before_disconnect(Self::stale_target(
                        client,
                        "The input target closed",
                        t_start,
                    ));
                }
                return Err(err);
            }
        }

        let (active_now, is_paused_now) = {
            let ts = client.tabs.lock().unwrap();
            (ts.active_target_id.clone(), ts.paused)
        };
        let (wake_tid, wake_q) = {
            let cap = client.capture.lock().unwrap();
            let need_sc = !is_paused_now
                && !params.include_frame
                && (was_idle_paused
                    || (tab_mutated
                        && active_now.is_some()
                        && cap.screencast_target_id != active_now));
            (
                need_sc.then_some(active_now).flatten(),
                cap.screencast_quality.clone(),
            )
        };
        if !is_paused_now {
            if let Some(tid) = wake_tid {
                if !client.tabs.lock().unwrap().has_dialog(&tid) {
                    let _ = client.ensure_screencast(&tid, &wake_q, 0.0);
                }
            }
        }

        let tabs = if tab_mutated || nav_mutated {
            match latest_tabs {
                Some(t) => t,
                None => client.list_tabs(true)?,
            }
        } else {
            client.tabs.lock().unwrap().cached_tabs.clone()
        };
        let (active_tid, epoch, paused, pause_epoch, dialog) = {
            let ts = client.tabs.lock().unwrap();
            (
                ts.active_target_id.clone(),
                ts.tab_epoch,
                ts.paused,
                ts.pause_epoch,
                ts.active_dialog_value(),
            )
        };
        let seq = client.capture.lock().unwrap().frame_seq;

        let mut resp = json!({
            "ok": true,
            "connected": client.is_connected(),
            "paused": paused,
            "pauseEpoch": pause_epoch,
            "screencastPausedIdle": false,
            "noTabs": tabs.is_empty() && active_tid.is_none(),
            "recovered": recovered,
            "activeTargetId": active_tid,
            "dialog": dialog,
            "epoch": epoch,
            "tabsHash": hash_tabs(&tabs),
            "seq": seq,
        });
        if tab_mutated || nav_mutated {
            resp["tabs"] = json!(tabs);
        }
        let image_frame = crate::cdp::capture::piggyback_post_input_frame_reply(
            client,
            &mut resp,
            &params,
            pre_input_seq,
            &tabs,
            tab_mutated || nav_mutated,
        );
        resp["serverMs"] = json!(t_start.elapsed().as_millis() as u64);
        Ok(FrameReply {
            meta: resp,
            image_frame,
        })
    }

    fn switch_tab(
        client: &Arc<CdpClient>,
        req: Option<&str>,
    ) -> Result<(Option<Vec<TabInfo>>, bool), CdpError> {
        let cur_tabs = client.list_tabs(false)?;
        let active = client.active_target_id();
        let chosen = req
            .and_then(|id| cur_tabs.iter().find(|tab| tab.target_id == id))
            .or_else(|| {
                cur_tabs
                    .iter()
                    .find(|tab| Some(tab.target_id.as_str()) == active.as_deref())
            })
            .or_else(|| cur_tabs.first());
        let Some(tid) = chosen.map(|tab| tab.target_id.as_str()) else {
            client.stop_screencast();
            client.tabs.lock().unwrap().clear_no_tabs();
            client.capture.lock().unwrap().clear_latest_frame();
            return Ok((Some(cur_tabs), false));
        };
        match client.attach(tid) {
            Ok(_) => {
                client.tabs.lock().unwrap().set_active_target(tid, true);
                client.sync_focus_emulation(Some(tid));
                client.capture.lock().unwrap().clear_latest_frame();
                Ok((None, false))
            }
            Err(err) if err.is_target_gone() && client.is_connected() => {
                client.handle_target_gone(tid, true);
                let (fb_tid, fb_tabs) = client.resolve_target_id(None, true, true)?;
                if let Some(fb) = fb_tid {
                    if client.attach(&fb).is_ok() {
                        client.sync_focus_emulation(Some(&fb));
                    }
                }
                Ok((Some(fb_tabs), true))
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_mouse(
        client: &Arc<CdpClient>,
        sid: &str,
        kind: &str,
        x: i64,
        y: i64,
        button: &str,
        buttons: u8,
        click_count: Option<u8>,
        mods: i32,
    ) -> Result<(), CdpError> {
        let mut payload = json!({
            "type": kind,
            "x": x,
            "y": y,
            "button": button,
            "buttons": buttons,
            "modifiers": mods,
        });
        if let Some(cc) = click_count {
            payload["clickCount"] = json!(cc);
        }
        client.send_cdp("Input.dispatchMouseEvent", payload, Some(sid), CMD_TIMEOUT)?;
        Ok(())
    }

    fn dispatch_page_event(
        client: &Arc<CdpClient>,
        tid: &str,
        sid: &str,
        ev: &crate::cdp::client::InputEvent,
        nav_mutated: &mut bool,
    ) -> Result<(), CdpError> {
        let mods = ev.modifiers.unwrap_or(0).clamp(0, 15);
        let coord = |v: Option<f64>, def: f64| v.unwrap_or(def).max(0.0).round() as i64;
        match ev.action.as_str() {
            "dialog" => {
                let mut dlg_params = json!({ "accept": ev.accept.unwrap_or(true) });
                if let Some(pt) = ev.prompt_text.as_deref().or(ev.text.as_deref()) {
                    dlg_params["promptText"] = json!(pt);
                }
                let res = client.send_cdp(
                    "Page.handleJavaScriptDialog",
                    dlg_params,
                    Some(sid),
                    Duration::from_secs(5),
                );
                client.tabs.lock().unwrap().clear_dialog(tid);
                if let Err(err) = res {
                    if !err.message.to_ascii_lowercase().contains("no dialog") {
                        return Err(err);
                    }
                }
            }
            "mousemove" => {
                let btns = ev.buttons.unwrap_or(0);
                let btn = match ev.button.as_deref() {
                    Some(b @ ("left" | "right" | "middle")) => b,
                    _ if btns & 1 != 0 => "left",
                    _ if btns & 2 != 0 => "right",
                    _ if btns & 4 != 0 => "middle",
                    _ => "none",
                };
                Self::dispatch_mouse(
                    client,
                    sid,
                    "mouseMoved",
                    coord(ev.x, 0.0),
                    coord(ev.y, 0.0),
                    btn,
                    btns,
                    None,
                    mods,
                )?;
            }
            "mousedown" | "mouseup" => {
                let (btn, default_mask) = mouse_button_and_mask(ev.button.as_deref());
                let is_down = ev.action == "mousedown";
                let btns = ev.buttons.unwrap_or(if is_down { default_mask } else { 0 });
                let count = ev.click_count.unwrap_or(1).clamp(1, 3);
                Self::dispatch_mouse(
                    client,
                    sid,
                    if is_down {
                        "mousePressed"
                    } else {
                        "mouseReleased"
                    },
                    coord(ev.x, 0.0),
                    coord(ev.y, 0.0),
                    btn,
                    btns,
                    Some(count),
                    mods,
                )?;
            }
            "click" => {
                let (cx, cy) = (coord(ev.x, 0.0), coord(ev.y, 0.0));
                let (btn, mask) = mouse_button_and_mask(ev.button.as_deref());
                let count = ev.click_count.unwrap_or(1).clamp(1, 3);
                Self::dispatch_mouse(client, sid, "mouseMoved", cx, cy, "none", 0, None, mods)?;
                Self::dispatch_mouse(
                    client,
                    sid,
                    "mousePressed",
                    cx,
                    cy,
                    btn,
                    mask,
                    Some(count),
                    mods,
                )?;
                Self::dispatch_mouse(
                    client,
                    sid,
                    "mouseReleased",
                    cx,
                    cy,
                    btn,
                    0,
                    Some(count),
                    mods,
                )?;
            }
            "scroll" => {
                client.send_cdp(
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseWheel",
                        "x": coord(ev.x, 500.0),
                        "y": coord(ev.y, 350.0),
                        "deltaX": ev.delta_x.unwrap_or(0.0),
                        "deltaY": ev.delta_y.unwrap_or(0.0),
                        "modifiers": mods,
                    }),
                    Some(sid),
                    CMD_TIMEOUT,
                )?;
            }
            "type" => {
                if let Some(txt) = ev.text.as_deref().filter(|t| !t.is_empty()) {
                    client.send_cdp(
                        "Input.insertText",
                        json!({ "text": txt }),
                        Some(sid),
                        CMD_TIMEOUT,
                    )?;
                }
                if ev.press_enter == Some(true) {
                    Self::dispatch_key(client, sid, "Enter", 0)?;
                }
            }
            "key" => {
                let key_name = ev.key.as_deref().unwrap_or("Enter");
                let repeat = ev.repeat.unwrap_or(1).clamp(1, 20);
                let base_cmd_mod = platform_cmd_modifier();
                for _ in 0..repeat {
                    if let Some((k, code, vk, cmd_mods, cmd)) =
                        edit_command_def_for_os(key_name, base_cmd_mod)
                    {
                        client.send_cdp(
                            "Input.dispatchKeyEvent",
                            json!({
                                "type": "rawKeyDown",
                                "key": k, "code": code,
                                "windowsVirtualKeyCode": vk,
                                "modifiers": cmd_mods,
                                "commands": [cmd],
                            }),
                            Some(sid),
                            CMD_TIMEOUT,
                        )?;
                        client.send_cdp(
                            "Input.dispatchKeyEvent",
                            json!({
                                "type": "keyUp",
                                "key": k, "code": code,
                                "windowsVirtualKeyCode": vk,
                                "modifiers": cmd_mods,
                            }),
                            Some(sid),
                            CMD_TIMEOUT,
                        )?;
                    } else {
                        Self::dispatch_key(client, sid, key_name, mods)?;
                    }
                }
            }
            "navigate" => {
                let url = normalize_url(ev.url.as_deref().unwrap_or("about:blank"))
                    .map_err(CdpError::new)?;
                client.send_cdp(
                    "Page.navigate",
                    json!({ "url": url }),
                    Some(sid),
                    CMD_TIMEOUT,
                )?;
                *nav_mutated = true;
            }
            "back" | "forward" => {
                let hist = client.send_cdp(
                    "Page.getNavigationHistory",
                    json!({}),
                    Some(sid),
                    CMD_TIMEOUT,
                )?;
                let cur_idx = hist["currentIndex"].as_i64().unwrap_or(0);
                let next_idx = cur_idx + if ev.action == "back" { -1 } else { 1 };
                if let Some(entry_id) = hist["entries"]
                    .as_array()
                    .and_then(|e| usize::try_from(next_idx).ok().and_then(|i| e.get(i)))
                    .and_then(|entry| entry.get("id"))
                {
                    client.send_cdp(
                        "Page.navigateToHistoryEntry",
                        json!({ "entryId": entry_id }),
                        Some(sid),
                        CMD_TIMEOUT,
                    )?;
                    *nav_mutated = true;
                }
            }
            "reload" => {
                client.send_cdp("Page.reload", json!({}), Some(sid), CMD_TIMEOUT)?;
                *nav_mutated = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn disconnect(client: &Arc<CdpClient>, started_at: Instant) -> Value {
        client.disconnect();
        json!({
            "ok": true,
            "connected": false,
            "paused": false,
            "pauseEpoch": client.pause_epoch(),
            "screencastPausedIdle": false,
            "portFile": client.public_port_file(),
            "locale": current_lang().as_str(),
            "serverMs": started_at.elapsed().as_millis() as u64,
        })
    }

    fn open_tab(client: &Arc<CdpClient>, url: Option<&str>) -> Result<(), CdpError> {
        let default_url = client.default_new_tab_url();
        let raw_url = url.map(str::trim).filter(|s| !s.is_empty());
        let target_url = normalize_url(raw_url.unwrap_or(&default_url)).map_err(CdpError::new)?;
        let created = client.send_cdp(
            "Target.createTarget",
            json!({ "url": target_url, "background": true }),
            None,
            CMD_TIMEOUT,
        )?;
        let tid = created["targetId"]
            .as_str()
            .filter(|id| is_valid_target_id(id))
            .ok_or_else(|| CdpError::new("Target.createTarget missing valid targetId"))?;
        client.tabs.lock().unwrap().activate_new_tab(tid);
        client.capture.lock().unwrap().clear_latest_frame();
        if client.attach(tid).is_ok() {
            client.sync_focus_emulation(Some(tid));
        }
        Ok(())
    }

    pub(crate) fn stale_target(
        client: &Arc<CdpClient>,
        _reason: &str,
        started_at: Instant,
    ) -> Value {
        let _ = client.list_tabs(false);
        let lang = current_lang();
        let (active, epoch, tabs, dialog, pause_epoch, paused) = {
            let state = client.tabs.lock().unwrap();
            (
                state.active_target_id.clone(),
                state.tab_epoch,
                state.cached_tabs.clone(),
                state.active_dialog_value(),
                state.pause_epoch,
                state.paused,
            )
        };
        json!({
            "ok": false,
            "staleTarget": true,
            "needsRefresh": true,
            "recoverable": true,
            "connected": client.is_connected(),
            "errorCode": "tab_changed",
            "error": crate::i18n::error_message("tab_changed", lang),
            "activeTargetId": active,
            "epoch": epoch,
            "tabsHash": hash_tabs(&tabs),
            "tabs": tabs,
            "dialog": dialog,
            "pauseEpoch": pause_epoch,
            "paused": paused,
            "seq": client.capture.lock().unwrap().frame_seq,
            "serverMs": started_at.elapsed().as_millis() as u64,
        })
    }

    fn dispatch_key(
        client: &Arc<CdpClient>,
        session_id: &str,
        key_name: &str,
        modifiers: i32,
    ) -> Result<(), CdpError> {
        let (key, code, key_code, text) = key_def(key_name);
        let emit_char = (modifiers & (2 | 4)) == 0;
        let mut down = json!({
            "type": "rawKeyDown",
            "key": key, "code": code,
            "windowsVirtualKeyCode": key_code,
            "nativeVirtualKeyCode": key_code,
            "modifiers": modifiers,
        });
        if emit_char {
            if let Some(ref txt) = text {
                down["text"] = json!(txt);
                down["unmodifiedText"] = json!(txt.to_ascii_lowercase());
            }
        }
        client.send_cdp(
            "Input.dispatchKeyEvent",
            down,
            Some(session_id),
            CMD_TIMEOUT,
        )?;
        if emit_char {
            if let Some(txt) = text {
                client.send_cdp(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "char",
                        "text": txt, "key": key, "code": code,
                        "windowsVirtualKeyCode": key_code,
                        "modifiers": modifiers,
                    }),
                    Some(session_id),
                    CMD_TIMEOUT,
                )?;
            }
        }
        client.send_cdp(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key, "code": code,
                "windowsVirtualKeyCode": key_code,
                "nativeVirtualKeyCode": key_code,
                "modifiers": modifiers,
            }),
            Some(session_id),
            CMD_TIMEOUT,
        )?;
        Ok(())
    }
}

pub fn mouse_button_and_mask(raw: Option<&str>) -> (&'static str, u8) {
    match raw {
        Some("right") => ("right", 2),
        Some("middle") => ("middle", 4),
        _ => ("left", 1),
    }
}

pub const fn platform_cmd_modifier() -> i32 {
    #[cfg(target_os = "macos")]
    {
        4
    }
    #[cfg(not(target_os = "macos"))]
    {
        2
    }
}

pub fn edit_command_def_for_os(
    name: &str,
    base_cmd_mod: i32,
) -> Option<(&'static str, &'static str, i32, i32, &'static str)> {
    match name {
        "SelectAll" => Some(("a", "KeyA", 65, base_cmd_mod, "selectAll")),
        "Copy" => Some(("c", "KeyC", 67, base_cmd_mod, "copy")),
        "Paste" => Some(("v", "KeyV", 86, base_cmd_mod, "paste")),
        "Cut" => Some(("x", "KeyX", 88, base_cmd_mod, "cut")),
        "Undo" => Some(("z", "KeyZ", 90, base_cmd_mod, "undo")),
        "Redo" => Some(("z", "KeyZ", 90, base_cmd_mod | 8, "redo")),
        _ => None,
    }
}

pub fn key_def(name: &str) -> (String, String, i32, Option<String>) {
    const NAMED: &[(&str, &str, &str, i32, Option<&str>)] = &[
        ("Backspace", "Backspace", "Backspace", 8, None),
        ("Delete", "Delete", "Delete", 46, None),
        ("Tab", "Tab", "Tab", 9, None),
        ("Escape", "Escape", "Escape", 27, None),
        ("ArrowUp", "ArrowUp", "ArrowUp", 38, None),
        ("ArrowDown", "ArrowDown", "ArrowDown", 40, None),
        ("ArrowLeft", "ArrowLeft", "ArrowLeft", 37, None),
        ("ArrowRight", "ArrowRight", "ArrowRight", 39, None),
        ("PageUp", "PageUp", "PageUp", 33, None),
        ("PageDown", "PageDown", "PageDown", 34, None),
        ("Home", "Home", "Home", 36, None),
        ("End", "End", "End", 35, None),
        ("Space", " ", "Space", 32, Some(" ")),
        (" ", " ", "Space", 32, Some(" ")),
        ("Enter", "Enter", "Enter", 13, Some("\r")),
    ];
    if let Some(&(_, k, code, vk, txt)) = NAMED.iter().find(|&&(n, ..)| n == name) {
        return (k.into(), code.into(), vk, txt.map(String::from));
    }
    if name.len() == 1 && name.is_ascii() {
        let b = name.as_bytes()[0];
        let (code, vk): (String, i32) = match b {
            b'a'..=b'z' => (format!("Key{}", (b - 32) as char), (b - 32) as i32),
            b'A'..=b'Z' => (format!("Key{}", b as char), b as i32),
            b'0'..=b'9' => (format!("Digit{}", b as char), b as i32),
            _ => {
                const PUNCT: &[(u8, &str, i32)] = &[
                    (b'/', "Slash", 191),
                    (b'?', "Slash", 191),
                    (b'.', "Period", 190),
                    (b'>', "Period", 190),
                    (b',', "Comma", 188),
                    (b'<', "Comma", 188),
                    (b';', "Semicolon", 186),
                    (b':', "Semicolon", 186),
                    (b'\'', "Quote", 222),
                    (b'"', "Quote", 222),
                    (b'[', "BracketLeft", 219),
                    (b'{', "BracketLeft", 219),
                    (b']', "BracketRight", 221),
                    (b'}', "BracketRight", 221),
                    (b'\\', "Backslash", 220),
                    (b'|', "Backslash", 220),
                    (b'-', "Minus", 189),
                    (b'_', "Minus", 189),
                    (b'=', "Equal", 187),
                    (b'+', "Equal", 187),
                    (b'`', "Backquote", 192),
                    (b'~', "Backquote", 192),
                    (b'!', "Digit1", 49),
                    (b'@', "Digit2", 50),
                    (b'#', "Digit3", 51),
                    (b'$', "Digit4", 52),
                    (b'%', "Digit5", 53),
                    (b'^', "Digit6", 54),
                    (b'&', "Digit7", 55),
                    (b'*', "Digit8", 56),
                    (b'(', "Digit9", 57),
                    (b')', "Digit0", 48),
                ];
                PUNCT
                    .iter()
                    .find(|&&(ch, ..)| ch == b)
                    .map_or(("Unidentified".into(), b as i32), |&(_, c, v)| {
                        (c.into(), v)
                    })
            }
        };
        let txt = (0x20..=0x7E).contains(&b).then(|| name.to_string());
        return (name.to_string(), code, vk, txt);
    }
    (name.into(), name.into(), 0, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdp::client::InputEvent;
    use std::path::PathBuf;

    #[test]
    fn dispatch_batch_rejects_oversized_event_batches() {
        let client = CdpClient::new(PathBuf::from("/tmp/nonexistent-port"), 9222);
        let events = vec![
            InputEvent {
                action: "mousemove".into(),
                ..Default::default()
            };
            MAX_INPUT_BATCH_EVENTS + 1
        ];
        let err = InputDispatcher::dispatch_batch(
            &client,
            InputBatchParams {
                target_id: None,
                target_epoch: None,
                events,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.message.contains("exceeds maximum"));
    }
}
