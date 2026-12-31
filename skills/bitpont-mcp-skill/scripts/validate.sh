#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
skill=SKILL.md
usage=references/usage-patterns.md
ui=agents/openai.yaml

fail() { echo "[validate] $*" >&2; exit 1; }
command -v rg >/dev/null || fail "ripgrep is required"
for file in "$skill" "$ui" "$usage"; do
  [[ -s "$file" ]] || fail "Missing $file"
done

[[ "$(head -n 1 "$skill")" == "---" ]] || fail "Missing frontmatter"
[[ "$(head -n 4 "$skill" | tail -n 1)" == "---" ]] || fail "Unclosed frontmatter"
rg -qx 'name: bitpont-mcp-skill' "$skill" || fail "Wrong skill name"
rg -q '^description: .+' "$skill" || fail "Missing description"
rg -q '^  display_name: "Bitpont MCP"$' "$ui" || fail "Wrong display name"
rg -q '^  short_description: ".+"' "$ui" || fail "Missing short description"
rg -q '^  default_prompt: ".*\$bitpont-mcp-skill' "$ui" || fail "Missing skill prompt"

for step in 'uxc https://www.bitpont.com/api/v1/mcp -h' \
  'command -v bitpont-mcp-cli' 'uxc link bitpont-mcp-cli https://www.bitpont.com/api/v1/mcp' \
  'bitpont-mcp-cli -h' 'bitpont-mcp-cli bitpont_callTool -h' \
  'bitpont_getToolPermissions name=bitpont_solQuote' 'references/usage-patterns.md'; do
  rg -Fq "$step" "$skill" || fail "Missing $step"
done

if rg -q -- '--input-json|--args|bitpont-mcp-cli (list|describe|call)\b' "$skill" "$usage"; then
  fail "Use help-first CLI syntax and positional JSON"
fi

# Check the actual examples offline. Never execute commands extracted from Markdown.
rg -q '^bitpont-mcp-cli bitpont_validateArguments ' "$usage" || fail "Missing validation example"
for op in solQuote bridgeQuote treasuryWeightedPayout; do
  rg -q "^bitpont-mcp-cli bitpont_callTool '\\{\"name\":\"bitpont_${op}\",\"arguments\":" "$usage" \
    || fail "Missing example for $op"
done
[[ "$(rg -c '^bitpont-mcp-cli bitpont_callTool ' "$usage")" == 3 ]] || fail "Unexpected gateway example"
if rg -q '"(wallet|recipient|sourceWallet|privateKey|workspace)"' "$usage"; then
  fail "Examples must not contain account fields"
fi

echo "skills/bitpont-mcp-skill validation passed"
