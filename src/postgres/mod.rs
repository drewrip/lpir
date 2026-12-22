//! PostgreSQL adapter: converts `EXPLAIN (FORMAT JSON)` output, with or without `ANALYZE`
//! and `VERBOSE`, into a [`Plan`].
//!
//! # Input
//! The raw JSON value (e.g. from `psql -XAt -c "EXPLAIN (FORMAT JSON) …"`), with the
//! [`Version`] of PostgreSQL that produced it: 17.x or 18.x (validated against 17.12 and
//! 18.1). The version is never detected. `ANALYZE` is detected from `Actual Loops`,
//! `VERBOSE` from `Output`; with `COSTS OFF` estimates are `None`. Other options only show
//! up in [`SourceOperator::details`]. Only read-only `SELECT`s are supported.
//!
//! Every field has an unknown type ([`crate::schema::unknown_field`]), so plans always
//! fail [`crate::verify()`]'s schema checks.
//!
//! # Figures
//! - `actual_rows` = `round(Actual Rows × Actual Loops)`: total rows over all executions.
//!   Exact when `Actual Loops ≤ 1`, a rounded approximation otherwise; `Known(0)` for
//!   nodes never executed.
//! - `estimated_rows` = `Plan Rows`, except where it is per execution and doesn't
//!   describe the output: below `Gather`/`Gather Merge` (per worker), inside a correlated
//!   subquery, on input 1 of a dependent join, and in a recursive step (per iteration).
//!   There it is `None`; the figure stays in [`SourceOperator::stats`].
//!
//! # Operators
//! | PostgreSQL | IR |
//! |---|---|
//! | `Seq Scan`, `Index Scan`, `Index Only Scan`, `Tid Scan`, `Tid Range Scan`, `Foreign Scan` with `Relation Name` | `Scan{Table}`; index `Order By` (KNN) adds a `Sort` |
//! | `Bitmap Heap Scan` + its bitmap subtree | `Scan{Table}` (collapse) |
//! | `Sample Scan` | `Sample` over `Scan` (a `Filter` above the `Sample`) |
//! | `Function Scan` | `Scan{Function}`, or `Scan{RowsFrom}` for several functions |
//! | `Table Function Scan` | `Scan{Function}` |
//! | `Values Scan`, `Result` without children | `Values` |
//! | `Result` with a child | `Projection` or elided; `One-Time Filter`/`Filter` → `Filter` |
//! | `ProjectSet` | `Unnest` (all `unnest(…)`) or `TableFunction` (one function) |
//! | `Subquery Scan`, `CTE Scan`, `WorkTable Scan` | alias scan (see below) |
//! | `Nested Loop`, `Hash Join`, `Merge Join` | `Join`, dependent if parameterized |
//! | `Hash`, `Materialize`, `Memoize`, `Gather`, `Gather Merge` | elided |
//! | `Sort`, `Incremental Sort` | `Sort` |
//! | `Aggregate`, `Group` | `Aggregate`; `Finalize` + `Partial`s collapse into one |
//! | `WindowAgg` | `Window`; `Run Condition` → `Filter` above |
//! | `Unique` | `Distinct{on: None}` |
//! | `Limit` | `Limit` (count and offset aren't printed) |
//! | `Append` | `Union{all: true}` |
//! | `Merge Append` | `Sort` over `Union{all: true}` |
//! | `SetOp` | `Intersect` / `Except` (17: collapses the `Append` below) |
//! | `Recursive Union` | `RecursiveUnion{mode: None}` under the CTE's `Cte` |
//!
//! `ModifyTable`, `LockRows`, `Custom Scan`, `Named Tuplestore Scan`, a `Foreign Scan`
//! without `Relation Name` and anything else are [`Error::UnsupportedOperator`].
//!
//! # Rewrites
//! - **Projections (VERBOSE).** A scan's schema is the distinct columns its `Output`
//!   references; a join's is left ++ right; an aggregate's groups ++ aggregates; a
//!   window's input ++ window expressions. If `Output` differs, a synthesized `Projection`
//!   gets the reported figures and the node below the same by exact derivation.
//!   Non-projecting nodes must report their child's `Output`.
//! - **Aggregates.** `group_by` is `Group Key`, or the distinct keys of `Grouping Sets`
//!   with [`Grouping::Sets`] indexing them. `aggregates` are the `Output` items that
//!   aren't group keys (`None` without VERBOSE). HAVING becomes `Projection` over `Filter`
//!   over the `Aggregate`, with the predicate as an extra aggregate column; the
//!   `Aggregate` gets `Rows + Rows Removed by Filter`. A `Finalize` aggregate and its
//!   `Partial`s (through `Gather`, `Gather Merge`, `Sort`, `Incremental Sort`) collapse
//!   into one `Aggregate` over the partial's input, or over a `Union{all: true}` of the
//!   partials' inputs for an `Append` of partials (partitionwise); that `Union` takes the
//!   sum of its inputs, the `Append`'s figures count partial groups.
//! - **Dependent joins.** A `Nested Loop` whose inner side references the outer side
//!   becomes `Join{correlation: Some(id)}`; the references become
//!   [`Expr::OuterColumn`] where PostgreSQL put them. The scope of a reference is found by
//!   its alias, which is unique within the plan.
//! - **Subplans.** A `SubPlan`/`InitPlan` becomes a [`SubqueryInput`] of the node that
//!   evaluates it (the lowest node where its reference doesn't bind to an input column).
//!   Correlated `SubPlan`s get a correlation; one evaluated by several nodes is wrapped in
//!   a synthesized `Cte`. Without VERBOSE, a subplan used only in an unprinted select list
//!   is attached to the node PostgreSQL attaches it to.
//! - **CTEs.** An `InitPlan` named `CTE c` becomes `Cte{name}` over its plan, with a
//!   `CTE` source (the InitPlan has no node of its own) and its plan's figures; `CTE
//!   Scan`s read it. A recursive CTE's `Recursive Union` (base, step) becomes a `RecursiveUnion`;
//!   `WorkTable Scan`s read a synthesized `WorkTable` leaf.
//! - **Set operations.** `SetOp` becomes `Intersect`/`Except`. In 17 it reads an `Append`
//!   of `Subquery Scan`s that add a trailing constant flag column, which is dropped.
//! - **Alias scans** (`Subquery Scan`, `CTE Scan`, `WorkTable Scan`) introduce a new alias
//!   whose columns aren't mapped to input columns. With VERBOSE they become, top-down: a
//!   `Projection` (if `Output` isn't the rename's columns), a `Filter` (if any), and a
//!   primary rename `Projection` of `UnresolvedColumn("x.col")` items over the input.
//!   Without VERBOSE the scan is elided into its input, with any `Filter` mapped above.
//!
//! # Binding
//! Each field remembers its parsed `Output` item. A maximal subexpression equal to exactly
//! one input field becomes `Column(i)`; a column of an enclosing scope becomes
//! `OuterColumn`; anything else stays `UnresolvedColumn`. Join conditions bind each
//! operand to its side (mirrored if reversed) or go to `filter`. Unqualified names belong
//! to the scan for scan predicates, else to the plan's only relation. A qualifier that
//! names no relation of the plan (a partitioned table above its partitions) is never an
//! outer reference; it binds to an `Append` output field only if every member's field is
//! a bare column of that name and exactly one field matches.
//!
//! # Known quirks
//! - `Limit` counts and offsets aren't printed.
//! - Ordering implied by an index scan isn't represented.
//! - `actual_rows` is rounded when `Actual Loops > 1`, so [`crate::verify()`] skips row
//!   checks on such figures; rescanned nodes count rows over all executions.
//! - A `Sort`, `Incremental Sort` or `WindowAgg` (without `Run Condition`) reports the rows
//!   its consumer pulled (a `Limit` stops early) or re-read (rescans), not its output: it
//!   takes its input's actual rows, and the reported ones stay in `SourceOperator::stats`.
//!   So does a `Merge Append`'s.
//! - CTEs are evaluated lazily, so a `Cte`'s figures can be partial.
//! - Without VERBOSE there are no schemas, projections, aggregate or window expressions,
//!   and outer references stay `UnresolvedColumn` (correlations are still found).
//! - Alias scan renames stay unresolved, and so do a semi join's `Output` columns of its
//!   first inner match.
//! - 17 window expressions (`OVER (?)`) are `Opaque`; so are 18 windows with a frame
//!   clause unless the function ignores frames.
//! - `Distinct` keys aren't reported.
//! - `ROWS FROM` doesn't say which column comes from which function or whether `WITH
//!   ORDINALITY` is used; without VERBOSE the functions aren't named
//!   (`RowsFrom([])`), even for a single function.
//! - `ProjectSet` functions are recognized syntactically: every top-level call in its
//!   `Output` is taken to be set-returning.

mod expr;
mod format;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use arrow_schema::SchemaRef;
use serde_json::Value;

use self::expr::{
    Ctx, Ref, WindowDef, call_name, conjuncts, parse as parse_text, parse_sort, parse_window, refs,
    split_column, split_conjuncts, split_top_level,
};
use self::format::{FormatSpec, RawNode, format_error};
use crate::expr::{BinaryOp, Expr, Literal, SortExpr};
use crate::lower::{known, lower_stats, schema_of, sum, unknown};
use crate::plan::{
    CorrelationId, Grouping, JoinCondition, JoinType, NodeId, Operator, Origin, Plan, PlanNode,
    RecursionId, Rows, ScanSource, SourceOperator, Stats, SubqueryInput,
};

/// A supported PostgreSQL major version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Version {
    /// PostgreSQL 17.x (validated against 17.12).
    V17,
    /// PostgreSQL 18.x (validated against 18.1).
    V18,
}

impl Version {
    /// Every supported version, oldest first.
    pub const ALL: &[Version] = &[Version::V17, Version::V18];

    /// The release the adapter was validated against, e.g. `"18.1"`.
    pub fn validated_against(self) -> &'static str {
        match self {
            Version::V17 => "17.12",
            Version::V18 => "18.1",
        }
    }

    fn major(self) -> &'static str {
        match self {
            Version::V17 => "17",
            Version::V18 => "18",
        }
    }

    fn spec(self) -> &'static FormatSpec {
        match self {
            Version::V17 => &format::PG_17,
            Version::V18 => &format::PG_18,
        }
    }
}

/// `major[.minor]` with an optional leading `v`: `"17"`, `"17.6"`, `"v18"` and `"18.1"`.
/// Anything else is [`Error::UnsupportedVersion`].
impl FromStr for Version {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let release = s.strip_prefix('v').unwrap_or(s);
        let minor = |m: &str| !m.is_empty() && m.bytes().all(|b| b.is_ascii_digit());
        Version::ALL
            .iter()
            .copied()
            .find(|v| match release.strip_prefix(v.major()) {
                Some("") => true,
                Some(rest) => rest.strip_prefix('.').is_some_and(minor),
                None => false,
            })
            .ok_or_else(|| Error::UnsupportedVersion(s.to_string()))
    }
}

/// The major version, e.g. `"18"`; parses back with [`FromStr`].
impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.major())
    }
}

/// PostgreSQL adapter errors. `path` is a JSON-pointer-style location in the input.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Unexpected shape for the version, missing keys, unknown join types, or unmatched
    /// subplan, CTE or scope references.
    #[error("unexpected plan format at {path:?}: {message}")]
    Format { path: String, message: String },
    /// `name` is the `Node Type`, qualified where that alone isn't the reason.
    #[error("unsupported operator {name} at {path:?}")]
    UnsupportedOperator { path: String, name: String },
    /// A version string [`Version`] doesn't accept.
    #[error("unsupported PostgreSQL version {0:?}")]
    UnsupportedVersion(String),
}

/// Parses `EXPLAIN (FORMAT JSON)` output of the given version.
pub fn parse(json: &str, version: Version) -> Result<Plan, Error> {
    let raw = format::read(json)?;
    let mut lowerer = Lowerer::new(&raw.root, version.spec(), raw.verbose)?;
    let root = lowerer.lower(&raw.root)?;
    lowerer.finish(root.id)
}

/// An output field: its name (the engine text) and parsed expression.
#[derive(Clone)]
struct Fld {
    name: String,
    expr: Expr,
    /// For an `Append` output: the column name every member has at this position.
    appendrel: Option<String>,
}

impl Fld {
    fn new(name: String, expr: Expr) -> Self {
        Fld {
            name,
            expr,
            appendrel: None,
        }
    }
}

/// A lowered subtree.
#[derive(Clone)]
struct Out {
    id: NodeId,
    /// `None` = unknown (without VERBOSE).
    fields: Option<Vec<Fld>>,
    /// Relation aliases whose columns this output carries.
    aliases: Vec<String>,
}

/// A correlation scope being lowered.
struct Frame {
    aliases: Vec<String>,
    fields: Option<Vec<Fld>>,
    id: u32,
    used: bool,
}

/// The context of one node's expressions.
struct Eval<'a> {
    fields: Option<&'a [Fld]>,
    aliases: &'a [String],
    qualifier: Option<String>,
    windows: Option<&'a HashMap<String, WindowDef>>,
    /// Global indices of the subplans evaluated here; the slot is the position.
    subs: Vec<usize>,
    path: &'a str,
}

struct SubplanState<'r> {
    raw: &'r RawNode,
    /// The node PostgreSQL attaches it to.
    parent: &'r RawNode,
    lowered: Option<(NodeId, Option<CorrelationId>)>,
    /// (owner, slot) of every evaluation.
    uses: Vec<(NodeId, usize)>,
}

struct CteState<'r> {
    raw: &'r RawNode,
    lowered: Option<NodeId>,
    readers: usize,
}

struct Recursion {
    id: RecursionId,
    schema: Option<SchemaRef>,
    readers: usize,
}

struct Lowerer<'r> {
    spec: &'static FormatSpec,
    verbose: bool,
    nodes: Vec<PlanNode>,
    /// The plan's only relation alias, if there is exactly one.
    default_qualifier: Option<String>,
    /// Every relation alias in the plan.
    aliases: HashSet<String>,
    subplan_ids: HashMap<String, usize>,
    subplans: Vec<SubplanState<'r>>,
    /// Subplan names referenced by some printed expression.
    printed: HashSet<String>,
    ctes: HashMap<String, CteState<'r>>,
    recursions: HashMap<String, Recursion>,
    frames: Vec<Frame>,
    next_correlation: u32,
    next_recursion: u32,
}

const TABLE_SCANS: [&str; 7] = [
    "Seq Scan",
    "Index Scan",
    "Index Only Scan",
    "Tid Scan",
    "Tid Range Scan",
    "Bitmap Heap Scan",
    "Sample Scan",
];
const SCAN_CONDITIONS: [&str; 4] = ["Index Cond", "Recheck Cond", "TID Cond", "Filter"];
const ELIDED: [&str; 5] = ["Hash", "Materialize", "Memoize", "Gather", "Gather Merge"];
const ABSORBED: [&str; 4] = ["Gather", "Gather Merge", "Sort", "Incremental Sort"];

fn key_path(raw: &RawNode, key: &str) -> String {
    format!("{}/{key}", raw.path)
}

/// A string field.
fn text<'a>(raw: &'a RawNode, key: &str) -> Result<Option<&'a str>, Error> {
    match raw.fields.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format_error(&key_path(raw, key), "expected a string")),
    }
}

fn required<'a>(raw: &'a RawNode, key: &str) -> Result<&'a str, Error> {
    text(raw, key)?.ok_or_else(|| format_error(&key_path(raw, key), "missing key"))
}

/// `Schema.Relation Name`, or just `Relation Name` without a schema; `None` without a
/// relation.
fn table_name(raw: &RawNode) -> Result<Option<String>, Error> {
    let Some(table) = text(raw, "Relation Name")? else {
        return Ok(None);
    };
    Ok(Some(match text(raw, "Schema")? {
        Some(schema) => format!("{schema}.{table}"),
        None => table.to_string(),
    }))
}

/// A string or a list of strings.
fn list(raw: &RawNode, key: &str) -> Result<Option<Vec<String>>, Error> {
    strings(raw.fields.get(key)).map_err(|()| format_error(&key_path(raw, key), "expected strings"))
}

fn strings(value: Option<&Value>) -> Result<Option<Vec<String>>, ()> {
    match value {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(vec![s.clone()])),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or(()))
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err(()),
    }
}

/// The engine's own figures for `raw`.
fn reported(raw: &RawNode) -> Stats {
    Stats {
        estimated_rows: raw.estimated_rows.map(Rows::Known),
        actual_rows: raw.actual_rows.map(Rows::Known),
    }
}

/// The figures of `raw`'s input before its `Filter`: `Rows + Rows Removed by Filter`
/// under ANALYZE, an `Unknown` estimate.
fn before_filter(raw: &RawNode) -> Stats {
    let removed = raw
        .fields
        .get("Rows Removed by Filter")
        .and_then(Value::as_f64)
        .zip(raw.fields.get("Actual Loops").and_then(Value::as_u64))
        .map(|(r, loops)| (r * loops as f64).round() as u64);
    Stats {
        estimated_rows: raw.estimated_rows.map(|_| Rows::Unknown),
        actual_rows: raw.actual_rows.map(|a| match removed {
            Some(r) => Rows::Known(a.saturating_add(r)),
            None => Rows::Unknown,
        }),
    }
}

fn source(raw: &RawNode, elided: bool) -> SourceOperator {
    SourceOperator {
        name: raw.node_type.clone(),
        details: raw.fields.clone(),
        stats: reported(raw),
        elided,
    }
}

fn engine(sources: Vec<SourceOperator>, expanded: bool) -> Origin {
    Origin::Engine { sources, expanded }
}

fn mapped(raw: &RawNode) -> Origin {
    engine(vec![source(raw, false)], false)
}

fn synthesized(raw: &RawNode) -> Origin {
    Origin::Synthesized {
        expanded_from: raw.node_type.clone(),
    }
}

fn unsupported(raw: &RawNode, name: impl Into<String>) -> Error {
    Error::UnsupportedOperator {
        path: raw.path.clone(),
        name: name.into(),
    }
}

fn names(fields: &Option<Vec<Fld>>) -> Option<Vec<String>> {
    fields
        .as_ref()
        .map(|f| f.iter().map(|f| f.name.clone()).collect())
}

fn concat_fields(outs: &[&Out]) -> Option<Vec<Fld>> {
    let mut all = Vec::new();
    for o in outs {
        all.extend(o.fields.clone()?);
    }
    Some(all)
}

fn concat_aliases(outs: &[&Out]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for o in outs {
        for a in &o.aliases {
            if !all.contains(a) {
                all.push(a.clone());
            }
        }
    }
    all
}

/// Whether bound items are exactly `Column(0..n)`.
fn identity(items: &[Expr], n: usize) -> bool {
    items.len() == n && items.iter().enumerate().all(|(i, e)| *e == Expr::Column(i))
}

fn mirror(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        op => op,
    }
}

/// Column qualifiers referenced by `e`, including inside `Opaque` text, and whether it
/// references a subquery.
fn qualifiers(e: &Expr) -> (Vec<String>, bool) {
    let mut quals = Vec::new();
    let mut subquery = false;
    e.walk(&mut |e| match e {
        Expr::UnresolvedColumn(text) => {
            if let Some((Some(q), _)) = split_column(text) {
                quals.push(q);
            }
        }
        Expr::Opaque(text) => {
            for r in refs(text) {
                match r {
                    Ref::Column(q, _) => quals.push(q),
                    Ref::Subplan(_) => subquery = true,
                }
            }
        }
        Expr::Subquery { .. }
        | Expr::Exists { .. }
        | Expr::Quantified { .. }
        | Expr::ArraySubquery { .. } => subquery = true,
        _ => {}
    });
    (quals, subquery)
}

impl<'r> Lowerer<'r> {
    fn new(root: &'r RawNode, spec: &'static FormatSpec, verbose: bool) -> Result<Self, Error> {
        let mut l = Lowerer {
            spec,
            verbose,
            nodes: Vec::new(),
            default_qualifier: None,
            aliases: HashSet::new(),
            subplan_ids: HashMap::new(),
            subplans: Vec::new(),
            printed: HashSet::new(),
            ctes: HashMap::new(),
            recursions: HashMap::new(),
            frames: Vec::new(),
            next_correlation: 1,
            next_recursion: 1,
        };
        l.collect(root)?;
        if l.aliases.len() == 1 {
            l.default_qualifier = l.aliases.iter().next().cloned();
        }
        Ok(l)
    }

    /// Collects aliases, subplans, CTEs and printed subplan references.
    fn collect(&mut self, raw: &'r RawNode) -> Result<(), Error> {
        if let Some(alias) = text(raw, "Alias")? {
            self.aliases.insert(alias.to_string());
        }
        for (key, value) in &raw.fields {
            if key == "Subplan Name" {
                continue;
            }
            let texts = match value {
                Value::String(s) => vec![s.as_str()],
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            for t in texts {
                for r in refs(t) {
                    if let Ref::Subplan(name) = r {
                        self.printed.insert(name);
                    }
                }
            }
        }
        for sub in &raw.subplans {
            let duplicate = match sub.name.strip_prefix("CTE ") {
                Some(name) => self
                    .ctes
                    .insert(
                        name.to_string(),
                        CteState {
                            raw: &sub.node,
                            lowered: None,
                            readers: 0,
                        },
                    )
                    .is_some(),
                None => {
                    let index = self.subplans.len();
                    self.subplans.push(SubplanState {
                        raw: &sub.node,
                        parent: raw,
                        lowered: None,
                        uses: Vec::new(),
                    });
                    self.subplan_ids.insert(sub.name.clone(), index).is_some()
                }
            };
            if duplicate {
                return Err(format_error(
                    &sub.node.path,
                    format!("duplicate subplan {}", sub.name),
                ));
            }
            self.collect(&sub.node)?;
        }
        for input in &raw.inputs {
            self.collect(input)?;
        }
        Ok(())
    }

    fn push(
        &mut self,
        op: Operator,
        inputs: Vec<NodeId>,
        schema: Option<SchemaRef>,
        stats: Stats,
        origin: Origin,
    ) -> NodeId {
        self.nodes.push(PlanNode {
            op,
            inputs,
            subqueries: Vec::new(),
            schema,
            stats,
            origin,
        });
        NodeId(self.nodes.len() - 1)
    }

    /// Pushes a node evaluating the subplans `subs` against the row `eval` (fields,
    /// aliases).
    #[allow(clippy::too_many_arguments)]
    fn push_eval(
        &mut self,
        subs: &[usize],
        eval: (Option<&[Fld]>, &[String]),
        op: Operator,
        inputs: Vec<NodeId>,
        fields: &Option<Vec<Fld>>,
        stats: Stats,
        origin: Origin,
    ) -> Result<NodeId, Error> {
        let subqueries = self.attach(subs, eval.0, eval.1)?;
        let id = self.push(op, inputs, schema_of(names(fields)), stats, origin);
        self.nodes[id.0].subqueries = subqueries;
        for (slot, &g) in subs.iter().enumerate() {
            self.subplans[g].uses.push((id, slot));
        }
        Ok(id)
    }

    fn eval<'a>(
        &self,
        fields: Option<&'a [Fld]>,
        aliases: &'a [String],
        qualifier: Option<&str>,
        path: &'a str,
    ) -> Eval<'a> {
        Eval {
            fields,
            aliases,
            qualifier: qualifier
                .map(str::to_string)
                .or_else(|| self.default_qualifier.clone()),
            windows: None,
            subs: Vec::new(),
            path,
        }
    }

    fn ctx<'a>(&'a self, ev: &'a Eval, empty: &'a HashMap<String, WindowDef>) -> Ctx<'a> {
        Ctx {
            qualifier: ev.qualifier.as_deref(),
            subplans: &self.subplan_ids,
            windows: ev.windows.unwrap_or(empty),
        }
    }

    fn parse(&self, text: &str, ev: &Eval) -> Expr {
        let empty = HashMap::new();
        parse_text(text, &self.ctx(ev, &empty))
    }

    fn bind_text(&mut self, text: &str, ev: &mut Eval) -> Result<Expr, Error> {
        let e = self.parse(text, ev);
        self.bind(e, ev)
    }

    /// Binds each top-level conjunct of `text`.
    fn bind_conjuncts(&mut self, text: &str, ev: &mut Eval) -> Result<Vec<Expr>, Error> {
        let mut out = Vec::new();
        for part in split_conjuncts(text) {
            out.extend(conjuncts(self.bind_text(part, ev)?));
        }
        Ok(out)
    }

    fn bind_sort(&mut self, text: &str, ev: &mut Eval) -> Result<SortExpr, Error> {
        let empty = HashMap::new();
        let s = parse_sort(text, &self.ctx(ev, &empty));
        Ok(SortExpr {
            expr: self.bind(s.expr, ev)?,
            ..s
        })
    }

    /// The unique field matching `e`, by expression or, for a column with an unknown
    /// qualifier, by `Append` column name.
    fn match_field(&self, fields: &[Fld], e: &Expr) -> Option<usize> {
        let exact: Vec<usize> = (0..fields.len())
            .filter(|&i| fields[i].expr == *e)
            .collect();
        match exact.as_slice() {
            [i] => return Some(*i),
            [] => {}
            _ => return None,
        }
        if let Expr::UnresolvedColumn(text) = e
            && let Some((Some(q), n)) = split_column(text)
            && !self.aliases.contains(&q)
        {
            let hits: Vec<usize> = (0..fields.len())
                .filter(|&i| fields[i].appendrel.as_deref() == Some(n.as_str()))
                .collect();
            if let [i] = hits.as_slice() {
                return Some(*i);
            }
        }
        None
    }

    fn bind(&mut self, e: Expr, ev: &mut Eval) -> Result<Expr, Error> {
        if !matches!(e, Expr::Literal(_))
            && let Some(fields) = ev.fields
            && let Some(i) = self.match_field(fields, &e)
        {
            return Ok(Expr::Column(i));
        }
        Ok(match e {
            Expr::UnresolvedColumn(text) => self.resolve_column(text, ev)?,
            Expr::Opaque(text) => {
                self.scan_refs(&text, ev)?;
                Expr::Opaque(text)
            }
            Expr::Subquery { subquery, column } => Expr::Subquery {
                subquery: slot(ev, subquery),
                column,
            },
            Expr::Exists { subquery } => Expr::Exists {
                subquery: slot(ev, subquery),
            },
            Expr::ArraySubquery { subquery } => Expr::ArraySubquery {
                subquery: slot(ev, subquery),
            },
            Expr::Quantified {
                left,
                op,
                quantifier,
                subquery,
                column,
            } => Expr::Quantified {
                left: self.bind_box(*left, ev)?,
                op,
                quantifier,
                subquery: slot(ev, subquery),
                column,
            },
            Expr::Unary { op, expr } => Expr::Unary {
                op,
                expr: self.bind_box(*expr, ev)?,
            },
            Expr::Binary { op, left, right } => Expr::Binary {
                op,
                left: self.bind_box(*left, ev)?,
                right: self.bind_box(*right, ev)?,
            },
            Expr::Cast { expr, to } => Expr::Cast {
                expr: self.bind_box(*expr, ev)?,
                to,
            },
            Expr::Function {
                name,
                args,
                distinct,
            } => Expr::Function {
                name,
                args: args
                    .into_iter()
                    .map(|a| self.bind(a, ev))
                    .collect::<Result<_, _>>()?,
                distinct,
            },
            Expr::Window {
                func,
                partition_by,
                order_by,
            } => Expr::Window {
                func: Box::new(self.bind(*func, ev)?),
                partition_by: partition_by
                    .into_iter()
                    .map(|a| self.bind(a, ev))
                    .collect::<Result<_, _>>()?,
                order_by: order_by
                    .into_iter()
                    .map(|s| {
                        Ok(SortExpr {
                            expr: self.bind(s.expr, ev)?,
                            ..s
                        })
                    })
                    .collect::<Result<_, Error>>()?,
            },
            e @ (Expr::Column(_) | Expr::Literal(_) | Expr::OuterColumn { .. }) => e,
        })
    }

    fn bind_box(&mut self, e: Expr, ev: &mut Eval) -> Result<Box<Expr>, Error> {
        self.bind(e, ev).map(Box::new)
    }

    /// The frame declaring the scope of a column qualified by `q`, if `q` names a
    /// relation outside `ev`'s row. Errors if no enclosing scope has it.
    fn scope_of(&mut self, q: &str, ev: &Eval) -> Result<Option<usize>, Error> {
        if ev.aliases.iter().any(|a| a == q) || !self.aliases.contains(q) {
            return Ok(None);
        }
        match self
            .frames
            .iter()
            .rposition(|f| f.aliases.iter().any(|a| a == q))
        {
            Some(k) => {
                self.frames[k].used = true;
                Ok(Some(k))
            }
            None => Err(format_error(
                ev.path,
                format!("column of {q:?} has no enclosing scope"),
            )),
        }
    }

    fn resolve_column(&mut self, text: String, ev: &Eval) -> Result<Expr, Error> {
        let Some((Some(q), _)) = split_column(&text) else {
            return Ok(Expr::UnresolvedColumn(text));
        };
        let Some(k) = self.scope_of(&q, ev)? else {
            return Ok(Expr::UnresolvedColumn(text));
        };
        let frame = &self.frames[k];
        let target = Expr::UnresolvedColumn(text.clone());
        let index = frame.fields.as_ref().and_then(|fields| {
            let hits: Vec<usize> = (0..fields.len())
                .filter(|&i| fields[i].expr == target)
                .collect();
            (hits.len() == 1).then(|| hits[0])
        });
        Ok(match index {
            Some(index) => Expr::OuterColumn {
                correlation: CorrelationId(frame.id),
                index,
            },
            None => Expr::UnresolvedColumn(text),
        })
    }

    /// Scopes and subplans referenced by text that isn't parsed into expressions.
    fn scan_refs(&mut self, text: &str, ev: &mut Eval) -> Result<(), Error> {
        for r in refs(text) {
            match r {
                Ref::Column(q, _) => {
                    self.scope_of(&q, ev)?;
                }
                Ref::Subplan(name) => {
                    if let Some(&g) = self.subplan_ids.get(&name) {
                        slot(ev, g);
                    }
                }
            }
        }
        Ok(())
    }

    /// Lowers the subplans `subs` evaluated against the row `fields`/`aliases`.
    fn attach(
        &mut self,
        subs: &[usize],
        fields: Option<&[Fld]>,
        aliases: &[String],
    ) -> Result<Vec<SubqueryInput>, Error> {
        let mut out = Vec::new();
        for &g in subs {
            let (input, correlation) = match self.subplans[g].lowered {
                Some((_, Some(_))) => {
                    return Err(format_error(
                        &self.subplans[g].raw.path,
                        "correlated subplan evaluated by several nodes",
                    ));
                }
                Some((id, None)) => (id, None),
                None => {
                    let raw = self.subplans[g].raw;
                    let (out, correlation) =
                        self.correlated(fields.map(<[_]>::to_vec), aliases.to_vec(), |l| {
                            l.lower(raw)
                        })?;
                    self.subplans[g].lowered = Some((out.id, correlation));
                    (out.id, correlation)
                }
            };
            out.push(SubqueryInput { input, correlation });
        }
        Ok(out)
    }

    /// Lowers a subtree inside a new scope binding the row `fields`/`aliases`. If the
    /// subtree references the scope, returns its correlation and clears the subtree's
    /// per-execution estimates.
    fn correlated(
        &mut self,
        fields: Option<Vec<Fld>>,
        aliases: Vec<String>,
        lower: impl FnOnce(&mut Self) -> Result<Out, Error>,
    ) -> Result<(Out, Option<CorrelationId>), Error> {
        let id = self.next_correlation;
        self.next_correlation += 1;
        self.frames.push(Frame {
            aliases,
            fields,
            id,
            used: false,
        });
        let since = self.nodes.len();
        let out = lower(self);
        let frame = self.frames.pop().expect("pushed above");
        let out = out?;
        let correlation = frame.used.then_some(CorrelationId(frame.id));
        if correlation.is_some() {
            self.clear_estimates(out.id, since);
        }
        Ok((out, correlation))
    }

    /// Clears the estimates of the subtree at `root` created since node `since`, except
    /// inside uncorrelated subqueries.
    fn clear_estimates(&mut self, root: NodeId, since: usize) {
        let mut stack = vec![root];
        let mut seen = HashSet::new();
        while let Some(id) = stack.pop() {
            if id.0 < since || !seen.insert(id) {
                continue;
            }
            let node = &mut self.nodes[id.0];
            node.stats.estimated_rows = None;
            stack.extend(&node.inputs);
            stack.extend(
                node.subqueries
                    .iter()
                    .filter(|s| s.correlation.is_some())
                    .map(|s| s.input),
            );
        }
    }

    /// Records an elided operator on the node producing `out`: the top node, or the
    /// primary of the expansion it tops (a shared `Cte` for re-readers).
    fn elide(&mut self, raw: &RawNode, out: &Out) {
        let mut id = out.id;
        while let Origin::Synthesized { .. } = self.nodes[id.0].origin {
            match self.nodes[id.0].inputs.first() {
                Some(&input) => id = input,
                None => return,
            }
        }
        let cte = matches!(self.nodes[id.0].op, Operator::Cte { .. });
        if let Origin::Engine { sources, .. } = &mut self.nodes[id.0].origin {
            // A shared result lists its readers after its own source.
            let at = if cte { sources.len() } else { 0 };
            sources.insert(at, source(raw, true));
        }
    }

    /// VERBOSE `Output` items; `None` without VERBOSE. A missing key is an empty list.
    fn output(&self, raw: &RawNode) -> Result<Option<Vec<String>>, Error> {
        if !self.verbose {
            return Ok(None);
        }
        Ok(Some(list(raw, "Output")?.unwrap_or_default()))
    }

    /// Fields named and parsed from `Output` items.
    fn output_fields(&self, items: &[String], path: &str) -> Vec<Fld> {
        let ev = self.eval(None, &[], None, path);
        items
            .iter()
            .map(|t| Fld::new(t.clone(), self.parse(t, &ev)))
            .collect()
    }

    /// Checks that a non-projecting node reports its child's `Output`.
    fn check_passthrough(&mut self, raw: &RawNode, child: &Out, flag: bool) -> Result<(), Error> {
        let (Some(mut items), Some(fields)) = (self.output(raw)?, child.fields.as_ref()) else {
            return Ok(());
        };
        if flag {
            self.drop_flag(raw, &mut items)?;
        }
        let mut ev = self.eval(Some(fields), &child.aliases, None, &raw.path);
        let mut bound = Vec::new();
        for item in &items {
            bound.push(self.bind_text(item, &mut ev)?);
        }
        if !identity(&bound, fields.len()) {
            return Err(format_error(
                &key_path(raw, "Output"),
                "differs from the child's output",
            ));
        }
        Ok(())
    }

    /// Drops 17's trailing constant set-operation flag column.
    fn drop_flag(&self, raw: &RawNode, items: &mut Vec<String>) -> Result<(), Error> {
        let ev = self.eval(None, &[], None, &raw.path);
        match items.pop().map(|t| self.parse(&t, &ev)) {
            Some(Expr::Literal(Literal::Number(_))) => Ok(()),
            _ => Err(format_error(
                &key_path(raw, "Output"),
                "expected a trailing flag column",
            )),
        }
    }

    fn lower(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        self.lower_flagged(raw, false)
    }

    /// Lowers `raw`; `flag`: it adds 17's set-operation flag column.
    fn lower_flagged(&mut self, raw: &'r RawNode, flag: bool) -> Result<Out, Error> {
        for sub in &raw.subplans {
            if let Some(name) = sub.name.strip_prefix("CTE ") {
                self.lower_cte(name, &raw.path)?;
            }
        }
        let out = self.lower_node(raw, flag)?;
        // Without VERBOSE, a subplan used only in a select list is never printed.
        if !self.verbose {
            for sub in &raw.subplans {
                let Some(&g) = self.subplan_ids.get(&sub.name) else {
                    continue;
                };
                if self.subplans[g].lowered.is_none() && !self.printed.contains(&sub.name) {
                    let aliases = out.aliases.clone();
                    let inputs = self.attach(&[g], None, &aliases)?;
                    self.nodes[out.id.0].subqueries.extend(inputs);
                    let slot = self.nodes[out.id.0].subqueries.len() - 1;
                    self.subplans[g].uses.push((out.id, slot));
                }
            }
        }
        Ok(out)
    }

    fn lower_node(&mut self, raw: &'r RawNode, flag: bool) -> Result<Out, Error> {
        let name = raw.node_type.as_str();
        match name {
            _ if TABLE_SCANS.contains(&name) => {
                let table = table_name(raw)?
                    .ok_or_else(|| format_error(&key_path(raw, "Relation Name"), "missing key"))?;
                self.scan(raw, ScanSource::Table(table))
            }
            "Foreign Scan" => match table_name(raw)? {
                Some(table) => self.scan(raw, ScanSource::Table(table)),
                None => Err(unsupported(
                    raw,
                    "Foreign Scan (join or aggregate pushdown)",
                )),
            },
            "Function Scan" => {
                let source = match (text(raw, "Function Name")?, text(raw, "Function Call")?) {
                    (Some(f), _) => ScanSource::Function(f.to_string()),
                    (None, Some(call)) => ScanSource::RowsFrom(
                        split_top_level(call)
                            .into_iter()
                            .map(|c| call_name(c).unwrap_or_else(|| c.to_string()))
                            .collect(),
                    ),
                    (None, None) => ScanSource::RowsFrom(Vec::new()),
                };
                self.scan(raw, source)
            }
            "Table Function Scan" => {
                let f = required(raw, "Table Function Name")?;
                self.scan(raw, ScanSource::Function(f.to_string()))
            }
            "Values Scan" => self.values(raw),
            "Result" => self.result(raw),
            "ProjectSet" => self.project_set(raw),
            "Subquery Scan" => {
                let [child] = self.inputs::<1>(raw)?;
                let child = self.lower(child)?;
                self.alias_scan(raw, AliasInput::Out(child), flag)
            }
            "CTE Scan" => {
                self.inputs::<0>(raw)?;
                let cte = required(raw, "CTE Name")?;
                self.lower_cte(cte, &raw.path)?;
                let state = self.ctes.get_mut(cte).expect("lowered above");
                state.readers += 1;
                let id = state.lowered.expect("lowered above");
                self.alias_scan(raw, AliasInput::Cte(id), flag)
            }
            "WorkTable Scan" => {
                self.inputs::<0>(raw)?;
                let cte = required(raw, "CTE Name")?;
                let r = self.recursions.get_mut(cte).ok_or_else(|| {
                    format_error(
                        &key_path(raw, "CTE Name"),
                        format!("no recursive union for {cte}"),
                    )
                })?;
                r.readers += 1;
                let input = AliasInput::WorkTable(r.id, r.schema.clone());
                self.alias_scan(raw, input, flag)
            }
            "Nested Loop" | "Hash Join" | "Merge Join" => self.join(raw),
            _ if ELIDED.contains(&name) => {
                let [child] = self.inputs::<1>(raw)?;
                let since = self.nodes.len();
                let out = self.lower(child)?;
                self.check_passthrough(raw, &out, false)?;
                if name.starts_with("Gather") {
                    self.clear_estimates(out.id, since);
                }
                self.elide(raw, &out);
                Ok(out)
            }
            "Sort" | "Incremental Sort" => {
                let [child] = self.inputs::<1>(raw)?;
                let input = self.lower(child)?;
                self.check_passthrough(raw, &input, false)?;
                self.sort(raw, &input, "Sort Key", mapped(raw), true)
            }
            "Aggregate" | "Group" => self.aggregate(raw),
            "WindowAgg" => self.window(raw),
            "Unique" | "Limit" => {
                let [child] = self.inputs::<1>(raw)?;
                let input = self.lower(child)?;
                self.check_passthrough(raw, &input, false)?;
                let op = if name == "Unique" {
                    Operator::Distinct { on: None }
                } else {
                    Operator::Limit {
                        offset: None,
                        fetch: None,
                    }
                };
                let id = self.push(
                    op,
                    vec![input.id],
                    schema_of(names(&input.fields)),
                    reported(raw),
                    mapped(raw),
                );
                Ok(Out { id, ..input })
            }
            "Append" => self.append(raw),
            "Merge Append" => {
                let union = self.union(raw, true)?;
                self.set_origin(union.id, engine(vec![source(raw, false)], true));
                self.sort(raw, &union, "Sort Key", synthesized(raw), true)
            }
            "SetOp" => self.setop(raw),
            "Recursive Union" => Err(format_error(&raw.path, "Recursive Union outside a CTE")),
            "Bitmap Index Scan" | "BitmapAnd" | "BitmapOr" => Err(format_error(
                &raw.path,
                "bitmap node outside a Bitmap Heap Scan",
            )),
            _ => Err(unsupported(raw, name)),
        }
    }

    fn inputs<const N: usize>(&self, raw: &'r RawNode) -> Result<&'r [RawNode; N], Error> {
        raw.inputs.as_slice().try_into().map_err(|_| {
            format_error(
                &raw.path,
                format!(
                    "{} must have {N} inputs, found {}",
                    raw.node_type,
                    raw.inputs.len()
                ),
            )
        })
    }

    /// Lowers the CTE `name` once: `Cte{name}` over its plan.
    fn lower_cte(&mut self, name: &str, path: &str) -> Result<(), Error> {
        let state = self
            .ctes
            .get(name)
            .ok_or_else(|| format_error(path, format!("no CTE {name}")))?;
        if state.lowered.is_some() {
            return Ok(());
        }
        let raw = state.raw;
        let root = if raw.node_type == "Recursive Union" {
            self.recursive_union(raw, name)?
        } else {
            self.lower(raw)?
        };
        let pseudo = SourceOperator {
            name: "CTE".to_string(),
            details: serde_json::Map::from_iter([(
                "Subplan Name".to_string(),
                Value::String(format!("CTE {name}")),
            )]),
            stats: Stats::default(),
            elided: false,
        };
        let id = self.push(
            Operator::Cte {
                name: Some(name.to_string()),
            },
            vec![root.id],
            schema_of(names(&root.fields)),
            known(self.nodes[root.id.0].stats),
            engine(vec![pseudo], false),
        );
        let state = self.ctes.get_mut(name).expect("checked above");
        state.lowered = Some(id);
        Ok(())
    }

    fn recursive_union(&mut self, raw: &'r RawNode, cte: &str) -> Result<Out, Error> {
        let [base, step] = self.inputs::<2>(raw)?;
        let id = RecursionId(self.next_recursion);
        self.next_recursion += 1;
        let base = self.lower(base)?;
        let schema = schema_of(names(&base.fields));
        let recursion = Recursion {
            id,
            schema: schema.clone(),
            readers: 0,
        };
        let outer = self.recursions.insert(cte.to_string(), recursion);
        let since = self.nodes.len();
        let step = self.lower(step);
        let recursion = match outer {
            Some(outer) => self.recursions.insert(cte.to_string(), outer),
            None => self.recursions.remove(cte),
        };
        let step = step?;
        if recursion.is_none_or(|r| r.readers == 0) {
            return Err(format_error(
                &raw.path,
                "recursive union has no WorkTable Scan",
            ));
        }
        self.clear_estimates(step.id, since);
        let id = self.push(
            Operator::RecursiveUnion { id, mode: None },
            vec![base.id, step.id],
            schema,
            reported(raw),
            mapped(raw),
        );
        let aliases = concat_aliases(&[&base, &step]);
        Ok(Out {
            id,
            fields: base.fields,
            aliases,
        })
    }

    fn scan(&mut self, raw: &'r RawNode, source_: ScanSource) -> Result<Out, Error> {
        let alias = required(raw, "Alias")?.to_string();
        let aliases = vec![alias.clone()];
        let mut sources = vec![source(raw, false)];
        let mut bitmap_texts = Vec::new();
        if raw.node_type == "Bitmap Heap Scan" {
            let [bitmap] = self.inputs::<1>(raw)?;
            collect_bitmap(bitmap, &mut sources, &mut bitmap_texts)?;
        } else {
            self.inputs::<0>(raw)?;
        }
        let output = self.output(raw)?;
        let natural = output
            .as_ref()
            .map(|items| self.natural_scan(items, &alias, &raw.path));

        // Exact predicates, evaluated against the scan's own output.
        let sample = raw.node_type == "Sample Scan";
        let mut ev = self.eval(natural.as_deref(), &aliases, Some(&alias), &raw.path);
        let mut filters = Vec::new();
        for key in SCAN_CONDITIONS {
            if sample && key == "Filter" {
                continue;
            }
            if let Some(t) = text(raw, key)? {
                filters.extend(self.bind_conjuncts(t, &mut ev)?);
            }
        }
        for t in &bitmap_texts {
            self.scan_refs(t, &mut ev)?;
        }
        let subs = std::mem::take(&mut ev.subs);
        drop(ev);

        let rep = reported(raw);
        let knn = text(raw, "Order By")?;
        let sample_filter = text(raw, "Filter")?.filter(|_| sample);
        let projection = match (&output, &natural) {
            (Some(items), Some(natural)) => {
                let mut ev = self.eval(Some(natural), &aliases, None, &raw.path);
                let mut bound = Vec::new();
                for item in items {
                    bound.push(self.bind_text(item, &mut ev)?);
                }
                (!identity(&bound, natural.len())).then_some((bound, ev.subs))
            }
            _ => None,
        };
        let expanded = sample || knn.is_some() || projection.is_some();

        // The scan's figures: exact below a projection or sort, unknown below a sample.
        let scan_stats = if sample { unknown(rep) } else { rep };
        let op = Operator::Scan {
            source: source_,
            filters,
        };
        let id = self.push_eval(
            &subs,
            (natural.as_deref(), &aliases),
            op,
            Vec::new(),
            &natural,
            scan_stats,
            engine(sources, expanded),
        )?;
        let mut out = Out {
            id,
            fields: natural,
            aliases,
        };
        if sample {
            let method = sample_method(raw)?;
            let stats = if sample_filter.is_some() {
                before_filter(raw)
            } else {
                rep
            };
            out.id = self.push(
                Operator::Sample { method },
                vec![out.id],
                schema_of(names(&out.fields)),
                stats,
                synthesized(raw),
            );
            if let Some(t) = sample_filter {
                out = self.filter(raw, &out, t, Some(&alias), rep)?;
            }
        }
        if knn.is_some() {
            out = self.sort(raw, &out, "Order By", synthesized(raw), false)?;
        }
        if let (Some((exprs, subs)), Some(items)) = (projection, output) {
            out = self.projection(raw, &out, exprs, &subs, &items, rep, synthesized(raw))?;
        }
        Ok(out)
    }

    /// A scan's natural output: the distinct columns of `alias` its `Output` references.
    fn natural_scan(&self, items: &[String], alias: &str, path: &str) -> Vec<Fld> {
        let ev = self.eval(None, &[], None, path);
        let parsed: Vec<Expr> = items.iter().map(|t| self.parse(t, &ev)).collect();
        let mut fields: Vec<Fld> = Vec::new();
        let add = |text: String, fields: &mut Vec<Fld>| {
            let e = Expr::UnresolvedColumn(text.clone());
            if fields.iter().any(|f| f.expr == e) {
                return;
            }
            // Named by the Output item that is exactly this column, if any.
            let name = items
                .iter()
                .zip(&parsed)
                .find(|(_, p)| **p == e)
                .map_or(text, |(t, _)| t.clone());
            fields.push(Fld::new(name, e));
        };
        for p in &parsed {
            p.walk(&mut |e| match e {
                Expr::UnresolvedColumn(text) => {
                    if let Some((Some(q), _)) = split_column(text)
                        && q == alias
                    {
                        add(text.clone(), &mut fields);
                    }
                }
                Expr::Opaque(text) => {
                    for r in refs(text) {
                        if let Ref::Column(q, n) = r
                            && q == alias
                        {
                            let Expr::UnresolvedColumn(text) = expr::column(Some(&q), &n) else {
                                unreachable!()
                            };
                            add(text, &mut fields);
                        }
                    }
                }
                _ => {}
            });
        }
        fields
    }

    /// Pushes a projection of bound `exprs` over `input`, named by `items`.
    #[allow(clippy::too_many_arguments)]
    fn projection(
        &mut self,
        raw: &RawNode,
        input: &Out,
        exprs: Vec<Expr>,
        subs: &[usize],
        items: &[String],
        stats: Stats,
        origin: Origin,
    ) -> Result<Out, Error> {
        let fields = Some(self.output_fields(items, &raw.path));
        let id = self.push_eval(
            subs,
            (input.fields.as_deref(), &input.aliases),
            Operator::Projection { exprs },
            vec![input.id],
            &fields,
            stats,
            origin,
        )?;
        Ok(Out {
            id,
            fields,
            aliases: input.aliases.clone(),
        })
    }

    /// Binds `Output` against `input`; `Some` if it isn't the identity.
    fn bind_output(&mut self, raw: &RawNode, input: &Out) -> Result<Option<Projected>, Error> {
        let (Some(items), Some(fields)) = (self.output(raw)?, input.fields.as_ref()) else {
            return Ok(None);
        };
        let mut ev = self.eval(Some(fields), &input.aliases, None, &raw.path);
        let mut bound = Vec::new();
        for item in &items {
            bound.push(self.bind_text(item, &mut ev)?);
        }
        Ok((!identity(&bound, fields.len())).then_some((bound, ev.subs, items)))
    }

    /// A `Filter` of `predicate` text over `input`; unqualified names belong to
    /// `qualifier` (else to the plan's only relation).
    fn filter(
        &mut self,
        raw: &RawNode,
        input: &Out,
        predicate: &str,
        qualifier: Option<&str>,
        stats: Stats,
    ) -> Result<Out, Error> {
        let mut ev = self.eval(
            input.fields.as_deref(),
            &input.aliases,
            qualifier,
            &raw.path,
        );
        let predicate = self
            .bind_conjuncts(predicate, &mut ev)?
            .into_iter()
            .reduce(|l, r| Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(l),
                right: Box::new(r),
            })
            .ok_or_else(|| format_error(&raw.path, "empty filter"))?;
        let subs = ev.subs;
        let id = self.push_eval(
            &subs,
            (input.fields.as_deref(), &input.aliases),
            Operator::Filter { predicate },
            vec![input.id],
            &input.fields,
            stats,
            synthesized(raw),
        )?;
        Ok(Out {
            id,
            ..input.clone()
        })
    }

    /// A `Sort` of `key` over `input`. `reported_estimate`: the estimate is `raw`'s, else
    /// the input's. The actual rows are always the input's: a reported figure counts the
    /// rows a consumer pulled or re-read.
    fn sort(
        &mut self,
        raw: &RawNode,
        input: &Out,
        key: &str,
        origin: Origin,
        reported_estimate: bool,
    ) -> Result<Out, Error> {
        let mut ev = self.eval(input.fields.as_deref(), &input.aliases, None, &raw.path);
        let mut order_by = Vec::new();
        for t in list(raw, key)?.unwrap_or_default() {
            order_by.push(self.bind_sort(&t, &mut ev)?);
        }
        let subs = ev.subs;
        let input_stats = known(self.nodes[input.id.0].stats);
        let stats = Stats {
            estimated_rows: if reported_estimate {
                raw.estimated_rows.map(Rows::Known)
            } else {
                input_stats.estimated_rows
            },
            actual_rows: input_stats.actual_rows.or(raw.actual_rows.map(Rows::Known)),
        };
        let id = self.push_eval(
            &subs,
            (input.fields.as_deref(), &input.aliases),
            Operator::Sort { order_by },
            vec![input.id],
            &input.fields,
            stats,
            origin,
        )?;
        Ok(Out {
            id,
            ..input.clone()
        })
    }

    fn values(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        self.inputs::<0>(raw)?;
        let alias = required(raw, "Alias")?.to_string();
        let output = self.output(raw)?;
        let fields = output
            .as_ref()
            .map(|items| self.natural_scan(items, &alias, &raw.path));
        let filter = text(raw, "Filter")?;
        let rep = reported(raw);
        let mut out = Out {
            id: NodeId(0),
            fields,
            aliases: vec![alias],
        };
        let projection = self.bind_output(raw, &out)?;
        let (stats, origin) = match filter {
            Some(_) => (before_filter(raw), synthesized(raw)),
            None => (rep, engine(vec![source(raw, false)], projection.is_some())),
        };
        out.id = self.push(
            Operator::Values,
            Vec::new(),
            schema_of(names(&out.fields)),
            stats,
            origin,
        );
        if let Some(predicate) = filter {
            let alias = out.aliases[0].clone();
            out = self.filter(raw, &out, predicate, Some(&alias), rep)?;
            self.set_origin(out.id, engine(vec![source(raw, false)], true));
        }
        if let Some((exprs, subs, items)) = projection {
            out = self.projection(raw, &out, exprs, &subs, &items, rep, synthesized(raw))?;
        }
        Ok(out)
    }

    fn set_origin(&mut self, id: NodeId, origin: Origin) {
        self.nodes[id.0].origin = origin;
    }

    /// `Result`: `Values` (no child) or a projection over its child, with `One-Time
    /// Filter` and `Filter` as a primary `Filter`.
    fn result(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        let predicate = match (text(raw, "One-Time Filter")?, text(raw, "Filter")?) {
            (Some(a), Some(b)) => Some(format!("({a}) AND ({b})")),
            (a, b) => a.or(b).map(str::to_string),
        };
        let rep = reported(raw);
        let (input, projection) = match raw.inputs.as_slice() {
            [] => {
                // One row, with the Output items as columns unless they evaluate subplans
                // (then a projection over a column-less row).
                let output = self.output(raw)?;
                let evaluates = output
                    .iter()
                    .flatten()
                    .flat_map(|t| refs(t))
                    .any(|r| matches!(r, Ref::Subplan(_)));
                let fields = match &output {
                    Some(items) if !evaluates => Some(self.output_fields(items, &raw.path)),
                    Some(_) => Some(Vec::new()),
                    None => None,
                };
                let mut values = Out {
                    id: NodeId(0),
                    fields,
                    aliases: Vec::new(),
                };
                let projection = if evaluates {
                    self.bind_output(raw, &values)?
                } else {
                    None
                };
                let (stats, origin) = if predicate.is_some() {
                    // One row per execution.
                    let loops = raw.fields.get("Actual Loops").and_then(Value::as_u64);
                    let stats = Stats {
                        estimated_rows: raw.estimated_rows.map(|_| Rows::Known(1)),
                        actual_rows: raw.actual_rows.and(loops).map(Rows::Known),
                    };
                    (stats, synthesized(raw))
                } else {
                    (rep, engine(vec![source(raw, false)], projection.is_some()))
                };
                values.id = self.push(
                    Operator::Values,
                    Vec::new(),
                    schema_of(names(&values.fields)),
                    stats,
                    origin,
                );
                (values, projection)
            }
            [child] => {
                let input = self.lower(child)?;
                let projection = self.bind_output(raw, &input)?;
                if predicate.is_none() && projection.is_none() {
                    self.elide(raw, &input);
                    return Ok(input);
                }
                (input, projection)
            }
            _ => {
                return Err(format_error(
                    &raw.path,
                    "Result must have at most one input",
                ));
            }
        };
        let mut out = input;
        if let Some(predicate) = &predicate {
            out = self.filter(raw, &out, predicate, None, rep)?;
            let expanded = projection.is_some() || raw.inputs.is_empty();
            self.set_origin(out.id, engine(vec![source(raw, false)], expanded));
        }
        if let Some((exprs, subs, items)) = projection {
            let origin = if predicate.is_some() || raw.inputs.is_empty() {
                synthesized(raw)
            } else {
                mapped(raw)
            };
            out = self.projection(raw, &out, exprs, &subs, &items, rep, origin)?;
        }
        Ok(out)
    }

    fn project_set(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        let [child] = self.inputs::<1>(raw)?;
        let input = self.lower(child)?;
        let output = self.output(raw)?;
        let op = match &output {
            None => Operator::TableFunction {
                name: "ProjectSet".to_string(),
            },
            Some(items) => {
                let ev = self.eval(None, &[], None, &raw.path);
                let mut functions: Vec<String> = Vec::new();
                for item in items {
                    if let Expr::Function { name, .. } = self.parse(item, &ev)
                        && !functions.contains(&name)
                    {
                        functions.push(name);
                    }
                }
                match functions.as_slice() {
                    [] => Operator::TableFunction {
                        name: "ProjectSet".to_string(),
                    },
                    [f] if f == "unnest" => Operator::Unnest,
                    [f] => Operator::TableFunction { name: f.clone() },
                    _ => return Err(unsupported(raw, "ProjectSet (several functions)")),
                }
            }
        };
        let fields = output.map(|items| self.output_fields(&items, &raw.path));
        let id = self.push(
            op,
            vec![input.id],
            schema_of(names(&fields)),
            reported(raw),
            mapped(raw),
        );
        Ok(Out {
            id,
            fields,
            aliases: input.aliases,
        })
    }

    /// `Subquery Scan`, `CTE Scan` or `WorkTable Scan`.
    fn alias_scan(&mut self, raw: &RawNode, input: AliasInput, flag: bool) -> Result<Out, Error> {
        let alias = required(raw, "Alias")?.to_string();
        let aliases = vec![alias.clone()];
        let rep = reported(raw);
        let filter = text(raw, "Filter")?;
        let Some(mut items) = self.output(raw)? else {
            // Without VERBOSE: elided into the input, with any Filter mapped above.
            let (out, elide_on) = match input {
                AliasInput::Out(out) => (out.clone(), Some(out)),
                AliasInput::Cte(id) => {
                    let out = Out {
                        id,
                        fields: None,
                        aliases: Vec::new(),
                    };
                    (out.clone(), Some(out))
                }
                AliasInput::WorkTable(id, schema) => {
                    let (stats, origin) = match filter {
                        Some(_) => (before_filter(raw), synthesized(raw)),
                        None => (rep, mapped(raw)),
                    };
                    let id = self.push(
                        Operator::WorkTable { id },
                        Vec::new(),
                        schema,
                        stats,
                        origin,
                    );
                    let out = Out {
                        id,
                        fields: None,
                        aliases: Vec::new(),
                    };
                    (out, None)
                }
            };
            let out = Out { aliases, ..out };
            return match filter {
                Some(predicate) => {
                    let out = self.filter(raw, &out, predicate, Some(&alias), rep)?;
                    self.set_origin(out.id, mapped(raw));
                    Ok(out)
                }
                None => {
                    if let Some(target) = elide_on {
                        self.elide(raw, &target);
                    }
                    Ok(out)
                }
            };
        };
        if flag {
            self.drop_flag(raw, &mut items)?;
        }

        // The rename: the distinct alias columns Output and Filter reference.
        let mut referenced = items.clone();
        referenced.extend(filter.map(str::to_string));
        let rename_fields: Vec<Fld> = self
            .natural_scan(&referenced, &alias, &raw.path)
            .into_iter()
            .map(|f| {
                let Expr::UnresolvedColumn(text) = &f.expr else {
                    unreachable!()
                };
                Fld::new(text.clone(), f.expr)
            })
            .collect();
        let rename_stats = if filter.is_some() {
            before_filter(raw)
        } else {
            rep
        };
        let input_id = match input {
            AliasInput::Out(out) => out.id,
            AliasInput::Cte(id) => id,
            AliasInput::WorkTable(id, schema) => self.push(
                Operator::WorkTable { id },
                Vec::new(),
                schema,
                rename_stats,
                synthesized(raw),
            ),
        };
        let fields = Some(rename_fields);
        let exprs = fields.iter().flatten().map(|f| f.expr.clone()).collect();
        let id = self.push(
            Operator::Projection { exprs },
            vec![input_id],
            schema_of(names(&fields)),
            rename_stats,
            engine(vec![source(raw, false)], true),
        );
        let mut out = Out {
            id,
            fields,
            aliases,
        };
        let mut ev = self.eval(out.fields.as_deref(), &out.aliases, None, &raw.path);
        let mut bound = Vec::new();
        for item in &items {
            bound.push(self.bind_text(item, &mut ev)?);
        }
        let subs = ev.subs;
        let n = out.fields.as_ref().map_or(0, Vec::len);
        let project = !identity(&bound, n);
        if let Some(predicate) = filter {
            let stats = if project { known(rep) } else { rep };
            out = self.filter(raw, &out, predicate, Some(&alias), stats)?;
        }
        if project {
            out = self.projection(raw, &out, bound, &subs, &items, rep, synthesized(raw))?;
        }
        Ok(out)
    }

    fn join(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        let [outer, inner] = self.inputs::<2>(raw)?;
        let join_type = match required(raw, "Join Type")? {
            "Inner" => JoinType::Inner,
            "Left" => JoinType::Left,
            "Right" => JoinType::Right,
            "Full" => JoinType::Full,
            "Semi" => JoinType::LeftSemi,
            "Anti" => JoinType::LeftAnti,
            "Right Semi" => JoinType::RightSemi,
            "Right Anti" => JoinType::RightAnti,
            other => {
                return Err(format_error(
                    &key_path(raw, "Join Type"),
                    format!("unknown join type {other}"),
                ));
            }
        };
        let left = self.lower(outer)?;
        let (right, correlation) = if raw.node_type == "Nested Loop" {
            self.correlated(left.fields.clone(), left.aliases.clone(), |l| {
                l.lower(inner)
            })?
        } else {
            (self.lower(inner)?, None)
        };

        let row_fields = concat_fields(&[&left, &right]);
        let row_aliases = concat_aliases(&[&left, &right]);
        let mut ev = self.eval(row_fields.as_deref(), &row_aliases, None, &raw.path);
        let mut on = Vec::new();
        let mut filter = Vec::new();
        for key in ["Hash Cond", "Merge Cond"] {
            let Some(t) = text(raw, key)? else { continue };
            let parsed = split_conjuncts(t)
                .into_iter()
                .flat_map(|part| conjuncts(self.parse(part, &ev)));
            for c in parsed.collect::<Vec<_>>() {
                match self.split_condition(&c, &left, &right, &raw.path)? {
                    Some(condition) => on.push(condition),
                    None => filter.push(self.bind(c, &mut ev)?),
                }
            }
        }
        if let Some(t) = text(raw, "Join Filter")? {
            filter.extend(self.bind_conjuncts(t, &mut ev)?);
        }
        let subs = ev.subs;

        let natural = match join_type {
            JoinType::LeftSemi | JoinType::LeftAnti => left.fields.clone(),
            JoinType::RightSemi | JoinType::RightAnti => right.fields.clone(),
            _ => row_fields.clone(),
        };
        // A semi join may output columns of the first match; they stay unresolved.
        let out = Out {
            id: NodeId(0),
            fields: natural.clone(),
            aliases: row_aliases.clone(),
        };
        let projection = self.bind_output(raw, &out)?;
        let rep = reported(raw);
        let op = Operator::Join {
            join_type,
            on,
            filter,
            correlation,
        };
        let id = self.push_eval(
            &subs,
            (row_fields.as_deref(), &row_aliases),
            op,
            vec![left.id, right.id],
            &natural,
            rep,
            engine(vec![source(raw, false)], projection.is_some()),
        )?;
        let out = Out { id, ..out };
        match projection {
            Some((exprs, subs, items)) => {
                self.projection(raw, &out, exprs, &subs, &items, rep, synthesized(raw))
            }
            None => Ok(out),
        }
    }

    /// Splits `left <cmp> right` with each operand bound to its own side (mirrored if
    /// reversed); `None` if the condition doesn't split.
    fn split_condition(
        &mut self,
        c: &Expr,
        left: &Out,
        right: &Out,
        path: &str,
    ) -> Result<Option<JoinCondition>, Error> {
        let Expr::Binary {
            op,
            left: l,
            right: r,
        } = c
        else {
            return Ok(None);
        };
        if !matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::IsDistinctFrom
                | BinaryOp::IsNotDistinctFrom
        ) {
            return Ok(None);
        }
        let side = |e: &Expr| -> Option<usize> {
            let (quals, subquery) = qualifiers(e);
            let local: Vec<&String> = quals
                .iter()
                .filter(|q| left.aliases.contains(q) || right.aliases.contains(q))
                .collect();
            if subquery || local.is_empty() {
                return None;
            }
            if local.iter().all(|q| left.aliases.contains(q)) {
                Some(0)
            } else if local.iter().all(|q| right.aliases.contains(q)) {
                Some(1)
            } else {
                None
            }
        };
        let (l, r, op) = match (side(l), side(r)) {
            (Some(0), Some(1)) => (l, r, *op),
            (Some(1), Some(0)) => (r, l, mirror(*op)),
            _ => return Ok(None),
        };
        let mut lev = self.eval(left.fields.as_deref(), &left.aliases, None, path);
        let l = self.bind((**l).clone(), &mut lev)?;
        let mut rev = self.eval(right.fields.as_deref(), &right.aliases, None, path);
        let r = self.bind((**r).clone(), &mut rev)?;
        Ok(Some(JoinCondition {
            left: l,
            op,
            right: r,
        }))
    }

    fn aggregate(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        let mode = text(raw, "Partial Mode")?.unwrap_or("Simple");
        let [child] = self.inputs::<1>(raw)?;
        let mut sources = vec![source(raw, false)];
        let input = match mode {
            "Simple" => self.lower(child)?,
            "Finalize" => self.partials(child, &mut sources)?,
            _ => {
                return Err(format_error(
                    &key_path(raw, "Partial Mode"),
                    format!("unexpected {mode} aggregate"),
                ));
            }
        };

        let mut ev = self.eval(input.fields.as_deref(), &input.aliases, None, &raw.path);
        // Group keys, and grouping sets as indices into them.
        let mut keys: Vec<String> = Vec::new();
        let grouping = match raw.fields.get("Grouping Sets") {
            None => {
                keys = list(raw, "Group Key")?.unwrap_or_default();
                Grouping::Single
            }
            Some(Value::Array(entries)) => {
                let mut sets = Vec::new();
                for entry in entries {
                    for key in ["Group Keys", "Hash Keys"] {
                        let Some(Value::Array(lists)) = entry.get(key) else {
                            continue;
                        };
                        for set in lists {
                            let set = strings(Some(set)).ok().flatten().ok_or_else(|| {
                                format_error(&key_path(raw, "Grouping Sets"), "expected strings")
                            })?;
                            let mut indices = Vec::new();
                            for k in set {
                                let i = match keys.iter().position(|x| *x == k) {
                                    Some(i) => i,
                                    None => {
                                        keys.push(k);
                                        keys.len() - 1
                                    }
                                };
                                indices.push(i);
                            }
                            sets.push(indices);
                        }
                    }
                }
                Grouping::Sets(sets)
            }
            Some(_) => {
                return Err(format_error(
                    &key_path(raw, "Grouping Sets"),
                    "expected a list",
                ));
            }
        };
        let key_exprs: Vec<Expr> = keys.iter().map(|k| self.parse(k, &ev)).collect();
        let mut group_by = Vec::new();
        for k in &key_exprs {
            group_by.push(self.bind(k.clone(), &mut ev)?);
        }
        let output = self.output(raw)?;
        let mut agg_items: Vec<String> = Vec::new();
        let mut aggregates = None;
        if let Some(items) = &output {
            let mut aggs = Vec::new();
            for item in items {
                let parsed = self.parse(item, &ev);
                if !key_exprs.contains(&parsed) {
                    aggs.push(self.bind(parsed, &mut ev)?);
                    agg_items.push(item.clone());
                }
            }
            aggregates = Some(aggs);
        }
        if raw.node_type == "Group" {
            aggregates = Some(Vec::new());
        }
        let having = text(raw, "Filter")?;
        let rep = reported(raw);
        let natural = output.as_ref().map(|_| {
            let mut fields: Vec<Fld> = keys
                .iter()
                .zip(&key_exprs)
                .map(|(k, e)| Fld::new(k.clone(), e.clone()))
                .collect();
            fields.extend(
                agg_items
                    .iter()
                    .map(|t| Fld::new(t.clone(), self.parse(t, &ev))),
            );
            fields
        });
        // HAVING: an extra boolean aggregate column, tested by a Filter.
        let having_column = match (having, &mut aggregates) {
            (Some(t), Some(aggs)) => {
                aggs.push(self.bind_text(t, &mut ev)?);
                Some(group_by.len() + aggs.len() - 1)
            }
            _ => None,
        };
        let subs = std::mem::take(&mut ev.subs);
        drop(ev);
        let agg_fields = natural.clone().map(|mut f| {
            if having_column.is_some() {
                f.push(Fld::new(
                    having.unwrap_or_default().to_string(),
                    Expr::Literal(Literal::Boolean(true)),
                ));
            }
            f
        });
        let out_check = Out {
            id: NodeId(0),
            fields: natural.clone(),
            aliases: input.aliases.clone(),
        };
        // The HAVING column is dropped by a projection, even an identity one.
        let projection = match (self.bind_output(raw, &out_check)?, &output) {
            (None, Some(items)) if having_column.is_some() => {
                let n = natural.as_ref().map_or(0, Vec::len);
                Some((
                    (0..n).map(Expr::Column).collect(),
                    Vec::new(),
                    items.clone(),
                ))
            }
            (projection, _) => projection,
        };
        let project = projection.is_some();
        let expanded = project || having.is_some();
        let agg_stats = if having.is_some() {
            before_filter(raw)
        } else {
            rep
        };
        let op = Operator::Aggregate {
            group_by,
            aggregates,
            grouping,
        };
        let id = self.push_eval(
            &subs,
            (input.fields.as_deref(), &input.aliases),
            op,
            vec![input.id],
            &agg_fields,
            agg_stats,
            engine(sources, expanded),
        )?;
        let mut out = Out {
            id,
            fields: agg_fields,
            aliases: input.aliases.clone(),
        };
        if let Some(t) = having {
            let filter_stats = if project { known(rep) } else { rep };
            out = match having_column {
                Some(c) => {
                    let id = self.push(
                        Operator::Filter {
                            predicate: Expr::Column(c),
                        },
                        vec![out.id],
                        schema_of(names(&out.fields)),
                        filter_stats,
                        synthesized(raw),
                    );
                    Out { id, ..out }
                }
                None => self.filter(raw, &out, t, None, filter_stats)?,
            };
        }
        if let Some((exprs, subs, items)) = projection {
            out = self.projection(raw, &out, exprs, &subs, &items, rep, synthesized(raw))?;
        }
        Ok(out)
    }

    /// The input of a `Finalize` aggregate: its partial's input, or a `Union` of the
    /// partials' inputs. Absorbed and collapsed operators are added to `sources`.
    fn partials(
        &mut self,
        mut raw: &'r RawNode,
        sources: &mut Vec<SourceOperator>,
    ) -> Result<Out, Error> {
        let mut gathered = false;
        while ABSORBED.contains(&raw.node_type.as_str()) {
            gathered |= raw.node_type.starts_with("Gather");
            sources.push(source(raw, true));
            let [child] = self.inputs::<1>(raw)?;
            raw = child;
        }
        let since = self.nodes.len();
        let out = if is_partial(raw) {
            sources.push(source(raw, false));
            let [child] = self.inputs::<1>(raw)?;
            self.lower(child)?
        } else if matches!(raw.node_type.as_str(), "Append" | "Merge Append")
            && raw.inputs.len() >= 2
        {
            let mut members = Vec::new();
            for member in &raw.inputs {
                let mut m = member;
                while ABSORBED.contains(&m.node_type.as_str()) {
                    gathered |= m.node_type.starts_with("Gather");
                    sources.push(source(m, true));
                    let [child] = self.inputs::<1>(m)?;
                    m = child;
                }
                if !is_partial(m) {
                    return Err(format_error(&m.path, "expected a Partial aggregate"));
                }
                sources.push(source(m, false));
                let [child] = self.inputs::<1>(m)?;
                members.push(self.lower(child)?);
            }
            self.union_of(raw, members, true)?
        } else {
            return Err(format_error(&raw.path, "expected a Partial aggregate"));
        };
        if gathered {
            self.clear_estimates(out.id, since);
        }
        Ok(out)
    }

    fn window(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        let [child] = self.inputs::<1>(raw)?;
        let input = self.lower(child)?;
        let mut windows = HashMap::new();
        if self.spec.window_defs {
            let ev = self.eval(None, &[], None, &raw.path);
            let empty = HashMap::new();
            let ctx = self.ctx(&ev, &empty);
            for def in list(raw, "Window")?.unwrap_or_default() {
                let (name, def) = parse_window(&def, &ctx).ok_or_else(|| {
                    format_error(&key_path(raw, "Window"), "unexpected window definition")
                })?;
                windows.insert(name, def);
            }
        }
        let output = self.output(raw)?;
        let run = text(raw, "Run Condition")?;

        // Window expressions: the Output items that aren't input columns.
        let mut ev = self.eval(input.fields.as_deref(), &input.aliases, None, &raw.path);
        ev.windows = Some(&windows);
        let mut exprs = None;
        let mut fields = None;
        if let (Some(items), Some(input_fields)) = (&output, &input.fields) {
            let mut bound = Vec::new();
            let mut all = input_fields.clone();
            for item in items {
                let parsed = self.parse(item, &ev);
                let e = self.bind(parsed.clone(), &mut ev)?;
                if !matches!(e, Expr::Column(_)) {
                    bound.push(e);
                    all.push(Fld::new(item.clone(), parsed));
                }
            }
            exprs = Some(bound);
            fields = Some(all);
        }
        let subs = std::mem::take(&mut ev.subs);
        drop(ev);
        let projection = match (&output, &fields) {
            (Some(items), Some(f)) => {
                let mut ev = self.eval(Some(f), &input.aliases, None, &raw.path);
                ev.windows = Some(&windows);
                let mut bound = Vec::new();
                for item in items {
                    bound.push(self.bind_text(item, &mut ev)?);
                }
                (!identity(&bound, f.len())).then(|| (bound, ev.subs, items.clone()))
            }
            _ => None,
        };

        // The window's actual rows are its input's; the reported ones count pulled rows.
        let rep = reported(raw);
        let input_stats = known(self.nodes[input.id.0].stats);
        let expanded = run.is_some() || projection.is_some();
        let stats = if run.is_some() {
            lower_stats(input_stats, rep)
        } else {
            Stats {
                estimated_rows: rep.estimated_rows,
                actual_rows: input_stats.actual_rows.or(rep.actual_rows),
            }
        };
        let id = self.push_eval(
            &subs,
            (input.fields.as_deref(), &input.aliases),
            Operator::Window { exprs },
            vec![input.id],
            &fields,
            stats,
            engine(vec![source(raw, false)], expanded),
        )?;
        let mut out = Out {
            id,
            fields,
            aliases: input.aliases,
        };
        if let Some(t) = run {
            let filter_stats = if projection.is_some() {
                known(rep)
            } else {
                rep
            };
            let mut ev = self.eval(out.fields.as_deref(), &out.aliases, None, &raw.path);
            ev.windows = Some(&windows);
            let predicate = self.bind_text(t, &mut ev)?;
            let subs = ev.subs;
            let id = self.push_eval(
                &subs,
                (out.fields.as_deref(), &out.aliases),
                Operator::Filter { predicate },
                vec![out.id],
                &out.fields,
                filter_stats,
                synthesized(raw),
            )?;
            out = Out { id, ..out };
        }
        if let Some((exprs, subs, items)) = projection {
            let stats = if run.is_some() {
                rep
            } else {
                // The projection preserves the window's rows.
                self.nodes[out.id.0].stats
            };
            out = self.projection(raw, &out, exprs, &subs, &items, stats, synthesized(raw))?;
        }
        Ok(out)
    }

    fn append(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        match raw.inputs.len() {
            0 => {
                let id = self.push(
                    Operator::Empty,
                    Vec::new(),
                    None,
                    reported(raw),
                    mapped(raw),
                );
                Ok(Out {
                    id,
                    fields: None,
                    aliases: Vec::new(),
                })
            }
            1 => {
                let out = self.lower(&raw.inputs[0])?;
                self.elide(raw, &out);
                Ok(out)
            }
            _ => self.union(raw, false),
        }
    }

    /// `Union{all: true}` over `raw`'s members; `derived`: the figures are the sum of the
    /// inputs', not the reported ones.
    fn union(&mut self, raw: &'r RawNode, derived: bool) -> Result<Out, Error> {
        if raw.inputs.len() < 2 {
            return Err(format_error(
                &raw.path,
                format!("{} must have at least 2 inputs", raw.node_type),
            ));
        }
        let mut members = Vec::new();
        for m in &raw.inputs {
            members.push(self.lower(m)?);
        }
        self.union_of(raw, members, derived)
    }

    /// `Union{all: true}` over `members`; `derived`: see [`Self::union`].
    fn union_of(&mut self, raw: &RawNode, members: Vec<Out>, derived: bool) -> Result<Out, Error> {
        let total = |figure: fn(&Stats) -> Option<Rows>, nodes: &[PlanNode]| {
            sum(members.iter().map(|m| figure(&nodes[m.id.0].stats)))
        };
        let stats = if !derived {
            reported(raw)
        } else {
            Stats {
                estimated_rows: total(|s| s.estimated_rows, &self.nodes),
                actual_rows: total(|s| s.actual_rows, &self.nodes),
            }
        };
        // Each position's column name, if every member has a bare column of that name.
        let fields = members[0].fields.clone().map(|first| {
            first
                .into_iter()
                .enumerate()
                .map(|(i, mut f)| {
                    let name_at = |m: &Out| -> Option<String> {
                        match &m.fields.as_ref()?.get(i)?.expr {
                            Expr::UnresolvedColumn(t) => split_column(t).map(|(_, n)| n),
                            _ => None,
                        }
                    };
                    let names: Option<Vec<String>> = members.iter().map(name_at).collect();
                    f.appendrel = names
                        .filter(|n| n.iter().all(|x| *x == n[0]))
                        .map(|n| n[0].clone());
                    f
                })
                .collect::<Vec<_>>()
        });
        let refs: Vec<&Out> = members.iter().collect();
        let aliases = concat_aliases(&refs);
        let id = self.push(
            Operator::Union { all: true },
            members.iter().map(|m| m.id).collect(),
            schema_of(names(&fields)),
            stats,
            mapped(raw),
        );
        Ok(Out {
            id,
            fields,
            aliases,
        })
    }

    fn setop(&mut self, raw: &'r RawNode) -> Result<Out, Error> {
        let (all, intersect) = match required(raw, "Command")? {
            "Intersect" => (false, true),
            "Intersect All" => (true, true),
            "Except" => (false, false),
            "Except All" => (true, false),
            other => {
                return Err(format_error(
                    &key_path(raw, "Command"),
                    format!("unknown command {other}"),
                ));
            }
        };
        let mut sources = vec![source(raw, false)];
        let members = if self.spec.setop_append {
            let [child] = self.inputs::<1>(raw)?;
            let mut child = child;
            if matches!(child.node_type.as_str(), "Sort" | "Incremental Sort") {
                sources.push(source(child, true));
                let [c] = self.inputs::<1>(child)?;
                child = c;
            }
            if child.node_type != "Append" || child.inputs.len() < 2 {
                return Err(format_error(
                    &child.path,
                    "expected an Append of set operation inputs",
                ));
            }
            sources.push(source(child, false));
            let mut members = Vec::new();
            for m in &child.inputs {
                members.push(self.lower_flagged(m, true)?);
            }
            members
        } else {
            let [l, r] = self.inputs::<2>(raw)?;
            vec![self.lower(l)?, self.lower(r)?]
        };
        if !intersect && members.len() != 2 {
            return Err(format_error(&raw.path, "Except must have 2 inputs"));
        }
        let first = members[0].clone();
        self.check_passthrough(raw, &first, self.spec.setop_append)?;
        let op = if intersect {
            Operator::Intersect { all }
        } else {
            Operator::Except { all }
        };
        let refs: Vec<&Out> = members.iter().collect();
        let aliases = concat_aliases(&refs);
        let id = self.push(
            op,
            members.iter().map(|m| m.id).collect(),
            schema_of(names(&first.fields)),
            reported(raw),
            engine(sources, false),
        );
        Ok(Out {
            id,
            fields: first.fields,
            aliases,
        })
    }

    /// Final passes: unreferenced subplans and CTEs, shared subplans, correlation ids in
    /// pre-order, topological node order.
    fn finish(mut self, root: NodeId) -> Result<Plan, Error> {
        for (name, cte) in &self.ctes {
            if cte.readers == 0 {
                return Err(format_error(
                    &cte.raw.path,
                    format!("CTE {name} has no reader"),
                ));
            }
        }
        for s in &self.subplans {
            if s.lowered.is_none() {
                return Err(format_error(
                    &s.raw.path,
                    format!("subplan of {} is never referenced", s.parent.node_type),
                ));
            }
        }
        // A subplan evaluated by several nodes is shared through a Cte.
        for g in 0..self.subplans.len() {
            let s = &self.subplans[g];
            let Some((input, None)) = s.lowered else {
                continue;
            };
            if s.uses.len() < 2 {
                continue;
            }
            let uses = s.uses.clone();
            let origin = Origin::Synthesized {
                expanded_from: s.raw.node_type.clone(),
            };
            let node = &self.nodes[input.0];
            let (schema, stats) = (node.schema.clone(), known(node.stats));
            let cte = self.push(
                Operator::Cte { name: None },
                vec![input],
                schema,
                stats,
                origin,
            );
            for (owner, slot) in uses {
                self.nodes[owner.0].subqueries[slot].input = cte;
            }
        }
        renumber_correlations(&mut self.nodes, root);
        let (nodes, root) = topological(self.nodes, root);
        Ok(Plan {
            engine: "postgres".to_string(),
            nodes,
            root,
        })
    }
}

/// A projection to add: bound items, the subplans they evaluate, and the item texts.
type Projected = (Vec<Expr>, Vec<usize>, Vec<String>);

/// What an alias scan reads.
enum AliasInput {
    Out(Out),
    Cte(NodeId),
    WorkTable(RecursionId, Option<SchemaRef>),
}

fn slot(ev: &mut Eval, g: usize) -> usize {
    match ev.subs.iter().position(|&s| s == g) {
        Some(k) => k,
        None => {
            ev.subs.push(g);
            ev.subs.len() - 1
        }
    }
}

fn is_partial(raw: &RawNode) -> bool {
    raw.node_type == "Aggregate"
        && raw.fields.get("Partial Mode").and_then(Value::as_str) == Some("Partial")
}

/// `method(params)[ REPEATABLE (seed)]`.
fn sample_method(raw: &RawNode) -> Result<String, Error> {
    let method = required(raw, "Sampling Method")?;
    let params = list(raw, "Sampling Parameters")?.unwrap_or_default();
    let mut s = format!("{method}({})", params.join(", "));
    if let Some(seed) = text(raw, "Repeatable Seed")? {
        s.push_str(&format!(" REPEATABLE ({seed})"));
    }
    Ok(s)
}

/// Collects a bitmap subtree's operators (collapsed into the heap scan) and their
/// conditions, top-down.
fn collect_bitmap(
    raw: &RawNode,
    sources: &mut Vec<SourceOperator>,
    texts: &mut Vec<String>,
) -> Result<(), Error> {
    match raw.node_type.as_str() {
        "Bitmap Index Scan" | "BitmapAnd" | "BitmapOr" => {
            sources.push(source(raw, false));
            if let Some(t) = text(raw, "Index Cond")? {
                texts.push(t.to_string());
            }
            for input in &raw.inputs {
                collect_bitmap(input, sources, texts)?;
            }
            Ok(())
        }
        other => Err(format_error(
            &raw.path,
            format!("unexpected {other} in a bitmap scan"),
        )),
    }
}

/// Assigns correlation ids `1..` in pre-order (scopes nearer the root first).
fn renumber_correlations(nodes: &mut [PlanNode], root: NodeId) {
    let mut map: HashMap<CorrelationId, CorrelationId> = HashMap::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let node = &nodes[id.0];
        let mut declared: Vec<CorrelationId> = Vec::new();
        if let Operator::Join {
            correlation: Some(c),
            ..
        } = node.op
        {
            declared.push(c);
        }
        declared.extend(node.subqueries.iter().filter_map(|s| s.correlation));
        for c in declared {
            let next = CorrelationId(map.len() as u32 + 1);
            map.entry(c).or_insert(next);
        }
        // Visit inputs, then subqueries, in order.
        let children: Vec<NodeId> = node
            .inputs
            .iter()
            .copied()
            .chain(node.subqueries.iter().map(|s| s.input))
            .collect();
        stack.extend(children.into_iter().rev());
    }
    let remap = |c: &mut CorrelationId| {
        if let Some(n) = map.get(c) {
            *c = *n;
        }
    };
    for node in nodes {
        if let Operator::Join {
            correlation: Some(c),
            ..
        } = &mut node.op
        {
            remap(c);
        }
        for s in &mut node.subqueries {
            if let Some(c) = &mut s.correlation {
                remap(c);
            }
        }
        for e in node.op.exprs_mut() {
            e.walk_mut(&mut |e| {
                if let Expr::OuterColumn { correlation, .. } = e {
                    remap(correlation);
                }
            });
        }
    }
}

/// Reorders the nodes reachable from `root` in post-order (inputs, then subqueries), so
/// that every input has a smaller id.
fn topological(nodes: Vec<PlanNode>, root: NodeId) -> (Vec<PlanNode>, NodeId) {
    let mut order = Vec::with_capacity(nodes.len());
    let mut new_id = vec![None; nodes.len()];
    // (node, children pushed)
    let mut stack = vec![(root, false)];
    while let Some((id, expanded)) = stack.pop() {
        if new_id[id.0].is_some() {
            continue;
        }
        if expanded {
            new_id[id.0] = Some(NodeId(order.len()));
            order.push(id);
            continue;
        }
        stack.push((id, true));
        let node = &nodes[id.0];
        let children: Vec<NodeId> = node
            .inputs
            .iter()
            .copied()
            .chain(node.subqueries.iter().map(|s| s.input))
            .collect();
        for c in children.into_iter().rev() {
            if new_id[c.0].is_none() {
                stack.push((c, false));
            }
        }
    }
    let mut slots: Vec<Option<PlanNode>> = nodes.into_iter().map(Some).collect();
    let map = |id: NodeId| new_id[id.0].expect("reachable");
    let reordered = order
        .iter()
        .map(|&old| {
            let mut node = slots[old.0].take().expect("visited once");
            for input in &mut node.inputs {
                *input = map(*input);
            }
            for s in &mut node.subqueries {
                s.input = map(s.input);
            }
            node
        })
        .collect();
    (reordered, map(root))
}
