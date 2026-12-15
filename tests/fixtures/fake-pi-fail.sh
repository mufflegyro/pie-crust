#!/bin/sh
# Canned pi whose turn fails: a provider error, not a cancellation.

while IFS= read -r line; do
    case "$line" in
        *'"type":"prompt"'*)
            printf '%s\n' '{"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
            printf '%s\n' '{"type":"agent_start"}'
            printf '%s\n' '{"type":"message_start","message":{"role":"assistant","content":[],"stopReason":"pending"}}'
            printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"529 overloaded"}}'
            printf '%s\n' '{"type":"agent_settled","aborted":false}'
            ;;
    esac
done
