#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
SKILL_DIR="${ROOT_DIR}/skills/nano-websocket-skill"
SKILL_FILE="${SKILL_DIR}/SKILL.md"
OPENAI_FILE="${SKILL_DIR}/agents/openai.yaml"
USAGE_FILE="${SKILL_DIR}/references/usage-patterns.md"

fail() {
  printf '[validate] error: %s\n' "$*" >&2
  exit 1
}

command -v rg >/dev/null 2>&1 || fail "required command not found: rg"

for file in "${SKILL_FILE}" "${OPENAI_FILE}" "${USAGE_FILE}" "${SKILL_DIR}/scripts/validate.sh"; do
  [[ -f "${file}" ]] || fail "missing required file: ${file}"
done

rg -q '^name:\s*nano-websocket-skill\s*$' "${SKILL_FILE}" || fail 'invalid skill name'
rg -q '^description:\s*.+' "${SKILL_FILE}" || fail 'missing description'
rg -q 'wss://nanoslo\.0x\.no/websocket' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing default Nano websocket endpoint'
rg -q 'uxc source ensure nano ' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing source ensure command'
rg -q 'uxc stream read ' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing stream read command'
rg -q -- '--transport websocket' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing raw websocket transport guidance'
rg -q -- '--init-frame' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing init frame guidance'
rg -q '"topic":"confirmation"' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing confirmation topic'
rg -q '"options":\{"accounts":\[' "${SKILL_FILE}" "${USAGE_FILE}" || fail 'missing accounts filter example'
rg -q 'link_as_account' "${SKILL_FILE}" || fail 'missing payment recognition rule'
rg -q '10\^30 raw' "${SKILL_FILE}" || fail 'missing raw unit guidance'

# every subscribe frame must name accounts
while IFS= read -r frame; do
  [[ "${frame}" == *'"accounts":['* ]] || fail "subscribe frame without accounts: ${frame}"
done < <(rg -o --no-filename "\-\-init-frame '[^']*'" "${SKILL_FILE}" "${USAGE_FILE}")

if rg -q 'uxc subscribe start' "${USAGE_FILE}"; then
  fail 'found removed uxc subscribe command'
fi

if rg -q -- '--input-json' "${SKILL_FILE}" "${USAGE_FILE}"; then
  fail 'found banned legacy or misleading command pattern'
fi

rg -q '^\s*display_name:\s*"Nano WebSocket"\s*$' "${OPENAI_FILE}" || fail 'missing display_name'
rg -q '^\s*short_description:\s*".+"\s*$' "${OPENAI_FILE}" || fail 'missing short_description'
rg -q '^\s*default_prompt:\s*".*\$nano-websocket-skill.*"\s*$' "${OPENAI_FILE}" || fail 'default_prompt must mention $nano-websocket-skill'

echo "skills/nano-websocket-skill validation passed"
