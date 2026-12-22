//! lpir: an engine-agnostic logical plan IR.
//!
//! # Plans are DAGs
//! A [`Plan`] holds its [`PlanNode`]s in topological order: every node's inputs and
//! subquery inputs ([`PlanNode::subqueries`]) have smaller ids than the node itself, so the
//! graph is acyclic by construction, and every node is reachable from `root`. Sharing goes
//! through [`Operator::Cte`] nodes: a `Cte` has one input, the CTE's definition, and every
//! node reading it lists the `Cte`'s id among its inputs or subquery inputs. Only `Cte`
//! nodes may have more than one parent. A `Cte` says nothing about whether the engine
//! materializes or inlines it.
//!
//! # Subqueries and correlation
//! A node's subquery inputs are evaluated by its expressions ([`Expr::Subquery`],
//! [`Expr::Exists`], [`Expr::Quantified`], [`Expr::ArraySubquery`]); they are not part of
//! its input row. A *scope* declares a [`CorrelationId`] and binds one row to it:
//! - a dependent [`Operator::Join`] (`correlation: Some(id)`) binds each row of input 0
//!   while evaluating input 1;
//! - a correlated [`SubqueryInput`] binds its owner's evaluation row: the row the owner's
//!   expressions index (its input row, or a `Scan`'s own output).
//!
//! [`Expr::OuterColumn`] reads the bound row. It may appear anywhere in the scope's
//! correlated input, including nested scopes, but nowhere else, and that subtree is never
//! shared: every node from a reference up to its scope has exactly one parent. Each
//! `CorrelationId` is declared once.
//!
//! # Recursion
//! [`Operator::RecursiveUnion`] (base, step) declares a [`RecursionId`]; the step reads
//! the previous iteration's new rows through [`Operator::WorkTable`] leaves with that id,
//! under the same placement rules as outer columns. Each `RecursionId` is declared once,
//! and its step contains at least one `WorkTable`.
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
//! - `Known(n)`: exact, except for PostgreSQL's rounded totals (below).
//! - `Unknown`: the engine reported figures, but the adapter added or collapsed nodes, so
//!   this node's output can't be determined exactly.
//!
//! `actual_rows` is the total over all executions: a node evaluated several times (the
//! input 1 subtree of a dependent join, a correlated subquery, a recursive step, a
//! rescanned input) reports the rows of all of them. Estimates are per execution, so an
//! adapter reports `None` where an engine estimate doesn't describe the total.
//!
//! A `Cte`'s figures are its single output, however many parents read it. Nothing is
//! guessed, except that PostgreSQL's per-loop averages are multiplied back into rounded
//! totals (see [`postgres`]).
//!
//! # Adapter rules
//! Adapters map engine operators to nodes in one of four ways:
//! - **Map:** one engine operator to one node.
//! - **Collapse:** several engine operators that together implement one logical operator
//!   to one node. Absorbed operators sit between the collapsed ones, except for operators
//!   computing partial states of the collapsed node (e.g. partial aggregates), which may
//!   lie below its input.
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
//!   `Engine { sources, expanded: true }`, whose non-elided sources are the operator(s) it
//!   was mapped or collapsed from; the others are `Synthesized`.
//! - Nothing is elided into a synthesized node: an operator eliding into an expansion whose
//!   top is synthesized is recorded on the expansion's primary instead. Where a non-`Cte`
//!   node would get more than one parent, a synthesized `Cte { name: None }` is inserted
//!   above it.
//!
//! Row figures:
//! - Mapped: the source's figure, or an exact derivation if it reported none or one known
//!   not to count output rows (e.g. a `Union { all: true }` sums its inputs, a `Cte`
//!   equals its input).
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
//! Adapters: [`duckdb`], [`postgres`].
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
mod lower;
pub mod plan;
pub mod postgres;
pub mod schema;
pub mod verify;

pub use expr::{BinaryOp, Expr, Literal, Quantifier, SortExpr, UnaryOp};
pub use plan::{
    CorrelationId, Fetch, Grouping, JoinCondition, JoinType, NodeId, Operator, Origin, Plan,
    PlanNode, RecursionId, RecursionMode, Rows, ScanSource, SourceOperator, Stats, SubqueryInput,
};
pub use schema::{is_unknown, unknown_field};
pub use verify::{VerifyError, VerifyErrorKind, verify};
