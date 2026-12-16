import { div, View } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { get_selection, list_tables } from "teabloom";

function formatCellValue(value) {
  if (value === null || value === undefined) return "—";
  if (typeof value === "object" && !Array.isArray(value) && "kind" in value) {
    if ("value" in value) return formatCellValue(value.value);
    if ("error" in value) return `#ERR: ${value.error}`;
  }
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "object") {
    try {
      return JSON.stringify(value);
    } catch {
      return String(value);
    }
  }
  return String(value);
}

export default class RowInspector extends View {
  init(_props, cx) {
    this.tableCount = null;
    this.tablesError = null;
    this.loadTables(cx);
  }

  loadTables(cx) {
    cx.spawn(async (cx) => {
      try {
        const tables = await list_tables();
        this.tableCount = Array.isArray(tables) ? tables.length : 0;
        this.tablesError = null;
      } catch (err) {
        this.tablesError = String(err && err.message ? err.message : err);
      }
      cx.notify();
    });
  }

  render() {
    const sel = get_selection();
    const tableName = sel && sel.table ? sel.table : "(none)";
    const rowId = sel && sel.row_id !== null && sel.row_id !== undefined ? `#${sel.row_id}` : "—";
    const multiCount = sel && Array.isArray(sel.multi_row_ids) ? sel.multi_row_ids.length : 0;
    const row = sel ? sel.row : null;

    let root = v_flex()
      .size_full()
      .p(12)
      .gap(10)
      .child(
        h_flex()
          .items_center()
          .justify_between()
          .pb(8)
          .child(div().text_sm().font_bold().child("Row Inspector"))
          .child(
            div()
              .text_xs()
              .child(
                this.tableCount !== null
                  ? `${this.tableCount} tables`
                  : this.tablesError
                    ? "offline"
                    : "loading..."
              )
          )
      )
      .child(
        h_flex()
          .gap(12)
          .child(div().text_xs().child(`Table: ${tableName}`))
          .child(div().text_xs().child(`Row: ${rowId}`))
          .child(div().text_xs().child(`Multi: ${multiCount}`))
      );

    if (!row || !row.values) {
      return root.child(
        div()
          .p(12)
          .text_xs()
          .child("Select any row in the table to inspect its live field values.")
      );
    }

    const entries = Object.entries(row.values);
    let fields = v_flex().gap(6);
    for (const [key, val] of entries) {
      fields = fields.child(
        h_flex()
          .justify_between()
          .gap(8)
          .py(4)
          .child(div().text_xs().font_semibold().child(key))
          .child(div().text_xs().child(formatCellValue(val)))
      );
    }

    return root.child(fields);
  }
}
