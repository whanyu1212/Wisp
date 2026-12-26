#!/bin/sh
# Synthetic backend for rpc_smoke.exp. Keep the process ID across a real launch.
set -eu
test "$#" -eq 2 && test "$1" = --mode && test "$2" = rpc || exit 2
echo $$ > backend.pid
if test "$SCENARIO" = real; then exec "$WISP_EXE" "$@"; fi

IFS= read -r hello
case "$hello" in
    *rpc.handshake.request*wisp-blood*0.20.0*) ;;
    *) exit 3 ;;
esac
echo 'PRIVATE_STDERR' >&2
case "$SCENARIO" in
    reject)
        echo '{"type":"rpc.handshake.rejected","backend_package_version":"0.20.0","code":"invalid_handshake","message":"PRIVATE_REASON"}'
        exec sleep 30 ;;
    pending|success)
        # The test types and presses Enter before releasing the handshake.
        echo started > ready
        read -r _ < release ;;
esac

version=0.20.0
if test "$SCENARIO" = mismatch; then version=0.19.0; fi
printf '{"type":"rpc.handshake.accepted","backend_package_version":"%s",' "$version"
dd if=/dev/zero bs=65536 count=16 >&2 2>/dev/null
echo '"capabilities":[],"limits":{"max_client_frame_bytes":1048576,"max_server_frame_bytes":512}}'
IFS= read -r start
test "$start" = '{"type":"get_state","id":"blood-start"}'
if test "$SCENARIO" = startup; then
    echo '{"type":"error","timestamp":"2026-01-02T03:04:05Z","message":"PRIVATE_REASON"}'
    exit 1
fi
case "$SCENARIO" in
    signal|hang)
        sleep 30 &
        echo $! > descendant.pid ;;
esac
echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-start","command_type":"get_state","ok":true,"error":null}'
IFS= read -r scope
test "$scope" = '{"type":"get_permissions","id":"blood-scope"}'
start_prompt() {
    IFS= read -r prompt
    case "$prompt" in
        *"blood-prompt-$1"*"$2"*) ;;
        *) exit 9 ;;
    esac
    printf '{"type":"rpc.command.started","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-prompt-%s","command_type":"prompt"}\n' "$1"
    echo '{"type":"turn.started","timestamp":"2026-01-02T03:04:05Z","turn":1}'
}
finish_prompt() {
    printf '{"type":"message.completed","timestamp":"2026-01-02T03:04:05Z","turn":1,"content":"%s","finish_reason":"stop","usage":{"input_tokens":121,"output_tokens":17,"total_tokens":138}}\n' "$2"
    echo '{"type":"agent.completed","timestamp":"2026-01-02T03:04:05Z","session_id":"PRIVATE_SESSION","turns":1,"outcome":"completed","output_tokens":17}'
    printf '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-prompt-%s","command_type":"prompt","ok":true}\n' "$1"
}
case "$SCENARIO" in
    stall) exec sleep 30 ;;
    eof) exit 0 ;;
    truncated) printf '{"type":"PRIVATE_TAIL'; exit 0 ;;
    oversized) printf '%0513d' 1; exec sleep 30 ;;
    signal|hang) wait; exit 1 ;;
    multiline)
        start_prompt 1 '"prompt":"first\nsecond\nthird"'
        finish_prompt 1 "multiline received" ;;
    allow|deny|stale|refused|review_loss)
        start_prompt 1 question
        echo '{"type":"tool.execution.started","timestamp":"2026-01-02T03:04:05Z","name":"read","call_id":"PRIVATE_ID","arguments":{"path":"PRIVATE_ARGS"}}'
        read -r _ < release
        echo '{"type":"tool.approval.requested","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_ID","name":"read","arguments":{"path":"src/main.txt"},"safety":"read"}'
        case "$SCENARIO" in
            stale|review_loss)
                read -r _ < release
                if test "$SCENARIO" = review_loss; then exit 1; fi
                echo '{"type":"tool.approval.resolved","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_ID","name":"read","approved":false}'
                finish_prompt 1 "approval expired" ;;
            refused)
                IFS= read -r decision
                test "$decision" = '{"type":"approval","id":"decision-1","call_id":"PRIVATE_ID","approved":true}'
                echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"decision-1","command_type":"approval","ok":false,"error":"PRIVATE_REASON"}'
                IFS= read -r cancel
                test "$cancel" = '{"type":"cancel","id":"stop-1","target_id":"blood-prompt-1"}'
                echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-prompt-1","command_type":"prompt","ok":false,"error":"RPC command cancelled: blood-prompt-1"}' ;;
            allow|deny)
                IFS= read -r decision
                approved=false
                if test "$SCENARIO" = allow; then approved=true; fi
                test "$decision" = '{"type":"approval","id":"decision-1","call_id":"PRIVATE_ID","approved":'"$approved"'}'
                echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"decision-1","command_type":"approval","ok":true}'
                printf '{"type":"tool.approval.resolved","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_ID","name":"read","approved":%s}\n' "$approved"
                finish_prompt 1 "decision received"
                start_prompt 2 draft-kept
                finish_prompt 2 "follow-up received" ;;
        esac ;;
    stream|interrupt|approval|lost|lost_signal)
        start_prompt 1 question
        echo '{"type":"message.delta","timestamp":"2026-01-02T03:04:05Z","turn":1,"content_kind":"thinking","delta":"PRIVATE_THINKING"}'
        echo '{"type":"message.delta","timestamp":"2026-01-02T03:04:05Z","turn":1,"delta":"partial"}'
        case "$SCENARIO" in
            stream)
                finish_prompt 1 "first reply"
                start_prompt 2 follow-up
                finish_prompt 2 "second reply" ;;
            lost|lost_signal)
                read -r _ < release
                exit 1 ;;
            interrupt|approval)
                if test "$SCENARIO" = approval; then
                    echo '{"type":"tool.approval.requested","timestamp":"2026-01-02T03:04:05Z","call_id":"PRIVATE_ID","name":"bash","arguments":{},"safety":"command"}'
                fi
                IFS= read -r cancel
                test "$cancel" = '{"type":"cancel","id":"stop-1","target_id":"blood-prompt-1"}'
                echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"stop-1","command_type":"cancel","ok":true}'
                echo '{"type":"message.delta","timestamp":"2026-01-02T03:04:05Z","turn":1,"delta":"PRIVATE_LATE"}'
                echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-prompt-1","command_type":"prompt","ok":false,"error":"RPC command cancelled: blood-prompt-1"}' ;;
        esac ;;
    queued|cancel)
        IFS= read -r prompt
        case "$prompt" in
            *blood-prompt-1*long-running*) ;;
            *) exit 6 ;;
        esac
        if test "$SCENARIO" = cancel; then echo started > ready; fi
        IFS= read -r cancel
        case "$cancel" in
            *'"type":"cancel"'*'"target_id":"blood-prompt-1"'*) ;;
            *) exit 7 ;;
        esac
        echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-prompt-1","command_type":"prompt","ok":false,"error":"PRIVATE_CANCEL"}' ;;
    success)
        IFS= read -r prompt
        case "$prompt" in
            *blood-prompt-1*early-late*) ;;
            *) exit 4 ;;
        esac
        echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-prompt-1","command_type":"prompt","ok":true,"error":null}' ;;
esac
IFS= read -r stop
test "$stop" = '{"type":"shutdown","id":"blood-stop"}'
if test "$SCENARIO" = wake || test "$SCENARIO" = finished_wake; then
    # A wake started just as the user quit. Its notification arrives after
    # shutdown was written, while the backend waits for the run to finish.
    if test "$SCENARIO" = finished_wake; then exec 0<&-; fi
    echo '{"type":"rpc.command.started","timestamp":"2026-01-02T03:04:05Z","command_id":"wake-1","command_type":"process_wake"}'
    if test "$SCENARIO" = wake; then
        IFS= read -r cancel
        case "$cancel" in
            *'"type":"cancel"'*'"target_id":"wake-1"'*) ;;
            *) exit 8 ;;
        esac
    fi
    echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"wake-1","command_type":"process_wake","ok":false,"error":"PRIVATE_CANCEL"}'
fi
echo '{"type":"rpc.command.finished","timestamp":"2026-01-02T03:04:05Z","command_id":"blood-stop","command_type":"shutdown","ok":true,"error":null}'
if test "$SCENARIO" != finished_wake && IFS= read -r extra; then exit 5; fi
