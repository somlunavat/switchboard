#!/bin/sh
# Smoke test for a packaged switchboard binary on a clean machine: the
# README demo with a stand-in harness, plus an MCP handshake.
set -eu
fail() { echo "smoke: $*" >&2; exit 1; }
expect() { echo "$1" | grep -q -- "$2" || fail "expected '$2' in: $1"; }

switchboard --version
work=$(mktemp -d)
cd "$work"
git init -q -b main repo && cd repo
git -c user.name=ci -c user.email=ci@example.com commit -q --allow-empty -m init

# A harness that exits at once stands in for Claude Code.
printf '#!/bin/sh\nexit 0\n' > "$work/harness" && chmod +x "$work/harness"
export SWITCHBOARD_CLAUDE_BIN="$work/harness"

switchboard task add "Add a SQLite cache layer" >/dev/null
switchboard task add "Expose cache stats on /metrics" --depends-on 1 >/dev/null
expect "$(switchboard spawn 1)" "spawned agent-1 on task #1"
[ -d "$work/repo.worktrees/agent-1" ] || fail "no worktree"
[ -f "$work/repo.worktrees/agent-1/.claude/settings.local.json" ] || fail "no hooks"

SWITCHBOARD_AGENT=agent-1 switchboard mail send human "Which journal mode?" \
  -m "WAL or rollback?" --kind needs_decision >/dev/null
expect "$(switchboard mail)" "needs_decision"
expect "$(switchboard mail reply 1 -m 'Use WAL mode')" "sent #2 to agent-1"

status=$(switchboard status)
expect "$status" "agent-1"
expect "$status" "claimed agent-1"
expect "$(switchboard task list --ready)" "no tasks"

init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"ci","version":"0"}}}'
list='{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
mcp=$(printf '%s\n%s\n' "$init" "$list" | SWITCHBOARD_AGENT=agent-1 switchboard mcp)
expect "$mcp" '"name":"switchboard"'
expect "$mcp" '"name":"done"'

switchboard daemon --stop
echo "smoke: ok"
