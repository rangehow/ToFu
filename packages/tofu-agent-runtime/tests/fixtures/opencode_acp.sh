#!/bin/sh
set -eu

IFS= read -r line
case "$line" in
    *'"method":"initialize"'*) ;;
    *) exit 70 ;;
esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{},"fork":{},"list":{},"delete":{},"close":{}}},"authMethods":[]}}'

IFS= read -r line
case "$line" in
    *'"method":"session/new"'*) ;;
    *) exit 70 ;;
esac
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_fixture","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"opencode/muse-ember-1.1-free","options":[{"value":"opencode/big-pickle","name":"OpenCode / Big Pickle"},{"value":"opencode/muse-ember-1.1-free","name":"OpenCode / Muse Ember 1.1 Free"}]}]}}'

IFS= read -r line
case "$line" in
    *'"method":"session/set_config_option"'*'"configId":"model"'*'"value":"opencode/big-pickle"'*)
        printf '%s' "$line" > model-request.json
        ;;
    *) exit 70 ;;
esac
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"configOptions":[{"id":"model","category":"model","currentValue":"opencode/big-pickle","options":[{"value":"opencode/big-pickle"},{"value":"opencode/muse-ember-1.1-free"}]}]}}'

IFS= read -r line
case "$line" in
    *'"method":"session/prompt"'*) ;;
    *) exit 70 ;;
esac
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_fixture","update":{"sessionUpdate":"tool_call","toolCallId":"call_fixture","title":"bash","status":"completed"}}}'
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_fixture","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OK"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}}'

while IFS= read -r line; do
    : "$line"
done
