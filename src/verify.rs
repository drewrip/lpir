//! Optional plan checks: structure, schemas and stats.

use arrow_schema::{DataType, Field, FieldRef};

use crate::expr::Expr;
use crate::plan::{Fetch, JoinCondition, JoinType, NodeId, Operator, Origin, Plan, Rows};
use crate::schema::is_unknown;

/// One failed check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError {
    pub node: NodeId,
    pub kind: VerifyErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyErrorKind {
    /// DAG invariants and input counts.
    Structure,
    /// Missing or unknown schemas, unresolved expressions, schema consistency.
    Schema,
    /// Row figures and origins.
    Stats,
}

/// Checks the plan's structure, schemas and stats, and collects every failure.
///
/// - Structure: `root` in range, inputs have smaller ids, every node reachable, input
///   counts match the operator, only `Cte` nodes have more than one parent.
/// - Schema: every schema known with no unknown types; no `Opaque` expressions;
///   `UnresolvedColumn` only in scan-level predicates; columns in range; output schemas
///   consistent with the operator (names and types, ignoring metadata).
/// - Stats: known `actual_rows` consistent with the inputs'; `Rows::Unknown` only on
///   synthesized nodes, expansion primaries and collapsed nodes; well-formed origins.
///
/// Plans with unknown types (e.g. from an adapter without type inference) always fail
/// the schema checks.
pub fn verify(plan: &Plan) -> Result<(), Vec<VerifyError>> {
    let mut v = Verifier {
        plan,
        errors: Vec::new(),
    };
    v.run();
    if v.errors.is_empty() {
        Ok(())
    } else {
        Err(v.errors)
    }
}

struct Verifier<'a> {
    plan: &'a Plan,
    errors: Vec<VerifyError>,
}

impl<'a> Verifier<'a> {
    fn err(&mut self, node: usize, kind: VerifyErrorKind, message: impl Into<String>) {
        self.errors.push(VerifyError {
            node: NodeId(node),
            kind,
            message: message.into(),
        });
    }

    fn run(&mut self) {
        let plan = self.plan;
        let nodes = &plan.nodes;
        let root = self.plan.root.0;
        if root >= nodes.len() {
            self.err(root, VerifyErrorKind::Structure, "root out of range");
            return;
        }
        // `sound[i]`: node i's inputs are valid and match its operator, so the schema
        // and stats checks can look at them.
        let mut sound = vec![true; nodes.len()];
        let mut parents = vec![0usize; nodes.len()];
        for (i, node) in nodes.iter().enumerate() {
            for input in &node.inputs {
                if input.0 >= i {
                    self.err(
                        i,
                        VerifyErrorKind::Structure,
                        format!("input @{} is not smaller than the node id", input.0),
                    );
                    sound[i] = false;
                } else {
                    parents[input.0] += 1;
                }
            }
            if !arity_ok(&node.op, node.inputs.len()) {
                self.err(
                    i,
                    VerifyErrorKind::Structure,
                    format!("wrong input count {}", node.inputs.len()),
                );
                sound[i] = false;
            }
        }
        let mut reached = vec![false; nodes.len()];
        let mut stack = vec![root];
        while let Some(i) = stack.pop() {
            if !std::mem::replace(&mut reached[i], true) {
                stack.extend(nodes[i].inputs.iter().map(|id| id.0).filter(|&j| j < i));
            }
        }
        for i in 0..nodes.len() {
            if !reached[i] {
                self.err(i, VerifyErrorKind::Structure, "unreachable from root");
            }
            if parents[i] > 1 && !matches!(nodes[i].op, Operator::Cte { .. }) {
                self.err(
                    i,
                    VerifyErrorKind::Structure,
                    format!("non-Cte node has {} parents", parents[i]),
                );
            }
        }
        for (i, sound) in sound.into_iter().enumerate() {
            self.check_origin(i);
            if sound {
                self.check_schema(i);
                self.check_rows(i);
            }
        }
    }

    fn fields(&self, id: NodeId) -> Option<&'a [FieldRef]> {
        let plan: &'a Plan = self.plan;
        plan.node(id).schema.as_ref().map(|s| &s.fields()[..])
    }

    /// The concatenated output fields of `inputs`, if all are known.
    fn row(&self, inputs: &[NodeId]) -> Option<Vec<FieldRef>> {
        let mut row = Vec::new();
        for &id in inputs {
            row.extend_from_slice(self.fields(id)?);
        }
        Some(row)
    }

    fn check_schema(&mut self, i: usize) {
        let plan = self.plan;
        let node = &plan.nodes[i];
        let Some(schema) = &node.schema else {
            self.err(i, VerifyErrorKind::Schema, "unknown schema");
            return;
        };
        let out = &schema.fields()[..];
        for f in out {
            if is_unknown(f) {
                self.err(
                    i,
                    VerifyErrorKind::Schema,
                    format!("field {} has an unknown type", f.name()),
                );
            }
        }

        let input_row = self.row(&node.inputs);
        let row = input_row.as_deref();
        match &node.op {
            Operator::Scan { filters, .. } => {
                for e in filters {
                    self.check_expr(i, e, Some(out), true);
                }
            }
            Operator::Filter { predicate } => self.check_expr(i, predicate, row, false),
            Operator::InexactFilter { predicate } => {
                let scan_level = matches!(plan.node(node.inputs[0]).op, Operator::Scan { .. });
                self.check_expr(i, predicate, row, scan_level);
            }
            Operator::Projection { exprs } | Operator::Window { exprs } => {
                for e in exprs {
                    self.check_expr(i, e, row, false);
                }
            }
            Operator::Aggregate {
                group_by,
                aggregates,
            } => {
                for e in group_by.iter().chain(aggregates) {
                    self.check_expr(i, e, row, false);
                }
            }
            Operator::Sort { order_by } => {
                for s in order_by {
                    self.check_expr(i, &s.expr, row, false);
                }
            }
            Operator::Join { on, filter, .. } => {
                self.check_conditions(i, on);
                for e in filter {
                    self.check_expr(i, e, row, false);
                }
            }
            Operator::AsOfJoin { on, .. } => self.check_conditions(i, on),
            _ => {}
        }
        if let Some(row) = row {
            self.check_output(i, out, row);
        }
    }

    fn check_conditions(&mut self, i: usize, on: &[JoinCondition]) {
        let plan = self.plan;
        let inputs = &plan.nodes[i].inputs;
        let (left, right) = (self.fields(inputs[0]), self.fields(inputs[1]));
        for c in on {
            self.check_expr(i, &c.left, left, false);
            self.check_expr(i, &c.right, right, false);
        }
    }

    /// Checks one expression against its row (`None` = unknown, already reported).
    fn check_expr(&mut self, i: usize, e: &Expr, row: Option<&[FieldRef]>, scan_level: bool) {
        match e {
            Expr::Column(c) => {
                if let Some(row) = row
                    && *c >= row.len()
                {
                    self.err(
                        i,
                        VerifyErrorKind::Schema,
                        format!("column {c} out of range ({} columns)", row.len()),
                    );
                }
            }
            Expr::UnresolvedColumn(name) => {
                if !scan_level {
                    self.err(
                        i,
                        VerifyErrorKind::Schema,
                        format!("unresolved column {name}"),
                    );
                }
            }
            Expr::Opaque(text) => {
                self.err(
                    i,
                    VerifyErrorKind::Schema,
                    format!("opaque expression {text:?}"),
                );
            }
            Expr::Literal(_) => {}
            Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => {
                self.check_expr(i, expr, row, scan_level)
            }
            Expr::Binary { left, right, .. } => {
                self.check_expr(i, left, row, scan_level);
                self.check_expr(i, right, row, scan_level);
            }
            Expr::Function { args, .. } => {
                for a in args {
                    self.check_expr(i, a, row, scan_level);
                }
            }
            Expr::Window {
                func,
                partition_by,
                order_by,
            } => {
                self.check_expr(i, func, row, scan_level);
                for e in partition_by {
                    self.check_expr(i, e, row, scan_level);
                }
                for s in order_by {
                    self.check_expr(i, &s.expr, row, scan_level);
                }
            }
        }
    }

    /// Output schema consistency with the input row.
    fn check_output(&mut self, i: usize, out: &[FieldRef], row: &[FieldRef]) {
        let plan = self.plan;
        let node = &plan.nodes[i];
        let ok = match &node.op {
            Operator::Cte { .. }
            | Operator::Filter { .. }
            | Operator::InexactFilter { .. }
            | Operator::Sort { .. }
            | Operator::Limit { .. }
            | Operator::Sample { .. }
            | Operator::PositionalJoin => same(out, row),
            Operator::Projection { exprs } => {
                out.len() == exprs.len() && bare_types_kept(exprs, out, row)
            }
            Operator::Aggregate {
                group_by,
                aggregates,
            } => {
                out.len() == group_by.len() + aggregates.len()
                    && bare_types_kept(group_by, out, row)
            }
            Operator::Window { exprs } => {
                out.len() == row.len() + exprs.len() && same(&out[..row.len()], row)
            }
            Operator::Join { join_type, .. } | Operator::AsOfJoin { join_type, .. } => {
                let left_len = self.fields(node.inputs[0]).map_or(0, <[_]>::len);
                let (left, right) = row.split_at(left_len);
                match join_type {
                    JoinType::Inner
                    | JoinType::Left
                    | JoinType::Right
                    | JoinType::Full
                    | JoinType::Single => same(out, row),
                    JoinType::LeftSemi | JoinType::LeftAnti => same(out, left),
                    JoinType::RightSemi | JoinType::RightAnti => same(out, right),
                    JoinType::Mark => {
                        out.len() == left.len() + 1
                            && same(&out[..left.len()], left)
                            && out[left.len()].data_type() == &DataType::Boolean
                    }
                }
            }
            Operator::Union { .. } => node.inputs.iter().all(|&id| {
                self.fields(id).is_some_and(|f| {
                    f.len() == out.len()
                        && f.iter()
                            .zip(out)
                            .all(|(a, b)| a.data_type() == b.data_type())
                })
            }),
            Operator::Scan { .. }
            | Operator::Values
            | Operator::Empty
            | Operator::Unnest
            | Operator::TableFunction { .. } => true,
        };
        if !ok {
            self.err(
                i,
                VerifyErrorKind::Schema,
                "output schema inconsistent with the operator and its inputs",
            );
        }
    }

    fn check_rows(&mut self, i: usize) {
        let plan = self.plan;
        let node = &plan.nodes[i];
        let known = |id: NodeId| match plan.node(id).stats.actual_rows {
            Some(Rows::Known(n)) => Some(n),
            _ => None,
        };
        let Some(Rows::Known(out)) = node.stats.actual_rows else {
            return;
        };
        let first = node.inputs.first().and_then(|&id| known(id));
        let ok = match &node.op {
            Operator::Cte { .. }
            | Operator::Projection { .. }
            | Operator::Sort { .. }
            | Operator::Window { .. } => first.is_none_or(|n| out == n),
            Operator::Filter { .. } | Operator::InexactFilter { .. } | Operator::Sample { .. } => {
                first.is_none_or(|n| out <= n)
            }
            Operator::Limit { fetch, .. } => {
                first.is_none_or(|n| out <= n) && !matches!(fetch, Some(Fetch::Rows(f)) if out > *f)
            }
            Operator::Union { all } => {
                let sum: Option<u128> = node
                    .inputs
                    .iter()
                    .map(|&id| known(id).map(u128::from))
                    .sum();
                sum.is_none_or(|s| {
                    if *all {
                        u128::from(out) == s
                    } else {
                        u128::from(out) <= s
                    }
                })
            }
            _ => true,
        };
        if !ok {
            self.err(
                i,
                VerifyErrorKind::Stats,
                "actual_rows inconsistent with the inputs",
            );
        }
    }

    fn check_origin(&mut self, i: usize) {
        let plan = self.plan;
        let node = &plan.nodes[i];
        let unknown_allowed = match &node.origin {
            Origin::Synthesized { .. } => true,
            Origin::Engine { sources, expanded } => {
                let producers = sources.iter().filter(|s| !s.elided).count();
                if producers == 0 {
                    self.err(i, VerifyErrorKind::Stats, "origin has no non-elided source");
                }
                if *expanded && sources.len() != 1 {
                    self.err(
                        i,
                        VerifyErrorKind::Stats,
                        "expanded origin must have exactly one source",
                    );
                }
                *expanded || producers >= 2
            }
        };
        let stats = node.stats;
        if !unknown_allowed
            && (stats.estimated_rows == Some(Rows::Unknown)
                || stats.actual_rows == Some(Rows::Unknown))
        {
            self.err(i, VerifyErrorKind::Stats, "Rows::Unknown on a mapped node");
        }
    }
}

fn arity_ok(op: &Operator, n: usize) -> bool {
    match op {
        Operator::Scan { .. } | Operator::Values | Operator::Empty => n == 0,
        Operator::Join { .. } | Operator::AsOfJoin { .. } => n == 2,
        Operator::PositionalJoin | Operator::Union { .. } => n >= 2,
        _ => n == 1,
    }
}

fn field_eq(a: &Field, b: &Field) -> bool {
    a.name() == b.name() && a.data_type() == b.data_type()
}

fn same(a: &[FieldRef], b: &[FieldRef]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| field_eq(a, b))
}

/// Bare `Column(i)` items keep the type of input field `i`.
fn bare_types_kept(exprs: &[Expr], out: &[FieldRef], row: &[FieldRef]) -> bool {
    exprs.iter().zip(out).all(|(e, f)| match e {
        Expr::Column(c) => row.get(*c).is_none_or(|r| r.data_type() == f.data_type()),
        _ => true,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_schema::Schema;

    use super::*;
    use crate::expr::{BinaryOp, Literal};
    use crate::plan::{JoinCondition, PlanNode, ScanSource, SourceOperator, Stats};
    use crate::schema::unknown_field;

    fn node(op: Operator, inputs: &[usize], fields: Vec<Field>, rows: u64) -> PlanNode {
        PlanNode {
            op,
            inputs: inputs.iter().map(|&i| NodeId(i)).collect(),
            schema: Some(Arc::new(Schema::new(fields))),
            stats: Stats {
                estimated_rows: None,
                actual_rows: Some(Rows::Known(rows)),
            },
            origin: Origin::Engine {
                sources: vec![SourceOperator {
                    name: "OP".into(),
                    details: Default::default(),
                    stats: Stats::default(),
                    elided: false,
                }],
                expanded: false,
            },
        }
    }

    fn a() -> Field {
        Field::new("a", DataType::Int32, true)
    }

    fn b() -> Field {
        Field::new("b", DataType::Utf8, true)
    }

    /// Scan -> Cte read twice by a self-join -> Projection.
    fn typed_dag() -> Plan {
        let gt = Expr::Binary {
            op: BinaryOp::Gt,
            left: Box::new(Expr::Column(0)),
            right: Box::new(Expr::Literal(Literal::Number("1".into()))),
        };
        let scan = Operator::Scan {
            source: ScanSource::Table("t".into()),
            filters: vec![gt],
        };
        let join = Operator::Join {
            join_type: JoinType::Inner,
            on: vec![JoinCondition {
                left: Expr::Column(0),
                op: BinaryOp::Eq,
                right: Expr::Column(0),
            }],
            filter: vec![],
        };
        let projection = Operator::Projection {
            exprs: vec![Expr::Column(0), Expr::Column(3)],
        };
        Plan {
            engine: "test".into(),
            nodes: vec![
                node(scan, &[], vec![a(), b()], 10),
                node(Operator::Cte { name: None }, &[0], vec![a(), b()], 10),
                node(join, &[1, 1], vec![a(), b(), a(), b()], 10),
                node(projection, &[2], vec![a(), b()], 10),
            ],
            root: NodeId(3),
        }
    }

    fn kinds(plan: &Plan) -> Vec<VerifyErrorKind> {
        verify(plan)
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    #[test]
    fn typed_dag_passes() {
        assert_eq!(verify(&typed_dag()), Ok(()));

        // A real NULL-typed column is not an unknown type.
        let mut plan = typed_dag();
        let Operator::Projection { exprs } = &mut plan.nodes[3].op else {
            unreachable!()
        };
        exprs.push(Expr::Literal(Literal::Null));
        let fields = vec![a(), b(), Field::new("n", DataType::Null, true)];
        plan.nodes[3].schema = Some(Arc::new(Schema::new(fields)));
        assert_eq!(verify(&plan), Ok(()));
    }

    #[test]
    fn failures() {
        use VerifyErrorKind as K;

        let mut plan = typed_dag();
        plan.nodes[1].op = Operator::Filter {
            predicate: Expr::Literal(Literal::Boolean(true)),
        };
        assert_eq!(kinds(&plan), [K::Structure]);

        let mut plan = typed_dag();
        plan.nodes[3].schema = Some(Arc::new(Schema::new(vec![a(), unknown_field("b")])));
        let found = kinds(&plan);
        assert!(!found.is_empty() && found.iter().all(|k| *k == K::Schema));

        let mut plan = typed_dag();
        plan.nodes[1].inputs = vec![NodeId(1)];
        assert!(kinds(&plan).contains(&K::Structure));

        let mut plan = typed_dag();
        plan.nodes.push(node(Operator::Values, &[], vec![], 0));
        assert_eq!(kinds(&plan), [K::Structure]);

        let mut plan = typed_dag();
        plan.nodes[3].op = Operator::Projection {
            exprs: vec![Expr::Column(0), Expr::Column(4)],
        };
        assert_eq!(kinds(&plan), [K::Schema]);

        let mut plan = typed_dag();
        let Operator::Join { join_type, .. } = &mut plan.nodes[2].op else {
            unreachable!()
        };
        *join_type = JoinType::LeftSemi;
        assert_eq!(kinds(&plan), [K::Schema]);

        let mut plan = typed_dag();
        plan.nodes[3].stats.actual_rows = Some(Rows::Known(9));
        assert_eq!(kinds(&plan), [K::Stats]);

        let mut plan = typed_dag();
        plan.nodes[0].stats.estimated_rows = Some(Rows::Unknown);
        assert_eq!(kinds(&plan), [K::Stats]);
    }
}
