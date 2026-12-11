//! Finds running Claude Code sessions from `~/.claude/sessions/<pid>.json`,
//! which Claude Code keeps up to date with each session's status. This picks
//! up sessions that started before the app (or haven't fired a hook yet).
//! The file format is undocumented, so everything here is best-effort; hooks
//! still drive the permission popups. Codex sessions come from hooks alone.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tauri::{AppHandle, Manager};

use crate::focus;
use crate::hooks_install;
use crate::server;
use crate::state::{now_ms, Agent, AppState, Decision, Inner, Session, Status, Terminal};
use crate::ui;

const SCAN_EVERY: Duration = Duration::from_secs(2);
/// How much of the end of a transcript to search for the pending tool call.
const TRANSCRIPT_TAIL: u64 = 256 * 1024;
/// A session we never matched to a process is dropped after this long without a hook.
const UNMATCHED_TIMEOUT_MS: u64 = 10 * 60 * 1000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionFile {
    pid: u32,
    session_id: String,
    cwd: String,
    #[serde(default)]
    kind: String,
    name: Option<String>,
    status: Option<String>,
    waiting_for: Option<String>,
    status_updated_at: Option<u64>,
    /// Background sessions ("bg") run inside Claude's daemon under this job id.
    job_id: Option<String>,
    /// An interactive session showing a background one carries its job id here.
    parked_job_id: Option<String>,
    /// Pre-started background sessions nobody has used yet.
    #[serde(default)]
    spare: bool,
    /// How the session was started: see `is_terminal_entrypoint`.
    entrypoint: Option<String>,
}

/// Config dirs seen so far: ~/.claude plus any `CLAUDE_CONFIG_DIR` a running process uses.
static CONFIG_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Codex homes seen so far: ~/.codex once Codex has made it, plus any `CODEX_HOME` in use.
static CODEX_HOMES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || loop {
        update_config_dirs();
        scan(&app);
        std::thread::sleep(SCAN_EVERY);
    });
}

/// Every Claude Code config dir in use, ~/.claude first.
pub fn config_dirs() -> Vec<PathBuf> {
    let mut dirs = CONFIG_DIRS.lock().unwrap().clone();
    if dirs.is_empty() {
        dirs.extend(dirs::home_dir().map(|h| h.join(".claude")));
    }
    dirs
}

/// Every Codex home in use. Empty when Codex isn't installed.
pub fn codex_homes() -> Vec<PathBuf> {
    let mut homes = CODEX_HOMES.lock().unwrap().clone();
    if homes.is_empty() {
        homes.extend(default_codex_home());
    }
    homes
}

fn default_codex_home() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".codex")).filter(|d| d.is_dir())
}

/// Picks up config dirs and Codex homes from running processes' environments
/// (own processes only), and gives a newly seen one the same hooks ~/.claude has.
/// Every Codex home is new on the first scan, which also brings the hooks a
/// version without Codex support left behind up to date.
fn update_config_dirs() {
    let Some(default) = dirs::home_dir().map(|h| h.join(".claude")) else { return };
    let env = Command::new("ps")
        .args(["-A", "-E", "-ww", "-o", "command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    // shortcut: a dir containing spaces isn't recognised; parse `ps -E` properly if one ever does.
    let from_env = |var: &str| -> Vec<PathBuf> {
        env.split_whitespace()
            .filter_map(|kv| kv.strip_prefix(var)?.strip_prefix('='))
            .map(PathBuf::from)
            .filter(|d| d.is_absolute() && d.is_dir())
            .collect()
    };
    // Adds the dirs `known` doesn't have yet, returning those.
    let remember = |known: &Mutex<Vec<PathBuf>>, mut found: Vec<PathBuf>| -> Vec<PathBuf> {
        found.sort();
        found.dedup();
        let mut known = known.lock().unwrap();
        found.retain(|d| !known.contains(d));
        known.extend(found.iter().cloned());
        found
    };
    {
        // ~/.claude comes first, and its hooks are the ones the others copy.
        let mut dirs = CONFIG_DIRS.lock().unwrap();
        if dirs.is_empty() {
            dirs.push(default);
        }
    }
    let new_claude = remember(&CONFIG_DIRS, from_env("CLAUDE_CONFIG_DIR"));
    let new_codex = remember(&CODEX_HOMES, from_env("CODEX_HOME").into_iter().chain(default_codex_home()).collect());
    if (new_claude.is_empty() && new_codex.is_empty()) || !hooks_install::is_installed() {
        return;
    }
    let new = new_claude.into_iter().map(|d| (d, Agent::Claude)).chain(new_codex.into_iter().map(|d| (d, Agent::Codex)));
    for (dir, agent) in new {
        if let Err(e) = hooks_install::install_into(&dir, agent) {
            eprintln!("claude-companion: couldn't add hooks to {}: {e}", dir.display());
        }
    }
}

/// A session's file in whichever config dir has it.
fn session_file(pid: u32) -> Option<SessionFile> {
    config_dirs().iter().find_map(|d| {
        let text = fs::read_to_string(d.join("sessions").join(format!("{pid}.json"))).ok()?;
        serde_json::from_str(&text).ok()
    })
}

/// Skip sessions run for some app (see `is_terminal_entrypoint`), unused
/// background spares and leftovers from exited sessions.
fn is_listed(f: &SessionFile) -> bool {
    is_terminal_entrypoint(f.entrypoint.as_deref())
        && (matches!(f.kind.as_str(), "" | "interactive") || (f.kind == "bg" && !f.spare))
}

/// Whether Claude Code was started in a terminal (`cli`; older versions don't
/// say). Anything else runs for some app that asks you in its own window:
/// Agent SDK apps such as a web UI, `claude -p` (`sdk-*`), claude.ai and the
/// Claude mobile app (`remote*`), Claude Desktop, the VS Code extension.
pub fn is_terminal_entrypoint(entrypoint: Option<&str>) -> bool {
    matches!(entrypoint, None | Some("" | "cli"))
}

/// Whether this Claude process doesn't run in a terminal (its session file says so).
pub fn is_headless(pid: u32) -> bool {
    session_file(pid).is_some_and(|f| !is_listed(&f))
}

fn read_files() -> Vec<SessionFile> {
    config_dirs()
        .iter()
        .filter_map(|d| fs::read_dir(d.join("sessions")).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str::<SessionFile>(&fs::read_to_string(e.path()).ok()?).ok())
        .filter(is_listed)
        .filter(|f| focus::is_alive(f.pid))
        .collect()
}

fn scan(app: &AppHandle) {
    let files = read_files();
    let state = app.state::<AppState>();

    // A background session runs in Claude's daemon, but you see it (and type to it)
    // in the tab of the interactive session that has it parked.
    let hosts: HashMap<&str, u32> =
        files.iter().filter_map(|f| Some((f.parked_job_id.as_deref()?, f.pid))).collect();
    let host_of = |f: &SessionFile| (f.kind == "bg").then(|| hosts.get(f.job_id.as_deref()?).copied()).flatten();

    // Terminal lookups shell out to `ps`, so do them before taking the lock.
    let known: HashSet<(u32, Option<u32>)> = {
        let inner = state.0.lock().unwrap();
        inner
            .sessions
            .iter()
            .filter(|s| s.terminal.tty.is_some())
            .filter_map(|s| Some((s.terminal.claude_pid?, s.terminal.host_pid)))
            .collect()
    };
    let terminals: Vec<Option<Terminal>> = files
        .iter()
        .map(|f| {
            let host = host_of(f);
            (!known.contains(&(f.pid, host))).then(|| match host {
                Some(h) => Terminal { claude_pid: Some(f.pid), host_pid: Some(h), ..focus::process_terminal(h) },
                None => focus::process_terminal(f.pid),
            })
        })
        .collect();

    let mut changed = false;
    let mut finished = Vec::new();
    let mut inner = state.0.lock().unwrap();
    changed |= prune_ended(&mut inner);
    for (f, terminal) in files.iter().zip(terminals) {
        let file_status = match f.status.as_deref() {
            Some("busy") => Status::Working,
            Some("waiting") => Status::Waiting,
            _ => Status::Idle,
        };
        // A held request owns the status until it's answered.
        let has_popup = inner.pending.iter().any(|p| p.view.session_id == f.session_id && p.view.kind == "permission");

        let idx = inner
            .sessions
            .iter()
            .position(|s| s.id == f.session_id)
            .or_else(|| inner.sessions.iter().position(|s| s.terminal.claude_pid == Some(f.pid)));
        let Some(idx) = idx else {
            inner.sessions.push(Session {
                id: f.session_id.clone(),
                agent: Agent::Claude,
                cwd: f.cwd.clone(),
                name: f.name.clone(),
                quiet: false,
                waiting_for: f.waiting_for.clone(),
                last_prompt: None,
                injected: false,
                last_seen: 0,
                resolved_at: now_ms(),
                interactive: true,
                status: file_status,
                since: now_ms(),
                terminal: terminal.unwrap_or_else(|| Terminal { claude_pid: Some(f.pid), ..Default::default() }),
            });
            changed = true;
            continue;
        };

        let s = &mut inner.sessions[idx];
        if s.id != f.session_id || s.cwd != f.cwd || s.name != f.name {
            // After /clear the same process carries on under a new session id.
            s.id = f.session_id.clone();
            s.cwd = f.cwd.clone();
            s.name = f.name.clone();
            changed = true;
        }
        if let Some(t) = terminal {
            s.terminal = t;
        }
        s.waiting_for = f.waiting_for.clone();
        // Hooks report faster than the file; only trust the file when it's newer.
        if has_popup || f.status_updated_at.unwrap_or(0) <= s.since {
            continue;
        }
        let next = match (s.status, file_status) {
            (Status::Working | Status::Done, Status::Idle) => Status::Done,
            (_, st) => st,
        };
        if next != s.status {
            // Sessions without our hooks only show they finished through this file.
            if s.status == Status::Working && next == Status::Done {
                finished.push(s.id.clone());
            }
            s.status = next;
            s.quiet &= next == Status::Waiting;
            s.since = now_ms();
            changed = true;
        }
    }

    // A hook may have registered a session under an id the file has since replaced.
    let mut seen_ids = HashSet::new();
    let mut seen_pids = HashSet::new();
    let before = inner.sessions.len();
    inner.sessions.retain(|s| {
        seen_ids.insert(s.id.clone()) && s.terminal.claude_pid.is_none_or(|pid| seen_pids.insert(pid))
    });
    changed |= inner.sessions.len() != before;

    // Terminal-prompt popups follow the session's waiting state; a question goes once
    // the turn is over (answered or cancelled with Esc, which fires no hook).
    let status_of = |id: &str| inner.sessions.iter().find(|s| s.id == id).map(|s| s.status);
    let stale: HashSet<u64> = inner
        .pending
        .iter()
        .filter(|p| match p.view.kind {
            "prompt" => status_of(&p.view.session_id) != Some(Status::Waiting),
            "question" => matches!(status_of(&p.view.session_id), Some(Status::Idle | Status::Done)),
            _ => false,
        })
        .map(|p| p.view.id)
        .collect();
    let before = inner.pending.len();
    inner.pending.retain(|p| !stale.contains(&p.view.id));
    changed |= inner.pending.len() != before;
    // Codex has no session file to say it's still waiting once its prompt is in
    // the terminal (an approved command shows as waiting until it finishes), so
    // only Claude Code sessions get this popup.
    let to_announce: Vec<(String, String, Terminal)> = inner
        .sessions
        .iter()
        .filter(|s| s.agent == Agent::Claude)
        .filter(|s| s.status == Status::Waiting && !s.quiet && !inner.has_pending_for(&s.id))
        .map(|s| (s.id.clone(), s.cwd.clone(), s.terminal.clone()))
        .collect();
    let with_popup: Vec<(String, Terminal)> = inner
        .sessions
        .iter()
        .filter(|s| inner.has_pending_for(&s.id))
        .map(|s| (s.id.clone(), s.terminal.clone()))
        .collect();
    drop(inner);

    // The prompt is already in front of you; it pops up once you leave the tab.
    let to_announce = to_announce.into_iter().filter(|(_, _, t)| !focus::is_in_front(t));
    for (session_id, _) in with_popup.into_iter().filter(|(_, t)| focus::is_in_front(t)) {
        hand_to_terminal(&state, &session_id);
        changed = true;
    }
    for (session_id, cwd, _) in to_announce {
        let (tool_name, tool_input) = last_tool_call(&cwd, &session_id).unwrap_or_default();
        server::add_pending(app, "prompt", &session_id, &cwd, tool_name, tool_input, None);
    }
    for session_id in finished {
        server::announce_done(app, &session_id, None);
    }
    if changed {
        ui::refresh(app);
    }
}

/// The user switched to this session's tab, so its popups go: a held
/// permission request is released so Claude Code asks in the terminal.
fn hand_to_terminal(state: &AppState, session_id: &str) {
    let mut inner = state.0.lock().unwrap();
    let ids: Vec<u64> = inner.pending.iter().filter(|p| p.view.session_id == session_id).map(|p| p.view.id).collect();
    for id in ids {
        if let Some(reply) = inner.take_pending(id).and_then(|p| p.reply) {
            let _ = reply.send(Decision::Terminal);
        }
    }
}

/// Drops sessions that ended without a SessionEnd hook: the Claude process
/// was killed (closed tab, crash), or we never found its process and it has
/// gone quiet. Returns whether anything was removed.
fn prune_ended(inner: &mut Inner) -> bool {
    let now = now_ms();
    let ended: Vec<String> = inner
        .sessions
        .iter()
        .filter(|s| match s.terminal.claude_pid {
            Some(pid) => !focus::is_alive(pid),
            None => now.saturating_sub(s.last_seen) > UNMATCHED_TIMEOUT_MS && !inner.has_pending_for(&s.id),
        })
        .map(|s| s.id.clone())
        .collect();
    if ended.is_empty() {
        return false;
    }
    inner.sessions.retain(|s| !ended.contains(&s.id));
    inner.pending.retain(|p| !ended.contains(&p.view.session_id));
    true
}

/// Re-reads a session's file right before typing an answer, so a prompt the
/// user already answered in the terminal never gets a stray keystroke.
pub fn waiting_on_permission(pid: u32) -> bool {
    session_file(pid)
        .is_some_and(|f| f.status.as_deref() == Some("waiting") && f.waiting_for.as_deref() == Some("permission prompt"))
}

/// Whether the session's latest tool call is still the one a popup showed, so an
/// answer typed into the terminal can't land on a newer prompt you never saw.
pub fn still_asking_about(cwd: &str, session_id: &str, tool_name: &str, tool_input: &Value) -> bool {
    last_tool_call(cwd, session_id).is_some_and(|(name, input)| name == tool_name && input == *tool_input)
}

/// The most recent tool call in a session's transcript, which is what a
/// waiting permission prompt is about.
fn last_tool_call(cwd: &str, session_id: &str) -> Option<(String, Value)> {
    transcript_tail(cwd, session_id)?.lines().rev().find_map(|line| {
        let entry: Value = serde_json::from_str(line).ok()?;
        let content = entry.pointer("/message/content")?.as_array()?;
        let call = content.iter().rev().find(|c| c["type"] == "tool_use")?;
        Some((call["name"].as_str()?.to_string(), call["input"].clone()))
    })
}

/// The `session_meta` a Codex transcript starts with: who started the thread.
/// None while the transcript doesn't exist yet (Codex writes it once the first
/// turn gets going), and Null if it doesn't start that way.
pub fn codex_session_meta(transcript: &str) -> Option<Value> {
    if transcript.is_empty() {
        return None;
    }
    let mut line = String::new();
    // The first line carries Codex's whole system prompt; cap it anyway.
    BufReader::new(File::open(transcript).ok()?).take(4 << 20).read_line(&mut line).ok()?;
    let entry: Value = serde_json::from_str(&line).ok()?;
    Some(if entry["type"] == "session_meta" { entry["payload"].clone() } else { Value::Null })
}

/// A headless run: `codex exec`, Codex as an MCP server, or a subagent.
fn is_headless_meta(meta: &Value) -> bool {
    let headless_source = match &meta["source"] {
        Value::String(s) => s == "exec" || s == "mcp",
        Value::Null => false,
        // {"subagent": ...}
        _ => true,
    };
    meta["originator"] == "codex_exec" || headless_source
}

/// A thread you run in the Codex TUI. Threads from Codex's IDE extension, its
/// desktop app, ChatGPT (remote control) or another app using Codex ask you in
/// that app's own window, and headless ones don't ask at all.
pub fn is_tui_meta(meta: &Value) -> bool {
    meta["originator"] == "codex-tui" && !is_headless_meta(meta)
}

/// The user's last prompt and Claude's last reply in a session's transcript.
pub fn last_exchange(cwd: &str, session_id: &str) -> (Option<String>, Option<String>) {
    transcript_tail(cwd, session_id).map(|tail| exchange_in(&tail)).unwrap_or_default()
}

fn exchange_in(tail: &str) -> (Option<String>, Option<String>) {
    let mut reply = None;
    for line in tail.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
        let content = entry.pointer("/message/content");
        match entry["type"].as_str() {
            Some("assistant") if reply.is_none() => reply = text_of(content),
            // Tool results and injected context are "user" entries too; real prompts are plain text.
            Some("user") if entry["isMeta"] != true => {
                if let Some(prompt) = text_of(content).filter(|t| !t.starts_with('<')) {
                    return (Some(prompt), reply);
                }
            }
            _ => {}
        }
    }
    (None, reply)
}

/// The text of a message's content, which is either a string or a list of blocks.
fn text_of(content: Option<&Value>) -> Option<String> {
    let text = match content? {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The end of a session's transcript, as text.
fn transcript_tail(cwd: &str, session_id: &str) -> Option<String> {
    // Claude Code stores transcripts under the cwd with every non-alphanumeric char as '-'.
    let project: String = cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let mut file = config_dirs()
        .iter()
        .find_map(|d| File::open(d.join("projects").join(&project).join(format!("{session_id}.jsonl"))).ok())?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TRANSCRIPT_TAIL))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    // The seek can land mid-character; the partial first line is skipped anyway.
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_last_prompt_and_reply() {
        let tail = [
            r#"{"type":"user","message":{"content":"old question"}}"#,
            r#"{"type":"user","message":{"content":"Add a dark mode toggle"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"injected context"}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/model</command-name>"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Added it to Settings."}]}}"#,
        ]
        .join("\n");
        assert_eq!(
            exchange_in(&tail),
            (Some("Add a dark mode toggle".into()), Some("Added it to Settings.".into()))
        );
    }

    #[test]
    fn tells_codex_tui_threads_from_other_ones() {
        let tui = |json: &str| is_tui_meta(&serde_json::from_str(json).unwrap());
        assert!(tui(r#"{"originator":"codex-tui","source":"cli"}"#));
        // TUI threads run by Codex's shared server.
        assert!(tui(r#"{"originator":"codex-tui","source":"vscode"}"#));
        assert!(!tui(r#"{"originator":"codex_vscode","source":"vscode"}"#));
        assert!(!tui(r#"{"originator":"codex_exec","source":"exec"}"#));
        assert!(!tui(r#"{"originator":"codex-tui","source":{"subagent":"review"}}"#));
        assert!(!tui(&Value::Null.to_string()));
    }

    #[test]
    fn lists_only_sessions_run_in_a_terminal() {
        let file = |kind: &str, entrypoint: Option<&str>| SessionFile {
            pid: 1,
            session_id: "s".into(),
            cwd: "/repo".into(),
            kind: kind.into(),
            name: None,
            status: None,
            waiting_for: None,
            status_updated_at: None,
            job_id: None,
            parked_job_id: None,
            spare: false,
            entrypoint: entrypoint.map(str::to_string),
        };
        assert!(is_listed(&file("interactive", Some("cli"))));
        assert!(is_listed(&file("interactive", None)));
        assert!(is_listed(&file("bg", Some("cli"))));
        // An Agent SDK app (e.g. a web UI) driving Claude Code.
        assert!(!is_listed(&file("interactive", Some("sdk-py"))));
        assert!(!is_listed(&file("interactive", Some("claude-desktop"))));
        assert!(!is_listed(&file("interactive", Some("remote_mobile"))));
    }

    #[test]
    fn reads_the_codex_transcript_header() {
        let dir = std::env::temp_dir().join(format!("cc-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout.jsonl");
        let header = r#"{"type":"session_meta","payload":{"originator":"codex-tui","source":"vscode"}}"#;
        fs::write(&path, format!("{header}\n{{\"type\":\"response_item\"}}\n")).unwrap();
        let meta = codex_session_meta(path.to_str().unwrap()).unwrap();
        assert!(is_tui_meta(&meta));
        assert_eq!(codex_session_meta(dir.join("missing.jsonl").to_str().unwrap()), None);
        assert_eq!(codex_session_meta(""), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn handles_a_cut_off_first_line() {
        let tail = "e\":\"user\"}\n{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}";
        assert_eq!(exchange_in(tail), (Some("hi".into()), None));
    }
}
