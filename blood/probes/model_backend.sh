#!/bin/sh
# Strict, synthetic peer for model_smoke.exp. No backend, provider or settings.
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
catalog() {
    printf '{"type":"rpc.model_catalog","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-model-%s","catalog":{"selection":{"provider":"%s","model":"basic","effective_model":"basic","catalog_model":"basic","effort":%s},"providers":%s}}\n' "$1" "$2" "$3" "$providers"
    done_frame "blood-model-$1" "$4"
}

frame '{"type":"rpc.handshake.request","frontend_name":"wisp-blood","frontend_version":"0.22.0","supported_capabilities":[],"required_capabilities":[]}'
echo '{"type":"rpc.handshake.accepted","backend_package_version":"0.22.0","capabilities":[],"limits":{"max_client_frame_bytes":4096,"max_server_frame_bytes":4096}}'
frame '{"type":"get_state","id":"blood-start"}'
done_frame blood-start get_state
frame '{"type":"get_permissions","id":"blood-scope"}'
done_frame blood-scope get_permissions
frame '{"type":"get_commands","id":"blood-commands-1"}'
echo '{"type":"rpc.commands","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-commands-1","commands":[{"name":"provider","title":"Provider","description":"Show or switch the active provider","category":"configuration","order":50,"slash_command":"/provider"}]}'
done_frame blood-commands-1 get_commands

providers='[{"name":"local","display_name":"PRIVATE","available":true,"default_model":"basic","models":[{"id":"basic"}]},{"name":"offline","display_name":"PRIVATE","available":false,"default_model":"basic","models":[{"id":"basic"}]},{"name":"remote","display_name":"PRIVATE","available":true,"default_model":"basic","models":[{"id":"basic","effort_levels":["LOW","HIGH"],"default_effort":"LOW"},{"id":"sk-PRIVATE"}]}]'
frame '{"type":"get_model_catalog","id":"blood-model-1"}'
read -r _ < load
catalog 1 local null get_model_catalog
frame '{"type":"configure","id":"blood-model-2","provider":"remote","model":"basic","effort":"HIGH"}'
echo '{"type":"rpc.command.started","timestamp":"2026-01-02T03:04:05Z","command_id":"wake-1","command_type":"process_wake"}'
echo '{"type":"tool.approval.requested","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_ID","name":"read","arguments":{"path":"src/main.txt"},"safety":"read"}'
frame '{"type":"cancel","id":"stop-1","target_id":"wake-1"}'
done_frame stop-1 cancel
echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"wake-1","command_type":"process_wake","ok":false}'
read -r _ < apply
catalog 2 remote '"HIGH"' configure
frame '{"type":"get_model_catalog","id":"blood-model-3"}'
catalog 3 remote '"HIGH"' get_model_catalog
frame '{"type":"configure","id":"blood-model-4","provider":"remote","model":"basic","clear_effort":true}'
catalog 4 remote null configure
frame '{"type":"get_model_catalog","id":"blood-model-5"}'
catalog 5 remote null get_model_catalog
frame '{"type":"configure","id":"blood-model-6","provider":"local","model":"basic","clear_effort":true}'
echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-model-6","command_type":"configure","ok":false,"error":"PRIVATE_REJECTION"}'
frame '{"type":"prompt","id":"blood-prompt-1","prompt":"kept draft"}'
done_frame blood-prompt-1 prompt
frame '{"type":"shutdown","id":"blood-stop"}'
done_frame blood-stop shutdown
