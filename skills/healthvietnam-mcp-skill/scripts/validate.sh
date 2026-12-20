#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
SKILL_DIR="${ROOT_DIR}/skills/healthvietnam-mcp-skill"
SKILL_FILE="${SKILL_DIR}/SKILL.md"
OPENAI_FILE="${SKILL_DIR}/agents/openai.yaml"
REF_FILE="${SKILL_DIR}/references/usage-patterns.md"

fail() {
  printf '[validate] error: %s\n' "$*" >&2
  exit 1
}

search_q() {
  local pattern="$1"
  shift
  if command -v rg >/dev/null 2>&1; then
    rg -q -- "${pattern}" "$@"
  else
    grep -Eq -- "${pattern}" "$@"
  fi
}

search_qi() {
  local pattern="$1"
  shift
  if command -v rg >/dev/null 2>&1; then
    rg -qi -- "${pattern}" "$@"
  else
    grep -Eiq -- "${pattern}" "$@"
  fi
}

required_files=(
  "${SKILL_FILE}"
  "${OPENAI_FILE}"
  "${REF_FILE}"
)

for file in "${required_files[@]}"; do
  if [[ ! -f "${file}" ]]; then
    fail "missing required file: ${file}"
  fi
done

if ! head -n 1 "${SKILL_FILE}" | grep -Eq '^---$'; then
  fail "SKILL.md must include YAML frontmatter"
fi

if ! tail -n +2 "${SKILL_FILE}" | grep -Eq '^---$'; then
  fail "SKILL.md must include YAML frontmatter"
fi

if ! search_q '^name:[[:space:]]*healthvietnam-mcp-skill[[:space:]]*$' "${SKILL_FILE}"; then
  fail "SKILL.md frontmatter must define: name: healthvietnam-mcp-skill"
fi

if ! search_q '^description:[[:space:]]*.+' "${SKILL_FILE}"; then
  fail "SKILL.md frontmatter must define description"
fi

if ! search_q 'command -v healthvietnam-mcp-cli' "${SKILL_FILE}"; then
  fail "SKILL.md must include link command existence check"
fi

if ! search_q 'uxc link healthvietnam-mcp-cli https://healthvietnam\.com/mcp' "${SKILL_FILE}"; then
  fail "SKILL.md must include fixed link creation command"
fi

if ! search_q 'healthvietnam-mcp-cli -h' "${SKILL_FILE}"; then
  fail "SKILL.md must use healthvietnam-mcp-cli help-first discovery"
fi

if ! search_q 'search_medical_guides query=' "${SKILL_FILE}"; then
  fail "SKILL.md must include key=value examples"
fi

if ! search_q "recommend_clinical_tools '\{.*\}'" "${SKILL_FILE}"; then
  fail "SKILL.md must include a bare JSON positional example"
fi

if search_q '--input-json|healthvietnam-mcp-cli (list|describe|call)\b' "${SKILL_FILE}" "${REF_FILE}"; then
  fail "docs must not use list/describe/call/--input-json in default examples"
fi

if search_q "--args '\{" "${SKILL_FILE}" "${REF_FILE}"; then
  fail "docs must not pass raw JSON via --args"
fi

if ! search_q 'references/usage-patterns.md' "${SKILL_FILE}"; then
  fail "SKILL.md must reference usage-patterns.md"
fi

if ! search_q 'equivalent to `uxc https://healthvietnam.com/mcp' "${SKILL_FILE}" "${REF_FILE}"; then
  fail "docs must include single-point fallback equivalence guidance"
fi

if search_qi 'retry with .*suffix|append.*suffix|dynamic rename|auto-rename' "${SKILL_FILE}" "${REF_FILE}"; then
  fail "docs must not include dynamic command renaming guidance"
fi

if ! search_q '^[[:space:]]*display_name:[[:space:]]*"Health Vietnam"[[:space:]]*$' "${OPENAI_FILE}"; then
  fail "agents/openai.yaml must define interface.display_name"
fi

if ! search_q '^[[:space:]]*short_description:[[:space:]]*".+"[[:space:]]*$' "${OPENAI_FILE}"; then
  fail "agents/openai.yaml must define interface.short_description"
fi

if ! search_q '^[[:space:]]*default_prompt:[[:space:]]*".*\$healthvietnam-mcp-skill.*"[[:space:]]*$' "${OPENAI_FILE}"; then
  fail 'agents/openai.yaml default_prompt must mention $healthvietnam-mcp-skill'
fi

echo "skills/healthvietnam-mcp-skill validation passed"
