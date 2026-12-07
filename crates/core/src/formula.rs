use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, CaughtError, Context as JsContext, Ctx, Function, Object, Runtime, Value as JsValue};

use crate::error::{CoreError, Result};
use crate::model::{CellValue, ColId, ColType, ColumnSchema, FormulaError, RowId, TableSchema};
use crate::tree::TableSnapshot;

pub const DEFAULT_CELL_TIMEOUT_MS: u64 = 50;
pub const DEFAULT_BATCH_TIMEOUT_MS: u64 = 2_000;
pub const QUICKJS_STACK_LIMIT_BYTES: usize = 256 * 1024;
pub const QUICKJS_MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;

const HELPER_PRELUDE: &str = r#"
function sum(arr) {
    if (!Array.isArray(arr)) return 0;
    let total = 0;
    for (let i = 0; i < arr.length; i++) {
        const v = arr[i];
        if (typeof v === "number" && Number.isFinite(v)) total += v;
    }
    return total;
}

function count(arr) {
    if (!Array.isArray(arr)) return 0;
    let n = 0;
    for (let i = 0; i < arr.length; i++) {
        if (arr[i] !== null && arr[i] !== undefined) n++;
    }
    return n;
}

function avg(arr) {
    if (!Array.isArray(arr)) return 0;
    let total = 0;
    let n = 0;
    for (let i = 0; i < arr.length; i++) {
        const v = arr[i];
        if (typeof v === "number" && Number.isFinite(v)) {
            total += v;
            n++;
        }
    }
    return n === 0 ? 0 : total / n;
}

function min(arr) {
    if (!Array.isArray(arr)) return null;
    let m = null;
    for (let i = 0; i < arr.length; i++) {
        const v = arr[i];
        if (typeof v === "number" && Number.isFinite(v)) {
            if (m === null || v < m) m = v;
        }
    }
    return m;
}

function max(arr) {
    if (!Array.isArray(arr)) return null;
    let m = null;
    for (let i = 0; i < arr.length; i++) {
        const v = arr[i];
        if (typeof v === "number" && Number.isFinite(v)) {
            if (m === null || v > m) m = v;
        }
    }
    return m;
}

function round(n, digits) {
    if (typeof n !== "number" || !Number.isFinite(n)) return null;
    const d = typeof digits === "number" ? Math.max(0, Math.min(10, Math.trunc(digits))) : 0;
    const factor = Math.pow(10, d);
    return Math.round(n * factor) / factor;
}

function clamp(v, lo, hi) {
    if (typeof v !== "number" || !Number.isFinite(v)) return null;
    return Math.min(hi, Math.max(lo, v));
}

function daysBetween(a, b) {
    if (!a || !b) return null;
    const ta = Date.parse(String(a));
    const tb = Date.parse(String(b));
    if (!Number.isFinite(ta) || !Number.isFinite(tb)) return null;
    return Math.round((tb - ta) / 86400000);
}

function formatDate(d) {
    if (!d) return "";
    const dt = new Date(String(d));
    if (Number.isNaN(dt.getTime())) return String(d);
    const y = dt.getUTCFullYear();
    const m = String(dt.getUTCMonth() + 1).padStart(2, "0");
    const day = String(dt.getUTCDate()).padStart(2, "0");
    return y + "-" + m + "-" + day;
}

function __teabloom_compile(expr) {
    try {
        return new Function("row", "children", "parent", "ref", "return (\n" + expr + "\n);");
    } catch (e1) {
        return new Function("row", "children", "parent", "ref", expr);
    }
}

function __teabloom_make_ref(refMap) {
    return function(colName) {
        if (!refMap || typeof colName !== "string") return null;
        return Object.prototype.hasOwnProperty.call(refMap, colName) ? refMap[colName] : null;
    };
}
"#;

#[derive(Debug, Clone, Default)]
pub struct FormulaDeps {
    pub row_cols: HashSet<String>,
    pub child_cols: HashSet<String>,
    pub parent_cols: HashSet<String>,
    pub ref_cols: HashSet<String>,
    pub uses_children: bool,
    pub uses_parent: bool,
    pub uses_ref: bool,
}

#[derive(Debug, Clone)]
pub struct FormulaColPlan {
    pub col_id: ColId,
    pub name: String,
    pub expr: String,
    pub deps: FormulaDeps,
}

#[derive(Debug, Clone)]
pub struct FormulaPlan {
    /// Formula columns ordered topologically (upstream before downstream).
    pub ordered: Vec<FormulaColPlan>,
    /// Formula columns that reference `children` (cannot be exposed via `parent`).
    pub tree_aggregating: HashSet<String>,
}

impl FormulaPlan {
    pub fn build(schema: &TableSchema) -> Result<Self> {
        let formula_cols: Vec<&ColumnSchema> =
            schema.columns.iter().filter(|c| c.is_formula).collect();
        if formula_cols.is_empty() {
            return Ok(Self {
                ordered: Vec::new(),
                tree_aggregating: HashSet::new(),
            });
        }

        let formula_names: HashSet<&str> = formula_cols.iter().map(|c| c.name.as_str()).collect();
        let all_col_names: HashSet<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();

        let mut deps_by_col: HashMap<String, FormulaDeps> = HashMap::new();
        let mut tree_aggregating: HashSet<String> = HashSet::new();

        for col in &formula_cols {
            let expr = col.formula_expr.as_deref().unwrap_or("");
            let deps = analyze_formula_deps(expr, &all_col_names);
            if deps.uses_children {
                tree_aggregating.insert(col.name.clone());
            }
            deps_by_col.insert(col.name.clone(), deps);
        }

        // Build column dependency DAG (u -> v means u must be evaluated before v).
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        let mut indegree: HashMap<String, usize> = HashMap::new();
        for col in &formula_cols {
            edges.entry(col.name.clone()).or_default();
            indegree.insert(col.name.clone(), 0);
        }

        for col in &formula_cols {
            let deps = &deps_by_col[&col.name];

            // Same-row self-reference is always a cycle.
            if deps.row_cols.contains(&col.name) {
                return Err(CoreError::FormulaCycle(vec![
                    col.name.clone(),
                    col.name.clone(),
                ]));
            }

            // Parent reading a tree-aggregating column would create an up/down cycle.
            for pdep in &deps.parent_cols {
                if tree_aggregating.contains(pdep) {
                    return Err(CoreError::FormulaCycle(vec![
                        col.name.clone(),
                        format!("parent.{pdep}"),
                        col.name.clone(),
                    ]));
                }
            }

            let mut upstream: HashSet<String> = HashSet::new();
            for rdep in &deps.row_cols {
                if formula_names.contains(rdep.as_str()) {
                    upstream.insert(rdep.clone());
                }
            }
            for cdep in &deps.child_cols {
                // Accessing own column on children (`children.map(c => c.progress)`) is valid
                // bottom-up tree recursion, not a column-level cycle.
                if cdep != &col.name && formula_names.contains(cdep.as_str()) {
                    upstream.insert(cdep.clone());
                }
            }
            for pdep in &deps.parent_cols {
                if pdep == &col.name {
                    return Err(CoreError::FormulaCycle(vec![
                        col.name.clone(),
                        format!("parent.{}", col.name),
                    ]));
                }
                if formula_names.contains(pdep.as_str()) {
                    upstream.insert(pdep.clone());
                }
            }

            for u in upstream {
                edges.entry(u).or_default().push(col.name.clone());
                *indegree.entry(col.name.clone()).or_insert(0) += 1;
            }
        }

        // Deterministic Kahn's topological sort
        let mut queue: VecDeque<String> = formula_cols
            .iter()
            .filter(|c| indegree.get(&c.name).copied().unwrap_or(0) == 0)
            .map(|c| c.name.clone())
            .collect();

        let mut sorted_names = Vec::with_capacity(formula_cols.len());
        while let Some(name) = queue.pop_front() {
            sorted_names.push(name.clone());
            if let Some(nexts) = edges.get(&name) {
                for nxt in nexts {
                    if let Some(deg) = indegree.get_mut(nxt) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            queue.push_back(nxt.clone());
                        }
                    }
                }
            }
        }

        if sorted_names.len() < formula_cols.len() {
            let cycle = find_cycle_path(&edges, &indegree);
            return Err(CoreError::FormulaCycle(cycle));
        }

        let ordered = sorted_names
            .into_iter()
            .filter_map(|name| {
                let col = schema.column_by_name(&name)?;
                let deps = deps_by_col.remove(&name).unwrap_or_default();
                Some(FormulaColPlan {
                    col_id: col.id,
                    name: col.name.clone(),
                    expr: col.formula_expr.clone().unwrap_or_default(),
                    deps,
                })
            })
            .collect();

        Ok(Self {
            ordered,
            tree_aggregating,
        })
    }
}

fn find_cycle_path(
    edges: &HashMap<String, Vec<String>>,
    indegree: &HashMap<String, usize>,
) -> Vec<String> {
    let remaining: HashSet<&str> = indegree
        .iter()
        .filter(|(_, d)| **d > 0)
        .map(|(k, _)| k.as_str())
        .collect();

    let mut visited = HashSet::new();
    let mut stack = Vec::new();
    let mut in_stack = HashSet::new();

    fn dfs<'a>(
        node: &'a str,
        edges: &'a HashMap<String, Vec<String>>,
        remaining: &HashSet<&str>,
        visited: &mut HashSet<&'a str>,
        in_stack: &mut HashSet<&'a str>,
        stack: &mut Vec<&'a str>,
    ) -> Option<Vec<String>> {
        visited.insert(node);
        in_stack.insert(node);
        stack.push(node);

        if let Some(nexts) = edges.get(node) {
            for nxt in nexts {
                if !remaining.contains(nxt.as_str()) {
                    continue;
                }
                if in_stack.contains(nxt.as_str()) {
                    let start = stack.iter().position(|n| *n == nxt.as_str()).unwrap_or(0);
                    let mut path: Vec<String> =
                        stack[start..].iter().map(|s| (*s).to_string()).collect();
                    path.push(nxt.clone());
                    return Some(path);
                }
                if !visited.contains(nxt.as_str())
                    && let Some(found) =
                        dfs(nxt.as_str(), edges, remaining, visited, in_stack, stack)
                {
                    return Some(found);
                }
            }
        }

        stack.pop();
        in_stack.remove(node);
        None
    }

    for &node in &remaining {
        if !visited.contains(node)
            && let Some(path) = dfs(node, edges, &remaining, &mut visited, &mut in_stack, &mut stack)
        {
            return path;
        }
    }

    remaining.into_iter().map(ToString::to_string).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsToken {
    Ident(String),
    StringLit(String),
    Dot,
    LBracket,
    RBracket,
    LParen,
    RParen,
    Other,
}

fn tokenize_js(src: &str) -> Vec<JsToken> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Single-line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // String literal ('...' or "..." or `...`)
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            i += 1;
            let mut s = String::new();
            while i < len {
                let c = bytes[i];
                if c == b'\\' && i + 1 < len {
                    s.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                if c == quote {
                    i += 1;
                    break;
                }
                // Handle UTF-8 char cleanly
                let ch = src[i..].chars().next().unwrap();
                s.push(ch);
                i += ch.len_utf8();
            }
            tokens.push(JsToken::StringLit(s));
            continue;
        }
        // Identifier
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            tokens.push(JsToken::Ident(src[start..i].to_string()));
            continue;
        }
        // Optional chaining `?.` treated as Dot for member access scanning
        if b == b'?' && i + 1 < len && bytes[i + 1] == b'.' {
            tokens.push(JsToken::Dot);
            i += 2;
            continue;
        }
        match b {
            b'.' => tokens.push(JsToken::Dot),
            b'[' => tokens.push(JsToken::LBracket),
            b']' => tokens.push(JsToken::RBracket),
            b'(' => tokens.push(JsToken::LParen),
            b')' => tokens.push(JsToken::RParen),
            _ => tokens.push(JsToken::Other),
        }
        i += 1;
    }

    tokens
}

pub fn analyze_formula_deps(expr: &str, known_columns: &HashSet<&str>) -> FormulaDeps {
    let tokens = tokenize_js(expr);
    let mut deps = FormulaDeps::default();

    for i in 0..tokens.len() {
        match &tokens[i] {
            JsToken::Ident(ident) if ident == "children" => {
                deps.uses_children = true;
            }
            JsToken::Ident(ident) if ident == "parent" => {
                deps.uses_parent = true;
                if let Some(prop) = extract_member_after(&tokens, i) {
                    deps.parent_cols.insert(prop);
                }
            }
            JsToken::Ident(ident) if ident == "row" => {
                if let Some(prop) = extract_member_after(&tokens, i) {
                    deps.row_cols.insert(prop);
                }
            }
            JsToken::Ident(ident) if ident == "ref" => {
                if i + 3 < tokens.len()
                    && tokens[i + 1] == JsToken::LParen
                    && let JsToken::StringLit(ref_col) = &tokens[i + 2]
                {
                    deps.uses_ref = true;
                    deps.ref_cols.insert(ref_col.clone());
                    deps.row_cols.insert(ref_col.clone());
                } else if i + 1 < tokens.len() && tokens[i + 1] == JsToken::LParen {
                    deps.uses_ref = true;
                }
            }
            JsToken::Dot => {
                if let Some(JsToken::Ident(prop)) = tokens.get(i + 1) {
                    let prev_is_row_or_parent = matches!(
                        tokens.get(i.saturating_sub(1)),
                        Some(JsToken::Ident(p)) if p == "row" || p == "parent"
                    );
                    if !prev_is_row_or_parent && known_columns.contains(prop.as_str()) {
                        deps.child_cols.insert(prop.clone());
                    }
                }
            }
            _ => {}
        }
    }

    deps
}

fn extract_member_after(tokens: &[JsToken], idx: usize) -> Option<String> {
    match (tokens.get(idx + 1), tokens.get(idx + 2)) {
        (Some(JsToken::Dot), Some(JsToken::Ident(prop))) => Some(prop.clone()),
        (Some(JsToken::LBracket), Some(JsToken::StringLit(prop))) => Some(prop.clone()),
        _ => None,
    }
}

/// Lightweight read-only view of referenced tables passed into QuickJS evaluation.
#[derive(Debug, Clone, Default)]
pub struct RefTableIndex {
    /// table_name -> (row_id -> plain column map including raw & computed values)
    pub tables: HashMap<String, HashMap<RowId, HashMap<String, CellValue>>>,
}

impl RefTableIndex {
    pub fn from_snapshots(snapshots: &HashMap<String, TableSnapshot>) -> Self {
        let mut tables = HashMap::with_capacity(snapshots.len());
        for (name, snap) in snapshots {
            tables.insert(name.clone(), Self::index_snapshot(snap));
        }
        Self { tables }
    }

    pub fn index_snapshot(snap: &TableSnapshot) -> HashMap<RowId, HashMap<String, CellValue>> {
        let mut by_id = HashMap::with_capacity(snap.rows.len());
        for (&row_id, row) in &snap.rows {
            let mut map = HashMap::with_capacity(snap.schema.columns.len() + 1);
            map.insert("id".to_string(), CellValue::Integer(row_id));
            for col in &snap.schema.columns {
                let val = if col.is_formula {
                    snap.computed
                        .get(&(row_id, col.id))
                        .cloned()
                        .unwrap_or(CellValue::Null)
                } else {
                    row.get(&col.name).clone()
                };
                map.insert(col.name.clone(), val);
            }
            by_id.insert(row_id, map);
        }
        by_id
    }

    pub fn display_label_for(
        &self,
        col: &ColumnSchema,
        target_row_id: RowId,
        target_schemas: Option<&HashMap<String, TableSchema>>,
    ) -> Option<String> {
        let ref_table = col.options.ref_table.as_deref()?;
        let row_map = self.tables.get(ref_table)?.get(&target_row_id)?;
        if let Some(display_col) = col.options.ref_display_col.as_deref()
            && let Some(val) = row_map.get(display_col)
        {
            let text = val.display_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
        if let Some(schemas) = target_schemas
            && let Some(schema) = schemas.get(ref_table)
            && let Some(primary) = schema.primary_column()
            && let Some(val) = row_map.get(&primary.name)
        {
            let text = val.display_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
        for key in ["name", "title", "label", "sku"] {
            if let Some(val) = row_map.get(key) {
                let text = val.display_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        Some(format!("#{target_row_id}"))
    }
}

struct EvalBatchRequest {
    schema: TableSchema,
    plan: FormulaPlan,
    /// Raw rows indexed by RowId
    rows: HashMap<RowId, HashMap<String, CellValue>>,
    /// Existing computed values (used for incremental recalcs)
    existing_computed: HashMap<(RowId, ColId), CellValue>,
    /// Parent pointer for each row
    parents: HashMap<RowId, Option<RowId>>,
    /// Direct children for each row
    children_by_parent: HashMap<RowId, Vec<RowId>>,
    /// Rows to evaluate in bottom-up (post-order) sequence
    eval_row_order: Vec<RowId>,
    refs: Arc<RefTableIndex>,
    cell_timeout_ms: u64,
    batch_timeout_ms: u64,
    reply: mpsc::Sender<Result<HashMap<(RowId, ColId), CellValue>>>,
}

struct SyntaxCheckRequest {
    expr: String,
    reply: mpsc::Sender<std::result::Result<(), String>>,
}

type ComputedMap = HashMap<(RowId, ColId), CellValue>;
type EvalBatchReply = mpsc::Sender<Result<ComputedMap>>;

enum WorkerJob {
    EvalBatch(Box<EvalBatchRequest>),
    CheckSyntax(SyntaxCheckRequest),
}

/// Dedicated single-thread QuickJS worker wrapped behind a cheap-to-clone handle.
#[derive(Clone)]
pub struct FormulaEngine {
    tx: SyncSender<WorkerJob>,
    cell_timeout_ms: u64,
    batch_timeout_ms: u64,
}

impl Default for FormulaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FormulaEngine {
    pub fn new() -> Self {
        Self::with_timeouts(DEFAULT_CELL_TIMEOUT_MS, DEFAULT_BATCH_TIMEOUT_MS)
    }

    pub fn with_timeouts(cell_timeout_ms: u64, batch_timeout_ms: u64) -> Self {
        let (tx, rx) = mpsc::sync_channel::<WorkerJob>(64);
        thread::Builder::new()
            .name("teabloom-quickjs".to_string())
            .spawn(move || run_quickjs_worker(rx))
            .expect("failed to spawn QuickJS formula worker thread");
        Self {
            tx,
            cell_timeout_ms,
            batch_timeout_ms,
        }
    }

    /// Check JS syntax of a formula expression without running it.
    pub fn check_syntax(&self, expr: &str) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::CheckSyntax(SyntaxCheckRequest {
                expr: expr.to_string(),
                reply: reply_tx,
            }))
            .map_err(|_| CoreError::FormulaError {
                column: "<syntax>".to_string(),
                detail: "QuickJS worker thread terminated".to_string(),
            })?;
        match reply_rx.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(CoreError::FormulaError {
                column: "<syntax>".to_string(),
                detail: msg,
            }),
            Err(_) => Err(CoreError::FormulaError {
                column: "<syntax>".to_string(),
                detail: "QuickJS worker failed to respond".to_string(),
            }),
        }
    }

    /// Evaluate all formula columns across the entire snapshot.
    /// Zero-cost short-circuit when the table has no formula columns.
    pub fn evaluate_snapshot(
        &self,
        snapshot: &mut TableSnapshot,
        refs: &RefTableIndex,
    ) -> Result<()> {
        if !snapshot.schema.has_formula_columns() {
            snapshot.computed.clear();
            return Ok(());
        }
        let plan = FormulaPlan::build(&snapshot.schema)?;
        if plan.ordered.is_empty() {
            snapshot.computed.clear();
            return Ok(());
        }

        let eval_order = snapshot.post_order_row_ids();
        let computed = self.run_eval_job(snapshot, plan, eval_order, HashMap::new(), refs)?;
        snapshot.computed = computed;
        // Re-apply sort/filter if sorting or filtering touches formula values.
        if snapshot
            .sort
            .as_ref()
            .and_then(|s| snapshot.schema.column_by_name(&s.column_name))
            .is_some_and(|c| c.is_formula)
            || !snapshot.filter_query.trim().is_empty()
        {
            snapshot.rebuild_index();
        }
        Ok(())
    }

    /// Incrementally recompute formula values for `changed_row_ids` and their ancestor chains
    /// (`O(depth)` for tree-aggregating formulas).
    pub fn recompute_incremental(
        &self,
        snapshot: &mut TableSnapshot,
        changed_row_ids: &[RowId],
        refs: &RefTableIndex,
    ) -> Result<()> {
        if !snapshot.schema.has_formula_columns() || changed_row_ids.is_empty() {
            return Ok(());
        }
        let plan = FormulaPlan::build(&snapshot.schema)?;
        if plan.ordered.is_empty() {
            return Ok(());
        }

        // Collect target rows + all ancestors so bottom-up tree rollups stay consistent.
        let mut dirty_set: HashSet<RowId> = HashSet::new();
        for &rid in changed_row_ids {
            if snapshot.rows.contains_key(&rid) {
                dirty_set.insert(rid);
                for anc in snapshot.ancestor_chain(rid) {
                    dirty_set.insert(anc);
                }
            }
        }
        if dirty_set.is_empty() {
            return Ok(());
        }

        // Filter post-order sequence to only dirty rows (guarantees children before ancestors).
        let eval_order: Vec<RowId> = snapshot
            .post_order_row_ids()
            .into_iter()
            .filter(|id| dirty_set.contains(id))
            .collect();

        let patch = self.run_eval_job(
            snapshot,
            plan,
            eval_order,
            snapshot.computed.clone(),
            refs,
        )?;
        for (k, v) in patch {
            snapshot.computed.insert(k, v);
        }

        if snapshot
            .sort
            .as_ref()
            .and_then(|s| snapshot.schema.column_by_name(&s.column_name))
            .is_some_and(|c| c.is_formula)
            || !snapshot.filter_query.trim().is_empty()
        {
            snapshot.rebuild_index();
        }
        Ok(())
    }

    /// Validate syntax, check DAG acyclicity, and dry-run a candidate formula column on sample rows.
    pub fn validate_and_dry_run(
        &self,
        schema: &TableSchema,
        candidate: &ColumnSchema,
        snapshot: &TableSnapshot,
        refs: &RefTableIndex,
        sample_limit: usize,
    ) -> Result<Vec<(RowId, CellValue)>> {
        let expr = candidate
            .formula_expr
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();
        if expr.is_empty() {
            return Err(CoreError::FormulaError {
                column: candidate.name.clone(),
                detail: "formula_expr cannot be empty".to_string(),
            });
        }

        self.check_syntax(&expr)?;

        let mut test_schema = schema.clone();
        if let Some(existing) = test_schema
            .columns
            .iter_mut()
            .find(|c| c.name == candidate.name)
        {
            *existing = candidate.clone();
        } else {
            test_schema.columns.push(candidate.clone());
        }

        // Verify DAG has no cycles.
        let _plan = FormulaPlan::build(&test_schema)?;

        // Dry-run on a copy of the snapshot (or subset if huge).
        let mut dry_snap = snapshot.clone();
        dry_snap.schema = test_schema;
        self.evaluate_snapshot(&mut dry_snap, refs)?;

        let mut samples = Vec::new();
        for vr in dry_snap.tree.visible_rows.iter().take(sample_limit) {
            let val = dry_snap
                .computed
                .get(&(vr.row_id, candidate.id))
                .cloned()
                .unwrap_or(CellValue::Null);
            samples.push((vr.row_id, val));
        }
        Ok(samples)
    }

    fn run_eval_job(
        &self,
        snapshot: &TableSnapshot,
        plan: FormulaPlan,
        eval_row_order: Vec<RowId>,
        existing_computed: HashMap<(RowId, ColId), CellValue>,
        refs: &RefTableIndex,
    ) -> Result<HashMap<(RowId, ColId), CellValue>> {
        let mut rows = HashMap::with_capacity(snapshot.rows.len());
        let mut parents = HashMap::with_capacity(snapshot.rows.len());
        for (&id, row) in &snapshot.rows {
            let mut vals = HashMap::with_capacity(row.values.len() + 1);
            vals.insert("id".to_string(), CellValue::Integer(id));
            for (k, v) in &row.values {
                vals.insert(k.clone(), v.clone());
            }
            rows.insert(id, vals);
            parents.insert(id, row.parent_id);
        }

        let mut children_by_parent: HashMap<RowId, Vec<RowId>> = HashMap::new();
        for (&parent_opt, kids) in &snapshot.tree.children_by_parent {
            if let Some(pid) = parent_opt {
                children_by_parent.insert(pid, kids.clone());
            }
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::EvalBatch(Box::new(EvalBatchRequest {
                schema: snapshot.schema.clone(),
                plan,
                rows,
                existing_computed,
                parents,
                children_by_parent,
                eval_row_order,
                refs: Arc::new(refs.clone()),
                cell_timeout_ms: self.cell_timeout_ms,
                batch_timeout_ms: self.batch_timeout_ms,
                reply: reply_tx,
            })))
            .map_err(|_| CoreError::FormulaError {
                column: "<worker>".to_string(),
                detail: "QuickJS worker thread terminated".to_string(),
            })?;

        reply_rx.recv().map_err(|_| CoreError::FormulaError {
            column: "<worker>".to_string(),
            detail: "QuickJS worker failed to return evaluation results".to_string(),
        })?
    }
}

struct WorkerState {
    epoch: Instant,
    deadline_ms: Arc<AtomicU64>,
    runtime: Runtime,
    context: JsContext,
}

impl WorkerState {
    fn new(epoch: Instant, deadline_ms: Arc<AtomicU64>) -> Self {
        let runtime = Runtime::new().expect("failed to initialize QuickJS Runtime");
        runtime.set_max_stack_size(QUICKJS_STACK_LIMIT_BYTES);
        runtime.set_memory_limit(QUICKJS_MEMORY_LIMIT_BYTES);

        let dl = deadline_ms.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let limit = dl.load(AtomicOrdering::Relaxed);
            if limit == 0 {
                return false;
            }
            let now = epoch.elapsed().as_millis() as u64;
            now >= limit
        })));

        let context = JsContext::full(&runtime).expect("failed to initialize QuickJS Context");
        context.with(|ctx| {
            ctx.eval::<(), _>(HELPER_PRELUDE)
                .expect("failed to install Teabloom QuickJS helper prelude");
        });

        Self {
            epoch,
            deadline_ms,
            runtime,
            context,
        }
    }

    fn reset(&mut self) {
        self.deadline_ms.store(0, AtomicOrdering::Relaxed);
        *self = Self::new(self.epoch, self.deadline_ms.clone());
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
}

fn run_quickjs_worker(rx: mpsc::Receiver<WorkerJob>) {
    let epoch = Instant::now();
    let deadline_ms = Arc::new(AtomicU64::new(0));
    let mut state = WorkerState::new(epoch, deadline_ms);

    while let Ok(job) = rx.recv() {
        match job {
            WorkerJob::CheckSyntax(req) => {
                let res = check_syntax_in_worker(&mut state, &req.expr);
                let _ = req.reply.send(res);
            }
            WorkerJob::EvalBatch(req) => {
                let res = eval_batch_in_worker(&mut state, *req);
                let _ = res.1.send(res.0);
            }
        }
    }
}

fn check_syntax_in_worker(state: &mut WorkerState, expr: &str) -> std::result::Result<(), String> {
    state.deadline_ms.store(0, AtomicOrdering::Relaxed);
    let result = state.context.with(|ctx| {
        let compile_fn: Function = ctx
            .globals()
            .get("__teabloom_compile")
            .map_err(|e| e.to_string())?;
        compile_fn
            .call::<_, JsValue>((expr,))
            .catch(&ctx)
            .map(|_| ())
            .map_err(|e| format_caught_error(&e))
    });
    if result.is_err() {
        state.runtime.run_gc();
    }
    result
}

fn eval_batch_in_worker(
    state: &mut WorkerState,
    req: EvalBatchRequest,
) -> (Result<ComputedMap>, EvalBatchReply) {
    let EvalBatchRequest {
        schema,
        plan,
        rows,
        existing_computed,
        parents,
        children_by_parent,
        eval_row_order,
        refs,
        cell_timeout_ms,
        batch_timeout_ms,
        reply,
    } = req;

    let mut computed = existing_computed;
    let mut updated_entries: HashMap<(RowId, ColId), CellValue> =
        HashMap::with_capacity(eval_row_order.len() * plan.ordered.len());
    let batch_start = Instant::now();
    let mut needs_runtime_reset = false;

    let col_id_by_name: HashMap<&str, ColId> = schema
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.id))
        .collect();
    let ref_columns: Vec<&ColumnSchema> = schema
        .columns
        .iter()
        .filter(|c| c.col_type == ColType::Reference)
        .collect();

    for col_plan in &plan.ordered {
        if needs_runtime_reset {
            state.reset();
            needs_runtime_reset = false;
        }

        // Compile this formula column once for the whole batch.
        let compile_res: std::result::Result<(), FormulaError> = state.context.with(|ctx| {
            state.deadline_ms.store(0, AtomicOrdering::Relaxed);
            let compile_fn: Function = ctx
                .globals()
                .get("__teabloom_compile")
                .map_err(|e| FormulaError::Runtime(e.to_string()))?;
            let compiled = compile_fn
                .call::<_, Function>((col_plan.expr.as_str(),))
                .catch(&ctx)
                .map_err(|e| FormulaError::Syntax(format_caught_error(&e)))?;
            ctx.globals()
                .set("__teabloom_curr_fn", compiled)
                .map_err(|e| FormulaError::Runtime(e.to_string()))?;
            Ok(())
        });

        if let Err(err) = compile_res {
            for &rid in &eval_row_order {
                let val = CellValue::Error(err.clone());
                computed.insert((rid, col_plan.col_id), val.clone());
                updated_entries.insert((rid, col_plan.col_id), val);
            }
            continue;
        }

        for &row_id in &eval_row_order {
            if batch_start.elapsed() > Duration::from_millis(batch_timeout_ms) {
                let val = CellValue::Error(FormulaError::Timeout);
                computed.insert((row_id, col_plan.col_id), val.clone());
                updated_entries.insert((row_id, col_plan.col_id), val);
                continue;
            }

            if needs_runtime_reset {
                state.reset();
                needs_runtime_reset = false;
                let recompile = state.context.with(|ctx| {
                    let compile_fn: Function = ctx.globals().get("__teabloom_compile").ok()?;
                    let compiled = compile_fn
                        .call::<_, Function>((col_plan.expr.as_str(),))
                        .ok()?;
                    ctx.globals().set("__teabloom_curr_fn", compiled).ok()?;
                    Some(())
                });
                if recompile.is_none() {
                    let val = CellValue::Error(FormulaError::MemoryLimit);
                    computed.insert((row_id, col_plan.col_id), val.clone());
                    updated_entries.insert((row_id, col_plan.col_id), val);
                    continue;
                }
            }

            let eval_res = state.context.with(|ctx| -> std::result::Result<CellValue, (FormulaError, bool)> {
                state.deadline_ms.store(0, AtomicOrdering::Relaxed);

                let js_row = build_row_js_object(
                    &ctx,
                    row_id,
                    &rows,
                    &computed,
                    &schema,
                    None,
                )
                .map_err(|e| (FormulaError::Runtime(e), false))?;

                let js_children: JsValue = if col_plan.deps.uses_children {
                    let arr = rquickjs::Array::new(ctx.clone())
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    if let Some(kids) = children_by_parent.get(&row_id) {
                        for (idx, &cid) in kids.iter().enumerate() {
                            let child_obj = build_row_js_object(
                                &ctx,
                                cid,
                                &rows,
                                &computed,
                                &schema,
                                None,
                            )
                            .map_err(|e| (FormulaError::Runtime(e), false))?;
                            arr.set(idx, child_obj)
                                .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                        }
                    }
                    arr.into_value()
                } else {
                    rquickjs::Array::new(ctx.clone())
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                        .into_value()
                };

                let js_parent: JsValue = if col_plan.deps.uses_parent {
                    if let Some(Some(pid)) = parents.get(&row_id) {
                        build_row_js_object(
                            &ctx,
                            *pid,
                            &rows,
                            &computed,
                            &schema,
                            Some(&plan.tree_aggregating),
                        )
                        .map_err(|e| (FormulaError::Runtime(e), false))?
                        .into_value()
                    } else {
                        JsValue::new_null(ctx.clone())
                    }
                } else {
                    JsValue::new_null(ctx.clone())
                };

                let js_ref_fn: JsValue = if col_plan.deps.uses_ref {
                    let ref_map = Object::new(ctx.clone())
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    if let Some(row_vals) = rows.get(&row_id) {
                        for rcol in &ref_columns {
                            let target_obj: JsValue = if let Some(ref_table) =
                                rcol.options.ref_table.as_deref()
                                && let Some(target_id) =
                                    row_vals.get(&rcol.name).and_then(CellValue::as_row_id)
                                && let Some(target_row) =
                                    refs.tables.get(ref_table).and_then(|t| t.get(&target_id))
                            {
                                build_plain_map_js_object(&ctx, target_row)
                                    .map_err(|e| (FormulaError::Runtime(e), false))?
                                    .into_value()
                            } else {
                                JsValue::new_null(ctx.clone())
                            };
                            ref_map
                                .set(rcol.name.as_str(), target_obj)
                                .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                        }
                    }
                    let make_ref: Function = ctx
                        .globals()
                        .get("__teabloom_make_ref")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    make_ref
                        .call::<_, JsValue>((ref_map,))
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                } else {
                    let make_ref: Function = ctx
                        .globals()
                        .get("__teabloom_make_ref")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    make_ref
                        .call::<_, JsValue>((JsValue::new_null(ctx.clone()),))
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                };

                let func: Function = ctx
                    .globals()
                    .get("__teabloom_curr_fn")
                    .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;

                let deadline = state.now_ms().saturating_add(cell_timeout_ms).max(1);
                state.deadline_ms.store(deadline, AtomicOrdering::Relaxed);
                let call_result = func
                    .call::<_, JsValue>((js_row, js_children, js_parent, js_ref_fn))
                    .catch(&ctx);
                let timed_out = state.now_ms() >= deadline;
                state.deadline_ms.store(0, AtomicOrdering::Relaxed);

                match call_result {
                    Ok(val) => Ok(js_value_to_cell(val)),
                    Err(caught) => {
                        let msg = format_caught_error(&caught);
                        let lower = msg.to_lowercase();
                        if timed_out || lower.contains("interrupted") {
                            Err((FormulaError::Timeout, false))
                        } else if lower.contains("out of memory") {
                            Err((FormulaError::MemoryLimit, true))
                        } else {
                            Err((FormulaError::Runtime(msg), false))
                        }
                    }
                }
            });

            let cell = match eval_res {
                Ok(v) => v,
                Err((err, reset_needed)) => {
                    if reset_needed {
                        needs_runtime_reset = true;
                    }
                    CellValue::Error(err)
                }
            };
            let _ = col_id_by_name;
            computed.insert((row_id, col_plan.col_id), cell.clone());
            updated_entries.insert((row_id, col_plan.col_id), cell);
        }

        // Run GC periodically between formula columns to keep memory tight.
        state.deadline_ms.store(0, AtomicOrdering::Relaxed);
        state.runtime.run_gc();
    }

    (Ok(updated_entries), reply)
}

fn build_row_js_object<'js>(
    ctx: &Ctx<'js>,
    row_id: RowId,
    rows: &HashMap<RowId, HashMap<String, CellValue>>,
    computed: &HashMap<(RowId, ColId), CellValue>,
    schema: &TableSchema,
    exclude_formula_names: Option<&HashSet<String>>,
) -> std::result::Result<Object<'js>, String> {
    let obj = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
    obj.set("id", row_id).map_err(|e| e.to_string())?;

    let raw_row = rows.get(&row_id);
    for col in &schema.columns {
        if col.is_formula {
            if let Some(excluded) = exclude_formula_names
                && excluded.contains(&col.name)
            {
                continue;
            }
            let val = computed
                .get(&(row_id, col.id))
                .unwrap_or(&CellValue::Null);
            let js_v = cell_to_js_value(ctx, val)?;
            obj.set(col.name.as_str(), js_v)
                .map_err(|e| e.to_string())?;
        } else {
            let val = raw_row
                .and_then(|r| r.get(&col.name))
                .unwrap_or(&CellValue::Null);
            let js_v = cell_to_js_value(ctx, val)?;
            obj.set(col.name.as_str(), js_v)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(obj)
}

fn build_plain_map_js_object<'js>(
    ctx: &Ctx<'js>,
    map: &HashMap<String, CellValue>,
) -> std::result::Result<Object<'js>, String> {
    let obj = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
    for (k, v) in map {
        let js_v = cell_to_js_value(ctx, v)?;
        obj.set(k.as_str(), js_v).map_err(|e| e.to_string())?;
    }
    Ok(obj)
}

fn cell_to_js_value<'js>(ctx: &Ctx<'js>, val: &CellValue) -> std::result::Result<JsValue<'js>, String> {
    match val {
        CellValue::Null | CellValue::Error(_) => Ok(JsValue::new_null(ctx.clone())),
        CellValue::Text(s) => rquickjs::String::from_str(ctx.clone(), s)
            .map(JsValue::from_string)
            .map_err(|e| e.to_string()),
        CellValue::Number(n) => Ok(JsValue::new_float(ctx.clone(), *n)),
        CellValue::Integer(i) => {
            if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 {
                Ok(JsValue::new_int(ctx.clone(), *i as i32))
            } else {
                Ok(JsValue::new_float(ctx.clone(), *i as f64))
            }
        }
        CellValue::Boolean(b) => Ok(JsValue::new_bool(ctx.clone(), *b)),
        CellValue::Date(d) => rquickjs::String::from_str(ctx.clone(), &d.format("%Y-%m-%d").to_string())
            .map(JsValue::from_string)
            .map_err(|e| e.to_string()),
        CellValue::MultiSelect(items) => {
            let arr = rquickjs::Array::new(ctx.clone()).map_err(|e| e.to_string())?;
            for (idx, item) in items.iter().enumerate() {
                arr.set(idx, item.as_str()).map_err(|e| e.to_string())?;
            }
            Ok(arr.into_value())
        }
    }
}

fn js_value_to_cell(val: JsValue<'_>) -> CellValue {
    if val.is_null() || val.is_undefined() {
        return CellValue::Null;
    }
    if let Some(b) = val.as_bool() {
        return CellValue::Boolean(b);
    }
    if let Some(i) = val.as_int() {
        return CellValue::Integer(i as i64);
    }
    if let Some(f) = val.as_float() {
        if !f.is_finite() {
            return CellValue::Error(FormulaError::Runtime(
                "formula returned NaN or Infinity".to_string(),
            ));
        }
        if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
            return CellValue::Integer(f as i64);
        }
        return CellValue::Number(f);
    }
    if let Some(s) = val.as_string() {
        return match s.to_string() {
            Ok(text) => CellValue::Text(text),
            Err(e) => CellValue::Error(FormulaError::Runtime(e.to_string())),
        };
    }
    if let Some(arr) = val.as_array() {
        let mut items = Vec::with_capacity(arr.len());
        for i in 0..arr.len() {
            if let Ok(elem) = arr.get::<JsValue>(i) {
                items.push(js_value_to_cell(elem).display_string());
            }
        }
        return CellValue::MultiSelect(items);
    }
    // Fallback: convert via JS String() / JSON
    if let Some(obj) = val.as_object() {
        return CellValue::Text(format!("[object {:?}]", obj.keys::<String>().count()));
    }
    CellValue::Null
}

fn format_caught_error(err: &CaughtError<'_>) -> String {
    match err {
        CaughtError::Error(e) => e.to_string(),
        CaughtError::Exception(ex) => ex.message().unwrap_or_else(|| format!("{ex:?}")),
        CaughtError::Value(v) => js_value_to_cell(v.clone()).display_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Utc;

    use super::*;
    use crate::model::{ColumnOptions, RowData};

    fn col(id: ColId, name: &str, col_type: ColType) -> ColumnSchema {
        ColumnSchema {
            id,
            table_id: 1,
            name: name.to_string(),
            display_name: name.to_string(),
            col_type,
            is_formula: false,
            formula_expr: None,
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 120.0,
            position: id as i32,
        }
    }

    fn formula_col(id: ColId, name: &str, expr: &str) -> ColumnSchema {
        ColumnSchema {
            id,
            table_id: 1,
            name: name.to_string(),
            display_name: name.to_string(),
            col_type: ColType::Formula,
            is_formula: true,
            formula_expr: Some(expr.to_string()),
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 120.0,
            position: id as i32,
        }
    }

    fn row(id: RowId, parent_id: Option<RowId>, vals: Vec<(&str, CellValue)>) -> RowData {
        let now = Utc::now();
        RowData {
            id,
            parent_id,
            sort_order: (id as f64) * 1000.0,
            row_version: 1,
            values: vals
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect::<BTreeMap<_, _>>(),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn inline_formula_and_bottom_up_tree_rollup() {
        let schema = TableSchema {
            id: 1,
            name: "inventory".to_string(),
            display_name: "Inventory".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "name", ColType::Text),
                col(2, "qty", ColType::Integer),
                col(3, "unit_price", ColType::Number),
                formula_col(4, "stock_value", "(row.qty ?? 0) * (row.unit_price ?? 0)"),
                formula_col(
                    5,
                    "total_qty",
                    "(row.qty ?? 0) + sum(children.map(c => c.total_qty))",
                ),
            ],
        };

        let rows = vec![
            row(1, None, vec![("name", CellValue::Text("Warehouse".into())), ("qty", CellValue::Integer(0)), ("unit_price", CellValue::Number(0.0))]),
            row(2, Some(1), vec![("name", CellValue::Text("Shelf A".into())), ("qty", CellValue::Integer(0)), ("unit_price", CellValue::Number(0.0))]),
            row(3, Some(2), vec![("name", CellValue::Text("Item 1".into())), ("qty", CellValue::Integer(10)), ("unit_price", CellValue::Number(2.5))]),
            row(4, Some(2), vec![("name", CellValue::Text("Item 2".into())), ("qty", CellValue::Integer(5)), ("unit_price", CellValue::Number(4.0))]),
        ];

        let mut snap = TableSnapshot::new(schema, rows);
        let engine = FormulaEngine::new();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();

        assert_eq!(snap.computed.get(&(3, 4)), Some(&CellValue::Integer(25)));
        assert_eq!(snap.computed.get(&(4, 4)), Some(&CellValue::Integer(20)));
        assert_eq!(snap.computed.get(&(3, 5)), Some(&CellValue::Integer(10)));
        assert_eq!(snap.computed.get(&(2, 5)), Some(&CellValue::Integer(15)));
        assert_eq!(snap.computed.get(&(1, 5)), Some(&CellValue::Integer(15)));

        // Test incremental ancestor recomputation when a leaf changes
        snap.rows
            .get_mut(&3)
            .unwrap()
            .values
            .insert("qty".to_string(), CellValue::Integer(20));
        engine
            .recompute_incremental(&mut snap, &[3], &RefTableIndex::default())
            .unwrap();
        assert_eq!(snap.computed.get(&(3, 4)), Some(&CellValue::Integer(50)));
        assert_eq!(snap.computed.get(&(2, 5)), Some(&CellValue::Integer(25)));
        assert_eq!(snap.computed.get(&(1, 5)), Some(&CellValue::Integer(25)));
    }

    #[test]
    fn todo_progress_rollup_matches_design_example() {
        let schema = TableSchema {
            id: 1,
            name: "todos".to_string(),
            display_name: "Todos".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "title", ColType::Text),
                col(2, "done", ColType::Boolean),
                formula_col(
                    3,
                    "progress",
                    "children.length === 0 ? (row.done ? 100 : 0) : Math.round(sum(children.map(c => c.progress)) / children.length)",
                ),
            ],
        };

        let rows = vec![
            row(1, None, vec![("title", CellValue::Text("Epic".into())), ("done", CellValue::Boolean(false))]),
            row(2, Some(1), vec![("title", CellValue::Text("Sub 1".into())), ("done", CellValue::Boolean(true))]),
            row(3, Some(1), vec![("title", CellValue::Text("Sub 2".into())), ("done", CellValue::Boolean(false))]),
        ];

        let mut snap = TableSnapshot::new(schema, rows);
        let engine = FormulaEngine::new();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();

        assert_eq!(snap.computed.get(&(2, 3)), Some(&CellValue::Integer(100)));
        assert_eq!(snap.computed.get(&(3, 3)), Some(&CellValue::Integer(0)));
        assert_eq!(snap.computed.get(&(1, 3)), Some(&CellValue::Integer(50)));
    }

    #[test]
    fn ref_cross_table_lookup_works() {
        let suppliers_schema = TableSchema {
            id: 2,
            name: "suppliers".to_string(),
            display_name: "Suppliers".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![col(1, "name", ColType::Text)],
        };
        let suppliers_snap = TableSnapshot::new(
            suppliers_schema,
            vec![row(10, None, vec![("name", CellValue::Text("DigiKey".into()))])],
        );

        let mut ref_col = col(2, "supplier_id", ColType::Reference);
        ref_col.options.ref_table = Some("suppliers".to_string());
        let inv_schema = TableSchema {
            id: 1,
            name: "inventory".to_string(),
            display_name: "Inventory".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "name", ColType::Text),
                ref_col,
                formula_col(3, "supplier_name", r#"ref("supplier_id")?.name ?? "未指定""#),
            ],
        };
        let mut inv_snap = TableSnapshot::new(
            inv_schema,
            vec![
                row(1, None, vec![("name", CellValue::Text("ESP32".into())), ("supplier_id", CellValue::Integer(10))]),
                row(2, None, vec![("name", CellValue::Text("Resistor".into())), ("supplier_id", CellValue::Null)]),
            ],
        );

        let mut snaps = HashMap::new();
        snaps.insert("suppliers".to_string(), suppliers_snap);
        let ref_index = RefTableIndex::from_snapshots(&snaps);

        let engine = FormulaEngine::new();
        engine.evaluate_snapshot(&mut inv_snap, &ref_index).unwrap();

        assert_eq!(
            inv_snap.computed.get(&(1, 3)),
            Some(&CellValue::Text("DigiKey".to_string()))
        );
        assert_eq!(
            inv_snap.computed.get(&(2, 3)),
            Some(&CellValue::Text("未指定".to_string()))
        );
    }

    #[test]
    fn dag_cycle_is_rejected() {
        let schema = TableSchema {
            id: 1,
            name: "t".to_string(),
            display_name: "T".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "x", ColType::Integer),
                formula_col(2, "a", "row.b + 1"),
                formula_col(3, "b", "row.a + 1"),
            ],
        };
        let err = FormulaPlan::build(&schema).unwrap_err();
        assert!(matches!(err, CoreError::FormulaCycle(_)));
    }

    #[test]
    fn infinite_loop_times_out_safely_within_budget() {
        let schema = TableSchema {
            id: 1,
            name: "t".to_string(),
            display_name: "T".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "x", ColType::Integer),
                formula_col(2, "loop_col", "while (true) {}"),
                formula_col(3, "ok_col", "row.x * 2"),
            ],
        };
        let mut snap = TableSnapshot::new(schema, vec![row(1, None, vec![("x", CellValue::Integer(21))])]);
        let engine = FormulaEngine::with_timeouts(50, 500);
        let start = Instant::now();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(
            snap.computed.get(&(1, 2)),
            Some(&CellValue::Error(FormulaError::Timeout))
        );
        // Subsequent formula evaluation still works cleanly after timeout!
        assert_eq!(snap.computed.get(&(1, 3)), Some(&CellValue::Integer(42)));
        assert!(elapsed < Duration::from_millis(400), "took {elapsed:?}");
    }
}
