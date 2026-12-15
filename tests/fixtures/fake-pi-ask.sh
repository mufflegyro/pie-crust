#!/bin/sh
# Canned pi for headless tests: on a prompt it asks the interactive
# extension question (ui.confirm), echoes the extension_ui_response it
# receives back as a notice, then settles. Run through /bin/sh.

echo_request() {
    printf '%s\n' '{"type":"extension_ui_request","id":"ask-1","method":"confirm","title":"Ship it?","message":"Deploy to production?"}'
}

echo_request
while IFS= read -r line; do
    case "$line" in
        *'"extension_ui_response"'*)
            # Quotes stripped so the echoed line stays valid JSON.
            clean=$(printf '%s' "$line" | tr -d '"')
            printf '%s\n' "{\"type\":\"extension_ui_request\",\"id\":\"notice-1\",\"method\":\"notify\",\"notifyType\":\"info\",\"message\":\"answered:$clean\"}"
            printf '%s\n' '{"type":"agent_settled","aborted":false}'
            ;;
    esac
done
