//! lpir: an engine-agnostic logical plan IR.
//!
//! # Plans are DAGs
//! A [`Plan`] holds its [`PlanNode`]s in topological order: every node's inputs have
//! smaller ids than the node itself, so the graph is acyclic by construction, and every
//! node is reachable from `root`. Sharing goes through [`Operator::Cte`] nodes: a `Cte` has
//! one input, the CTE's definition, and every node reading it lists the `Cte`'s id among
//! its inputs. Only `Cte` nodes may have more than one parent. A `Cte` says nothing about
//! whether the engine materializes or inlines it.
//!
//! # Conventions
//! - A node's *input row* is its inputs' output rows concatenated, unless the operator
//!   says otherwise; [`Expr::Column`] indexes it. `Scan.filters` index the scan's own
//!   output. Join conditions evaluate `left` against input 0 and `right` against input 1.
//! - `PlanNode::schema` is the output schema (Arrow); `None` means arity and names are
//!   unknown.
//! - An unknown type is `DataType::Null` with field metadata
//!   `ARROW:extension:name = "lpir.unknown"` ([`unknown_field`], [`is_unknown`]). A plain
//!   `DataType::Null` field is a real NULL-typed column.
//! - [`Operator::InexactFilter`] passes every row satisfying its predicate, and may also
//!   pass rows that don't.
//! - [`Expr::Opaque`] is engine text that couldn't be parsed; [`Expr::UnresolvedColumn`] is
//!   a column known only by name.
//!
//! # Stats
//! [`Stats`] figures (`estimated_rows`, `actual_rows`, each independent) are the node's
//! output rows:
//! - `None`: the engine reported no output figure for this point, including figures known
//!   not to be output rows.
//! - `Known(n)`: exact.
//! - `Unknown`: the engine reported figures, but the adapter added or collapsed nodes, so
//!   this node's output can't be determined exactly.
//!
//! A `Cte`'s figures are its single output, however many parents read it. Nothing is
//! guessed.
//!
//! # Adapter rules
//! Adapters map engine operators to nodes in one of four ways:
//! - **Map:** one engine operator to one node.
//! - **Collapse:** several engine operators that together implement one logical operator
//!   to one node.
//! - **Elide:** an engine operator that is a logical no-op is folded into the node that
//!   produces its output: the node directly below it (e.g. identity projections), or the
//!   node it reads for operators that only re-read a shared result, which then becomes an
//!   edge from the reader's consumer to that node.
//! - **Expand:** one engine operator to a chain of nodes.
//!
//! Engine wrappers that aren't SQL operators are dropped. There is no catch-all operator:
//! an engine operator that fits none of these is an error.
//!
//! Every node records its [`Origin`]:
//! - Mapped, collapsed and elided-into nodes are `Engine { expanded: false }`, listing
//!   every engine operator they absorbed, top-down; elided ones are marked `elided`.
//! - In an expansion, the *primary* node (doing the main work) is
//!   `Engine { sources: [op], expanded: true }`; the others are `Synthesized`.
//! - Nothing is elided into a synthesized node. Where a non-`Cte` node would get more than
//!   one parent, a synthesized `Cte { name: None }` is inserted above it.
//!
//! Row figures:
//! - Mapped: the source's figure, or an exact derivation if it reported none (e.g. a
//!   `Union { all: true }` sums its inputs, a `Cte` equals its input).
//! - Collapsed: the figure of the topmost non-elided source that reported one.
//! - Elided-into: unchanged. Only operators whose output rows equal those of the node they
//!   fold into may be elided.
//! - Expanded: the top node gets the operator's figure; lower nodes get an exact derivation
//!   if one exists, otherwise `Unknown` if the operator reported the figure, else `None`.
//!
//! A figure the engine reported is never lost (except on elided operators, whose own
//! figures stay in [`SourceOperator::stats`]), and `Unknown` appears only on synthesized
//! nodes, expansion primaries and collapsed nodes. [`verify()`] checks these rules.
//!
//! Adapters: [`duckdb`].
//!
//! # Example
//! ```
//! use lpir::duckdb;
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let json = r#"[{"name": "DUMMY_SCAN", "children": [], "extra_info": {}}]"#;
//! // JSON from DuckDB 1.5's `EXPLAIN (FORMAT JSON) ...` or `EXPLAIN (ANALYZE, FORMAT JSON) ...`.
//! let plan = duckdb::parse(json, "1.5".parse()?)?;
//! println!("{plan}");
//! let result = lpir::verify(&plan);
//! # Ok(()) }
//! ```

mod display;
pub mod duckdb;
pub mod expr;
pub mod plan;
pub mod schema;
pub mod verify;

pub use expr::{BinaryOp, Expr, Literal, SortExpr, UnaryOp};
pub use plan::{
    Fetch, JoinCondition, JoinType, NodeId, Operator, Origin, Plan, PlanNode, Rows, ScanSource,
    SourceOperator, Stats,
};
pub use schema::{is_unknown, unknown_field};
pub use verify::{VerifyError, VerifyErrorKind, verify};
