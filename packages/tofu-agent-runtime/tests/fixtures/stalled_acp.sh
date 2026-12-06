#!/bin/sh
set -eu

IFS= read -r initialize
case "$initialize" in
    *'"method":"initialize"'*) ;;
    *) exit 70 ;;
esac
if [ "$TOFU_TEST_ACP_STALL" = initialize ]; then
    : > started
else
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
    IFS= read -r session
    case "$session" in
        *'"method":"session/new"'*) ;;
        *) exit 70 ;;
    esac
    : > opened
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"stalled-acp"}}'
    if [ "$TOFU_TEST_ACP_STALL" = input ]; then
        /bin/dd bs=1 count=1 >/dev/null 2>&1
    else
        IFS= read -r prompt
        case "$prompt" in
            *'"method":"session/prompt"'*) ;;
            *) exit 70 ;;
        esac
    fi
    : > prompted
fi
/bin/sleep 5
: > naturally-exited
