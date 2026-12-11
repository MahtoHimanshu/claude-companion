//! Local HTTP endpoint that the hook script posts every Claude Code and Codex
//! event to.
//!
//! Lifecycle events update session status and return immediately. A
//! `PermissionRequest` holds the request open until the user answers in the
//! popup, then replies with the decision JSON the agent expects (Claude Code
//! and Codex use the same shape). An empty reply means "no decision", so the
//! agent shows its normal terminal prompt.

use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tokio::sync::oneshot;

use crate::discover;
use crate::focus;
use crate::state::{now_ms, project_name, Agent, AppState, Decision, Pending, PendingView, Session, Status, Terminal};
use crate::ui;

pub const PORT: u16 = 47823;
/// How often to look again for the process of a session we couldn't place.
const RESOLVE_RETRY_MS: u64 = 15_000;
/// How long the popup waits before handing the prompt back to the terminal.
/// Must stay below the hook's curl --max-time and Claude Code's hook timeout.
pub const PROMPT_TIMEOUT_SECS: u64 = 540;
/// How long a "task finished" notice stays up.
pub const DONE_TIMEOUT_SECS: u64 = 12;

pub async fn serve(app: AppHandle) {
    let router = Router::new()
        .route("/hook", post(hook))
        .route("/sessions", get(sessions))
        .with_state(app.clone());
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", PORT)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("claude-companion: cannot bind 127.0.0.1:{PORT}: {e}");
            ui::set_error(&app, format!("Port {PORT} is in use, so popups are off"));
            return;
        }
    };
    if let Err(e) = axum::serve(listener, router).await {
        eprintln!("claude-companion: server stopped: {e}");
    }
}

/// Debug view of what the app currently knows: `curl 127.0.0.1:47823/sessions`
async fn sessions(State(app): State<AppHandle>) -> Json<Value> {
    let handle = app.clone();
    let popup = tokio::task::spawn_blocking(move || ui::popup_debug(&handle)).await.unwrap_or_default();
    let state = app.state::<AppState>();
    let inner = state.0.lock().unwrap();
    Json(json!({
        "popup": popup,
        "sessions": inner.sessions.iter().map(|s| json!({
            "id": s.id,
            "agent": s.agent,
            "cwd": s.cwd,
            "status": s.status,
            "claude_pid": s.terminal.claude_pid,
            "host_pid": s.terminal.host_pid,
            "tty": s.terminal.tty,
            "term_program": s.terminal.term_program,
            "bundle_id": s.terminal.bundle_id,
        })).collect::<Vec<_>>(),
        "pending": inner.pending.iter().map(|p| &p.view).collect::<Vec<_>>(),
    }))
}

type Reply = Response;

/// No output: Claude Code carries on as if the hook weren't there.
fn empty() -> Reply {
    StatusCode::OK.into_response()
}

async fn hook(State(app): State<AppHandle>, headers: HeaderMap, body: String) -> Result<Reply, StatusCode> {
    // Browsers can't send this custom header cross-origin without a preflight we
    // never answer, so web pages can't spam popups through this port.
    let pid = header(&headers, "x-cc-pid").ok_or(StatusCode::FORBIDDEN)?;
    let agent = Agent::from_hook(header(&headers, "x-cc-agent").as_deref());
    let event: Value = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;

    let name = str_field(&event, "hook_event_name");
    let session_id = str_field(&event, "session_id");
    if session_id.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let cwd = str_field(&event, "cwd");

    if name == "SessionEnd" {
        let state = app.state::<AppState>();
        state.0.lock().unwrap().forget(&session_id);
        ui::refresh(&app);
        return Ok(empty());
    }

    // Shells out (ps, lsof) and reads files: keep it off the async workers.
    let tracked = {
        let (app, session_id, cwd) = (app.clone(), session_id.clone(), cwd.clone());
        let transcript = str_field(&event, "transcript_path");
        tokio::task::spawn_blocking(move || track_session(&app, agent, &session_id, &cwd, &transcript, &headers, pid))
            .await
            .unwrap_or(true)
    };
    if !tracked {
        return Ok(empty());
    }
    // A Codex thread may still turn out to belong to another app once its
    // transcript appears; until then it gets no popups.
    let confirmed = app.state::<AppState>().0.lock().unwrap().session(&session_id).is_some_and(|s| s.interactive);
    // Notification fires when the terminal shows its own prompt, so it doesn't count.
    if name != "PermissionRequest" && name != "Notification" {
        clear_terminal_popups(&app, &session_id);
    }

    let tool_name = str_field(&event, "tool_name");
    let tool_input = event.get("tool_input").cloned().unwrap_or(Value::Null);
    let asking = name == "PreToolUse" && is_question(&tool_name);

    let status = match name.as_str() {
        // Compaction can happen mid-turn; the session carries on working.
        "SessionStart" if str_field(&event, "source") == "compact" => None,
        // Codex's Interrupt: you stopped the turn (Esc).
        "SessionStart" | "Interrupt" => Some(Status::Idle),
        "Stop" => Some(Status::Done),
        "PreToolUse" if asking => Some(Status::Waiting),
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => Some(Status::Working),
        "Notification" => match str_field(&event, "notification_type").as_str() {
            "idle_prompt" => Some(Status::Idle),
            "permission_prompt" | "elicitation_dialog" => Some(Status::Waiting),
            _ => None,
        },
        "PermissionRequest" => Some(Status::Waiting),
        _ => None,
    };
    if name == "UserPromptSubmit" {
        let prompt = str_field(&event, "prompt");
        let state = app.state::<AppState>();
        let mut inner = state.0.lock().unwrap();
        // The agent also submits things like Claude Code's <task-notification> when
        // a background task reports back; those aren't what you asked for.
        if let Some(s) = inner.session_mut(&session_id) {
            s.injected = prompt.starts_with('<');
            if !prompt.is_empty() && !s.injected {
                s.last_prompt = Some(prompt);
            }
        }
    }
    if let Some(status) = status {
        let was_working = set_status(&app, &session_id, status) == Some(Status::Working);
        if status == Status::Done && was_working && confirmed {
            let reply = str_field(&event, "last_assistant_message");
            let (app, session_id) = (app.clone(), session_id.clone());
            // Shells out (osascript, ps) and reads the transcript: keep it off the async workers.
            tokio::task::spawn_blocking(move || announce_done(&app, &session_id, (!reply.is_empty()).then_some(reply)));
        }
    }

    // Questions need the terminal's own picker, so don't hold Claude up: show a
    // heads-up popup and let Claude Code prompt in the terminal right away.
    // PreToolUse fires in every permission mode; PermissionRequest doesn't
    // (auto mode skips it), so the popup comes from PreToolUse alone.
    if asking {
        if confirmed && !in_front(&app, &session_id).await {
            add_pending(&app, "question", &session_id, &cwd, tool_name, tool_input, None);
        }
        return Ok(empty());
    }
    if name != "PermissionRequest" || is_question(&tool_name) || !confirmed {
        return Ok(empty());
    }

    // You're already in this session's tab: let Claude Code ask you there.
    if in_front(&app, &session_id).await {
        return Ok(empty());
    }

    let (tx, rx) = oneshot::channel();
    let id = add_pending(&app, "permission", &session_id, &cwd, tool_name, tool_input, Some(tx));
    // If Claude Code gives up on the hook (user answered in the terminal, Ctrl-C),
    // the connection drops and this future is dropped; the guard clears the popup.
    let _guard = PendingGuard { app: app.clone(), id };

    let decision = tokio::time::timeout(Duration::from_secs(PROMPT_TIMEOUT_SECS), rx)
        .await
        .ok()
        .and_then(Result::ok);

    match decision {
        Some(Decision::Allow) => {
            set_status(&app, &session_id, Status::Working);
            Ok(Json(permission_output(json!({ "behavior": "allow" }))).into_response())
        }
        Some(Decision::Deny) => {
            // Claude stops, as when you answer "No" in its terminal prompt; Codex carries on.
            let status = if agent == Agent::Claude { Status::Idle } else { Status::Working };
            set_status(&app, &session_id, status);
            Ok(Json(permission_output(deny(agent))).into_response())
        }
        // Go to terminal, or timed out: no decision, so the terminal prompt appears.
        Some(Decision::Terminal) | None => Ok(empty()),
    }
}

/// Claude Code's AskUserQuestion, or Codex's request_user_input.
fn is_question(tool_name: &str) -> bool {
    matches!(tool_name, "AskUserQuestion" | "request_user_input")
}

/// A Deny decision. Codex reserves `interrupt` and fails closed on a decision
/// that sets it, so only Claude Code is told to stop.
fn deny(agent: Agent) -> Value {
    let mut decision = json!({
        "behavior": "deny",
        "message": "The user denied this request from Claude Companion."
    });
    if agent == Agent::Claude {
        decision["interrupt"] = json!(true);
    }
    decision
}

fn permission_output(decision: Value) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": decision
        }
    })
}

struct PendingGuard {
    app: AppHandle,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let state = self.app.state::<AppState>();
        let mut inner = state.0.lock().unwrap();
        let removed = inner.take_pending(self.id);
        // Timed out or cancelled: the prompt is in the terminal now; don't re-pop it.
        if let Some(p) = &removed {
            inner.set_quiet(&p.view.session_id);
        }
        drop(inner);
        if removed.is_some() {
            ui::refresh(&self.app);
        }
    }
}

/// Shows a "task finished" notice for a session that just finished a turn.
/// `reply` is Claude's last message when the hook provided it.
pub fn announce_done(app: &AppHandle, session_id: &str, reply: Option<String>) {
    let state = app.state::<AppState>();
    let session = {
        let mut inner = state.0.lock().unwrap();
        // Something more important is already up for this session.
        if inner.pending.iter().any(|p| p.view.session_id == session_id && p.view.kind != "done") {
            return;
        }
        inner.pending.retain(|p| p.view.session_id != session_id);
        // A turn Claude Code started itself (a background task reporting back) isn't your task.
        inner.session(session_id).filter(|s| !s.injected).map(|s| (s.cwd.clone(), s.last_prompt.clone()))
    };
    let Some((cwd, prompt)) = session else { return };
    // You watched it finish.
    if session_terminal(app, session_id).is_some_and(|t| focus::is_in_front(&t)) {
        return;
    }
    // Sessions that predate the hooks only have their transcript to go on.
    let (prompt, reply) = match (prompt, reply) {
        (Some(prompt), Some(reply)) => (Some(prompt), Some(reply)),
        (prompt, reply) => {
            let (p, r) = discover::last_exchange(&cwd, session_id);
            (prompt.or(p), reply.or(r))
        }
    };
    let input = json!({ "prompt": prompt, "reply": reply });
    let id = add_pending(app, "done", session_id, &cwd, String::new(), input, None);

    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(DONE_TIMEOUT_SECS));
        let state = app.state::<AppState>();
        let removed = state.0.lock().unwrap().take_pending(id).is_some();
        if removed {
            ui::refresh(&app);
        }
    });
}

pub fn add_pending(
    app: &AppHandle,
    kind: &'static str,
    session_id: &str,
    cwd: &str,
    tool_name: String,
    tool_input: Value,
    reply: Option<oneshot::Sender<Decision>>,
) -> u64 {
    let state = app.state::<AppState>();
    let mut inner = state.0.lock().unwrap();
    let id = inner.next_id();
    let (agent, session_name, terminal_app, can_answer) = inner
        .session(session_id)
        .map(|s| {
            let at_permission_menu = s.waiting_for.as_deref() == Some("permission prompt");
            let can_answer = kind == "prompt" && at_permission_menu && focus::can_type_answers(&s.terminal);
            (s.agent, s.name.clone(), focus::app_name(&s.terminal), can_answer)
        })
        .unwrap_or_default();
    if reply.is_some() {
        // A real request supersedes the "go look at the terminal" popup.
        inner.pending.retain(|p| !(p.view.kind == "prompt" && p.view.session_id == session_id));
    }
    inner.pending.push(Pending {
        view: PendingView {
            id,
            kind,
            session_id: session_id.to_string(),
            agent,
            project: project_name(cwd),
            session_name,
            terminal_app,
            cwd: cwd.to_string(),
            tool_name,
            tool_input,
            created_at: now_ms(),
            timeout_secs: if kind == "done" { DONE_TIMEOUT_SECS } else { PROMPT_TIMEOUT_SECS },
            can_answer,
        },
        reply,
    });
    drop(inner);
    ui::refresh(app);
    id
}

/// Records the session a hook came from. Returns false for a headless run
/// (`claude -p`, `codex exec`), which has no tab to point at and whose events are ignored.
fn track_session(
    app: &AppHandle,
    agent: Agent,
    session_id: &str,
    cwd: &str,
    transcript: &str,
    headers: &HeaderMap,
    pid: String,
) -> bool {
    let state = app.state::<AppState>();
    // Claude Code run for some app (an Agent SDK web UI, claude.ai, Claude
    // Desktop, ...) asks you in that app's window, so leave it alone. Codex's
    // hooks may carry this too, from whatever started Codex: ignore it there.
    if agent == Agent::Claude && !discover::is_terminal_entrypoint(header(headers, "x-cc-entrypoint").as_deref()) {
        state.0.lock().unwrap().forget(session_id);
        return false;
    }
    let (needs_resolve, interactive, launch_dir, taken) = {
        let mut inner = state.0.lock().unwrap();
        let now = now_ms();
        let (needs_resolve, interactive) = match inner.session_mut(session_id) {
            Some(s) => {
                s.last_seen = now;
                let due = s.terminal.claude_pid.is_none() && now.saturating_sub(s.resolved_at) >= RESOLVE_RETRY_MS;
                if due {
                    s.resolved_at = now;
                }
                (due, s.interactive)
            }
            None => {
                inner.sessions.push(Session {
                    id: session_id.to_string(),
                    agent,
                    cwd: cwd.to_string(),
                    name: None,
                    quiet: false,
                    waiting_for: None,
                    last_prompt: None,
                    injected: false,
                    last_seen: now,
                    resolved_at: now,
                    // Whether Claude Code runs in a terminal shows in its process;
                    // Codex's in its transcript.
                    interactive: agent == Agent::Claude,
                    status: Status::Idle,
                    since: now,
                    terminal: match agent {
                        Agent::Claude => Terminal {
                            term_program: header(headers, "x-cc-term").unwrap_or_default(),
                            bundle_id: header(headers, "x-cc-bundle").unwrap_or_default(),
                            iterm_session: header(headers, "x-cc-iterm").unwrap_or_default(),
                            ..Default::default()
                        },
                        // Codex's hooks usually run in its background server, whose
                        // environment is some other tab's (or none): read the TUI's instead.
                        Agent::Codex => Terminal::default(),
                    },
                });
                (true, agent == Agent::Claude)
            }
        };
        // Keep the launch directory; the hook's cwd follows wherever the agent cd'd to.
        let launch_dir = inner.session(session_id).map(|s| s.cwd.clone()).unwrap_or_default();
        let taken: Vec<u32> = inner
            .sessions
            .iter()
            .filter(|s| s.id != session_id)
            .filter_map(|s| s.terminal.claude_pid)
            .collect();
        (needs_resolve, interactive, launch_dir, taken)
    };

    // Codex says what started a thread only in its transcript, which appears
    // once the first turn gets going.
    let meta = (agent == Agent::Codex && (!interactive || needs_resolve))
        .then(|| discover::codex_session_meta(transcript))
        .flatten();
    if !interactive {
        let mut inner = state.0.lock().unwrap();
        match &meta {
            Some(meta) if !discover::is_tui_meta(meta) => {
                inner.forget(session_id);
                return false;
            }
            Some(_) => {
                if let Some(s) = inner.session_mut(session_id) {
                    s.interactive = true;
                }
            }
            None => {}
        }
    }
    if !needs_resolve {
        return true;
    }
    // Any thread whose transcript says otherwise was dropped above.
    let from_tui = meta.is_some();
    let place = match pid.trim().parse::<u32>() {
        Ok(pid) => locate(agent, pid, session_id, &launch_dir, &taken, from_tui),
        Err(_) => Place::Unknown,
    };
    let (agent_pid, tty, terminal) = match place {
        Place::Process { pid, tty, terminal } => (pid, tty, terminal),
        Place::Unknown => return true,
        Place::Headless => {
            state.0.lock().unwrap().forget(session_id);
            return false;
        }
    };
    let mut inner = state.0.lock().unwrap();
    // After /clear (or /new in a Codex TUI) the same process carries on under a
    // new id: this entry replaces the old one.
    let old: Vec<String> = inner
        .sessions
        .iter()
        .filter(|s| s.id != session_id && s.terminal.claude_pid == Some(agent_pid))
        .map(|s| s.id.clone())
        .collect();
    inner.sessions.retain(|s| !old.contains(&s.id));
    inner.pending.retain(|p| !old.contains(&p.view.session_id));
    if let Some(s) = inner.session_mut(session_id) {
        if let Some(terminal) = terminal {
            s.terminal = terminal;
        }
        s.terminal.claude_pid = Some(agent_pid);
        s.terminal.tty = tty;
    }
    true
}

/// Where a hook's session runs.
enum Place {
    /// The agent's process in the tab, with the tab's details when the hook's
    /// own headers can't be trusted for them.
    Process { pid: u32, tty: Option<String>, terminal: Option<Terminal> },
    /// Claude Code run for some app rather than in a terminal (`claude -p`, an Agent SDK app, ...).
    Headless,
    Unknown,
}

/// Finds the process a session runs in, starting from the hook script's parent.
/// `from_tui`: a Codex thread's transcript says it's from the Codex TUI.
fn locate(agent: Agent, hook_pid: u32, session_id: &str, cwd: &str, taken: &[u32], from_tui: bool) -> Place {
    let Some((pid, tty)) = focus::resolve_claude_process(hook_pid) else { return Place::Unknown };
    let codex_tui = |pid: u32| {
        let terminal = focus::process_terminal(pid);
        Place::Process { pid, tty: terminal.tty.clone(), terminal: Some(terminal) }
    };
    match agent {
        Agent::Claude if discover::is_headless(pid) => Place::Headless,
        Agent::Claude => Place::Process { pid, tty, terminal: None },
        // One background server runs the threads of every Codex TUI (and of
        // Codex's other apps), so the hook came from there rather than from the
        // tab: work out which TUI it is.
        Agent::Codex if focus::is_codex_server(pid) => {
            focus::find_codex_tui(session_id, cwd, taken, from_tui).map_or(Place::Unknown, codex_tui)
        }
        // A Codex TUI running its own server (`codex exec` too, until its transcript gives it away).
        Agent::Codex => codex_tui(pid),
    }
}

/// Any further activity means whatever the terminal was asking got answered.
fn clear_terminal_popups(app: &AppHandle, session_id: &str) {
    let state = app.state::<AppState>();
    let removed = {
        let mut inner = state.0.lock().unwrap();
        let before = inner.pending.len();
        inner.pending.retain(|p| !(p.view.kind != "permission" && p.view.session_id == session_id));
        inner.pending.len() != before
    };
    if removed {
        ui::refresh(app);
    }
}

/// Returns the status the session had before, if it changed.
fn set_status(app: &AppHandle, session_id: &str, status: Status) -> Option<Status> {
    let state = app.state::<AppState>();
    let previous = {
        let mut inner = state.0.lock().unwrap();
        match inner.session_mut(session_id) {
            Some(s) if s.status != status => {
                let previous = s.status;
                s.status = status;
                s.quiet &= status == Status::Waiting;
                s.since = now_ms();
                Some(previous)
            }
            _ => None,
        }
    };
    if previous.is_some() {
        ui::refresh(app);
    }
    previous
}

/// Whether this session's terminal tab is the one you're looking at.
async fn in_front(app: &AppHandle, session_id: &str) -> bool {
    let terminal = session_terminal(app, session_id);
    tokio::task::spawn_blocking(move || terminal.is_some_and(|t| focus::is_in_front(&t)))
        .await
        .unwrap_or(false)
}

pub fn session_terminal(app: &AppHandle, session_id: &str) -> Option<Terminal> {
    let state = app.state::<AppState>();
    let inner = state.0.lock().unwrap();
    inner.session(session_id).map(|s| s.terminal.clone())
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_claude_is_told_to_stop_on_deny() {
        assert_eq!(deny(Agent::Claude)["interrupt"], true);
        // Codex fails closed on `interrupt` and its other reserved decision keys.
        let codex = deny(Agent::Codex);
        let keys: Vec<&String> = codex.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["behavior", "message"]);
        assert_eq!(permission_output(codex)["hookSpecificOutput"]["decision"]["behavior"], "deny");
    }
}
