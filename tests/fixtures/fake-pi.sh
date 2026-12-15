#!/bin/sh
# Canned pi for headless tests: answers one prompt with a streamed reply, then
# exits when its stdin closes. Arguments are ignored.
#
# Run it through /bin/sh; it is deliberately not marked executable.

printf '%s\n' '{"type":"response","command":"surprise","success":true,"data":{}}'

while IFS= read -r line; do
    case "$line" in
        *'"type":"prompt"'*)
            printf '%s\n' '{"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}'
            printf '%s\n' '{"type":"agent_start"}'
            printf '%s\n' '{"type":"message_start","message":{"role":"assistant","content":[],"stopReason":"pending"}}'
            printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hello "}}'
            printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"from fake pi"}}'
            printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Hello from fake pi"}],"stopReason":"stop"}}'
            printf '%s\n' '{"type":"tool_execution_start","toolCallId":"call_1","toolName":"bash","args":{"command":"echo hi"}}'
            printf '%s\n' '{"type":"tool_execution_end","toolCallId":"call_1","toolName":"bash","result":{"content":[{"type":"text","text":"\u001b[32mhi\u001b[0m"}]},"isError":false}'
            printf '%s\n' '{"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":500,"errorMessage":"overloaded"}'
            printf '%s\n' '{"type":"auto_retry_end","success":true,"attempt":1}'
            printf '%s\n' '{"type":"agent_settled","aborted":false}'
            printf '%s\n' 'this line is not JSON'
            ;;
    esac
done
