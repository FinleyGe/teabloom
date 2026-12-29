# Formula Autocomplete — Core Contract & `InputState` Research

> Status: Core layer, CTO core polish, App formula autocomplete popover (AC-F4~F8), and AC-11~14 UX polish completed on branch `feat/formula-autocomplete`.

---

## 1. Core Autocomplete Contract (`crates/core/src/formula.rs`)

All lexical scanning reuses the existing static-validation JS scanner (`scan_js_tokens` / `tokenize_js` — no separate parser) and compiles identically under both `native` and portable `--no-default-features` (WASM) builds.

### Public API (re-exported from `teabloom_core`)

- `FormulaAutocompleteContext`: `Trigger | Default | Formula | Unit | Summary`
- `FormulaCompletionKind`: `Column | Variable | Function | SelectOption`
- `FormulaCompletionItem { kind, label, insert_text, replace_start, detail, desc_en, desc_zh }`
- `formula_autocomplete_candidates(schema: &TableSchema, ctx: FormulaAutocompleteContext, before_cursor: &str) -> Vec<FormulaCompletionItem>`
- `formula_autocomplete_for_columns(columns: &[ColumnSchema], ctx: FormulaAutocompleteContext, before_cursor: &str) -> Vec<FormulaCompletionItem>`
- `is_valid_js_identifier(name: &str) -> bool`
- `format_formula_member_access(root: &str, col_name: &str, optional_chain: bool) -> String`

### Context Isolation Matrix

| Context | Top-level variables | Member roots | Column scope | QuickJS helpers |
|---|---|---|---|---|
| `Trigger` | `row`, `old`, `value` | `row.`, `old.` | Physical columns only (`!is_virtual()`) | Date + Text + Math |
| `Default` | *(none)* | *(none)* | *(none)* | Date + Text + Math |
| `Formula` | `row`, `children`, `parent`, `descendants`, `ref(colName)` | `row.`, `parent.` | All columns (incl. formula & system timestamps) | Date + Text + Math + Aggregate (`sum`/`count`/`avg`) |
| `Unit` | `row` | `row.` | All columns | Date + Text + Math |
| `Summary` | `row`, `children`, `parent`, `descendants`, `ref(colName)` | `row.`, `parent.` | All columns | Date + Text + Math + Aggregate (`sum`/`count`/`avg`) |

### Key Rules

- **Member column formatting**: label uses `展示名 (物理名)` when `display_name != name` (else `name`), fuzzy-matched against both display name (EN/CJK) and physical name. Valid ASCII JS identifiers (`^[a-zA-Z_$][a-zA-Z0-9_$]*$`) insert `row.<col>` / `old.<col>` (preserving `?.` when typed); non-JS identifiers (spaces, hyphens, leading digits, non-ASCII, etc.) insert `row["<col>"]` / `old["<col>"]` with proper JS string escaping, replacing from `replace_start` (start of `row`/`old`/`parent`).
- **Select option completion**: inside single (`'`) or double (`"`) quotes immediately following `row.<col>`, `row["<col>"]`, `row?.<col>`, or `old.<col>` + `==`/`===`/`!=`/`!==` for `SingleSelect` / `MultiSelect` columns. `insert_text` returns the quote-escaped option value **without** opening or closing quotes (`replace_start` points right after the opening quote), preventing duplicate closing quotes whether or not auto-closing quotes are active.
- **String & comment suppression**: returns empty inside unclosed `//...`, `/*...*/`, and arbitrary `'...'` / `"..."` / `` `...` `` string literals, as well as after arbitrary non-root dot accesses (`foo.`, `row.status.to`).

---

## 2. `gpui-kit` `InputState` Capability Research (Read-Only)

Audited dependency tree: `gpui-kit 1.0.0` → `gpui-component 1.0.0` → `gpui-base 1.0.0` (`InputState` is `pub type InputState = InputBaseState<InputMode>`).

### 2.1 Cursor Pixel Coordinates — **Available (with stable fallback)**

1. **Stable public API (`gpui-base 1.0.0` `state.rs`)**:
   - `state.cursor() -> usize` — active caret UTF-8 byte offset (`selected_range()` also available).
   - `state.range_to_bounds(&(offset..offset)) -> Option<Bounds<Pixels>>` — computes rendered window-coordinate pixel bounds for any UTF-8 byte range using `last_layout` + `last_bounds`. Returns `None` before the first paint or when the range is not laid out/visible.
   - `state.input_bounds() -> Bounds<Pixels>` & `state.text_bounds() -> Option<Bounds<Pixels>>` — reliable fallback to anchor the completion popover directly below the input box (`input_bounds().bottom_left()`) whenever caret bounds are unavailable or when narrow popovers prefer full-width below-input alignment.
2. **Hidden (`#[doc(hidden)]`) caret-geometry helpers**:
   - `state.cursor_layout() -> Option<(Bounds<Pixels>, Pixels)>` — returns `(cursor_bounds, line_height)` in window coordinates (already used by `crates/app/src/web_platform.rs:146` for WASM IME `<textarea>` positioning). Reflects the previous frame's layout during `render()`.
   - `state.prepaint_caret_geometry() -> Option<PrepaintCaretGeometry>` — populated during `InputElement::prepaint`, allowing a `deferred()` overlay element to read **current-frame** caret bounds (`cursor_bounds()`, `line_height()`, `input_bounds()`, `scroll_offset()`), matching `gpui-component`'s internal `CaretAnchoredPopup`.
   - *Risk note*: `cursor_layout()` and `prepaint_caret_geometry()` carry `#[doc(hidden)]` and are not semver-guaranteed across `gpui-kit` upgrades; prefer `range_to_bounds(&(cursor..cursor))` with `input_bounds()` fallback (or isolate `prepaint_caret_geometry` behind a thin helper if zero-frame-lag caret anchoring is required).
3. **Built-in completion menu**:
   - `gpui-component`'s LSP `CompletionProvider` / `CompletionMenu` only exist on `EditorState` (`InputBaseState<EditorMode>`), **not** on single-line `InputState` (`InputBaseState<InputMode>`). Therefore, formula inputs using `InputState` will render a lightweight custom popover anchored via the bounds APIs above.

### 2.2 IME Composition Detection — **Available (two public APIs)**

1. `state.is_composing() -> bool` — direct public read-only method on `InputState` (`self.ime_marked_range.is_some()`), callable inside `input.read(cx)` without `&mut Window`.
2. `EntityInputHandler::marked_text_range(&self, window, cx) -> Option<Range<usize>>` — returns the active UTF-16 IME preedit range; already used across `crates/app/src/` (`tree_grid.rs`, `detail_card.rs`, `schema_ops.rs`, `editing.rs`, `command_palette.rs`).

**Recommendation for App Popover Phase**:
- Guard completion trigger & `Enter`/`Tab`/`Escape`/arrow key handling whenever `input.read(cx).is_composing()` (or `marked_text_range(window, cx).is_some()`).
- Read `before_cursor` via `&value[..cursor.min(value.len())]` using `state.cursor()` (UTF-8 byte offset, guaranteed on a char boundary by `InputBaseState`).
- Apply acceptance by replacing `replace_start..cursor` (using `set_selected_range(replace_start..cursor, cx)` + `replace(item.insert_text, window, cx)` or `EntityInputHandler::replace_text_in_range` with UTF-16 range conversion) so undo history remains atomic.
- Anchor popover using `range_to_bounds(&(replace_start..replace_start))` (or `prepaint_caret_geometry()`) clamped to viewport bounds, falling back to `input_bounds().bottom_left()` directly below the input box.
