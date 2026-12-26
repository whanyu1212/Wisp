#!/bin/sh
# Exact JSONL peer for diff_smoke.exp. All file contents and decisions are synthetic.
set -eu
test "$#" -eq 2 && test "$1" = --mode && test "$2" = rpc || exit 2
echo $$ > backend.pid
frame() {
    IFS= read -r line
    test "$line" = "$1"
}
done_frame() {
    printf '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"%s","command_type":"%s","ok":true}\n' "$1" "$2"
}

frame '{"type":"rpc.handshake.request","frontend_name":"wisp-blood","frontend_version":"0.20.0","supported_capabilities":[],"required_capabilities":[]}'
echo '{"type":"rpc.handshake.accepted","backend_package_version":"0.20.0","capabilities":[],"limits":{"max_client_frame_bytes":4096,"max_server_frame_bytes":4096}}'
frame '{"type":"get_state","id":"blood-start"}'
done_frame blood-start get_state
frame '{"type":"get_permissions","id":"blood-scope"}'
done_frame blood-scope get_permissions
frame '{"type":"get_commands","id":"blood-commands-1"}'
echo '{"type":"rpc.commands","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-commands-1","commands":[{"name":"diff","title":"Git diff","description":"Review working tree changes against HEAD","category":"general","order":48,"slash_command":"/diff"}]}'
done_frame blood-commands-1 get_commands
frame '{"type":"get_git_diff","id":"blood-diff-1"}'
printf '%s\n' '{"type":"rpc.git_diff","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-diff-1","generation":1,"head":"PRIVATE","truncated":true,"files":[{"path":"src/main.txt","kind":"file","status":"modified","notice":"","before":"PRIVATE\nold line\n","after":"PRIVATE\nnew line\none\ntwo\nthree\nfour\n\u001b]52;c;data\u0007\u202e\nlast row\n"},{"path":"new.txt","kind":"file","status":"untracked","notice":"Untracked file; excluded from tracked diff totals","before":"","after":""}]}'
done_frame blood-diff-1 get_git_diff
read -r _ < invalidate
echo '{"type":"project_files.invalidated","timestamp":"2026-01-02T03:04:05Z","generation":2}'
frame '{"type":"get_git_diff","id":"blood-diff-2"}'
echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-diff-2","command_type":"get_git_diff","ok":false,"error":"PRIVATE"}'
frame '{"type":"prompt","id":"blood-prompt-1","prompt":"kept draft"}'
echo '{"type":"rpc.command.started","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-prompt-1","command_type":"prompt"}'
echo '{"type":"tool.approval.requested","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_EDIT","name":"edit","safety":"mutating","arguments":{"path":"src/main.txt","edits":[{"oldText":"before","newText":"after"}]}}'
frame '{"type":"approval","id":"decision-1","call_id":"PRIVATE_EDIT","approved":true}'
done_frame decision-1 approval
echo '{"type":"tool.approval.resolved","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_EDIT","name":"edit","approved":true}'
printf '%s\n' '{"type":"tool.approval.requested","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_WRITE","name":"write","safety":"mutating","arguments":{"path":"src/other.txt","content":"\u001b]0;PRIVATE\u0007"}}'
frame '{"type":"approval","id":"decision-2","call_id":"PRIVATE_WRITE","approved":false}'
done_frame decision-2 approval
echo '{"type":"tool.approval.resolved","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_WRITE","name":"write","approved":false}'
done_frame blood-prompt-1 prompt
frame '{"type":"shutdown","id":"blood-stop"}'
done_frame blood-stop shutdown
