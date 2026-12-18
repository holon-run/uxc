# Health Vietnam Usage Patterns

This skill defaults to fixed link command `healthvietnam-mcp-cli`.
Create it when missing:

```bash
command -v healthvietnam-mcp-cli
uxc link healthvietnam-mcp-cli https://healthvietnam.com/mcp
```

Note: Direct invocation is equivalent to `uxc https://healthvietnam.com/mcp`.

## Help-First Discovery

```bash
healthvietnam-mcp-cli -h
healthvietnam-mcp-cli get_clinical_methodology -h
healthvietnam-mcp-cli calculate_health_metric -h
```

## Common Read Workflows

### Search Medical Guides

```bash
healthvietnam-mcp-cli search_medical_guides query='fatty liver nutrition' lang=en limit=5
```

### List Health Topics (JSON Positional Example)

```bash
healthvietnam-mcp-cli recommend_clinical_tools '{"query":"hba1c","lang":"vi"}'
```

### Recommend & Compute Clinical Calculators

```bash
healthvietnam-mcp-cli recommend_clinical_tools query='kidney eGFR' lang=en
healthvietnam-mcp-cli calculate_health_metric '{"tool":"bmi","inputs":{"weight_kg":65,"height_cm":170},"lang":"en"}'
```

### Inspect Clinical Methodology & Safety Boundaries

```bash
healthvietnam-mcp-cli get_clinical_methodology tool=egfr lang=en
```

## Guardrails

- All 11 tools are strictly read-only and require zero authentication tokens.
- Never submit identifiable patient names, national IDs, or private medical records; keep calculator inputs anonymous.
