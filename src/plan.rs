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
    /// Output schema. `None` = arity and names unknown.
    pub schema: Option<SchemaRef>,
    /// This node's output row figures.
    pub stats: Stats,
    pub origin: Origin,
}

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
    /// 1 input. Output = groups ++ aggregates.
    Aggregate {
        group_by: Vec<Expr>,
        aggregates: Vec<Expr>,
    },
    /// 1 input. Output = input ++ exprs.
    Window { exprs: Vec<Expr> },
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
    /// 2 inputs. `on` conditions use per-side rows; `filter` holds residual predicates
    /// over the input 0 ++ input 1 row. A cross product is `Inner` with empty `on` and
    /// `filter`.
    Join {
        join_type: JoinType,
        on: Vec<JoinCondition>,
        filter: Vec<Expr>,
    },
    /// 2 inputs.
    AsOfJoin {
        join_type: JoinType,
        on: Vec<JoinCondition>,
    },
    /// >=2 inputs; row i of each input side by side.
    PositionalJoin,
    /// >=2 inputs. `all` = `UNION ALL` (bag), else `UNION` (set).
    Union { all: bool },
}

/// What a [`Operator::Scan`] reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ScanSource {
    Table(String),
    Function(String),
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
