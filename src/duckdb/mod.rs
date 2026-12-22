//! DuckDB adapter: converts `EXPLAIN (FORMAT JSON)` and `EXPLAIN (ANALYZE, FORMAT JSON)`
//! output into a [`Plan`].
//!
//! # Input
//! The raw JSON value only (not the DuckDB CLI's boxed text), with the [`Version`] of
//! DuckDB that produced it, e.g. `"1.5".parse()?` or [`Version::V1_5`]. Each version's
//! JSON format differs; supported are DuckDB 1.5.x and 2.0.x (validated against 1.5.0 and
//! 2.0.1). The version is never detected. EXPLAIN vs. ANALYZE is detected from the JSON
//! shape. Only read-only queries are supported.
//!
//! The adapter emits names only: every field has an unknown type
//! ([`crate::schema::unknown_field`]), so its plans always fail [`crate::verify()`]'s schema
//! checks.
//!
//! # Operators
//! | DuckDB | IR |
//! |---|---|
//! | `SEQ_SCAN`, `TABLE_SCAN`, `INDEX_SCAN` (with `Table`) | `Scan{Table}`, possibly expanded |
//! | any other operator with a `Function` | `Scan{Function}`, possibly expanded |
//! | `DUMMY_SCAN` (0 columns), `COLUMN_DATA_SCAN` | `Values` |
//! | `EMPTY_RESULT` | `Empty` |
//! | `PROJECTION` | `Projection`, or elided |
//! | `FILTER` | `Filter` / `InexactFilter` / both |
//! | `HASH_JOIN`, `NESTED_LOOP_JOIN`, `PIECEWISE_MERGE_JOIN`, `BLOCKWISE_NL_JOIN`, `IE_JOIN` | `Join` |
//! | `CROSS_PRODUCT` | `Join{Inner}` without conditions |
//! | `ASOF_JOIN` | `AsOfJoin` |
//! | `LEFT_DELIM_JOIN`, `RIGHT_DELIM_JOIN` | `Join` + synthesized `Cte` |
//! | `DELIM_SCAN`, `CTE_SCAN` | elided: an edge to the result they read |
//! | `CTE` | `Cte` |
//! | `REC_CTE` | `RecursiveUnion{mode: None}` |
//! | `REC_CTE_SCAN` | `WorkTable` |
//! | `HASH_GROUP_BY`, `PERFECT_HASH_GROUP_BY`, `UNGROUPED_AGGREGATE` | `Aggregate` |
//! | `WINDOW`, `STREAMING_WINDOW` | `Window` |
//! | `ORDER_BY` | `Sort` |
//! | `TOP_N` | `Limit` over `Sort` |
//! | `LIMIT`, `STREAMING_LIMIT`, `LIMIT_PERCENT` | `Limit` |
//! | `RESERVOIR_SAMPLE`, `STREAMING_SAMPLE` | `Sample` |
//! | `UNNEST` | `Unnest` |
//! | `INOUT_FUNCTION` | `TableFunction` |
//! | `UNION` | `Union{all: true}` |
//!
//! Wrappers (`EXPLAIN_ANALYZE`, and `RESULT_COLLECTOR` in 2.0) are dropped. Any other
//! operator, including DML/DDL/`COPY`, `POSITIONAL_SCAN` (position isn't a logical
//! property) and other recursive operators, is [`Error::UnsupportedOperator`].
//!
//! # Rewrites
//! - **Identity projections** (items `#0 … #n-1` after compress/decompress stripping, over
//!   a known `n`-column input) are elided into their input, unless the input is
//!   synthesized, an expansion or a shared result.
//! - **`TOP_N`** expands into a synthesized `Limit` over a primary `Sort`. The `Limit` gets
//!   the reported rows, the `Sort` its input's.
//! - **Filters** are split at top-level `AND` (fully parenthesized conjunctions are
//!   flattened). `optional:` conjuncts and `Dynamic Filters` are inexact. A `FILTER` with
//!   both kinds expands into a synthesized `InexactFilter` over a primary `Filter`.
//! - **Scans** with inexact conjuncts or a `Sample Method` expand, top-down, into
//!   `InexactFilter`, `Sample` and the primary `Scan` with the exact filters. The top
//!   node gets the reported rows; lower nodes get `Unknown`.
//! - **`CTE`** (child 0: definition, child 1: consumer) becomes a `Cte` over the
//!   definition; its `CTE_SCAN`s become edges to it and are recorded on it as elided
//!   sources, and the consumer takes the `CTE`'s place. 2.0's internal delim and
//!   grouping-set CTEs are handled the same way. A `CTE` without readers is an error.
//! - **1.5 delim joins** (children: outer input `O`, join `J`, distinct aggregate `D`): `O`
//!   is wrapped in a synthesized `Cte` read by the join and by `D`. `D` becomes an
//!   `Aggregate` over it; `DELIM_SCAN`s become edges to `D` (wrapped in a synthesized
//!   `Cte` if read more than once) and are recorded on `D`. The delim join and `J`
//!   collapse into one `Join`, with `J`'s placeholder for `O` (input 0 for
//!   `LEFT_DELIM_JOIN`, input 1 for `RIGHT_DELIM_JOIN`) elided into it. A delim join
//!   without `DELIM_SCAN` is an error.
//!
//! - **`REC_CTE`** (children: base, step) becomes a `RecursiveUnion` over both; each
//!   `REC_CTE_SCAN` whose `CTE Index` is the union's `Table Index` becomes a `WorkTable`
//!   with the union's schema. Unmatched scans and unions without scans are errors.
//!
//! # Binding
//! Expressions are bound against the input row. Only *trusted* field names are bound:
//! scan columns; fields named by an item's expression text without `#N` references (e.g.
//! `count_star()`, but not `sum(#3)`); bare `#N` items pass their input field's trust
//! through; `Cte`, `Filter`, `InexactFilter`, `Limit`, `Sample` and `Sort` keep their
//! input's trust. Bare-name items of
//! `Projections`/`Groups`/`Aggregates` may be aliases of computed expressions, so they
//! are untrusted and become `UnresolvedColumn`.
//! - `#N` binds to `Column(N)` (`UnresolvedColumn("#N")` if out of range).
//! - An unqualified name binds if it matches exactly one input field, and that field is
//!   trusted. An expression whose whole text (minus sort suffixes) is such a name binds
//!   directly.
//! - Qualified names (`x.main.t.a`) stay unresolved, except in scan-level predicates
//!   (`Scan.filters`, and an `InexactFilter` expanded from a scan), where the last segment
//!   is matched against the scan's columns.
//! - Join conditions split at the top-level comparison: left against input 0, right
//!   against input 1. Others go to `Join.filter` as `Opaque`.
//!
//! # Known quirks
//! - `rowid` is not listed in scan `Projections`, so a scan schema can be too narrow or
//!   misnamed (e.g. late materialization in `ORDER BY … LIMIT`).
//! - Aliases are printed in place of expressions (`a+1 AS x` → `x`); they stay unresolved.
//! - 1.5 qualifies sort keys (`x.main.t.b DESC`); 2.0 doesn't.
//! - `SUBQUERY` in a filter or join condition refers to an unprinted mark/subquery
//!   column, so it stays unresolved.
//! - 2.0 `#[0.0]` references don't parse, so their expression is `Opaque`.
//! - 2.0 compression casts (`CAST(#0 AS SMALLINT)`) look like user casts and are kept.
//! - Reported rows that aren't output rows (1.5 delim joins and `DELIM_SCAN`, `CTE`, 2.0
//!   `UNION`) are dropped; a `Union` without figures gets the sum of its inputs.
//! - SQL `UNION` and `DISTINCT` over `UNION ALL` plan identically, as a distinct
//!   `Aggregate` over `Union{all: true}`.
//! - Joins and `ORDER_BY` may drop columns, so their output schema is `None`.
//! - 1.5 prints `GROUP BY a, b` and `GROUPING SETS`/`ROLLUP`/`CUBE` over the same columns
//!   identically, without `GROUPING()` columns. A 1.5 aggregate is `Grouping::Single` only
//!   if it has no groups or provably one set (`PERFECT_HASH_GROUP_BY`, compressed-
//!   materialization projections around a `HASH_GROUP_BY`, a delim join's `D`); otherwise
//!   it is `Grouping::Unknown` with schema `None`. 2.0 spells grouping sets out as CTEs and
//!   a `UNION`, so its aggregates are `Single`.
//! - Recursion modes (`UNION`, `UNION ALL`, `USING KEY`) print identically, so `mode` is
//!   `None`.

mod expr;
mod format;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use arrow_schema::SchemaRef;
use serde_json::Value;

use self::expr::{
    ColumnRef, bare_name, parse_condition, parse_expr, parse_item, rejoin_entries, split_conjuncts,
    split_sort_suffix,
};
use self::format::{RawNode, format_error};
use crate::expr::{BinaryOp, Expr, Literal, SortExpr};
use crate::lower::{known, lower_stats, schema_of, sum, unknown};
use crate::plan::{
    Fetch, Grouping, JoinCondition, JoinType, NodeId, Operator, Origin, Plan, PlanNode,
    RecursionId, Rows, ScanSource, SourceOperator, Stats,
};

/// A supported DuckDB release line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Version {
    /// DuckDB 1.5.x (validated against 1.5.0).
    V1_5,
    /// DuckDB 2.0.x (validated against 2.0.1).
    V2_0,
}

impl Version {
    /// Every supported version, oldest first.
    pub const ALL: &[Version] = &[Version::V1_5, Version::V2_0];

    /// The exact release the adapter was validated against, e.g. `"1.5.0"`.
    pub fn validated_against(self) -> &'static str {
        match self {
            Version::V1_5 => "1.5.0",
            Version::V2_0 => "2.0.1",
        }
    }

    /// `major.minor`, e.g. `"1.5"`.
    fn line(self) -> &'static str {
        match self {
            Version::V1_5 => "1.5",
            Version::V2_0 => "2.0",
        }
    }

    fn spec(self) -> &'static format::FormatSpec {
        match self {
            Version::V1_5 => &format::DUCKDB_1_5,
            Version::V2_0 => &format::DUCKDB_2_0,
        }
    }
}

/// `major.minor[.patch]` with an optional leading `v`: `"1.5"`, `"1.5.0"` and `"v1.5.3"`
/// are [`Version::V1_5`]. Anything else is [`Error::UnsupportedVersion`].
impl FromStr for Version {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let release = s.strip_prefix('v').unwrap_or(s);
        let patch = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        Version::ALL
            .iter()
            .copied()
            .find(|v| match release.strip_prefix(v.line()) {
                Some("") => true,
                Some(rest) => rest.strip_prefix('.').is_some_and(patch),
                None => false,
            })
            .ok_or_else(|| Error::UnsupportedVersion(s.to_string()))
    }
}

/// `major.minor`, e.g. `"1.5"`; parses back with [`FromStr`].
impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.line())
    }
}

/// DuckDB adapter errors. `path` is a JSON-pointer-style location in the input.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Unexpected shape for the version, missing keys, wrong child counts, or unmatched
    /// CTE/delim references.
    #[error("unexpected plan format at {path:?}: {message}")]
    Format { path: String, message: String },
    #[error("unsupported operator {name} at {path:?}")]
    UnsupportedOperator { path: String, name: String },
    /// A version string [`Version`] doesn't accept.
    #[error("unsupported DuckDB version {0:?}")]
    UnsupportedVersion(String),
}

/// Parses EXPLAIN or EXPLAIN ANALYZE JSON; the kind is detected from the JSON shape within
/// the version.
pub fn parse(json: &str, version: Version) -> Result<Plan, Error> {
    let raw = format::read(json, version.spec())?;
    let mut lowerer = Lowerer {
        version,
        nodes: Vec::new(),
        ctes: HashMap::new(),
        delims: HashMap::new(),
        recursions: HashMap::new(),
        next_recursion: 1,
        single_set: match version {
            Version::V1_5 => single_set_aggregates(&raw),
            Version::V2_0 => HashSet::new(),
        },
    };
    let root = lowerer.lower(&raw)?;
    Ok(Plan {
        engine: "duckdb".to_string(),
        nodes: lowerer.nodes,
        root: root.id,
    })
}

/// A lowered subtree.
#[derive(Clone)]
struct Out {
    /// The node producing the subtree's output.
    id: NodeId,
    /// Per output field: whether its name can be bound to. Empty if the schema is unknown.
    trusted: Vec<bool>,
    /// `id` is a shared result reached through an elided reader.
    shared: bool,
}

/// A shared result read by elided `CTE_SCAN`s or `DELIM_SCAN`s.
struct Shared {
    /// The node readers become edges to.
    target: NodeId,
    /// The node elided readers are recorded on.
    record_on: NodeId,
    trusted: Vec<bool>,
    readers: usize,
}

/// One `extra_info` list entry.
struct Entry {
    text: String,
    /// Quotes and parentheses balance (see [`rejoin_entries`]).
    balanced: bool,
}

/// A bound projection, group, aggregate or window item.
struct BoundItem {
    expr: Expr,
    /// `None` = name unavailable.
    name: Option<String>,
    trusted: bool,
    ordinal: Option<usize>,
}

/// Column-name context for binding.
struct Scope {
    names: Option<Vec<String>>,
    trusted: Vec<bool>,
    scan_level: bool,
}

impl Scope {
    /// The index of the only field named `name`, if that field is trusted.
    fn unique(&self, name: &str) -> Option<usize> {
        let names = self.names.as_ref()?;
        let mut hits = names.iter().enumerate().filter(|(_, n)| *n == name);
        let (i, _) = hits.next()?;
        (hits.next().is_none() && self.trusted.get(i).copied().unwrap_or(false)).then_some(i)
    }

    fn resolve(&self, r: ColumnRef) -> Expr {
        match r {
            ColumnRef::Ordinal(n) => match &self.names {
                Some(names) if n >= names.len() => Expr::UnresolvedColumn(format!("#{n}")),
                _ => Expr::Column(n),
            },
            ColumnRef::Name(name) => self
                .unique(&name)
                .map_or(Expr::UnresolvedColumn(name), Expr::Column),
            ColumnRef::Qualified { text, last } if self.scan_level => self
                .unique(&last)
                .map_or(Expr::UnresolvedColumn(text), Expr::Column),
            ColumnRef::Qualified { text, .. } => Expr::UnresolvedColumn(text),
        }
    }

    fn expr(&self, text: &str) -> Expr {
        match self.unique(text.trim()) {
            Some(i) => Expr::Column(i),
            None => parse_expr(text, &|r| self.resolve(r)),
        }
    }

    fn conjunct(&self, entry: &Entry) -> Expr {
        if entry.balanced {
            self.expr(&entry.text)
        } else {
            Expr::Opaque(entry.text.clone())
        }
    }

    fn sort(&self, entry: &Entry) -> SortExpr {
        let (text, ascending, nulls_first) = split_sort_suffix(&entry.text);
        let expr = if entry.balanced {
            self.expr(text)
        } else {
            Expr::Opaque(entry.text.clone())
        };
        SortExpr {
            expr,
            ascending,
            nulls_first,
        }
    }

    fn item(&self, entry: &Entry) -> BoundItem {
        let text = entry.text.as_str();
        if !entry.balanced {
            return BoundItem {
                expr: Expr::Opaque(entry.text.clone()),
                name: None,
                trusted: false,
                ordinal: None,
            };
        }
        if let Some(name) = bare_name(text) {
            return BoundItem {
                expr: Expr::UnresolvedColumn(name.clone()),
                name: Some(name),
                trusted: false,
                ordinal: None,
            };
        }
        if let Some(i) = self.unique(text.trim()) {
            return BoundItem {
                expr: Expr::Column(i),
                name: Some(text.trim().to_string()),
                trusted: true,
                ordinal: None,
            };
        }
        let item = parse_item(text, &|r| self.resolve(r));
        let (name, trusted) = match item.ordinal {
            Some(n) => (
                self.names.as_ref().and_then(|names| names.get(n).cloned()),
                self.trusted.get(n).copied().unwrap_or(false),
            ),
            // `#N` is relative to this node's input, so such text names nothing upstream.
            None => {
                let trusted = !item.name.contains('#');
                (Some(item.name), trusted)
            }
        };
        BoundItem {
            expr: item.expr,
            name,
            trusted,
            ordinal: item.ordinal,
        }
    }
}

/// Exact and inexact filter conjuncts.
#[derive(Default)]
struct Conjuncts {
    exact: Vec<Entry>,
    inexact: Vec<Entry>,
}

impl Conjuncts {
    fn add(&mut self, entries: Vec<Entry>, always_inexact: bool) {
        for e in entries {
            if !e.balanced {
                self.push(always_inexact, e);
                continue;
            }
            for c in split_conjuncts(&e.text) {
                let (inexact, text) = match c.strip_prefix("optional:") {
                    Some(rest) => (true, rest.trim()),
                    None => (always_inexact, c),
                };
                let entry = Entry {
                    text: text.to_string(),
                    balanced: true,
                };
                self.push(inexact, entry);
            }
        }
    }

    fn push(&mut self, inexact: bool, entry: Entry) {
        if inexact {
            self.inexact.push(entry);
        } else {
            self.exact.push(entry);
        }
    }

    fn unbalanced(&self) -> bool {
        self.exact.iter().chain(&self.inexact).any(|e| !e.balanced)
    }
}

/// Bound conjuncts AND-ed together; `None` if empty.
fn conjunction(conjuncts: &[Entry], scope: &Scope) -> Option<Expr> {
    conjuncts
        .iter()
        .map(|c| scope.conjunct(c))
        .reduce(|l, r| Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(l),
            right: Box::new(r),
        })
}

const JOINS: [&str; 5] = [
    "HASH_JOIN",
    "NESTED_LOOP_JOIN",
    "PIECEWISE_MERGE_JOIN",
    "BLOCKWISE_NL_JOIN",
    "IE_JOIN",
];
const AGGREGATES: [&str; 3] = [
    "HASH_GROUP_BY",
    "PERFECT_HASH_GROUP_BY",
    "UNGROUPED_AGGREGATE",
];
const TABLE_SCANS: [&str; 3] = ["SEQ_SCAN", "TABLE_SCAN", "INDEX_SCAN"];

fn key_path(raw: &RawNode, key: &str) -> String {
    format!("{}/extra_info/{key}", raw.path)
}

/// A string `extra_info` value.
fn text<'a>(raw: &'a RawNode, key: &str) -> Result<Option<&'a str>, Error> {
    match raw.extra_info.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format_error(&key_path(raw, key), "expected a string")),
    }
}

fn required<'a>(raw: &'a RawNode, key: &str) -> Result<&'a str, Error> {
    text(raw, key)?.ok_or_else(|| format_error(&key_path(raw, key), "missing key"))
}

fn number(raw: &RawNode, key: &str) -> Result<Option<u64>, Error> {
    text(raw, key)?
        .map(|s| {
            s.parse()
                .map_err(|_| format_error(&key_path(raw, key), "expected an integer"))
        })
        .transpose()
}

/// A list `extra_info` value: a string or an array of strings; `""` is an empty list.
/// Entries are returned as printed, without rejoining.
fn raw_list(raw: &RawNode, key: &str) -> Result<Option<Vec<String>>, Error> {
    let entries = match raw.extra_info.get(key) {
        None => return Ok(None),
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| format_error(&key_path(raw, key), "expected strings"))?,
        Some(_) => {
            return Err(format_error(
                &key_path(raw, key),
                "expected a string or an array of strings",
            ));
        }
    };
    Ok(Some(entries))
}

/// A [`raw_list`] whose entries are rejoined expressions.
fn list(raw: &RawNode, key: &str) -> Result<Option<Vec<Entry>>, Error> {
    Ok(raw_list(raw, key)?.map(|entries| {
        rejoin_entries(entries)
            .into_iter()
            .map(|(text, balanced)| Entry { text, balanced })
            .collect()
    }))
}

fn required_list(raw: &RawNode, key: &str) -> Result<Vec<Entry>, Error> {
    list(raw, key)?.ok_or_else(|| format_error(&key_path(raw, key), "missing key"))
}

fn children<const N: usize>(raw: &RawNode) -> Result<&[RawNode; N], Error> {
    raw.children.as_slice().try_into().map_err(|_| {
        format_error(
            &raw.path,
            format!(
                "{} must have {N} children, found {}",
                raw.name,
                raw.children.len()
            ),
        )
    })
}

/// The engine's own figures for `raw`.
fn reported(raw: &RawNode) -> Result<Stats, Error> {
    Ok(Stats {
        estimated_rows: number(raw, "Estimated Cardinality")?.map(Rows::Known),
        actual_rows: raw.actual_rows.map(Rows::Known),
    })
}

fn source(raw: &RawNode, elided: bool) -> Result<SourceOperator, Error> {
    Ok(SourceOperator {
        name: raw.name.clone(),
        details: raw.extra_info.clone(),
        stats: reported(raw)?,
        elided,
    })
}

fn mapped(raw: &RawNode) -> Result<Origin, Error> {
    Ok(Origin::Engine {
        sources: vec![source(raw, false)?],
        expanded: false,
    })
}

fn primary(raw: &RawNode) -> Result<Origin, Error> {
    Ok(Origin::Engine {
        sources: vec![source(raw, false)?],
        expanded: true,
    })
}

fn synthesized(raw: &RawNode) -> Origin {
    Origin::Synthesized {
        expanded_from: raw.name.clone(),
    }
}

fn join_type(raw: &RawNode) -> Result<JoinType, Error> {
    Ok(match required(raw, "Join Type")? {
        "INNER" => JoinType::Inner,
        "LEFT" => JoinType::Left,
        "RIGHT" => JoinType::Right,
        "FULL" => JoinType::Full,
        "SEMI" => JoinType::LeftSemi,
        "ANTI" => JoinType::LeftAnti,
        "RIGHT_SEMI" => JoinType::RightSemi,
        "RIGHT_ANTI" => JoinType::RightAnti,
        "MARK" => JoinType::Mark,
        "SINGLE" => JoinType::Single,
        other => {
            return Err(format_error(
                &key_path(raw, "Join Type"),
                format!("unknown join type {other}"),
            ));
        }
    })
}

/// Counts `DELIM_SCAN`s with the given index in a subtree.
fn count_delim_scans(raw: &RawNode, index: &str) -> usize {
    let own = raw.name == "DELIM_SCAN"
        && raw.extra_info.get("Delim Index").and_then(Value::as_str) == Some(index);
    usize::from(own)
        + raw
            .children
            .iter()
            .map(|c| count_delim_scans(c, index))
            .sum::<usize>()
}

/// The paths of 1.5 `HASH_GROUP_BY`s proven to have a single grouping set: those reading
/// or feeding compressed-materialization projections, which DuckDB 1.5 only adds around
/// aggregates with at most one grouping set.
fn single_set_aggregates(root: &RawNode) -> HashSet<String> {
    fn items_contain(raw: &RawNode, needle: &str) -> bool {
        raw.name == "PROJECTION"
            && raw_list(raw, "Projections")
                .ok()
                .flatten()
                .is_some_and(|items| items.iter().any(|i| i.contains(needle)))
    }
    fn walk(raw: &RawNode, parent: Option<&RawNode>, out: &mut HashSet<String>) {
        if raw.name == "HASH_GROUP_BY"
            && (raw
                .children
                .first()
                .is_some_and(|c| items_contain(c, "__internal_compress_"))
                || parent.is_some_and(|p| items_contain(p, "__internal_decompress_")))
        {
            out.insert(raw.path.clone());
        }
        for c in &raw.children {
            walk(c, Some(raw), out);
        }
    }
    let mut out = HashSet::new();
    walk(root, None, &mut out);
    out
}

/// A `REC_CTE` whose step is being lowered.
struct Recursion {
    id: RecursionId,
    schema: Option<SchemaRef>,
    trusted: Vec<bool>,
    readers: usize,
}

struct Lowerer {
    version: Version,
    nodes: Vec<PlanNode>,
    ctes: HashMap<String, Shared>,
    delims: HashMap<String, Shared>,
    recursions: HashMap<String, Recursion>,
    next_recursion: u32,
    /// See [`single_set_aggregates`].
    single_set: HashSet<String>,
}

impl Lowerer {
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

    fn node(&self, id: NodeId) -> &PlanNode {
        &self.nodes[id.0]
    }

    fn names(&self, id: NodeId) -> Option<Vec<String>> {
        let schema = self.node(id).schema.as_ref()?;
        Some(schema.fields().iter().map(|f| f.name().clone()).collect())
    }

    fn scope(&self, input: &Out, scan_level: bool) -> Scope {
        Scope {
            names: self.names(input.id),
            trusted: input.trusted.clone(),
            scan_level,
        }
    }

    /// Pushes a node with `input`'s schema and trust.
    fn pass_through(&mut self, op: Operator, input: &Out, stats: Stats, origin: Origin) -> Out {
        let schema = self.node(input.id).schema.clone();
        let id = self.push(op, vec![input.id], schema, stats, origin);
        Out {
            id,
            trusted: input.trusted.clone(),
            shared: false,
        }
    }

    /// Pushes a node whose output schema is unknown.
    fn opaque_out(
        &mut self,
        op: Operator,
        inputs: Vec<NodeId>,
        stats: Stats,
        origin: Origin,
    ) -> Out {
        let id = self.push(op, inputs, None, stats, origin);
        Out {
            id,
            trusted: Vec::new(),
            shared: false,
        }
    }

    fn lower_child(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let [child] = children::<1>(raw)?;
        self.lower(child)
    }

    fn lower(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let name = raw.name.as_str();
        match name {
            _ if TABLE_SCANS.contains(&name) && raw.extra_info.contains_key("Table") => {
                let table = required(raw, "Table")?.to_string();
                self.scan(raw, ScanSource::Table(table))
            }
            "DUMMY_SCAN" => {
                children::<0>(raw)?;
                let id = self.push(
                    Operator::Values,
                    Vec::new(),
                    schema_of(Some(Vec::new())),
                    reported(raw)?,
                    mapped(raw)?,
                );
                Ok(Out {
                    id,
                    trusted: Vec::new(),
                    shared: false,
                })
            }
            "COLUMN_DATA_SCAN" | "EMPTY_RESULT" => {
                children::<0>(raw)?;
                let op = match name {
                    "EMPTY_RESULT" => Operator::Empty,
                    _ => Operator::Values,
                };
                Ok(self.opaque_out(op, Vec::new(), reported(raw)?, mapped(raw)?))
            }
            "PROJECTION" => self.projection(raw),
            "FILTER" => self.filter(raw),
            _ if JOINS.contains(&name) => {
                let [l, r] = children::<2>(raw)?;
                let (left, right) = (self.lower(l)?, self.lower(r)?);
                let (join_type, on, filter) = self.join_op(raw, &left, &right)?;
                let op = Operator::Join {
                    join_type,
                    on,
                    filter,
                    correlation: None,
                };
                Ok(self.opaque_out(op, vec![left.id, right.id], reported(raw)?, mapped(raw)?))
            }
            "CROSS_PRODUCT" => {
                let [l, r] = children::<2>(raw)?;
                let (left, right) = (self.lower(l)?, self.lower(r)?);
                let op = Operator::Join {
                    join_type: JoinType::Inner,
                    on: Vec::new(),
                    filter: Vec::new(),
                    correlation: None,
                };
                Ok(self.opaque_out(op, vec![left.id, right.id], reported(raw)?, mapped(raw)?))
            }
            "ASOF_JOIN" => {
                let [l, r] = children::<2>(raw)?;
                let (left, right) = (self.lower(l)?, self.lower(r)?);
                let (join_type, on, filter) = self.join_op(raw, &left, &right)?;
                // An unsplittable condition becomes an opaque operand.
                let on = on
                    .into_iter()
                    .chain(filter.into_iter().map(|f| JoinCondition {
                        left: f,
                        op: BinaryOp::Eq,
                        right: Expr::Literal(Literal::Boolean(true)),
                    }))
                    .collect();
                let op = Operator::AsOfJoin { join_type, on };
                Ok(self.opaque_out(op, vec![left.id, right.id], reported(raw)?, mapped(raw)?))
            }
            "LEFT_DELIM_JOIN" | "RIGHT_DELIM_JOIN" => self.delim_join(raw),
            "CTE" => self.cte(raw),
            "REC_CTE" => self.rec_cte(raw),
            "REC_CTE_SCAN" => self.rec_cte_scan(raw),
            "CTE_SCAN" => self.reader(raw, "CTE Index", false),
            "DELIM_SCAN" => self.reader(raw, "Delim Index", true),
            _ if AGGREGATES.contains(&name) => {
                let input = self.lower_child(raw)?;
                self.aggregate(raw, &input, false)
            }
            "WINDOW" | "STREAMING_WINDOW" => self.window(raw),
            "ORDER_BY" => {
                let input = self.lower_child(raw)?;
                let scope = self.scope(&input, false);
                let order_by = required_list(raw, "Order By")?
                    .iter()
                    .map(|e| scope.sort(e))
                    .collect();
                Ok(self.opaque_out(
                    Operator::Sort { order_by },
                    vec![input.id],
                    reported(raw)?,
                    mapped(raw)?,
                ))
            }
            "TOP_N" => self.top_n(raw),
            "LIMIT" | "STREAMING_LIMIT" | "LIMIT_PERCENT" => {
                let input = self.lower_child(raw)?;
                let fetch = match name {
                    "LIMIT_PERCENT" => text(raw, "Limit")?
                        .map(|s| Fetch::Percent(s.strip_suffix('%').unwrap_or(s).to_string())),
                    _ => number(raw, "Limit")?.map(Fetch::Rows),
                };
                let op = Operator::Limit {
                    offset: number(raw, "Offset")?,
                    fetch,
                };
                Ok(self.pass_through(op, &input, reported(raw)?, mapped(raw)?))
            }
            "RESERVOIR_SAMPLE" | "STREAMING_SAMPLE" => {
                let input = self.lower_child(raw)?;
                let method = match text(raw, "Sample Size")? {
                    Some(m) => m,
                    None => required(raw, "Sample Method")?,
                };
                let op = Operator::Sample {
                    method: method.to_string(),
                };
                Ok(self.pass_through(op, &input, reported(raw)?, mapped(raw)?))
            }
            "UNNEST" => {
                let input = self.lower_child(raw)?;
                Ok(self.opaque_out(
                    Operator::Unnest,
                    vec![input.id],
                    reported(raw)?,
                    mapped(raw)?,
                ))
            }
            "INOUT_FUNCTION" => {
                let input = self.lower_child(raw)?;
                let op = Operator::TableFunction {
                    name: required(raw, "Name")?.to_string(),
                };
                Ok(self.opaque_out(op, vec![input.id], reported(raw)?, mapped(raw)?))
            }
            "UNION" => self.union(raw),
            _ if raw.extra_info.contains_key("Function") => {
                let function = required(raw, "Function")?.to_string();
                self.scan(raw, ScanSource::Function(function))
            }
            _ => Err(Error::UnsupportedOperator {
                path: raw.path.clone(),
                name: raw.name.clone(),
            }),
        }
    }

    /// Lowers all children, requiring at least `min`.
    fn lower_all(&mut self, raw: &RawNode, min: usize) -> Result<Vec<NodeId>, Error> {
        if raw.children.len() < min {
            return Err(format_error(
                &raw.path,
                format!("{} must have at least {min} children", raw.name),
            ));
        }
        raw.children.iter().map(|c| Ok(self.lower(c)?.id)).collect()
    }

    fn scan(&mut self, raw: &RawNode, source: ScanSource) -> Result<Out, Error> {
        children::<0>(raw)?;
        // Column names, not expressions: never rejoined.
        let out_names = raw_list(raw, "Projections")?;
        let mut conjuncts = Conjuncts::default();
        if let Some(entries) = list(raw, "Filters")? {
            conjuncts.add(entries, false);
        }
        if let Some(entries) = list(raw, "Dynamic Filters")? {
            conjuncts.add(entries, true);
        }
        let sample = text(raw, "Sample Method")?;
        let trusted = vec![true; out_names.as_ref().map_or(0, Vec::len)];
        let scope = Scope {
            names: out_names.clone(),
            trusted: trusted.clone(),
            scan_level: true,
        };
        let filters = conjuncts.exact.iter().map(|c| scope.conjunct(c)).collect();
        let inexact = conjunction(&conjuncts.inexact, &scope);
        let schema = schema_of(out_names).filter(|_| !conjuncts.unbalanced());
        let trusted = if schema.is_some() {
            trusted
        } else {
            Vec::new()
        };
        let op = Operator::Scan { source, filters };
        let stats = reported(raw)?;
        if inexact.is_none() && sample.is_none() {
            let id = self.push(op, Vec::new(), schema, stats, mapped(raw)?);
            return Ok(Out {
                id,
                trusted,
                shared: false,
            });
        }
        let mut top = self.push(
            op,
            Vec::new(),
            schema.clone(),
            unknown(stats),
            primary(raw)?,
        );
        if let Some(method) = sample {
            let stats = match inexact {
                Some(_) => unknown(stats),
                None => stats,
            };
            let op = Operator::Sample {
                method: method.to_string(),
            };
            top = self.push(op, vec![top], schema.clone(), stats, synthesized(raw));
        }
        if let Some(predicate) = inexact {
            let op = Operator::InexactFilter { predicate };
            top = self.push(op, vec![top], schema, stats, synthesized(raw));
        }
        Ok(Out {
            id: top,
            trusted,
            shared: false,
        })
    }

    fn projection(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let input = self.lower_child(raw)?;
        let scope = self.scope(&input, false);
        let items: Vec<BoundItem> = required_list(raw, "Projections")?
            .iter()
            .map(|e| scope.item(e))
            .collect();
        let identity = scope.names.as_ref().is_some_and(|n| n.len() == items.len())
            && items
                .iter()
                .enumerate()
                .all(|(i, it)| it.ordinal == Some(i));
        if identity
            && !input.shared
            && let Origin::Engine {
                sources,
                expanded: false,
            } = &mut self.nodes[input.id.0].origin
        {
            sources.insert(0, source(raw, true)?);
            return Ok(input);
        }
        let names = items.iter().map(|it| it.name.clone()).collect();
        let trusted = items.iter().map(|it| it.trusted).collect();
        let exprs = items.into_iter().map(|it| it.expr).collect();
        self.with_items(raw, Operator::Projection { exprs }, &input, names, trusted)
    }

    /// Pushes a node over `input` whose output fields are named by bound items.
    fn with_items(
        &mut self,
        raw: &RawNode,
        op: Operator,
        input: &Out,
        names: Option<Vec<String>>,
        trusted: Vec<bool>,
    ) -> Result<Out, Error> {
        let trusted = if names.is_some() { trusted } else { Vec::new() };
        let id = self.push(
            op,
            vec![input.id],
            schema_of(names),
            reported(raw)?,
            mapped(raw)?,
        );
        Ok(Out {
            id,
            trusted,
            shared: false,
        })
    }

    /// `single_set`: the aggregate is known to have one grouping set.
    fn aggregate(&mut self, raw: &RawNode, input: &Out, single_set: bool) -> Result<Out, Error> {
        let scope = self.scope(input, false);
        let bind = |key| -> Result<Vec<BoundItem>, Error> {
            Ok(list(raw, key)?
                .unwrap_or_default()
                .iter()
                .map(|e| scope.item(e))
                .collect())
        };
        let (groups, aggs) = (bind("Groups")?, bind("Aggregates")?);
        // 1.5 prints grouping sets like a plain GROUP BY, without GROUPING() columns.
        let grouping = if self.version == Version::V2_0
            || single_set
            || groups.is_empty()
            || raw.name == "PERFECT_HASH_GROUP_BY"
            || self.single_set.contains(&raw.path)
        {
            Grouping::Single
        } else {
            Grouping::Unknown
        };
        let names = (grouping == Grouping::Single).then(|| {
            groups
                .iter()
                .chain(&aggs)
                .map(|it| it.name.clone())
                .collect::<Option<Vec<_>>>()
        });
        let trusted = groups.iter().chain(&aggs).map(|it| it.trusted).collect();
        let op = Operator::Aggregate {
            group_by: groups.into_iter().map(|it| it.expr).collect(),
            aggregates: Some(aggs.into_iter().map(|it| it.expr).collect()),
            grouping,
        };
        self.with_items(raw, op, input, names.flatten(), trusted)
    }

    fn window(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let input = self.lower_child(raw)?;
        let scope = self.scope(&input, false);
        let items: Vec<BoundItem> = required_list(raw, "Projections")?
            .iter()
            .map(|e| scope.item(e))
            .collect();
        let names = scope.names.clone().and_then(|mut names| {
            for it in &items {
                names.push(it.name.clone()?);
            }
            Some(names)
        });
        // Input fields pass through untrusted; only the window expressions are trusted.
        let trusted = vec![false; scope.names.as_ref().map_or(0, Vec::len)]
            .into_iter()
            .chain(items.iter().map(|it| it.trusted))
            .collect();
        let op = Operator::Window {
            exprs: Some(items.into_iter().map(|it| it.expr).collect()),
        };
        self.with_items(raw, op, &input, names, trusted)
    }

    fn filter(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let input = self.lower_child(raw)?;
        let scope = self.scope(&input, false);
        let mut conjuncts = Conjuncts::default();
        conjuncts.add(required_list(raw, "Expression")?, false);
        let exact = conjunction(&conjuncts.exact, &scope);
        let inexact = conjunction(&conjuncts.inexact, &scope);
        let stats = reported(raw)?;
        let out = match (exact, inexact) {
            (Some(predicate), None) => {
                self.pass_through(Operator::Filter { predicate }, &input, stats, mapped(raw)?)
            }
            (None, Some(predicate)) => self.pass_through(
                Operator::InexactFilter { predicate },
                &input,
                stats,
                mapped(raw)?,
            ),
            (Some(exact), Some(inexact)) => {
                let lower = self.pass_through(
                    Operator::Filter { predicate: exact },
                    &input,
                    unknown(stats),
                    primary(raw)?,
                );
                self.pass_through(
                    Operator::InexactFilter { predicate: inexact },
                    &lower,
                    stats,
                    synthesized(raw),
                )
            }
            (None, None) => return Err(format_error(&key_path(raw, "Expression"), "empty")),
        };
        if conjuncts.unbalanced() {
            self.nodes[out.id.0].schema = None;
            return Ok(Out {
                trusted: Vec::new(),
                ..out
            });
        }
        Ok(out)
    }

    fn top_n(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let input = self.lower_child(raw)?;
        let scope = self.scope(&input, false);
        let order_by = required_list(raw, "Order By")?
            .iter()
            .map(|e| scope.sort(e))
            .collect();
        let top = number(raw, "Top")?
            .ok_or_else(|| format_error(&key_path(raw, "Top"), "missing key"))?;
        let stats = reported(raw)?;
        let sort_stats = lower_stats(self.node(input.id).stats, stats);
        let sort = self.pass_through(
            Operator::Sort { order_by },
            &input,
            sort_stats,
            primary(raw)?,
        );
        let op = Operator::Limit {
            offset: number(raw, "Offset")?,
            fetch: Some(Fetch::Rows(top)),
        };
        Ok(self.pass_through(op, &sort, stats, synthesized(raw)))
    }

    fn union(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let inputs = self.lower_all(raw, 2)?;
        let mut stats = reported(raw)?;
        let total = |figure: fn(&Stats) -> Option<Rows>| {
            sum(inputs.iter().map(|id| figure(&self.node(*id).stats)))
        };
        stats.estimated_rows = stats.estimated_rows.or_else(|| total(|s| s.estimated_rows));
        stats.actual_rows = stats.actual_rows.or_else(|| total(|s| s.actual_rows));
        let schema = self.node(inputs[0]).schema.clone();
        let id = self.push(
            Operator::Union { all: true },
            inputs,
            schema,
            stats,
            mapped(raw)?,
        );
        Ok(Out {
            id,
            trusted: Vec::new(),
            shared: false,
        })
    }

    /// `raw`'s join type, and its conditions bound against both sides: split ones and
    /// unsplittable ones (`Opaque`).
    fn join_op(
        &self,
        raw: &RawNode,
        left: &Out,
        right: &Out,
    ) -> Result<(JoinType, Vec<JoinCondition>, Vec<Expr>), Error> {
        let join_type = join_type(raw)?;
        let entries = match list(raw, "Conditions")? {
            Some(e) => e,
            None => list(raw, "Condition")?.unwrap_or_default(),
        };
        let (ls, rs) = (self.scope(left, false), self.scope(right, false));
        let mut on = Vec::new();
        let mut filter = Vec::new();
        for e in entries {
            let split = e
                .balanced
                .then(|| parse_condition(&e.text, &|r| ls.resolve(r), &|r| rs.resolve(r)))
                .flatten();
            match split {
                Some((left, op, right)) => on.push(JoinCondition { left, op, right }),
                None => filter.push(Expr::Opaque(e.text)),
            }
        }
        Ok((join_type, on, filter))
    }

    fn cte(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let [definition, consumer] = children::<2>(raw)?;
        let name = required(raw, "CTE Name")?.to_string();
        let index = required(raw, "Table Index")?.to_string();
        let def = self.lower(definition)?;
        let schema = self.node(def.id).schema.clone();
        // The CTE's own figures describe the consumer; the Cte node has its input's rows.
        let stats = known(self.node(def.id).stats);
        let id = self.push(
            Operator::Cte { name: Some(name) },
            vec![def.id],
            schema,
            stats,
            mapped(raw)?,
        );
        let shared = Shared {
            target: id,
            record_on: id,
            trusted: def.trusted,
            readers: 0,
        };
        let outer = self.ctes.insert(index.clone(), shared);
        let out = self.lower(consumer);
        let shared = match outer {
            Some(outer) => self.ctes.insert(index, outer),
            None => self.ctes.remove(&index),
        };
        let out = out?;
        if shared.is_none_or(|s| s.readers == 0) {
            return Err(format_error(&raw.path, "CTE has no CTE_SCAN"));
        }
        Ok(out)
    }

    /// `REC_CTE` (children: base, step) becomes a `RecursiveUnion`; its `REC_CTE_SCAN`s
    /// become `WorkTable`s.
    fn rec_cte(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let [base, step] = children::<2>(raw)?;
        let index = required(raw, "Table Index")?.to_string();
        let id = RecursionId(self.next_recursion);
        self.next_recursion += 1;
        let base = self.lower(base)?;
        let schema = self.node(base.id).schema.clone();
        let recursion = Recursion {
            id,
            schema: schema.clone(),
            trusted: base.trusted.clone(),
            readers: 0,
        };
        let outer = self.recursions.insert(index.clone(), recursion);
        let step = self.lower(step);
        let recursion = match outer {
            Some(outer) => self.recursions.insert(index, outer),
            None => self.recursions.remove(&index),
        };
        let step = step?;
        if recursion.is_none_or(|r| r.readers == 0) {
            return Err(format_error(&raw.path, "REC_CTE has no REC_CTE_SCAN"));
        }
        let op = Operator::RecursiveUnion { id, mode: None };
        let id = self.push(
            op,
            vec![base.id, step.id],
            schema,
            reported(raw)?,
            mapped(raw)?,
        );
        Ok(Out {
            id,
            trusted: base.trusted,
            shared: false,
        })
    }

    fn rec_cte_scan(&mut self, raw: &RawNode) -> Result<Out, Error> {
        children::<0>(raw)?;
        let index = required(raw, "CTE Index")?;
        let recursion = self.recursions.get_mut(index).ok_or_else(|| {
            format_error(
                &key_path(raw, "CTE Index"),
                format!("no REC_CTE for CTE Index {index}"),
            )
        })?;
        recursion.readers += 1;
        let op = Operator::WorkTable { id: recursion.id };
        let (schema, trusted) = (recursion.schema.clone(), recursion.trusted.clone());
        let id = self.push(op, Vec::new(), schema, reported(raw)?, mapped(raw)?);
        Ok(Out {
            id,
            trusted,
            shared: false,
        })
    }

    /// An elided `CTE_SCAN` or `DELIM_SCAN`: an edge to the shared result it reads.
    fn reader(&mut self, raw: &RawNode, key: &str, delim: bool) -> Result<Out, Error> {
        children::<0>(raw)?;
        let index = required(raw, key)?;
        let elided = source(raw, true)?;
        let map = if delim {
            &mut self.delims
        } else {
            &mut self.ctes
        };
        let shared = map.get_mut(index).ok_or_else(|| {
            format_error(
                &key_path(raw, key),
                format!("no producer for {key} {index}"),
            )
        })?;
        shared.readers += 1;
        let out = Out {
            id: shared.target,
            trusted: shared.trusted.clone(),
            shared: true,
        };
        let record_on = shared.record_on;
        if let Origin::Engine { sources, .. } = &mut self.nodes[record_on.0].origin {
            sources.push(elided);
        }
        Ok(out)
    }

    fn delim_join(&mut self, raw: &RawNode) -> Result<Out, Error> {
        let [outer, join, distinct] = children::<3>(raw)?;
        let index = required(raw, "Delim Index")?.to_string();

        // O, shared by the join and D.
        let o = self.lower(outer)?;
        let schema = self.node(o.id).schema.clone();
        let stats = lower_stats(self.node(o.id).stats, reported(raw)?);
        let o_cte = self.push(
            Operator::Cte { name: None },
            vec![o.id],
            schema,
            stats,
            synthesized(raw),
        );
        let o_shared = Out {
            id: o_cte,
            trusted: o.trusted,
            shared: true,
        };

        // D, implicitly over O, read by the DELIM_SCANs.
        if !AGGREGATES.contains(&distinct.name.as_str()) || !distinct.children.is_empty() {
            return Err(format_error(
                &distinct.path,
                "expected a distinct aggregate without children",
            ));
        }
        // DuckDB generates D with a single grouping set.
        let d = self.aggregate(distinct, &o_shared, true)?;
        let scans = count_delim_scans(join, &index);
        if scans == 0 {
            return Err(format_error(&raw.path, "delim join has no DELIM_SCAN"));
        }
        let target = if scans > 1 {
            let schema = self.node(d.id).schema.clone();
            let stats = lower_stats(self.node(d.id).stats, reported(raw)?);
            let op = Operator::Cte { name: None };
            self.push(op, vec![d.id], schema, stats, synthesized(raw))
        } else {
            d.id
        };
        let shared = Shared {
            target,
            record_on: d.id,
            trusted: d.trusted,
            readers: 0,
        };
        let outer_delim = self.delims.insert(index.clone(), shared);

        // J, with its placeholder for O replaced by O's Cte.
        let result = self.delim_inner_join(raw, join, o_shared);
        match outer_delim {
            Some(outer) => self.delims.insert(index, outer),
            None => self.delims.remove(&index),
        };
        result
    }

    fn delim_inner_join(&mut self, raw: &RawNode, join: &RawNode, o: Out) -> Result<Out, Error> {
        if !JOINS.contains(&join.name.as_str()) {
            return Err(format_error(&join.path, "expected a join"));
        }
        let pair = children::<2>(join)?;
        let p = usize::from(raw.name == "RIGHT_DELIM_JOIN");
        let placeholder = &pair[p];
        if !placeholder.children.is_empty() {
            return Err(format_error(
                &placeholder.path,
                "expected a placeholder leaf",
            ));
        }
        let other = self.lower(&pair[1 - p])?;
        let (left, right) = if p == 0 { (o, other) } else { (other, o) };
        let (join_type, on, filter) = self.join_op(join, &left, &right)?;
        let op = Operator::Join {
            join_type,
            on,
            filter,
            correlation: None,
        };
        let (outer, inner) = (reported(raw)?, reported(join)?);
        let stats = Stats {
            estimated_rows: outer.estimated_rows.or(inner.estimated_rows),
            actual_rows: outer.actual_rows.or(inner.actual_rows),
        };
        let origin = Origin::Engine {
            sources: vec![
                source(raw, false)?,
                source(join, false)?,
                source(placeholder, true)?,
            ],
            expanded: false,
        };
        Ok(self.opaque_out(op, vec![left.id, right.id], stats, origin))
    }
}
