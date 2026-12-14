#!/bin/sh
set -eu

# Keep this worker standalone: the package replacement test copies it as an executable.
scenario=${1:?swap fixture scenario is required}
shift
mode=${1:?process $scenario fixture mode is required}
module_id=${2:-fixture}
component_id=${3:-$scenario-fixture}
marker=${4:-}

case "$scenario" in
    search)
        slot=tool
        mismatch=context_provider
        failure=search
        invalid='[]'
        ;;
    preparation)
        slot=hook
        mismatch=context
        failure=compaction
        invalid='{"messages":[],"changed":false,"summary":null,"token_estimate":null,"original_token_estimate":null,"trigger_tokens":null,"user_message_replacements":[],"summary_source":null,"skipped_reason":null,"metadata":null}'
        ;;
    *) echo "unknown swap fixture: $scenario" >&2; exit 2 ;;
esac

rpc_id() {
    printf '%s\n' "$1" | python3 -c 'import json, sys; print(json.dumps(json.load(sys.stdin)["id"]))'
}

IFS= read -r initialize_request
initialize_id=$(rpc_id "$initialize_request")
if [ "$mode" = "slow_initialize" ]; then
    sleep 0.4
fi
if [ "$mode" = "mismatch" ]; then
    slot=$mismatch
fi
printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$initialize_id,\"result\":{\"protocol_version\":\"proteus.component/v1\",\"component_id\":\"$component_id\",\"exports\":[{\"slot\":\"$slot\",\"module_id\":\"$module_id\",\"contract_version\":\"v1\",\"composition\":\"ordered_many\",\"module_features\":[],\"config_schema\":null}]}}"

while IFS= read -r request; do
    request_id=$(rpc_id "$request")
    if [ "$scenario" = search ]; then
        case "$request" in
            *'"method":"list"'*)
                printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$request_id,\"result\":{\"result\":[{\"spec\":{\"name\":\"search\",\"description\":\"Search fixture\",\"input_schema\":{\"type\":\"object\"},\"surface\":{\"kind\":\"function\",\"strict\":false,\"output_schema\":null},\"safety\":\"ReadOnly\",\"supports_parallel_tool_calls\":true,\"timeout_ms\":3000,\"metadata\":{}},\"model_visible\":true,\"user_command\":null}]}}"
                continue
                ;;
        esac
        call_id=$(printf '%s' "$request" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["params"]["params"]["call"]["id"]))')
    fi
    case "$mode" in
        exit) exit 9 ;;
        error)
            printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$request_id,\"error\":{\"code\":-32000,\"message\":\"fixture $failure failure\"}}"
            continue
            ;;
        invalid)
            printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$request_id,\"result\":$invalid}"
            continue
            ;;
    esac

    if [ "$scenario" = search ]; then
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$request_id,\"result\":{\"result\":{\"call_id\":$call_id,\"ok\":true,\"output\":\"hit from $module_id\",\"content\":[],\"error\":null,\"metadata\":{\"chunks\":[{\"source\":\"process:$module_id\",\"path\":\"sample.txt\",\"content\":\"hit from $module_id\",\"render_mode\":\"source_annotated\",\"score\":1.0,\"metadata\":{\"fixture\":true}}]}}}}"
    else
        if [ "$mode" = exit_once ] && [ ! -e "$marker" ]; then
            : > "$marker"
            exit 9
        fi
        messages=$(printf '%s' "$request" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["params"]["params"]["event"]["input"]["messages"]))')
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$request_id,\"result\":{\"result\":{\"action\":\"context_preparation\",\"output\":{\"messages\":$messages,\"changed\":false,\"summary\":null,\"token_estimate\":null,\"original_token_estimate\":null,\"trigger_tokens\":null,\"user_message_replacements\":[],\"summary_source\":null,\"skipped_reason\":null,\"metadata\":{\"fixture\":true}}}}}"
    fi
done
