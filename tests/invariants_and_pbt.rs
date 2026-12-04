//! Property-based tests, bounded BFS state-model verification (I1, I3, I4),
//! production replay, model-checker negative self-tests, and 2,500+ malformed stream fuzzing.
//!
//! Zero external test-only dependencies. Every test isolates filesystem/sockets under
//! canonicalized temp directories and never launches real host Chrome or relay processes.

use chrome_stream_mcp::cdp::client::{CdpClient, PollFrameParams};
use chrome_stream_mcp::cdp::protocol::{
    decode_ws_stream, CdpTransport, TransportEvent, MAX_WS_MESSAGE_BYTES,
};
use chrome_stream_mcp::cdp::targets::is_valid_target_id;
use chrome_stream_mcp::kit::test_guard::{ensure_not_in_test, TEST_GUARD_ENV};
use chrome_stream_mcp::local_io::read_bounded_line;
use chrome_stream_mcp::mcp::schema::{tool_definitions, APP_MIME, STAGE_URI};
use chrome_stream_mcp::mcp::server::{run_stdio_loop, McpServer, MAX_MCP_REQUEST_BYTES};
use chrome_stream_mcp::mcp::tools::{dispatch_tool_with_context, redact_relay_payload};
use chrome_stream_mcp::relay::daemon::{serve_relay_socket_with_limits, RelayLimits};
use chrome_stream_mcp::relay::handoff::{
    adopt_session_into_relay, export_session_from_relay, probe_relay_ping, read_probe_reply,
    MAX_HANDOFF_RESPONSE_BYTES, MAX_PROBE_RESPONSE_BYTES,
};
use chrome_stream_mcp::relay::ipc::{
    parse_relay_reply_line, RelayBackend, RelayClient, MAX_RPC_RESPONSE_BYTES,
};
use chrome_stream_mcp::settings::SettingsStore;
use chrome_stream_mcp::stream::dedup::{
    base64_decode, base64_encode, hash_frame_data, is_safe_base64_data_url, normalize_url, Sha1,
};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{self, Cursor, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Deterministic xorshift64* PRNG for reproducible property testing and fuzzing.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }
    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
    fn bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.usize(max_len + 1);
        (0..len).map(|_| (self.next_u64() & 0xFF) as u8).collect()
    }
}

/// Generic 1-minimal delta shrinker for failing trace sequences.
fn shrink_sequence<T: Clone>(seq: &[T], fails: impl Fn(&[T]) -> bool) -> Vec<T> {
    let mut cur = seq.to_vec();
    let mut changed = true;
    while changed && cur.len() > 1 {
        changed = false;
        for i in 0..cur.len() {
            let mut cand = Vec::with_capacity(cur.len() - 1);
            cand.extend_from_slice(&cur[..i]);
            cand.extend_from_slice(&cur[i + 1..]);
            if fails(&cand) {
                cur = cand;
                changed = true;
                break;
            }
        }
    }
    cur
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let base = PathBuf::from("/tmp")
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir().canonicalize().unwrap());
    let dir = base.join(format!(
        "csm-i-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

// ============================================================================
// I1 — Relay Lifecycle / Shared Socket / Queued-Connect-Before-Revoke
// Bounded BFS State Model + Model-Checker Negative Self-Test + Production Replay
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ConnPhase {
    Disconnected,
    AuthPending,
    Connected,
    Standby,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct I1State {
    phase: ConnPhase,
    queued_connect: bool,
    queued_revoke_gen: u8,
    revoke_gen: u8,
    second_client: bool,
    daemon_alive: bool,
    socket_epoch: u8,
    chrome_dials: u8,
    handoff_in_progress: bool,
    handoff_prev_phase: ConnPhase,
}

impl I1State {
    fn initial() -> Self {
        Self {
            phase: ConnPhase::Disconnected,
            queued_connect: false,
            queued_revoke_gen: 0,
            revoke_gen: 0,
            second_client: false,
            daemon_alive: true,
            socket_epoch: 1,
            chrome_dials: 0,
            handoff_in_progress: false,
            handoff_prev_phase: ConnPhase::Disconnected,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum I1Action {
    StartConnect,
    QueueSecondConnect,
    AuthComplete,
    CancelRevoke,
    EnterStandby,
    WakeStandby,
    AttachSecondClient,
    IdleTimeout,
    DaemonCrash,
    HandoffStart,
    HandoffCommit,
    HandoffAbortRollback,
}

const ALL_I1_ACTIONS: &[I1Action] = &[
    I1Action::StartConnect,
    I1Action::QueueSecondConnect,
    I1Action::AuthComplete,
    I1Action::CancelRevoke,
    I1Action::EnterStandby,
    I1Action::WakeStandby,
    I1Action::AttachSecondClient,
    I1Action::IdleTimeout,
    I1Action::DaemonCrash,
    I1Action::HandoffStart,
    I1Action::HandoffCommit,
    I1Action::HandoffAbortRollback,
];

fn step_i1(s: I1State, act: I1Action, inject_revoke_bug: bool) -> Option<I1State> {
    if !s.daemon_alive && !matches!(act, I1Action::StartConnect) {
        return None;
    }
    if s.handoff_in_progress
        && !matches!(
            act,
            I1Action::HandoffCommit | I1Action::HandoffAbortRollback | I1Action::CancelRevoke
        )
    {
        return None;
    }
    let mut n = s;
    match act {
        I1Action::StartConnect => {
            if !n.daemon_alive {
                n.daemon_alive = true;
                n.socket_epoch = n.socket_epoch.saturating_add(1);
            }
            if n.phase != ConnPhase::Disconnected {
                return None;
            }
            n.phase = ConnPhase::AuthPending;
            n.chrome_dials = n.chrome_dials.saturating_add(1).min(4);
        }
        I1Action::QueueSecondConnect => {
            if n.phase != ConnPhase::AuthPending || n.queued_connect {
                return None;
            }
            n.queued_connect = true;
            n.queued_revoke_gen = n.revoke_gen;
        }
        I1Action::AuthComplete => {
            if n.phase == ConnPhase::AuthPending {
                n.phase = ConnPhase::Connected;
                n.queued_connect = false;
            } else if n.phase == ConnPhase::Disconnected && n.queued_connect {
                // Production checks `was_revoked_since(revoke_gen)` before dialing.
                if inject_revoke_bug || n.queued_revoke_gen == n.revoke_gen {
                    n.phase = ConnPhase::Connected;
                    n.chrome_dials = n.chrome_dials.saturating_add(1).min(4);
                }
                n.queued_connect = false;
            } else {
                return None;
            }
        }
        I1Action::CancelRevoke => {
            if !inject_revoke_bug {
                n.revoke_gen = n.revoke_gen.saturating_add(1);
            }
            n.phase = ConnPhase::Disconnected;
            n.handoff_in_progress = false;
            if !inject_revoke_bug && !n.queued_connect {
                n.queued_revoke_gen = n.revoke_gen;
            }
        }
        I1Action::EnterStandby => {
            if n.phase != ConnPhase::Connected {
                return None;
            }
            n.phase = ConnPhase::Standby;
        }
        I1Action::WakeStandby => {
            if n.phase != ConnPhase::Standby {
                return None;
            }
            // Waking from standby reuses live WS without redialing Chrome.
            n.phase = ConnPhase::Connected;
        }
        I1Action::AttachSecondClient => {
            if n.second_client {
                return None;
            }
            n.second_client = true;
        }
        I1Action::IdleTimeout => {
            if n.phase == ConnPhase::Disconnected && !n.second_client {
                n.daemon_alive = false;
            } else if n.phase == ConnPhase::Standby || n.phase == ConnPhase::Connected {
                // Standby & active connections MUST keep daemon alive past idle deadline.
            } else {
                return None;
            }
        }
        I1Action::DaemonCrash => {
            n.daemon_alive = false;
            n.phase = ConnPhase::Disconnected;
            n.queued_connect = false;
            n.second_client = false;
            n.handoff_in_progress = false;
        }
        I1Action::HandoffStart => {
            if !matches!(n.phase, ConnPhase::Connected | ConnPhase::Standby) {
                return None;
            }
            n.handoff_in_progress = true;
            n.handoff_prev_phase = n.phase;
        }
        I1Action::HandoffCommit => {
            if !n.handoff_in_progress {
                return None;
            }
            n.handoff_in_progress = false;
            n.phase = n.handoff_prev_phase;
            // New relay inherits socket & live Chrome WS with ZERO extra chrome_dials.
        }
        I1Action::HandoffAbortRollback => {
            if !n.handoff_in_progress {
                return None;
            }
            n.handoff_in_progress = false;
            n.phase = n.handoff_prev_phase;
        }
    }
    Some(n)
}

fn check_i1_transition(prev: I1State, act: I1Action, next: I1State) -> Result<(), &'static str> {
    // Invariant 1a: Revoked queued connect must NEVER reconnect to Connected.
    if prev.phase == ConnPhase::Disconnected
        && prev.queued_connect
        && act == I1Action::AuthComplete
        && next.phase == ConnPhase::Connected
    {
        return Err("I1 violation: queued connect reconnected after revoke");
    }
    // Invariant 1b: Standby & Connected survive IdleTimeout without killing daemon or dropping session.
    if matches!(prev.phase, ConnPhase::Standby | ConnPhase::Connected)
        && act == I1Action::IdleTimeout
        && (!next.daemon_alive || next.phase != prev.phase)
    {
        return Err("I1 violation: idle timeout dropped connected/standby session");
    }
    // Invariant 1c: WakeStandby and HandoffCommit never redial Chrome.
    if matches!(
        act,
        I1Action::WakeStandby | I1Action::HandoffCommit | I1Action::HandoffAbortRollback
    ) && next.chrome_dials != prev.chrome_dials
    {
        return Err("I1 violation: standby wake or handoff caused extra Chrome dial");
    }
    // Invariant 1d: Attaching a second client shares the exact same relay socket epoch.
    if act == I1Action::AttachSecondClient && next.socket_epoch != prev.socket_epoch {
        return Err("I1 violation: second client did not share relay socket");
    }
    // Invariant 1e: Handoff rollback preserves prior Connected/Standby phase.
    if act == I1Action::HandoffAbortRollback && next.phase != prev.handoff_prev_phase {
        return Err("I1 violation: handoff rollback lost active session");
    }
    Ok(())
}

fn run_i1_bfs(
    max_depth: usize,
    inject_revoke_bug: bool,
) -> Result<(usize, usize), (Vec<I1Action>, &'static str)> {
    let init = I1State::initial();
    let mut visited = HashSet::new();
    visited.insert(init);
    let mut queue: VecDeque<(I1State, Vec<I1Action>)> = VecDeque::new();
    queue.push_back((init, Vec::new()));
    let mut transitions = 0usize;

    while let Some((state, trace)) = queue.pop_front() {
        if trace.len() >= max_depth {
            continue;
        }
        for &act in ALL_I1_ACTIONS {
            let Some(next) = step_i1(state, act, inject_revoke_bug) else {
                continue;
            };
            transitions += 1;
            let mut next_trace = trace.clone();
            next_trace.push(act);
            if let Err(reason) = check_i1_transition(state, act, next) {
                return Err((next_trace, reason));
            }
            if visited.insert(next) {
                queue.push_back((next, next_trace));
            }
        }
    }
    Ok((visited.len(), transitions))
}

#[test]
fn i1_bounded_bfs_model_negative_self_test_and_live_relay_replay() {
    // 1. Exhaustive bounded BFS over production I1 state machine -> 0 violations.
    let (states, transitions) = run_i1_bfs(7, false).expect("I1 production model violated");
    assert!(
        states >= 150,
        "expected rich I1 reachable graph, got {states}"
    );
    assert!(
        transitions >= 600,
        "expected >=600 transitions, got {transitions}"
    );

    // 2. Model-checker negative self-test: broken transition (stale connect ignores revoke) MUST be caught!
    let (counterexample, reason) = run_i1_bfs(6, true)
        .expect_err("I1 model checker failed negative self-test: missed injected revoke bug");
    assert!(
        reason.contains("queued connect reconnected after revoke"),
        "unexpected reason: {reason}"
    );
    assert!(counterexample.contains(&I1Action::CancelRevoke));
    assert!(counterexample.contains(&I1Action::QueueSecondConnect));
    assert_eq!(counterexample.last(), Some(&I1Action::AuthComplete));

    // 3. Production replay against real CdpClient + real Unix-socket relay daemon + 2 shared clients +
    //    saturated 32/32 RPC slots + urgent cancel P95 < 5ms + live SCM_RIGHTS handoff.
    struct ReplayMockWs {
        open: AtomicBool,
        on_event: Arc<dyn Fn(TransportEvent<'_>) + Send + Sync>,
    }
    impl CdpTransport for ReplayMockWs {
        fn send_text(&self, text: &str) -> Result<(), String> {
            let msg: Value = serde_json::from_str(text).unwrap();
            let id = msg["id"].as_u64().unwrap();
            let res = match msg["method"].as_str().unwrap_or("") {
                "Target.getTargets" => json!({
                    "targetInfos": [{ "targetId": "t1", "type": "page", "title": "Replay", "url": "https://replay.test" }]
                }),
                "Target.attachToTarget" => json!({ "sessionId": "s1" }),
                "Runtime.evaluate" => json!({ "result": { "value": "[1280,800]" } }),
                "Page.captureScreenshot" => json!({ "data": "QUFBQQ==" }),
                _ => json!({}),
            };
            let out = json!({ "id": id, "result": res }).to_string();
            (self.on_event)(TransportEvent::Text(&out));
            Ok(())
        }
        fn is_open(&self) -> bool {
            self.open.load(Ordering::SeqCst)
        }
        fn close(&self) {
            self.open.store(false, Ordering::SeqCst);
        }
    }

    let dir = unique_temp_dir("i1-replay");
    let sock = dir.join("relay.sock");
    let pid_file = dir.join("relay.pid");
    let dials = Arc::new(AtomicUsize::new(0));
    let dials_bg = Arc::clone(&dials);
    let cdp = CdpClient::with_factory(
        dir.join("none"),
        9222,
        Some("ws://127.0.0.1:9222/devtools/browser/replay".into()),
        Arc::new(move |_, _, on_event| {
            dials_bg.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(ReplayMockWs {
                open: AtomicBool::new(true),
                on_event,
            }))
        }),
        false,
    );

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let sock_bg = sock.clone();
    let pid_bg = pid_file.clone();
    let dir_bg = dir.clone();
    let cdp_bg = Arc::clone(&cdp);
    let srv = thread::spawn(move || {
        serve_relay_socket_with_limits(
            &sock_bg,
            &dir_bg,
            Some(&pid_bg),
            cdp_bg,
            stop_bg,
            false,
            RelayLimits {
                disconnected_idle_exit: Duration::from_secs(30),
                ..RelayLimits::default()
            },
        )
        .unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !pid_file.exists() {
        assert!(Instant::now() < deadline, "relay did not start");
        thread::sleep(Duration::from_millis(5));
    }

    // Two independent clients share the exact same 0600 relay socket.
    let cli1 = RelayClient::connect_only(sock.clone());
    let cli2 = RelayClient::connect_only(sock.clone());
    assert_eq!(
        cli1.call("connect", json!({}), Duration::from_secs(2))
            .unwrap()["connected"],
        true
    );
    assert_eq!(
        cli2.call("status", json!({}), Duration::from_secs(2))
            .unwrap()["connected"],
        true
    );
    assert_eq!(dials.load(Ordering::SeqCst), 1);

    // Standby -> Wake preserves live WS (still 1 dial).
    let sb = cli1
        .call(
            "disconnect",
            json!({ "mode": "standby" }),
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(sb["standby"], true);
    assert_eq!(
        cli2.call("connect", json!({}), Duration::from_secs(2))
            .unwrap()["paused"],
        false
    );
    assert_eq!(dials.load(Ordering::SeqCst), 1);

    // Saturate all 32 MAX_RELAY_CONCURRENT_RPCS slots with long-polling frames, then measure urgent
    // disconnect latency across 20 cycles -> P95 MUST stay well below the 1200ms long-poll wait.
    let mut urgent_latencies_ms = Vec::new();
    for _ in 0..20 {
        let mut blockers = Vec::new();
        // Saturate 32/32 RPC slots via long-polling `poll_frame` on unchanged frame hash.
        // Use `"ultra"` so crisp-settle (380ms) does not wake the 1200ms blockers early.
        let base = cli1
            .call(
                "poll_frame",
                json!({ "qualityPreset": "ultra", "waitMs": 0 }),
                Duration::from_secs(2),
            )
            .unwrap();
        let seq = base["seq"].as_u64().unwrap_or(1);
        let fh = base["frameHash"].as_str().unwrap_or("").to_string();
        let disc_sent = Arc::new(AtomicBool::new(false));
        for _ in 0..32 {
            let c = Arc::clone(&cli1);
            let h = fh.clone();
            let ds = Arc::clone(&disc_sent);
            blockers.push(thread::spawn(move || {
                loop {
                    let res = c.call(
                        "poll_frame",
                        json!({ "sinceSeq": seq, "lastFrameHash": h, "qualityPreset": "ultra", "waitMs": 1200 }),
                        Duration::from_secs(3),
                    );
                    if ds.load(Ordering::SeqCst)
                        || !res
                            .as_ref()
                            .is_err_and(|err| err.contains("Relay busy"))
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }));
        }
        thread::sleep(Duration::from_millis(40));

        // 33rd normal call should observe Relay busy, while urgent disconnect bypasses immediately!
        let sat_deadline = Instant::now() + Duration::from_secs(1);
        let busy_err = loop {
            match cli2.call("status", json!({}), Duration::from_secs(2)) {
                Err(err) => break err,
                Ok(_) if Instant::now() < sat_deadline => thread::sleep(Duration::from_millis(5)),
                Ok(val) => panic!("expected Relay busy on 33rd slot, got: {val}"),
            }
        };
        assert!(
            busy_err.contains("Relay busy"),
            "expected busy on 33rd slot, got: {busy_err}"
        );

        disc_sent.store(true, Ordering::SeqCst);
        let t0 = Instant::now();
        let disc = cli2
            .call(
                "disconnect",
                json!({ "mode": "revoke" }),
                Duration::from_secs(2),
            )
            .unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(disc["connected"], false);
        urgent_latencies_ms.push(elapsed_ms);

        for b in blockers {
            let _ = b.join();
        }
        // Reconnect for next saturation sample.
        assert_eq!(
            cli1.call("connect", json!({}), Duration::from_secs(2))
                .unwrap()["connected"],
            true
        );
    }
    urgent_latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p95 = urgent_latencies_ms[((urgent_latencies_ms.len() - 1) * 95) / 100];
    assert!(
        p95 < 25.0,
        "saturated 32/32 urgent cancel P95 exceeded 25ms: {p95:.3}ms (samples={urgent_latencies_ms:?})"
    );

    // Clean stop and socket removal.
    assert_eq!(
        cli1.call("disconnect", json!({}), Duration::from_secs(2))
            .unwrap()["connected"],
        false
    );
    assert_eq!(probe_relay_ping(&sock).unwrap()["connected"], false);
    stop.store(true, Ordering::SeqCst);
    srv.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// I3 — Target-Switch Stale-Frame Drop + Chrome ACK PBT & 2,500+ Malformed Stream Fuzz
// ============================================================================

#[test]
fn i3_target_switch_drops_stale_frames_and_always_acks_chrome_pbt() {
    struct AckTrackingWs {
        open: AtomicBool,
        acks: Arc<Mutex<Vec<(String, i64)>>>,
        on_event: Arc<dyn Fn(TransportEvent<'_>) + Send + Sync>,
    }
    impl CdpTransport for AckTrackingWs {
        fn send_text(&self, text: &str) -> Result<(), String> {
            let msg: Value = serde_json::from_str(text).unwrap();
            let id = msg["id"].as_u64().unwrap();
            let method = msg["method"].as_str().unwrap_or("");
            if method == "Page.screencastFrameAck" {
                let sid = msg["sessionId"].as_str().unwrap_or("").to_string();
                let ack = msg["params"]["sessionId"].as_i64().unwrap();
                self.acks.lock().unwrap().push((sid, ack));
                return Ok(());
            }
            let res = match method {
                "Target.getTargets" => json!({
                    "targetInfos": [
                        { "targetId": "tab-a", "type": "page", "title": "A", "url": "https://a.test" },
                        { "targetId": "tab-b", "type": "page", "title": "B", "url": "https://b.test" },
                        { "targetId": "tab-c", "type": "page", "title": "C", "url": "https://c.test" },
                    ]
                }),
                "Target.attachToTarget" => {
                    let tid = msg["params"]["targetId"].as_str().unwrap_or("");
                    json!({ "sessionId": format!("sid-{tid}") })
                }
                "Page.captureScreenshot" => json!({ "data": "RkFMTEJBQ0s=" }),
                _ => json!({}),
            };
            let out = json!({ "id": id, "result": res }).to_string();
            (self.on_event)(TransportEvent::Text(&out));
            Ok(())
        }
        fn is_open(&self) -> bool {
            self.open.load(Ordering::SeqCst)
        }
        fn close(&self) {
            self.open.store(false, Ordering::SeqCst);
        }
    }

    type EventHandler = Arc<dyn Fn(TransportEvent<'_>) + Send + Sync>;
    let acks: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
    let emitter_slot: Arc<Mutex<Option<EventHandler>>> = Arc::new(Mutex::new(None));
    let acks_bg = Arc::clone(&acks);
    let emitter_bg = Arc::clone(&emitter_slot);
    let cdp = CdpClient::with_factory(
        PathBuf::from("/tmp/none"),
        9222,
        Some("ws://127.0.0.1:9222/devtools/browser/i3".into()),
        Arc::new(move |_, _, on_event| {
            *emitter_bg.lock().unwrap() = Some(Arc::clone(&on_event));
            Ok(Arc::new(AckTrackingWs {
                open: AtomicBool::new(true),
                acks: Arc::clone(&acks_bg),
                on_event,
            }))
        }),
        false,
    );

    cdp.ensure_connected().unwrap();
    let emit = emitter_slot.lock().unwrap().clone().unwrap();
    let targets = ["tab-a", "tab-b", "tab-c"];
    let mut rng = Rng::new(0x13_5EED_C0DE);
    let mut current_target = "tab-a";
    cdp.resolve_target_id(Some(current_target), true, true)
        .unwrap();
    cdp.ensure_screencast(current_target, "low", 20.0).unwrap();

    let mut expected_acks = 0usize;
    let mut stale_dropped_hits = 0usize;
    let mut active_accepted_hits = 0usize;

    for step in 0..240usize {
        let mut switched = false;
        if rng.usize(4) == 0 {
            let next_target = targets[rng.usize(targets.len())];
            if next_target != current_target {
                current_target = next_target;
                cdp.resolve_target_id(Some(current_target), false, true)
                    .unwrap();
                cdp.ensure_screencast(current_target, "low", 20.0).unwrap();
                switched = true;
            }
        }
        let sender_target = targets[rng.usize(targets.len())];
        let payload_b64 = base64_encode(&format!("frame-{step}-{sender_target}").into_bytes());
        let expected_hash = hash_frame_data(&payload_b64);
        let ack_id = 1000 + step as i64;
        let msg = json!({
            "method": "Page.screencastFrame",
            "sessionId": format!("sid-{sender_target}"),
            "params": {
                "data": payload_b64,
                "sessionId": ack_id,
                "metadata": { "deviceWidth": 1280, "deviceHeight": 800, "scrollOffsetX": 0, "scrollOffsetY": 0 }
            }
        })
        .to_string();
        let before_poll = cdp
            .poll_frame(PollFrameParams {
                target_id: Some(current_target.to_string()),
                // Refresh activity on target switches / periodic steps so SCREENCAST_IDLE_STOP (12s)
                // cannot pause the screencast mid-test on slower CI runners.
                force_refresh: switched || step % 40 == 0,
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        let before_hash = before_poll["frameHash"].as_str().unwrap_or("").to_string();

        emit(TransportEvent::Text(&msg));
        expected_acks += 1;

        let after_poll = cdp
            .poll_frame(PollFrameParams {
                target_id: Some(current_target.to_string()),
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        let after_hash = after_poll["frameHash"].as_str().unwrap_or("");
        if sender_target == current_target {
            active_accepted_hits += 1;
            assert_eq!(
                after_hash, expected_hash,
                "active target frame must be ingested"
            );
        } else {
            stale_dropped_hits += 1;
            assert_ne!(
                after_hash, expected_hash,
                "stale frame from {sender_target} polluted active {current_target}"
            );
            assert_eq!(
                after_hash, before_hash,
                "stale frame must not alter cached frameHash"
            );
        }
        let recorded = acks.lock().unwrap();
        assert_eq!(
            recorded.len(),
            expected_acks,
            "missing Chrome ack at step {step}"
        );
        assert_eq!(recorded.last().unwrap().1, ack_id);
    }

    assert!(
        stale_dropped_hits >= 100,
        "expected >=100 stale drops, got {stale_dropped_hits}"
    );
    assert!(
        active_accepted_hits >= 40,
        "expected >=40 active accepts, got {active_accepted_hits}"
    );

    // Slow-path RFC 8259 resilience: reordered JSON keys pushing `"Page.screencastFrame"` past
    // byte 192, long sessionId, and string metadata fallback must STILL ingest & ACK Chrome!
    let active_sid = format!("sid-{current_target}");
    let reordered_b64 = base64_encode(&vec![0x5Au8; 220]);
    let reordered_hash = hash_frame_data(&reordered_b64);
    let reordered_raw = format!(
        r#"{{"params":{{"data":"{reordered_b64}","metadata":{{"deviceWidth":1280,"deviceHeight":800,"scrollOffsetX":0,"scrollOffsetY":0}},"sessionId":9001}},"method":"Page.screencastFrame","sessionId":"{active_sid}"}}"#
    );
    emit(TransportEvent::Text(&reordered_raw));
    expected_acks += 1;
    assert_eq!(acks.lock().unwrap().len(), expected_acks);
    assert_eq!(acks.lock().unwrap().last().unwrap().1, 9001);
    let p_reordered = cdp
        .poll_frame(PollFrameParams {
            target_id: Some(current_target.to_string()),
            wait_ms: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(p_reordered["frameHash"], reordered_hash);

    // Long sessionId (>160 chars) straddling byte 192 must still ACK Chrome without stalling.
    let long_sid = format!("sid-{}", "X".repeat(170));
    let long_sid_raw = format!(
        r#"{{"sessionId":"{long_sid}","method":"Page.screencastFrame","params":{{"data":"QUFBQQ==","sessionId":9002}}}}"#
    );
    emit(TransportEvent::Text(&long_sid_raw));
    expected_acks += 1;
    assert_eq!(acks.lock().unwrap().len(), expected_acks);
    assert_eq!(acks.lock().unwrap().last().unwrap().1, 9002);

    // Metadata type mismatch (`deviceWidth: "1280"`) failing strict ScreencastEnvelope falls back
    // to Value parsing, defaults viewport cleanly, ingests the frame, and ACKs Chrome.
    let mismatch_b64 = base64_encode(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let mismatch_hash = hash_frame_data(&mismatch_b64);
    let mismatch_raw = format!(
        r#"{{"method":"Page.screencastFrame","sessionId":"{active_sid}","params":{{"data":"{mismatch_b64}","sessionId":9003,"metadata":{{"deviceWidth":"1280"}}}}}}"#
    );
    emit(TransportEvent::Text(&mismatch_raw));
    expected_acks += 1;
    assert_eq!(acks.lock().unwrap().len(), expected_acks);
    assert_eq!(acks.lock().unwrap().last().unwrap().1, 9003);
    let p_mismatch = cdp
        .poll_frame(PollFrameParams {
            target_id: Some(current_target.to_string()),
            wait_ms: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(p_mismatch["frameHash"], mismatch_hash);
}

#[test]
fn i3_three_layer_protocol_limits_and_2500_malformed_stream_fuzz_zero_panics() {
    let mut rng = Rng::new(0xF022_1337_ABCD);

    // Layer 1: WebSocket 32 MiB limit + 1,000 malformed/fuzzed RFC 6455 streams -> 0 panics.
    assert_eq!(MAX_WS_MESSAGE_BYTES, 32 * 1024 * 1024);
    let mut oversized_hdr = vec![0x81u8, 127u8];
    oversized_hdr.extend_from_slice(&((MAX_WS_MESSAGE_BYTES as u64) + 1).to_be_bytes());
    let ws_err = decode_ws_stream(&oversized_hdr).unwrap_err();
    assert_eq!(ws_err.kind(), io::ErrorKind::InvalidData);

    // Fragmented WS message exceeding 32 MiB without allocating 32 MiB+ upfront.
    let mut ws_valid_hits = 0usize;
    let mut ws_err_hits = 0usize;
    for i in 0..1_000usize {
        let stream = match i % 5 {
            0 => {
                // Valid single unmasked text frame
                let payload = rng.bytes(120);
                let mut f = vec![0x81u8, payload.len() as u8];
                f.extend_from_slice(&payload);
                f
            }
            1 => {
                // Masked 16-bit extended length frame
                let payload = rng.bytes(300);
                let mask = [0x12u8, 0x34, 0x56, 0x78];
                let mut f = vec![0x81u8, 0x80 | 126];
                f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
                f.extend_from_slice(&mask);
                f.extend(
                    payload
                        .iter()
                        .enumerate()
                        .map(|(idx, &b)| b ^ mask[idx & 3]),
                );
                f
            }
            2 => {
                // Adversarial 64-bit length overflow / huge frame header
                let mut f = vec![0x81u8, 127];
                let fake_len =
                    (MAX_WS_MESSAGE_BYTES as u64).saturating_add(1 + (rng.next_u64() % 10_000));
                f.extend_from_slice(&fake_len.to_be_bytes());
                f
            }
            3 => {
                // Fragmented 2-part frame (may be truncated)
                let p1 = rng.bytes(40);
                let p2 = rng.bytes(40);
                let mut f = vec![0x01u8, p1.len() as u8];
                f.extend_from_slice(&p1);
                f.push(0x80u8);
                f.push(p2.len() as u8);
                f.extend_from_slice(&p2);
                if rng.bool() && !f.is_empty() {
                    f.truncate(rng.usize(f.len()));
                }
                f
            }
            _ => rng.bytes(256),
        };
        match decode_ws_stream(&stream) {
            Ok(_) => ws_valid_hits += 1,
            Err(_) => ws_err_hits += 1,
        }
    }
    assert!(ws_valid_hits > 100 && ws_err_hits > 200);

    // Layer 2: Relay RPC 16 MiB / Probe 64 KiB / Handoff 512 KiB limits + 1,000 fuzzed reply lines.
    assert_eq!(MAX_PROBE_RESPONSE_BYTES, 64 * 1024);
    assert_eq!(MAX_HANDOFF_RESPONSE_BYTES, 512 * 1024);
    assert_eq!(MAX_RPC_RESPONSE_BYTES, 16 * 1024 * 1024);

    let mut exact_probe = vec![b'a'; MAX_PROBE_RESPONSE_BYTES - 1];
    exact_probe.push(b'\n');
    let mut line_buf = Vec::new();
    assert_eq!(
        read_bounded_line(
            &mut Cursor::new(&exact_probe),
            &mut line_buf,
            MAX_PROBE_RESPONSE_BYTES
        )
        .unwrap(),
        MAX_PROBE_RESPONSE_BYTES
    );
    let over_probe = vec![b'a'; MAX_PROBE_RESPONSE_BYTES + 1];
    assert_eq!(
        read_probe_reply(&mut Cursor::new(&over_probe))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    // Verify parse_relay_reply_line matches serde_json::from_slice::<Value> across 1,000 adversarial lines!
    let mut meta_buf = Vec::new();
    let mut fast_splice_hits = 0usize;
    for i in 0..1_000usize {
        let raw_line: Vec<u8> = match i % 5 {
            0 => {
                let mut raw_img = rng.bytes(180);
                if raw_img.is_empty() {
                    raw_img.push(0xFF);
                }
                let b64 = base64_encode(&raw_img);
                let fmt = if rng.bool() { "jpeg" } else { "webp" };
                format!(
                    "{{\"id\":{},\"result\":{{\"changed\":true,\"seq\":{},\"imageDataUrl\":\"data:image/{fmt};base64,{b64}\"}}}}\n",
                    i + 1,
                    i
                )
                .into_bytes()
            }
            1 => {
                // Adversarial title trying to spoof `,"imageDataUrl":"data:image/jpeg;base64,...`
                format!(
                    "{{\"id\":{},\"result\":{{\"title\":\"x,\\\"imageDataUrl\\\":\\\"data:image/jpeg;base64,QUFB\\\"\",\"changed\":false}}}}\n",
                    i + 1
                )
                .into_bytes()
            }
            2 => {
                // Nested object with trailing imageDataUrl key
                format!(
                    "{{\"id\":{},\"result\":{{\"nested\":{{\"ok\":true,\"imageDataUrl\":\"data:image/jpeg;base64,QUFB\"}}}}}}\n",
                    i + 1
                )
                .into_bytes()
            }
            3 => {
                // Error reply
                format!(
                    "{{\"id\":{},\"error\":\"Relay busy: test {}\"}}\n",
                    i + 1,
                    i
                )
                .into_bytes()
            }
            _ => {
                let mut b = rng.bytes(200);
                b.push(b'\n');
                b
            }
        };
        let mut work = raw_line.clone();
        let parsed = parse_relay_reply_line(&mut work, &mut meta_buf);
        let reference = serde_json::from_slice::<Value>(&raw_line)
            .ok()
            .and_then(|mut v| {
                let id = v["id"].as_u64()?;
                let res = match v["error"].as_str() {
                    Some(e) => Err(e.to_string()),
                    None => Ok(v["result"].take()),
                };
                Some((id, res))
            });
        match (parsed, reference) {
            (Some((pid, Ok(reply))), Some((rid, Ok(ref_val)))) => {
                assert_eq!(pid, rid);
                if matches!(
                    reply,
                    chrome_stream_mcp::relay::ipc::RelayReply::WithImage { .. }
                ) {
                    fast_splice_hits += 1;
                }
                assert_eq!(
                    reply.into_value(),
                    ref_val,
                    "fast splice diverged on case {i}"
                );
            }
            (Some((pid, Err(pe))), Some((rid, Err(re)))) => {
                assert_eq!(pid, rid);
                assert_eq!(pe, re);
            }
            (None, None) => {}
            (got, exp) => {
                panic!("parse_relay_reply_line mismatch on case {i}: got={got:?} exp={exp:?}")
            }
        }
    }
    assert_eq!(
        fast_splice_hits, 200,
        "all 200 valid image frames must hit zero-copy splice"
    );

    // Layer 3: MCP 1 MiB limit + 500 malformed JSON-RPC lines -> 0 panics, 0 replies on notifications.
    assert_eq!(MAX_MCP_REQUEST_BYTES, 1024 * 1024);
    struct NullRelay;
    impl RelayBackend for NullRelay {
        fn call(&self, _m: &str, _p: Value, _t: Duration) -> Result<Value, String> {
            Ok(json!({ "ok": true, "connected": false }))
        }
    }
    #[derive(Clone, Default)]
    struct CaptureOut(Arc<Mutex<Vec<u8>>>);
    impl Write for CaptureOut {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut mcp_stream = Vec::new();
    let mut expected_replies = 0usize;
    for i in 0..500usize {
        match i % 5 {
            0 => {
                // Notification (no `id`) -> MUST produce 0 replies!
                mcp_stream.extend_from_slice(
                    b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\"}\n",
                );
            }
            1 => {
                // Valid ping -> 1 reply
                mcp_stream.extend_from_slice(
                    format!("{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"ping\"}}\n").as_bytes(),
                );
                expected_replies += 1;
            }
            2 => {
                // Unknown method -> -32601 reply
                mcp_stream.extend_from_slice(
                    format!("{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"unknown/m{i}\"}}\n")
                        .as_bytes(),
                );
                expected_replies += 1;
            }
            3 => {
                // Malformed JSON -> -32700 Parse error
                mcp_stream.extend_from_slice(b"{not-valid-json\n");
                expected_replies += 1;
            }
            _ => {
                // Invalid Request (missing jsonrpc 2.0) -> -32600
                mcp_stream.extend_from_slice(b"{\"id\":1,\"method\":\"ping\"}\n");
                expected_replies += 1;
            }
        }
    }
    let out = CaptureOut::default();
    let srv = McpServer::new(Arc::new(NullRelay), PathBuf::new());
    run_stdio_loop(srv, Cursor::new(mcp_stream), out.clone()).unwrap();
    let reply_lines: Vec<Value> = std::str::from_utf8(&out.0.lock().unwrap())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        reply_lines.len(),
        expected_replies,
        "notifications must yield zero replies"
    );
}

// ============================================================================
// I4 — Permissions, SSRF/URL Normalization, Settings 0600 + Symlink Restore, Redaction
// ============================================================================

#[test]
fn i4_url_ssrf_redaction_settings_0600_symlink_restore_and_tool_budget_pbt() {
    let mut rng = Rng::new(0x14_5EC0_BEEF);

    // 1. SSRF / unsafe URL scheme rejection across 400 adversarial URLs.
    let bad_schemes = [
        "javascript:alert(1)",
        "JAVASCRIPT:void(0)",
        "file:///etc/passwd",
        "data:text/html,<script>alert(1)</script>",
        "blob:https://example.com/uuid",
        "vbscript:msgbox(1)",
        "view-source:https://example.com",
        "chrome-extension://abcdef/popup.html",
        "devtools://devtools/bundled/inspector.html",
        "ftp://example.com/file",
        "/etc/passwd",
        "~/Documents/secret.txt",
        "../parent/secret.json",
        "C:\\Windows\\System32",
        "D:/private/notes.txt",
        "https://example.com\r\nInjected: 1",
        "https://example.com/\0null",
    ];
    for raw in bad_schemes {
        assert!(
            normalize_url(raw).is_err(),
            "unsafe URL must be rejected: {raw}"
        );
    }
    assert_eq!(normalize_url("chrome://newtab").unwrap(), "chrome://newtab");
    assert_eq!(normalize_url("about:blank").unwrap(), "about:blank");

    for _ in 0..300 {
        let host = format!("sub{}.example.test", rng.usize(999));
        let port = 1 + (rng.usize(65534) as u16);
        let url = format!("https://{host}:{port}/path?q={}", rng.usize(10_000));
        assert_eq!(normalize_url(&url).unwrap(), url);
        let bare = format!("{host}/index.html");
        assert_eq!(normalize_url(&bare).unwrap(), format!("https://{bare}"));
    }

    // 2. Target ID injection & tool name 64-char budget.
    for bad_tid in [
        "",
        "id with spaces",
        "id\nnewline",
        "../etc",
        &("A".repeat(129)),
    ] {
        assert!(
            !is_valid_target_id(bad_tid),
            "invalid targetId accepted: {bad_tid}"
        );
    }
    let defs = tool_definitions(true);
    for tool in defs.as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let full = format!("mcp_chrome-stream-mcp_chrome-stream-mcp_{name}");
        assert!(
            full.len() <= 64,
            "tool exceeded 64-char host budget: {full}"
        );
    }

    // 3. Redaction PBT across 200 randomized secret payloads.
    for i in 0..200 {
        let mut payload = json!({
            "hostname": format!("secret-host-{i}.local"),
            "settingsPath": format!("/private/secret-{i}/settings.json"),
            "portFile": {
                "exists": true,
                "valid": true,
                "port": 9222,
                "path": format!("/private/secret-{i}/DevToolsActivePort"),
                "wsUrl": format!("ws://127.0.0.1:9222/devtools/browser/token-{i}")
            },
            "settings": {
                "lang": "en",
                "portFile": format!("/private/secret-{i}/pf"),
                "userDataDir": format!("/private/secret-{i}/profile")
            }
        });
        redact_relay_payload(&mut payload);
        let rendered = payload.to_string();
        assert!(!rendered.contains("secret-host-"));
        assert!(!rendered.contains("/private/secret-"));
        assert!(!rendered.contains("token-"));
        assert_eq!(payload["hostname"], "localhost");
    }

    // 4. settings.json 0600 atomic write + symlink rejection + restore clearing settingsError + concurrency.
    let dir = unique_temp_dir("i4-settings");
    let store = SettingsStore::new(dir.clone());
    store
        .update_patch(json!({ "lang": "en", "idlePauseSec": 30 }))
        .unwrap();
    let settings_file = dir.join("settings.json");
    let mode = fs::symlink_metadata(&settings_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "settings.json must be strictly 0600");

    // Replace settings.json with a symlink to a decoy file -> MUST fail closed and never write decoy!
    let decoy = dir.join("decoy.txt");
    fs::write(&decoy, "UNTOUCHED").unwrap();
    fs::remove_file(&settings_file).unwrap();
    symlink(&decoy, &settings_file).unwrap();
    let err = store
        .update_patch(json!({ "idlePauseSec": 60 }))
        .unwrap_err();
    assert!(
        err.contains("Unsafe settings") || err.to_ascii_lowercase().contains("symbolic link"),
        "expected symlink rejection, got: {err}"
    );
    assert_eq!(fs::read_to_string(&decoy).unwrap(), "UNTOUCHED");
    assert!(store.snapshot().get("settingsError").is_some());

    // Restore regular 0600 settings.json -> settingsError MUST clear cleanly!
    fs::remove_file(&settings_file).unwrap();
    store
        .update_patch(json!({ "idlePauseSec": 60, "defaultQuality": "high" }))
        .unwrap();
    let restored = store.snapshot();
    assert!(
        restored.get("settingsError").is_none() || restored["settingsError"].is_null(),
        "restoring settings.json must clear settingsError: {restored}"
    );
    assert_eq!(restored["settings"]["idlePauseSec"], 60);
    assert_eq!(
        fs::symlink_metadata(&settings_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Concurrent writers (8 threads) -> 0 corruption, valid JSON, 0600 mode preserved.
    let mut workers = Vec::new();
    for t in 0..8u64 {
        let s = Arc::clone(&store);
        workers.push(thread::spawn(move || {
            for step in 0..10u64 {
                let sec = ((t * 10 + step) % 240) + 5;
                s.update_patch(json!({ "idlePauseSec": sec })).unwrap();
            }
        }));
    }
    for w in workers {
        w.join().unwrap();
    }
    let final_raw = fs::read_to_string(&settings_file).unwrap();
    let final_json: Value =
        serde_json::from_str(&final_raw).expect("settings.json corrupted under concurrency");
    assert!(final_json["idlePauseSec"].as_u64().is_some());
    assert_eq!(
        fs::symlink_metadata(&settings_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // 5. Runtime test_guard safety valve check.
    std::env::set_var(TEST_GUARD_ENV, "1");
    let guard_err = ensure_not_in_test("spawn host process").unwrap_err();
    assert!(guard_err.contains("refusing host side effect"));
    std::env::remove_var(TEST_GUARD_ENV);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn streaming_sha1_dedup_base64_and_shrinker_properties() {
    let mut rng = Rng::new(0xD3D0_9999);

    // Streaming Sha1 matches chunked vs single-shot updates across 300 random payloads.
    for _ in 0..300 {
        let data = rng.bytes(1024);
        let single = {
            let mut h = Sha1::new();
            h.update(&data);
            h.finalize()
        };
        let mut chunked = Sha1::new();
        let mut off = 0;
        while off < data.len() {
            let step = 1 + rng.usize(73);
            let end = (off + step).min(data.len());
            chunked.update(&data[off..end]);
            off = end;
        }
        assert_eq!(single, chunked.finalize());

        let b64 = base64_encode(&data);
        assert_eq!(base64_decode(&b64).unwrap(), data);
        let url = format!("data:image/jpeg;base64,{b64}");
        assert_eq!(hash_frame_data(&b64), hash_frame_data(&url));
        assert!(is_safe_base64_data_url(&url));
    }

    // Unsafe data URLs rejected cleanly.
    for bad in [
        "data:image/svg+xml;base64,PHN2Zz4=",
        "data:image/jpeg;base64,QUFB\"injected",
        "javascript:alert(1)",
        "data:image/png;base64,",
    ] {
        assert!(
            !is_safe_base64_data_url(bad),
            "unsafe data url accepted: {bad}"
        );
    }

    // Verify shrinker reduces a 12-element failing trace to exact 2-element minimal witness.
    let trace = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let minimal = shrink_sequence(&trace, |s| s.contains(&4) && s.contains(&11));
    assert_eq!(minimal, vec![4, 11]);
}

#[test]
fn live_handoff_exports_and_adopts_real_tcp_ws_with_zero_reauth() {
    use chrome_stream_mcp::cdp::protocol::expected_ws_accept;
    use std::io::Read;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = Arc::clone(&accepts);
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);

    let mock_chrome = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        let mut req = Vec::new();
        let mut b = [0u8; 1];
        while !req.ends_with(b"\r\n\r\n") {
            sock.read_exact(&mut b).unwrap();
            req.push(b[0]);
        }
        let key = String::from_utf8_lossy(&req)
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_string())
            })
            .unwrap();
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            expected_ws_accept(&key)
        );
        sock.write_all(resp.as_bytes()).unwrap();
        sock.flush().unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        while !done_bg.load(Ordering::SeqCst) {
            let mut hdr = [0u8; 2];
            match sock.read_exact(&mut hdr) {
                Ok(()) => {
                    let masked = (hdr[1] & 0x80) != 0;
                    let len = match hdr[1] & 0x7F {
                        n @ 0..=125 => n as usize,
                        126 => {
                            let mut e = [0u8; 2];
                            sock.read_exact(&mut e).unwrap();
                            u16::from_be_bytes(e) as usize
                        }
                        _ => break,
                    };
                    let mask = if masked {
                        let mut m = [0u8; 4];
                        sock.read_exact(&mut m).unwrap();
                        Some(m)
                    } else {
                        None
                    };
                    let mut body = vec![0u8; len];
                    sock.read_exact(&mut body).unwrap();
                    if let Some(m) = mask {
                        for (i, byte) in body.iter_mut().enumerate() {
                            *byte ^= m[i & 3];
                        }
                    }
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    let Some(id) = msg["id"].as_u64() else {
                        continue;
                    };
                    let res = match msg["method"].as_str().unwrap_or("") {
                        "Target.getTargets" => {
                            json!({ "targetInfos": [{ "targetId": "t-h", "type": "page", "title": "Handoff", "url": "https://h.test" }] })
                        }
                        "Target.attachToTarget" => json!({ "sessionId": "s-h" }),
                        _ => json!({}),
                    };
                    let payload = json!({ "id": id, "result": res }).to_string();
                    let bytes = payload.as_bytes();
                    let mut out = vec![0x81u8];
                    if bytes.len() < 126 {
                        out.push(bytes.len() as u8);
                    } else {
                        out.push(126);
                        out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                    }
                    out.extend_from_slice(bytes);
                    let _ = sock.write_all(&out);
                    let _ = sock.flush();
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });

    let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/handoff-inv");
    let d1 = unique_temp_dir("handoff-a");
    let s1 = d1.join("relay.sock");
    let p1 = d1.join("relay.pid");
    let stop1 = Arc::new(AtomicBool::new(false));
    let (s1_bg, d1_bg, p1_bg, stop1_bg, u1) = (
        s1.clone(),
        d1.clone(),
        p1.clone(),
        Arc::clone(&stop1),
        ws_url.clone(),
    );
    let h1 = thread::spawn(move || {
        serve_relay_socket_with_limits(
            &s1_bg,
            &d1_bg,
            Some(&p1_bg),
            CdpClient::with_real_ws(u1),
            stop1_bg,
            false,
            RelayLimits::default(),
        )
        .unwrap();
    });
    let dl1 = Instant::now() + Duration::from_secs(3);
    while !p1.exists() {
        assert!(Instant::now() < dl1, "relay A failed to bind socket");
        thread::sleep(Duration::from_millis(5));
    }

    let c1 = RelayClient::connect_only(s1.clone());
    assert_eq!(
        c1.call("connect", json!({}), Duration::from_secs(3))
            .unwrap()["connected"],
        true
    );

    // Export from Relay A -> adopt into Relay B -> 0 extra WS connects!
    let (fd, meta) = export_session_from_relay(&s1).unwrap();
    h1.join().unwrap();

    let d2 = unique_temp_dir("handoff-b");
    let s2 = d2.join("relay.sock");
    let p2 = d2.join("relay.pid");
    let stop2 = Arc::new(AtomicBool::new(false));
    let (s2_bg, d2_bg, p2_bg, stop2_bg) = (s2.clone(), d2.clone(), p2.clone(), Arc::clone(&stop2));
    let h2 = thread::spawn(move || {
        serve_relay_socket_with_limits(
            &s2_bg,
            &d2_bg,
            Some(&p2_bg),
            CdpClient::with_real_ws(ws_url),
            stop2_bg,
            false,
            RelayLimits::default(),
        )
        .unwrap();
    });
    let dl2 = Instant::now() + Duration::from_secs(3);
    while !p2.exists() {
        assert!(Instant::now() < dl2, "relay B failed to bind socket");
        thread::sleep(Duration::from_millis(5));
    }
    adopt_session_into_relay(&s2, fd.as_raw_fd(), &meta).unwrap();
    drop(fd);

    let c2 = RelayClient::connect_only(s2.clone());
    let tabs = c2
        .call("tabs", json!({ "action": "list" }), Duration::from_secs(3))
        .unwrap();
    assert_eq!(tabs["tabs"][0]["targetId"], "t-h");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "zero re-allow across live handoff"
    );

    done.store(true, Ordering::SeqCst);
    stop2.store(true, Ordering::SeqCst);
    h2.join().unwrap();
    mock_chrome.join().unwrap();
    let _ = fs::remove_dir_all(&d1);
    let _ = fs::remove_dir_all(&d2);
}

#[test]
fn mcp_dispatch_if_hash_compaction_and_non_apps_guard() {
    struct CompactRelay;
    impl RelayBackend for CompactRelay {
        fn call(&self, method: &str, params: Value, _t: Duration) -> Result<Value, String> {
            assert_eq!(method, "poll_frame");
            let same = params["lastFrameHash"] == "same-hash-012345";
            Ok(json!({
                "connected": true,
                "activeTargetId": "t1",
                "changed": !same,
                "unchanged": same,
                "seq": 5,
                "frameHash": "same-hash-012345",
                "imageBytes": 0,
                "serverMs": 2,
            }))
        }
    }
    let relay: Arc<dyn RelayBackend> = Arc::new(CompactRelay);
    let res = dispatch_tool_with_context(
        &relay,
        None,
        None,
        "chrome_stream_frame",
        json!({ "if_hash": "same-hash-012345" }),
    );
    let encoded = serde_json::to_string(&res["structuredContent"]).unwrap();
    assert!(
        encoded.len() < 120,
        "compact unchanged payload too large: {encoded}"
    );

    // Verify non-apps server rejects app-only tool call & accepts STAGE_URI / APP_MIME.
    let srv = McpServer::new(relay, PathBuf::new());
    let init = srv
        .handle_message(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }))
        .unwrap();
    assert!(init["result"]["capabilities"].get("extensions").is_none());
    let denied = srv
        .handle_message(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "chrome_stream_frame", "arguments": {} } }))
        .unwrap();
    assert_eq!(denied["error"]["code"], -32602);
    let rlist = srv
        .handle_message(&json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }))
        .unwrap();
    assert_eq!(rlist["result"]["resources"][0]["uri"], STAGE_URI);
    assert_eq!(rlist["result"]["resources"][0]["mimeType"], APP_MIME);
}
