//! Installs/removes Claude Companion's hooks: in Claude Code's settings.json
//! (~/.claude and any other config dir in use) and in Codex's hooks.json
//! (~/.codex and any other `CODEX_HOME`). Both use the same layout.
//!
//! Every event is routed through one small script that forwards the hook JSON
//! to the app. Only entries whose command points at that script are touched;
//! everything else in those files is left as-is.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::discover;
use crate::server::PORT;
use crate::state::Agent;

const SCRIPT_NAME: &str = "hook.sh";
/// (event, hook timeout in seconds)
const CLAUDE_EVENTS: &[(&str, u64)] = &[
    ("SessionStart", 5),
    ("UserPromptSubmit", 5),
    ("PreToolUse", 5),
    ("PostToolUse", 5),
    ("PermissionRequest", 600),
    ("Notification", 5),
    ("Stop", 5),
    ("SessionEnd", 2),
];
/// Codex has no Notification, but says when you interrupt a turn. It caps
/// SessionEnd and Interrupt hooks at 3 seconds.
const CODEX_EVENTS: &[(&str, u64)] = &[
    ("SessionStart", 5),
    ("UserPromptSubmit", 5),
    ("PreToolUse", 5),
    ("PostToolUse", 5),
    ("PermissionRequest", 600),
    ("Stop", 5),
    ("Interrupt", 2),
    ("SessionEnd", 2),
];

fn events(agent: Agent) -> &'static [(&'static str, u64)] {
    match agent {
        Agent::Claude => CLAUDE_EVENTS,
        Agent::Codex => CODEX_EVENTS,
    }
}

/// The file in a config dir (Claude Code) or home (Codex) that holds its hooks.
fn file_name(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "settings.json",
        Agent::Codex => "hooks.json",
    }
}

fn hooks_file(dir: &Path, agent: Agent) -> PathBuf {
    dir.join(file_name(agent))
}

fn command(script: &str, agent: Agent) -> String {
    match agent {
        Agent::Claude => format!("'{script}'"),
        Agent::Codex => format!("'{script}' codex"),
    }
}

fn script_path() -> Result<PathBuf, String> {
    Ok(dirs::home_dir().ok_or("no home directory")?.join(".claude-companion").join(SCRIPT_NAME))
}

fn default_dir() -> Result<PathBuf, String> {
    Ok(dirs::home_dir().ok_or("no home directory")?.join(".claude"))
}

fn script_body() -> String {
    format!(
        r#"#!/bin/sh
# Claude Companion hook: forwards the Claude Code or Codex hook event (JSON on
# stdin) to the menu bar app and prints its reply (a permission decision, or
# nothing). The first argument names the agent; Claude Code's hooks pass none.
# Claude Code's entrypoint says whether it runs in a terminal or for some app.
# When the app isn't running, curl fails fast and the agent carries on.
curl -sf --max-time 590 -X POST \
  -H 'Content-Type: application/json' \
  -H "X-CC-Agent: ${{1:-claude}}" \
  -H "X-CC-Entrypoint: ${{CLAUDE_CODE_ENTRYPOINT:-}}" \
  -H "X-CC-PID: $PPID" \
  -H "X-CC-Term: ${{TERM_PROGRAM:-}}" \
  -H "X-CC-Bundle: ${{__CFBundleIdentifier:-}}" \
  -H "X-CC-Iterm: ${{ITERM_SESSION_ID:-}}" \
  --data-binary @- "http://127.0.0.1:{PORT}/hook" || true
"#
    )
}

/// Writes the hook script unless it's already current. Hooks may be running it,
/// so the new one replaces the old in a single rename rather than being rewritten in place.
fn write_script() -> Result<PathBuf, String> {
    let script = script_path()?;
    let body = script_body();
    if fs::read_to_string(&script).is_ok_and(|current| current == body) {
        return Ok(script);
    }
    fs::create_dir_all(script.parent().unwrap()).map_err(|e| e.to_string())?;
    let tmp = script.with_extension("sh.tmp");
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, &script).map_err(|e| e.to_string())?;
    Ok(script)
}

fn is_ours(group: &Value, script: &str) -> bool {
    group
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks
                .iter()
                .any(|h| h.get("command").and_then(Value::as_str).is_some_and(|c| c.contains(script)))
        })
}

fn read_settings(path: &Path) -> Result<Map<String, Value>, String> {
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => match serde_json::from_str(&text) {
            Ok(Value::Object(map)) => Ok(map),
            _ => Err(format!("{} is not a JSON object; not touching it", path.display())),
        },
        _ => Ok(Map::new()),
    }
}

fn write_settings(path: &Path, settings: &Map<String, Value>) -> Result<(), String> {
    if path.exists() {
        let backup = path.with_extension("json.companion-bak");
        fs::copy(path, &backup).map_err(|e| format!("backup failed: {e}"))?;
    } else if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    fs::write(path, text + "\n").map_err(|e| e.to_string())
}

/// Removes our matcher groups from every event, dropping events left empty.
fn strip_ours(settings: &mut Map<String, Value>, script: &str) {
    let Some(Value::Object(hooks)) = settings.get_mut("hooks") else { return };
    for groups in hooks.values_mut() {
        if let Value::Array(groups) = groups {
            groups.retain(|g| !is_ours(g, script));
        }
    }
    hooks.retain(|_, groups| !groups.as_array().is_some_and(Vec::is_empty));
    if hooks.is_empty() {
        settings.remove("hooks");
    }
}

/// Adds our hooks to a settings map, updating any earlier copy where it is.
/// New ones go after everything else and existing ones never move: Codex
/// remembers which hooks you trusted by their position, so moving any would
/// make it ask about them again.
fn add_ours(settings: &mut Map<String, Value>, script: &str, agent: Agent) -> Result<(), String> {
    let file = file_name(agent);
    let wanted = events(agent);
    // Drop ours from events we no longer hook.
    if let Some(Value::Object(hooks)) = settings.get_mut("hooks") {
        for (event, groups) in hooks.iter_mut() {
            if let (false, Value::Array(groups)) = (wanted.iter().any(|(e, _)| e == event), groups) {
                groups.retain(|g| !is_ours(g, script));
            }
        }
        hooks.retain(|_, groups| !groups.as_array().is_some_and(Vec::is_empty));
    }
    let hooks = settings
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or(format!("\"hooks\" in {file} is not an object"))?;
    for (event, timeout) in wanted {
        let ours = json!({
            "hooks": [{
                "type": "command",
                "command": command(script, agent),
                "timeout": timeout
            }]
        });
        let groups = hooks.entry(*event).or_insert_with(|| Value::Array(vec![]));
        let Value::Array(groups) = groups else {
            return Err(format!("hooks.{event} in {file} is not an array"));
        };
        match groups.iter().position(|g| is_ours(g, script)) {
            Some(first) => {
                groups[first] = ours;
                let mut i = first + 1;
                while i < groups.len() {
                    if is_ours(&groups[i], script) {
                        groups.remove(i);
                    } else {
                        i += 1;
                    }
                }
            }
            None => groups.push(ours),
        }
    }
    Ok(())
}

/// Adds the hooks to every Claude Code config dir and Codex home in use.
pub fn install() -> Result<(), String> {
    discover::config_dirs().iter().try_for_each(|d| install_into(d, Agent::Claude))?;
    discover::codex_homes().iter().try_for_each(|d| install_into(d, Agent::Codex))
}

/// Adds the hooks to one Claude Code config dir or Codex home, writing (or
/// updating) the hook script first.
pub fn install_into(dir: &Path, agent: Agent) -> Result<(), String> {
    let script = write_script()?.to_string_lossy().into_owned();
    let path = hooks_file(dir, agent);
    let original = read_settings(&path)?;
    let mut settings = original.clone();
    add_ours(&mut settings, &script, agent)?;
    // Already set up: leave the file (and its backup) alone.
    if settings == original {
        return Ok(());
    }
    write_settings(&path, &settings)
}

pub fn uninstall() -> Result<(), String> {
    let script = script_path()?.to_string_lossy().into_owned();
    let claude = discover::config_dirs().into_iter().map(|d| hooks_file(&d, Agent::Claude));
    let codex = discover::codex_homes().into_iter().map(|d| hooks_file(&d, Agent::Codex));
    claude.chain(codex).try_for_each(|path| {
        let original = read_settings(&path)?;
        let mut settings = original.clone();
        strip_ours(&mut settings, &script);
        if settings == original {
            return Ok(());
        }
        write_settings(&path, &settings)
    })
}

/// True until hooks have been installed once; removing them later via the
/// menu leaves the script behind, so we don't silently reinstall.
pub fn is_first_run() -> bool {
    script_path().is_ok_and(|p| !p.exists())
}

/// Whether the hooks are on, going by ~/.claude (the menu adds and removes them everywhere at once).
pub fn is_installed() -> bool {
    let Ok(dir) = default_dir() else { return false };
    let (Ok(script), Ok(settings)) = (script_path(), read_settings(&hooks_file(&dir, Agent::Claude))) else {
        return false;
    };
    let script = script.to_string_lossy();
    settings
        .get("hooks")
        .and_then(|h| h.get("PermissionRequest"))
        .and_then(Value::as_array)
        .is_some_and(|groups| groups.iter().any(|g| is_ours(g, &script)))
}

/// Which agents the menu's install/remove item covers, e.g. "Claude Code and Codex".
pub fn agents_label() -> &'static str {
    if discover::codex_homes().is_empty() {
        "Claude Code"
    } else {
        "Claude Code and Codex"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "/Users/me/.claude-companion/hook.sh";

    fn parse(text: &str) -> Map<String, Value> {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn codex_hooks_go_after_existing_ones_and_name_the_agent() {
        let mut hooks = parse(
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"flow hook stop"}]}]}}"#,
        );
        add_ours(&mut hooks, SCRIPT, Agent::Codex).unwrap();
        let stop = hooks["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "flow hook stop");
        assert_eq!(stop[1]["hooks"][0]["command"], format!("'{SCRIPT}' codex"));
        assert!(hooks["hooks"].get("Interrupt").is_some());
        // Codex has no Notification event.
        assert!(hooks["hooks"].get("Notification").is_none());
    }

    #[test]
    fn reinstalling_changes_nothing() {
        let mut once = Map::new();
        add_ours(&mut once, SCRIPT, Agent::Codex).unwrap();
        let mut twice = once.clone();
        add_ours(&mut twice, SCRIPT, Agent::Codex).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn ours_keep_their_place_when_others_were_added_after() {
        let mut hooks = Map::new();
        add_ours(&mut hooks, SCRIPT, Agent::Codex).unwrap();
        hooks["hooks"]["Stop"]
            .as_array_mut()
            .unwrap()
            .push(json!({"hooks":[{"type":"command","command":"later hook"}]}));
        let before = hooks.clone();
        add_ours(&mut hooks, SCRIPT, Agent::Codex).unwrap();
        assert_eq!(hooks, before);
    }

    #[test]
    fn removing_leaves_other_hooks_alone() {
        let flow = r#"{"hooks":[{"type":"command","command":"flow hook stop"}]}"#;
        let mut hooks = parse(&format!(r#"{{"model":"x","hooks":{{"Stop":[{flow}]}}}}"#));
        let before = hooks.clone();
        add_ours(&mut hooks, SCRIPT, Agent::Codex).unwrap();
        strip_ours(&mut hooks, SCRIPT);
        assert_eq!(hooks, before);
    }

    #[test]
    fn claude_hooks_pass_no_agent() {
        let mut settings = Map::new();
        add_ours(&mut settings, SCRIPT, Agent::Claude).unwrap();
        assert_eq!(settings["hooks"]["Notification"][0]["hooks"][0]["command"], format!("'{SCRIPT}'"));
        assert!(settings["hooks"].get("Interrupt").is_none());
    }
}
