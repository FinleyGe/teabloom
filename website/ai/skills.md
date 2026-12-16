# Official Agent Skills

Teabloom ships **5 portable Agent Skills** under `skills/` in the repository. They follow the standard `SKILL.md` convention and teach AI coding agents (Claude Code, Hermes Agent, Cursor, and generic MCP agents) how to use Teabloom's 22 MCP tools safely, accurately, and token-efficiently.

## Included Skills

| Skill | Purpose |
| --- | --- |
| `teabloom-schema-modeling` | Design and evolve tables, pick `tree_enabled` vs flat layouts, choose strongly typed columns (`reference`, `single_select`, steppers), and configure saved views from natural-language requirements. |
| `teabloom-formula-authoring` | Author, dry-run, and debug sandboxed QuickJS formula columns using `row`, `children`, `parent`, `ref()`, and `descendants` (`_depth`, `_is_leaf`), while diagnosing `#ERR`, `#CYCLE`, `#REF`, and `#TIMEOUT`. |
| `teabloom-data-migration` | Import CSV, TSV, Markdown tables, JSON exports, or spreadsheet datasets with type inference, select-choice alignment, hierarchy mapping, and atomic `batch_write_rows` transactions (1–200 ops per batch). |
| `teabloom-todo-tree-capture` | Turn unstructured meeting notes, brainstorms, or release checklists into clean 2–3 level parent-child Todo trees in a single `batch_write_rows` call using `client_ref` / `parent_ref`. |
| `teabloom-ops-digest` | Generate daily/weekly standups, overdue task sweeps, low-stock reports, and recent-change audits using `columns` projection, `omit_nulls: true`, structured `filters`, and `list_row_history`. |

## Installation (`install-skills.sh`)

Run `./scripts/install-skills.sh` from a clone of the Teabloom repository to symlink (or copy) all 5 official skills into your agent's skill directory:

```bash
# Default: symlink into ~/.claude/skills (Claude Code / Delta)
./scripts/install-skills.sh

# Symlink into ~/.agents/skills (generic agents)
./scripts/install-skills.sh --agents

# Install into both ~/.claude/skills and ~/.agents/skills
./scripts/install-skills.sh --all

# Install into a custom skill directory (e.g. Hermes Agent)
./scripts/install-skills.sh --dir ~/.hermes/skills

# Copy files instead of symlinking
./scripts/install-skills.sh --all --copy
```

::: tip Safe Re-Runs
Existing symlinks are cleanly refreshed on re-run. Existing non-symlink directories are skipped unless you pass `--copy`.
:::
