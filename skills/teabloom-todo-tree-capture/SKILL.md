---
name: teabloom-todo-tree-capture
description: Decompose unstructured meeting notes, brainstorms, or project specs into a structured parent-child Todo tree in Teabloom using a single atomic batch_write_rows transaction.
---

# Teabloom Todo Tree Capture

Use this skill when turning meeting notes, voice transcripts, brainstorm bullets, or release checklists into a structured parent-child task tree in Teabloom.

## Workflow

1. **Inspect the target table**
   - Call `list_tables` to find the user's task/todo table (e.g. `todos`), then call `describe_table` to verify exact column names, allowed `single_select` choices (status, priority), date columns, and whether `tree_enabled` is `true`.
   - If the user wants to nest under an existing epic/project row, locate its `id` with `query_rows` (`columns: ["title", "status"]`, `omit_nulls: true`).

2. **Structure the task tree before writing**
   - Group raw notes into clear 2–3 level hierarchies:
     - Level 0 (Epic / Milestone / Workstream)
     - Level 1 (Actionable Tasks with owner, priority, due date)
     - Level 2 (Concrete Subtasks when needed)
   - Only use valid `single_select` choices from `describe_table` (do not invent unconfigured status labels unless the user asks to extend choices via `update_column`).
   - Normalize dates to `YYYY-MM-DD`.
   - Skip formula columns (e.g. `progress`) in `values` — Teabloom computes them automatically.

3. **Write the entire tree atomically with `batch_write_rows`**
   - Emit parent nodes before their children in `ops`.
   - Give each parent a unique `client_ref` (e.g. `"epic_launch"`, `"task_docs"`) and point children to it via `parent_ref`.
   - If attaching under an existing row in the table, set `parent_id` on the top-level newly created node(s).
   - Keep `ops.length <= 200`. Because everything runs in one transaction with one `batch_id`, there are never half-created trees on error.

4. **Verify & summarize**
   - Call `get_tree` on the created root `row_id` (using `columns` + `omit_nulls: true`) to confirm hierarchy depth and rolled-up formula values.
   - Present a compact tree summary with created row IDs and `batch_id`. Mention that every row carries `MCP AI` provenance in Teabloom's desktop Detail Panel → History tab if the user ever wants to inspect or roll back a change.

## Example

```json
{
  "table": "todos",
  "ops": [
    {
      "op": "create",
      "client_ref": "epic_v02",
      "values": { "title": "v0.2 Release Prep", "status": "In Progress", "priority": "High", "due_date": "2026-12-20" }
    },
    {
      "op": "create",
      "client_ref": "task_qa",
      "parent_ref": "epic_v02",
      "values": { "title": "Run macOS bundle smoke test", "status": "Todo", "priority": "High", "due_date": "2026-12-15" }
    },
    {
      "op": "create",
      "parent_ref": "epic_v02",
      "values": { "title": "Write release notes", "status": "Todo", "priority": "Medium", "due_date": "2026-12-18" }
    }
  ]
}
```
