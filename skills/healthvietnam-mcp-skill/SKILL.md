---
name: healthvietnam-mcp-skill
description: Query bilingual evidence-based health guides, lab reference ranges, WHO Asia-Pacific clinical calculators, and healthcare career guides via Health Vietnam MCP through UXC. Use when an agent needs structured health knowledge retrieval, clinical metric calculations, or verified guide links without API keys or PHI storage.
metadata:
  short-description: Evidence-based health guides & calculators via Health Vietnam MCP
---

# Health Vietnam MCP Skill

Use this skill to query Health Vietnam's read-only remote Streamable HTTP MCP server (`https://healthvietnam.com/mcp`) through `uxc`.

This server requires zero authentication and exposes 11 read-only educational tools (WHO Asia-Pacific BMI/TDEE, CKD-EPI 2021 eGFR, ADAG HbA1c, FIB-4, SI/US unit conversions, medical guide search, and healthcare career directories). Outputs are informational and educational — never send identifiable personal health information (PHI) or treat outputs as medical diagnosis.

## Prerequisites

- `uxc` is installed and available in `PATH`.
- Network access to `https://healthvietnam.com/mcp`.

## Core Workflow

1. Use the fixed link command by default:
   - Check if `healthvietnam-mcp-cli` exists: `command -v healthvietnam-mcp-cli`
   - If missing, create it once: `uxc link healthvietnam-mcp-cli https://healthvietnam.com/mcp`
2. Inspect operations help-first before calling:
   - `healthvietnam-mcp-cli -h`
   - `healthvietnam-mcp-cli search_medical_guides -h`
   - `healthvietnam-mcp-cli calculate_health_metric -h`
3. Prefer `key=value` arguments for flat parameters or bare JSON positional objects for nested inputs:
   - `healthvietnam-mcp-cli search_medical_guides query='gestational diabetes' lang=en limit=5`
   - `healthvietnam-mcp-cli recommend_clinical_tools '{"query":"liver fibrosis","lab_keys":["ast","alt","platelets"],"lang":"en"}'`
4. Direct endpoint fallback (single-point usage) is equivalent to `uxc https://healthvietnam.com/mcp <operation> ...`.

## Available Operations Summary

- Guides & knowledge graph: `search_medical_guides`, `get_medical_knowledge_graph`, `search_medical_hubs`, `list_health_topics`
- Clinical calculators & quizzes: `recommend_clinical_tools`, `calculate_health_metric`, `get_clinical_methodology`, `get_health_quiz_methodology`
- Vietnam healthcare salaries & jobs: `calculate_vn_salary_benefits`, `search_healthcare_jobs`, `get_career_knowledge_graph`

See `references/usage-patterns.md` for complete tool schemas, `key=value` vs. bare JSON examples, and response handling.
