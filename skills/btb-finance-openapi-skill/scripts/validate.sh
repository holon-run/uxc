#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
SKILL_DIR="${ROOT_DIR}/skills/btb-finance-openapi-skill"
SKILL_FILE="${SKILL_DIR}/SKILL.md"
OPENAI_FILE="${SKILL_DIR}/agents/openai.yaml"
USAGE_FILE="${SKILL_DIR}/references/usage-patterns.md"
SCHEMA_FILE="${SKILL_DIR}/references/btb-finance.openapi.json"

fail() {
  printf '[validate] error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

need_cmd jq
need_cmd rg

for file in "${SKILL_FILE}" "${OPENAI_FILE}" "${USAGE_FILE}" "${SCHEMA_FILE}"; do
  [[ -f "${file}" ]] || fail "missing required file: ${file}"
done

jq -e '.openapi and .paths["/api/v1/yield/compare"] and .paths["/api/v1/pool/top"] and .paths["/api/v1/token/quick_check"] and .paths["/api/v1/scan/depeg"]' "${SCHEMA_FILE}" >/dev/null 2>&1 || fail 'OpenAPI schema missing expected BTB Finance paths'
if jq -e '[.paths[] | keys[]] | any(. != "get")' "${SCHEMA_FILE}" >/dev/null 2>&1; then
  fail 'curated schema must stay read-only (GET only)'
fi
rg -q '^name:\s*btb-finance-openapi-skill\s*$' "${SKILL_FILE}" || fail 'invalid skill name'
rg -q 'command -v btb-finance-openapi-cli' "${SKILL_FILE}" || fail 'missing link-first command check'
rg -q 'uxc link btb-finance-openapi-cli https://mcp.btb.finance --schema-url ' "${SKILL_FILE}" || fail 'missing fixed link create command'
rg -q 'btb-finance-openapi-cli get:/api/v1/yield/compare -h' "${SKILL_FILE}" || fail 'missing operation help example'
rg -q 'does not require auth' "${USAGE_FILE}" || fail 'missing no-auth guidance'
if rg -q -- "--args\\s+'\\{" "${SKILL_FILE}" "${USAGE_FILE}"; then
  fail 'found banned legacy JSON argument pattern'
fi
if rg -q -i 'x-api-key:\s*\S+' "${SKILL_FILE}" "${USAGE_FILE}"; then
  fail 'found an embedded API key value'
fi
rg -q '^\s*display_name:\s*"BTB Finance API"\s*$' "${OPENAI_FILE}" || fail 'missing display_name'
rg -q '^\s*default_prompt:\s*".*\$btb-finance-openapi-skill.*"\s*$' "${OPENAI_FILE}" || fail 'default_prompt must mention $btb-finance-openapi-skill'

echo "skills/btb-finance-openapi-skill validation passed"
