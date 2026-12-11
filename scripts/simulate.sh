#!/bin/sh
# Simulates Claude Code (or Codex) hook events against a running Claude Companion,
# so the tray and popup can be tried without a real session.
#   scripts/simulate.sh start       # session appears, tray goes idle
#   scripts/simulate.sh work        # tray starts blinking
#   scripts/simulate.sh permission  # popup appears; prints the decision JSON
#   scripts/simulate.sh patch       # popup for a Codex-style file patch
#   scripts/simulate.sh question    # AskUserQuestion heads-up popup
#   scripts/simulate.sh stop        # "task finished" popup, tray turns green
#   scripts/simulate.sh end         # session removed
# AGENT=codex sends them as Codex does (e.g. Deny doesn't ask it to stop).
set -e
SID="${SID:-sim-session-1}"
CWD="${CWD:-$PWD}"
AGENT="${AGENT:-claude}"

send() {
  printf '%s' "$1" | curl -s -X POST -H 'Content-Type: application/json' \
    -H "X-CC-Agent: $AGENT" -H "X-CC-PID: $$" -H "X-CC-Term: ${TERM_PROGRAM:-}" \
    -H "X-CC-Bundle: ${__CFBundleIdentifier:-}" -H "X-CC-Iterm: ${ITERM_SESSION_ID:-}" \
    --data-binary @- http://127.0.0.1:47823/hook
  echo
}

if [ "$AGENT" = codex ]; then question_tool=request_user_input; else question_tool=AskUserQuestion; fi
patch='*** Begin Patch\n*** Update File: src/settings.ts\n@@ export function Settings()\n-  const theme = \"light\";\n+  const theme = useSystemTheme();\n   return render(theme);\n*** End Patch\n'

base="\"session_id\":\"$SID\",\"cwd\":\"$CWD\""
case "$1" in
  start) send "{$base,\"hook_event_name\":\"SessionStart\",\"source\":\"startup\"}" ;;
  work) send "{$base,\"hook_event_name\":\"UserPromptSubmit\",\"prompt\":\"Add a dark mode toggle to the settings page\"}" ;;
  permission) send "{$base,\"hook_event_name\":\"PermissionRequest\",\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"rm -rf node_modules && npm install\",\"description\":\"Reinstall dependencies\"}}" ;;
  patch) send "{$base,\"hook_event_name\":\"PermissionRequest\",\"tool_name\":\"apply_patch\",\"tool_input\":{\"command\":\"$patch\"}}" ;;
  question) send "{$base,\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"$question_tool\",\"tool_input\":{\"questions\":[{\"question\":\"Which database should we use?\"}]}}" ;;
  stop) send "{$base,\"hook_event_name\":\"Stop\",\"last_assistant_message\":\"Added a dark mode toggle to Settings. It follows the system theme by default and remembers your choice.\"}" ;;
  end) send "{$base,\"hook_event_name\":\"SessionEnd\",\"reason\":\"other\"}" ;;
  *) sed -n '2,12p' "$0"; exit 1 ;;
esac
