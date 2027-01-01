#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
SKILL_DIR="${ROOT_DIR}/skills/nanswap-openapi-skill"
SKILL_FILE="${SKILL_DIR}/SKILL.md"
OPENAI_FILE="${SKILL_DIR}/agents/openai.yaml"
USAGE_FILE="${SKILL_DIR}/references/usage-patterns.md"
SCHEMA_FILE="${SKILL_DIR}/references/nanswap-public.openapi.json"

fail() {
  printf '[validate] error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

need_cmd jq
need_cmd rg

for file in "${SKILL_FILE}" "${OPENAI_FILE}" "${USAGE_FILE}" "${SCHEMA_FILE}" "${SKILL_DIR}/scripts/validate.sh"; do
  [[ -f "${file}" ]] || fail "missing required file: ${file}"
done

jq -e '.openapi and (.servers[0].url == "https://api.nanswap.com")' "${SCHEMA_FILE}" >/dev/null 2>&1 || fail 'OpenAPI schema must target https://api.nanswap.com'
jq -e '.paths | keys == ["/v1/all-currencies","/v1/get-estimate","/v1/get-limits"]' "${SCHEMA_FILE}" >/dev/null 2>&1 || fail 'schema must expose exactly the three read-only paths'
jq -e '[.paths[] | keys[]] | all(. == "get")' "${SCHEMA_FILE}" >/dev/null 2>&1 || fail 'schema must only use GET operations'
jq -e '[.paths["/v1/get-estimate"].get.parameters[] | select(.required) | .name] | sort == ["amount","from","to"]' "${SCHEMA_FILE}" >/dev/null 2>&1 || fail 'get-estimate must require from, to and amount'

# Each 200 response is a oneOf of a success shape and an error shape (errors arrive with HTTP 200).
# Every sample below must match exactly one branch, judged by each branch's `required` and `not.required`.
branch_matches() {
  local path="$1" sample="$2"
  jq --arg p "${path}" --argjson s "${sample}" '
    [ .paths[$p].get.responses["200"].content["application/json"].schema.oneOf[]
      | select(((.required // []) | length) > 0)
      | select(all((.required // [])[]; . as $k | $s | has($k)))
      | select(((.not.required // []) | length) == 0 or (any(.not.required[]; . as $k | $s | has($k)) | not))
    ] | length' "${SCHEMA_FILE}"
}
check_sample() {
  local path="$1" sample="$2" n
  n="$(branch_matches "${path}" "${sample}")"
  [[ "${n}" == "1" ]] || fail "${path}: sample ${sample} matches ${n} response branches, expected exactly 1"
}
check_sample /v1/get-estimate '{"amountFrom":10,"amountTo":47.85}'
check_sample /v1/get-estimate '{"error":true,"message":"tickers not valid"}'
check_sample /v1/get-limits '{"min":0.1188,"max":4252.74}'
check_sample /v1/get-limits '{"error":true,"message":{}}'

rg -q '^name:\s*nanswap-openapi-skill\s*$' "${SKILL_FILE}" || fail 'invalid skill name'
rg -q '^description:\s*.+' "${SKILL_FILE}" || fail 'missing description'
rg -q 'command -v nanswap-openapi-cli' "${SKILL_FILE}" || fail 'missing link-first command check'
rg -q 'uxc link nanswap-openapi-cli https://api.nanswap.com --schema-url ' "${SKILL_FILE}" || fail 'missing fixed link create command'
rg -q 'nanswap-openapi-cli get:/v1/get-estimate -h' "${SKILL_FILE}" || fail 'missing operation help example'
rg -q 'from=USDC-BASE to=XNO' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing stablecoin-to-XNO example'
rg -q 'do not require auth' "${USAGE_FILE}" || fail 'missing no-auth guidance'
rg -q '10\^30 raw' "${SKILL_FILE}" || fail 'missing raw unit guidance'

if rg -q -- 'create-order|nanswap-api-key' "${SCHEMA_FILE}" "${USAGE_FILE}"; then
  fail 'order creation or API keys do not belong in this read-only skill'
fi

if rg -q -- "--args\\s+'\\{" "${SKILL_FILE}" "${USAGE_FILE}"; then
  fail 'found banned legacy JSON argument pattern'
fi

rg -q '^\s*display_name:\s*"Nanswap Quotes"\s*$' "${OPENAI_FILE}" || fail 'missing display_name'
rg -q '^\s*short_description:\s*".+"\s*$' "${OPENAI_FILE}" || fail 'missing short_description'
rg -q '^\s*default_prompt:\s*".*\$nanswap-openapi-skill.*"\s*$' "${OPENAI_FILE}" || fail 'default_prompt must mention $nanswap-openapi-skill'

echo "skills/nanswap-openapi-skill validation passed"
