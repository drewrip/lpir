//! The plan DAG: nodes, operators, stats and origins.

use arrow_schema::SchemaRef;
use serde::{Deserialize, Serialize};

use crate::expr::{BinaryOp, Expr, SortExpr};

/// Index of a node in [`Plan::nodes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(pub usize);

/// A logical plan: a DAG of [`PlanNode`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// Engine the plan came from, e.g. `"duckdb"`.
    pub engine: String,
    /// Topologically ordered: every node's inputs have smaller ids than the node itself,
    /// so the graph is acyclic by construction. Every node is reachable from `root`.
    /// Only `Cte` nodes may have more than one parent.
    pub nodes: Vec<PlanNode>,
    pub root: NodeId,
}

impl Plan {
    /// Returns the node with the given id. Panics if it is out of range.
    pub fn node(&self, id: NodeId) -> &PlanNode {
        &self.nodes[id.0]
    }
}

/// One operator in the plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanNode {
    pub op: Operator,
    /// Ordered inputs. The node's *input row* is its inputs' output rows concatenated,
    /// unless the operator says otherwise; [`Expr::Column`] indexes it.
    pub inputs: Vec<NodeId>,
    /// Subquery inputs, referenced by [`Expr::Subquery`], [`Expr::Exists`],
    /// [`Expr::Quantified`] and [`Expr::ArraySubquery`] by index. They are not part of the
    /// input row. Same topological and parent rules as `inputs`.
    #[serde(default)]
    pub subqueries: Vec<SubqueryInput>,
    /// Output schema. `None` = arity and names unknown.
    pub schema: Option<SchemaRef>,
    /// This node's output row figures.
    pub stats: Stats,
    pub origin: Origin,
}

/// A subquery input of a [`PlanNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubqueryInput {
    pub input: NodeId,
    /// `Some(id)` = correlated: evaluated per evaluation of the owner, with the owner's
    /// evaluation row bound to `id`. `None` = uncorrelated, evaluated once.
    pub correlation: Option<CorrelationId>,
}

/// Names a correlation scope; unique within a plan. See [`Expr::OuterColumn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CorrelationId(pub u32);

/// Names a recursion; unique within a plan. See [`Operator::RecursiveUnion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RecursionId(pub u32);

/// Output row figures of a node. Each figure is independent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// `None` = the engine reported no output figure here.
    pub estimated_rows: Option<Rows>,
    /// `None` = the engine reported no output figure here (always `None` without ANALYZE).
    pub actual_rows: Option<Rows>,
}

/// A row figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rows {
    Known(u64),
    /// The engine reported figures, but because the adapter added or collapsed nodes
    /// this node's output can't be determined exactly.
    Unknown,
}

/// Where a node came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Origin {
    /// Derived from these engine operators, listed top-down. Contains more than one when
    /// operators were collapsed or elided into this node.
    /// `expanded` = this node is the primary node of an expansion.
    Engine {
        sources: Vec<SourceOperator>,
        expanded: bool,
    },
    /// Added by the adapter; did not exist in the engine plan.
    /// `expanded_from` is the name of the engine operator whose expansion produced it.
    Synthesized { expanded_from: String },
}

/// An engine operator a node was derived from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceOperator {
    /// Engine operator name, e.g. `"HASH_JOIN"`.
    pub name: String,
    /// The operator's raw details as reported by the engine.
    pub details: serde_json::Map<String, serde_json::Value>,
    /// The engine's own figures for this one operator (`Known` or `None`).
    pub stats: Stats,
    /// Folded into this node; not this node's producer.
    pub elided: bool,
}

/// A logical operator. Input counts are given per variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Operator {
    /// 0 inputs. Schema = scanned columns. `filters` are exact; their columns index the
    /// scan's own output.
    Scan {
        source: ScanSource,
        filters: Vec<Expr>,
    },
    /// 0 inputs; inline or precomputed rows.
    Values,
    /// 0 inputs; produces no rows.
    Empty,
    /// 1 input: the CTE's definition. Readers use this node's id as an input.
    /// Output == input. `name` is `None` for synthesized, unnamed CTEs.
    Cte { name: Option<String> },
    /// 1 input.
    Projection { exprs: Vec<Expr> },
    /// 1 input.
    Filter { predicate: Expr },
    /// 1 input. Passes every row satisfying `predicate`, and may also pass rows that don't.
    InexactFilter { predicate: Expr },
    /// 1 input. Output = groups ++ aggregates. `aggregates: None` = not reported; the
    /// schema is then `None` too.
    Aggregate {
        group_by: Vec<Expr>,
        aggregates: Option<Vec<Expr>>,
        grouping: Grouping,
    },
    /// 1 input. Output = input ++ exprs. `exprs: None` = not reported; the schema is then
    /// `None` too.
    Window { exprs: Option<Vec<Expr>> },
    /// 1 input.
    Sort { order_by: Vec<SortExpr> },
    /// 1 input. `None` = absent or not reported by the engine.
    Limit {
        offset: Option<u64>,
        fetch: Option<Fetch>,
    },
    /// 1 input. `method` is the engine's sample description, verbatim.
    Sample { method: String },
    /// 1 input. Expands list values; the engine doesn't report the expressions.
    Unnest,
    /// 1 input. A table function applied to an input (in-out function).
    TableFunction { name: String },
    /// 1 input; output == input. Keeps one row per distinct `on` value. `None` = keys not
    /// reported (a prefix of the columns, possibly all).
    Distinct { on: Option<Vec<Expr>> },
    /// 2 inputs. `on` conditions use per-side rows; `filter` holds residual predicates
    /// over the input 0 ++ input 1 row. A cross product is `Inner` with empty `on` and
    /// `filter`.
    ///
    /// `correlation: Some(id)` = dependent join: input 1 is evaluated once per row of
    /// input 0, with that row bound to `id` ([`Expr::OuterColumn`]). Its `join_type` is
    /// one where input 0 drives: `Inner`, `Left`, `LeftSemi`, `LeftAnti`, `Mark` or
    /// `Single`.
    Join {
        join_type: JoinType,
        on: Vec<JoinCondition>,
        filter: Vec<Expr>,
        correlation: Option<CorrelationId>,
    },
    /// 2 inputs.
    AsOfJoin {
        join_type: JoinType,
        on: Vec<JoinCondition>,
    },
    /// >=2 inputs. `all` = `UNION ALL` (bag), else `UNION` (set).
    Union { all: bool },
    /// >=2 inputs. Bag (`all`) or set intersection.
    Intersect { all: bool },
    /// 2 inputs: input 0 minus input 1, as bags (`all`) or sets.
    Except { all: bool },
    /// 2 inputs: base (0) and step (1). Output schema = input 0's; input 1's types must
    /// match.
    ///
    /// Evaluation: `R := base` (deduplicated for `Union`), `W := R`. Then repeat:
    /// `T := step(W)`; for `Union`, `T := distinct(T) − R`; stop if `T` is empty;
    /// `R := R ∪ T`, `W := T`. The output is `R`. [`Operator::WorkTable`] yields `W`, the
    /// previous iteration's new rows, not the accumulated result.
    ///
    /// `mode: None` = not reported; it may also hide engine-specific variants (e.g.
    /// DuckDB's `USING KEY`). The union's and the step's figures are totals over all
    /// iterations.
    RecursiveUnion {
        id: RecursionId,
        mode: Option<RecursionMode>,
    },
    /// 0 inputs. Inside the step (input 1) of the [`Operator::RecursiveUnion`] declaring
    /// `id`: the rows the previous iteration added. Schema = that union's.
    WorkTable { id: RecursionId },
}

/// The grouping sets of an [`Operator::Aggregate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grouping {
    /// Plain `GROUP BY` (or no groups). Output = group_by ++ aggregates.
    Single,
    /// One grouping per set; each set lists indices into `group_by`. Output =
    /// group_by ++ aggregates. Group columns not in a row's set are NULL.
    Sets(Vec<Vec<usize>>),
    /// The engine didn't say. Any sets over `group_by`, possibly with unreported
    /// `GROUPING()` output columns, so the node's schema is `None`.
    Unknown,
}

/// How a [`Operator::RecursiveUnion`] combines iterations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecursionMode {
    UnionAll,
    Union,
}

impl Operator {
    /// The operator's top-level expressions, in declaration order.
    pub(crate) fn exprs(&self) -> Vec<&Expr> {
        match self {
            Operator::Scan { filters, .. } => filters.iter().collect(),
            Operator::Projection { exprs } => exprs.iter().collect(),
            Operator::Window { exprs } => exprs.iter().flatten().collect(),
            Operator::Filter { predicate } | Operator::InexactFilter { predicate } => {
                vec![predicate]
            }
            Operator::Aggregate {
                group_by,
                aggregates,
                ..
            } => group_by.iter().chain(aggregates.iter().flatten()).collect(),
            Operator::Sort { order_by } => order_by.iter().map(|s| &s.expr).collect(),
            Operator::Distinct { on } => on.iter().flatten().collect(),
            Operator::Join { on, filter, .. } => {
                let mut all = conditions(on);
                all.extend(filter);
                all
            }
            Operator::AsOfJoin { on, .. } => conditions(on),
            Operator::Values
            | Operator::Empty
            | Operator::Cte { .. }
            | Operator::Limit { .. }
            | Operator::Sample { .. }
            | Operator::Unnest
            | Operator::TableFunction { .. }
            | Operator::Union { .. }
            | Operator::Intersect { .. }
            | Operator::Except { .. }
            | Operator::RecursiveUnion { .. }
            | Operator::WorkTable { .. } => Vec::new(),
        }
    }

    /// [`Operator::exprs`], mutably.
    pub(crate) fn exprs_mut(&mut self) -> Vec<&mut Expr> {
        match self {
            Operator::Scan { filters, .. } => filters.iter_mut().collect(),
            Operator::Projection { exprs } => exprs.iter_mut().collect(),
            Operator::Window { exprs } => exprs.iter_mut().flatten().collect(),
            Operator::Filter { predicate } | Operator::InexactFilter { predicate } => {
                vec![predicate]
            }
            Operator::Aggregate {
                group_by,
                aggregates,
                ..
            } => group_by
                .iter_mut()
                .chain(aggregates.iter_mut().flatten())
                .collect(),
            Operator::Sort { order_by } => order_by.iter_mut().map(|s| &mut s.expr).collect(),
            Operator::Distinct { on } => on.iter_mut().flatten().collect(),
            Operator::Join { on, filter, .. } => on
                .iter_mut()
                .flat_map(|c| [&mut c.left, &mut c.right])
                .chain(filter.iter_mut())
                .collect(),
            Operator::AsOfJoin { on, .. } => on
                .iter_mut()
                .flat_map(|c| [&mut c.left, &mut c.right])
                .collect(),
            Operator::Values
            | Operator::Empty
            | Operator::Cte { .. }
            | Operator::Limit { .. }
            | Operator::Sample { .. }
            | Operator::Unnest
            | Operator::TableFunction { .. }
            | Operator::Union { .. }
            | Operator::Intersect { .. }
            | Operator::Except { .. }
            | Operator::RecursiveUnion { .. }
            | Operator::WorkTable { .. } => Vec::new(),
        }
    }
}

fn conditions(on: &[JoinCondition]) -> Vec<&Expr> {
    on.iter().flat_map(|c| [&c.left, &c.right]).collect()
}

/// What a [`Operator::Scan`] reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ScanSource {
    Table(String),
    Function(String),
    /// `ROWS FROM (f1, …, fn)`: the functions' results zipped by their output position,
    /// shorter ones padded with NULLs. Names in order; empty = not reported. Which output
    /// columns belong to which function, and `WITH ORDINALITY`, aren't represented.
    RowsFrom(Vec<String>),
}

/// Row count of a [`Operator::Limit`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Fetch {
    Rows(u64),
    /// Exact engine text of the percentage, e.g. `"10.000000"`.
    Percent(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    LeftSemi,
    LeftAnti,
    RightSemi,
    RightAnti,
    Mark,
    Single,
}

/// `left <op> right`, where `left` is evaluated against input 0's output and `right`
/// against input 1's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinCondition {
    pub left: Expr,
    pub op: BinaryOp,
    pub right: Expr,
}
