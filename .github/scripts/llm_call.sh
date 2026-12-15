#!/usr/bin/env bash
# Minimal Anthropic Messages API call for the advisory CI workflows (#7240).
# Usage: llm_call.sh SYSTEM_FILE USER_FILE [MAX_TOKENS]  -> assistant text on stdout.
# Env: ANTHROPIC_API_KEY (required), LLM_MODEL (required).
set -euo pipefail

system_file="$1"
user_file="$2"
max_tokens="${3:-2000}"
: "${ANTHROPIC_API_KEY:?ANTHROPIC_API_KEY is not set}"
: "${LLM_MODEL:?LLM_MODEL is not set}"

body="$(jq -n --arg model "$LLM_MODEL" --argjson max "$max_tokens" \
  --rawfile system "$system_file" --rawfile user "$user_file" \
  '{model: $model, max_tokens: $max, system: $system, messages: [{role: "user", content: $user}]}')"

response="$(mktemp)"
trap 'rm -f "$response"' EXIT
for attempt in 1 2 3; do
  if curl -sS --fail-with-body --max-time 180 https://api.anthropic.com/v1/messages \
    -H "x-api-key: $ANTHROPIC_API_KEY" \
    -H "anthropic-version: 2023-06-01" \
    -H "content-type: application/json" \
    -d "$body" -o "$response"; then
    jq -r '[.content[] | select(.type == "text") | .text] | join("\n")' "$response"
    exit 0
  fi
  echo "LLM call failed (attempt $attempt)" >&2
  sleep $((attempt * 5))
done
exit 1
