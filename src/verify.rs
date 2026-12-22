//! Optional plan checks: structure, schemas and stats.

use std::collections::HashMap;

use arrow_schema::{DataType, Field, FieldRef};

use crate::expr::Expr;
use crate::plan::{
    CorrelationId, Fetch, Grouping, JoinCondition, JoinType, NodeId, Operator, Origin, Plan,
    PlanNode, RecursionId, RecursionMode, Rows, SourceOperator,
};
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
    /// DAG invariants, input counts, scopes and recursions.
    Structure,
    /// Missing or unknown schemas, unresolved expressions, schema consistency.
    Schema,
    /// Row figures and origins.
    Stats,
}

/// Checks the plan's structure, schemas and stats, and collects every failure.
///
/// - Structure: `root` in range; inputs and subquery inputs have smaller ids; every node
///   reachable; input counts match the operator; only `Cte` nodes have more than one
///   parent (subquery edges count); subquery indices in expressions in range; each
///   [`CorrelationId`] declared at most once and every [`Expr::OuterColumn`] inside its
///   scope's correlated input, with one parent per node on the way; dependent joins of a
///   type where input 0 drives; grouping-set indices in range and `Grouping::Unknown`
///   only with an unknown schema; each [`RecursionId`] declared by exactly one
///   `RecursiveUnion` whose step reaches at least one `WorkTable`, every `WorkTable`
///   inside its union's step, with one parent per node on the way.
/// - Schema: every schema known with no unknown types; no `Opaque` expressions;
///   `UnresolvedColumn` only in scan-level predicates; columns, outer columns and subquery
///   columns in range; output schemas consistent with the operator (names and types,
///   ignoring metadata).
/// - Stats: known `actual_rows` consistent with the inputs' (skipping figures rounded by
///   the adapter: PostgreSQL's under `Actual Loops > 1`); `Rows::Unknown` only on
///   synthesized nodes, expansion primaries and collapsed nodes; well-formed origins.
///
/// Plans with unknown types (e.g. from an adapter without type inference) always fail
/// the schema checks.
pub fn verify(plan: &Plan) -> Result<(), Vec<VerifyError>> {
    let mut v = Verifier {
        plan,
        errors: Vec::new(),
        bound: HashMap::new(),
        rescanned: plan.engine == "postgres"
            && plan.nodes.iter().any(|n| sources(n).any(|s| loops(s) > 1)),
    };
    v.run();
    if v.errors.is_empty() {
        Ok(())
    } else {
        Err(v.errors)
    }
}

/// An edge from a parent: its `inputs[i]` or its `subqueries[i]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    Input(usize),
    Subquery(usize),
}

/// A scope: the node declaring it and the edge to the scope's correlated input.
#[derive(Clone, Copy)]
struct Scope {
    node: usize,
    edge: Edge,
}

struct Verifier<'a> {
    plan: &'a Plan,
    errors: Vec<VerifyError>,
    /// The row each declared correlation binds (`None` = unknown).
    bound: HashMap<CorrelationId, Option<Vec<FieldRef>>>,
    /// Some PostgreSQL operator ran more than once, so some figures are rounded.
    rescanned: bool,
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
        let mut parents: Vec<Vec<(usize, Edge)>> = vec![Vec::new(); nodes.len()];
        for (i, node) in nodes.iter().enumerate() {
            let edges = node
                .inputs
                .iter()
                .enumerate()
                .map(|(k, id)| (*id, Edge::Input(k)))
                .chain(
                    node.subqueries
                        .iter()
                        .enumerate()
                        .map(|(k, s)| (s.input, Edge::Subquery(k))),
                );
            for (input, edge) in edges {
                if input.0 >= i {
                    self.err(
                        i,
                        VerifyErrorKind::Structure,
                        format!("input @{} is not smaller than the node id", input.0),
                    );
                    sound[i] = false;
                } else {
                    parents[input.0].push((i, edge));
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
                let node = &nodes[i];
                let edges = node
                    .inputs
                    .iter()
                    .chain(node.subqueries.iter().map(|s| &s.input));
                stack.extend(edges.map(|id| id.0).filter(|&j| j < i));
            }
        }
        for i in 0..nodes.len() {
            if !reached[i] {
                self.err(i, VerifyErrorKind::Structure, "unreachable from root");
            }
            if parents[i].len() > 1 && !matches!(nodes[i].op, Operator::Cte { .. }) {
                self.err(
                    i,
                    VerifyErrorKind::Structure,
                    format!("non-Cte node has {} parents", parents[i].len()),
                );
            }
        }
        self.check_scopes(&parents, &sound);
        self.check_recursions(&parents);
        for (i, sound) in sound.into_iter().enumerate() {
            self.check_node_structure(i);
            self.check_origin(i);
            if sound {
                self.check_schema(i);
                self.check_rows(i);
            }
        }
    }

    /// Correlation declarations and the placement of their references.
    fn check_scopes(&mut self, parents: &[Vec<(usize, Edge)>], sound: &[bool]) {
        let plan = self.plan;
        let mut scopes: HashMap<CorrelationId, Scope> = HashMap::new();
        for (i, node) in plan.nodes.iter().enumerate() {
            let mut declared = Vec::new();
            if let Operator::Join {
                correlation: Some(c),
                ..
            } = node.op
            {
                declared.push((c, Edge::Input(1)));
            }
            for (k, s) in node.subqueries.iter().enumerate() {
                if let Some(c) = s.correlation {
                    declared.push((c, Edge::Subquery(k)));
                }
            }
            for (c, edge) in declared {
                if scopes.insert(c, Scope { node: i, edge }).is_some() {
                    self.err(
                        i,
                        VerifyErrorKind::Structure,
                        format!("correlation ${} declared more than once", c.0),
                    );
                }
                let row = if !sound[i] {
                    None
                } else {
                    match edge {
                        Edge::Input(_) => self.fields(node.inputs[0]).map(<[_]>::to_vec),
                        Edge::Subquery(_) => self.eval_row(i),
                    }
                };
                self.bound.insert(c, row);
            }
        }
        for (i, node) in plan.nodes.iter().enumerate() {
            let mut refs = Vec::new();
            for e in node.op.exprs() {
                e.walk(&mut |e| {
                    if let Expr::OuterColumn { correlation, .. } = e {
                        refs.push(*correlation);
                    }
                });
            }
            refs.sort();
            refs.dedup();
            for c in refs {
                let Some(&scope) = scopes.get(&c) else {
                    self.err(
                        i,
                        VerifyErrorKind::Structure,
                        format!("correlation ${} is not declared", c.0),
                    );
                    continue;
                };
                if let Err(message) = enclosed(parents, i, scope) {
                    self.err(
                        i,
                        VerifyErrorKind::Structure,
                        format!("reference to ${}: {message}", c.0),
                    );
                }
            }
        }
    }

    /// Recursion declarations and the placement of their work tables.
    fn check_recursions(&mut self, parents: &[Vec<(usize, Edge)>]) {
        let plan = self.plan;
        let mut unions: HashMap<RecursionId, usize> = HashMap::new();
        for (i, node) in plan.nodes.iter().enumerate() {
            if let Operator::RecursiveUnion { id, .. } = node.op
                && unions.insert(id, i).is_some()
            {
                self.err(
                    i,
                    VerifyErrorKind::Structure,
                    format!("recursion $r{} declared more than once", id.0),
                );
            }
        }
        let mut readers: HashMap<RecursionId, usize> = HashMap::new();
        for (i, node) in plan.nodes.iter().enumerate() {
            let Operator::WorkTable { id } = node.op else {
                continue;
            };
            *readers.entry(id).or_default() += 1;
            let Some(&union) = unions.get(&id) else {
                self.err(
                    i,
                    VerifyErrorKind::Structure,
                    format!("recursion $r{} is not declared", id.0),
                );
                continue;
            };
            let scope = Scope {
                node: union,
                edge: Edge::Input(1),
            };
            if let Err(message) = enclosed(parents, i, scope) {
                self.err(
                    i,
                    VerifyErrorKind::Structure,
                    format!("work table: {message}"),
                );
            }
        }
        for (id, union) in unions {
            if !readers.contains_key(&id) {
                self.err(union, VerifyErrorKind::Structure, "step has no WorkTable");
            }
        }
    }

    /// Per-node structure: subquery indices, dependent join types, grouping sets.
    fn check_node_structure(&mut self, i: usize) {
        let plan = self.plan;
        let node = &plan.nodes[i];
        let count = node.subqueries.len();
        let mut bad = Vec::new();
        for e in node.op.exprs() {
            e.walk(&mut |e| match e {
                Expr::Subquery { subquery, .. }
                | Expr::Exists { subquery }
                | Expr::ArraySubquery { subquery }
                | Expr::Quantified { subquery, .. }
                    if *subquery >= count =>
                {
                    bad.push(*subquery)
                }
                _ => {}
            });
        }
        for k in bad {
            self.err(
                i,
                VerifyErrorKind::Structure,
                format!("subquery {k} out of range ({count} subqueries)"),
            );
        }
        match &node.op {
            Operator::Join {
                join_type,
                correlation: Some(_),
                ..
            } if !matches!(
                join_type,
                JoinType::Inner
                    | JoinType::Left
                    | JoinType::LeftSemi
                    | JoinType::LeftAnti
                    | JoinType::Mark
                    | JoinType::Single
            ) =>
            {
                self.err(
                    i,
                    VerifyErrorKind::Structure,
                    format!("dependent join of type {join_type:?}"),
                );
            }
            Operator::Aggregate {
                group_by, grouping, ..
            } => match grouping {
                Grouping::Sets(sets) if sets.iter().flatten().any(|&k| k >= group_by.len()) => self
                    .err(
                        i,
                        VerifyErrorKind::Structure,
                        "grouping set index out of range",
                    ),
                Grouping::Unknown if node.schema.is_some() => self.err(
                    i,
                    VerifyErrorKind::Structure,
                    "unknown grouping with a known schema",
                ),
                _ => {}
            },
            _ => {}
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

    /// The row node `i`'s expressions index: a scan's own output, otherwise its input row.
    fn eval_row(&self, i: usize) -> Option<Vec<FieldRef>> {
        let node = &self.plan.nodes[i];
        match node.op {
            Operator::Scan { .. } => self.fields(NodeId(i)).map(<[_]>::to_vec),
            _ => self.row(&node.inputs),
        }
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
            Operator::InexactFilter { predicate } => {
                let scan_level = matches!(plan.node(node.inputs[0]).op, Operator::Scan { .. });
                self.check_expr(i, predicate, row, scan_level);
            }
            Operator::Join { on, filter, .. } => {
                self.check_conditions(i, on);
                for e in filter {
                    self.check_expr(i, e, row, false);
                }
            }
            Operator::AsOfJoin { on, .. } => self.check_conditions(i, on),
            op => {
                for e in op.exprs() {
                    self.check_expr(i, e, row, false);
                }
            }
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
        let mut problems = Vec::new();
        e.walk(&mut |e| match e {
            Expr::Column(c) => {
                if let Some(row) = row
                    && *c >= row.len()
                {
                    problems.push(format!("column {c} out of range ({} columns)", row.len()));
                }
            }
            Expr::UnresolvedColumn(name) if !scan_level => {
                problems.push(format!("unresolved column {name}"))
            }
            Expr::Opaque(text) => problems.push(format!("opaque expression {text:?}")),
            Expr::OuterColumn { correlation, index } => {
                if let Some(Some(bound)) = self.bound.get(correlation)
                    && *index >= bound.len()
                {
                    problems.push(format!(
                        "outer column ${}#{index} out of range ({} columns)",
                        correlation.0,
                        bound.len()
                    ));
                }
            }
            Expr::Subquery {
                subquery, column, ..
            }
            | Expr::Quantified {
                subquery, column, ..
            } => {
                let input = self.plan.nodes[i].subqueries.get(*subquery);
                if let Some(fields) = input.and_then(|s| self.fields(s.input))
                    && *column >= fields.len()
                {
                    problems.push(format!(
                        "subquery column {column} out of range ({} columns)",
                        fields.len()
                    ));
                }
            }
            _ => {}
        });
        for p in problems {
            self.err(i, VerifyErrorKind::Schema, p);
        }
    }

    /// Output schema consistency with the input row.
    fn check_output(&mut self, i: usize, out: &[FieldRef], row: &[FieldRef]) {
        let plan = self.plan;
        let node = &plan.nodes[i];
        let types_match = |id: NodeId| {
            self.fields(id).is_some_and(|f| {
                f.len() == out.len()
                    && f.iter()
                        .zip(out)
                        .all(|(a, b)| a.data_type() == b.data_type())
            })
        };
        let ok = match &node.op {
            Operator::Cte { .. }
            | Operator::Filter { .. }
            | Operator::InexactFilter { .. }
            | Operator::Sort { .. }
            | Operator::Limit { .. }
            | Operator::Sample { .. }
            | Operator::Distinct { .. } => same(out, row),
            Operator::Projection { exprs } => {
                out.len() == exprs.len() && bare_types_kept(exprs, out, row)
            }
            Operator::Aggregate {
                group_by,
                aggregates: Some(aggregates),
                ..
            } => {
                out.len() == group_by.len() + aggregates.len()
                    && bare_types_kept(group_by, out, row)
            }
            Operator::Window { exprs: Some(exprs) } => {
                out.len() == row.len() + exprs.len() && same(&out[..row.len()], row)
            }
            Operator::Aggregate {
                aggregates: None, ..
            }
            | Operator::Window { exprs: None } => false,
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
            Operator::Union { .. } | Operator::Intersect { .. } | Operator::Except { .. } => {
                node.inputs.iter().all(|&id| types_match(id))
            }
            Operator::RecursiveUnion { .. } => {
                self.fields(node.inputs[0]).is_some_and(|f| same(out, f))
                    && types_match(node.inputs[1])
            }
            Operator::WorkTable { id } => plan
                .nodes
                .iter()
                .position(|n| matches!(n.op, Operator::RecursiveUnion { id: u, .. } if u == *id))
                .is_none_or(|u| types_match(NodeId(u))),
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

    /// Whether node `i`'s `actual_rows` may be rounded: it comes from a PostgreSQL operator
    /// with `Actual Loops > 1`, or is synthesized (no loops of its own) in a plan with one.
    fn rounded(&self, i: usize) -> bool {
        let node = &self.plan.nodes[i];
        self.rescanned
            && (matches!(node.origin, Origin::Synthesized { .. })
                || sources(node).any(|s| loops(s) > 1))
    }

    fn check_rows(&mut self, i: usize) {
        let plan = self.plan;
        let node = &plan.nodes[i];
        let known = |id: NodeId| match plan.node(id).stats.actual_rows {
            Some(Rows::Known(n)) if !self.rounded(id.0) => Some(n),
            _ => None,
        };
        let Some(Rows::Known(out)) = node.stats.actual_rows else {
            return;
        };
        if self.rounded(i) {
            return;
        }
        let first = node.inputs.first().and_then(|&id| known(id));
        let ok = match &node.op {
            Operator::Cte { .. }
            | Operator::Projection { .. }
            | Operator::Sort { .. }
            | Operator::Window { .. } => first.is_none_or(|n| out == n),
            Operator::Filter { .. }
            | Operator::InexactFilter { .. }
            | Operator::Sample { .. }
            | Operator::Distinct { .. }
            | Operator::Except { .. } => first.is_none_or(|n| out <= n),
            Operator::Intersect { .. } => node
                .inputs
                .iter()
                .all(|&id| known(id).is_none_or(|n| out <= n)),
            Operator::RecursiveUnion {
                mode: Some(RecursionMode::UnionAll),
                ..
            } => first.is_none_or(|n| out >= n),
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

/// A node's engine operators (none if synthesized).
fn sources(node: &PlanNode) -> impl Iterator<Item = &SourceOperator> {
    match &node.origin {
        Origin::Engine { sources, .. } => sources.as_slice(),
        Origin::Synthesized { .. } => &[],
    }
    .iter()
}

/// A PostgreSQL operator's `Actual Loops` (0 if absent).
fn loops(source: &SourceOperator) -> u64 {
    source
        .details
        .get("Actual Loops")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

/// Whether node `from` lies in `scope`'s correlated input: walking up from `from`, every
/// node has exactly one parent, until the scope is reached through its correlated edge.
fn enclosed(parents: &[Vec<(usize, Edge)>], from: usize, scope: Scope) -> Result<(), String> {
    let mut cur = from;
    loop {
        match parents[cur].as_slice() {
            [] => return Err("not inside its scope".to_string()),
            [(parent, edge)] if *parent == scope.node => {
                return if *edge == scope.edge {
                    Ok(())
                } else {
                    Err("not inside its scope's correlated input".to_string())
                };
            }
            [(parent, _)] => cur = *parent,
            _ => return Err(format!("@{cur} on the path to its scope is shared")),
        }
    }
}

fn arity_ok(op: &Operator, n: usize) -> bool {
    match op {
        Operator::Scan { .. } | Operator::Values | Operator::Empty | Operator::WorkTable { .. } => {
            n == 0
        }
        Operator::Join { .. }
        | Operator::AsOfJoin { .. }
        | Operator::Except { .. }
        | Operator::RecursiveUnion { .. } => n == 2,
        Operator::Union { .. } | Operator::Intersect { .. } => n >= 2,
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
    use crate::plan::{JoinCondition, PlanNode, ScanSource, SourceOperator, Stats, SubqueryInput};
    use crate::schema::unknown_field;

    fn node(op: Operator, inputs: &[usize], fields: Vec<Field>, rows: u64) -> PlanNode {
        PlanNode {
            op,
            inputs: inputs.iter().map(|&i| NodeId(i)).collect(),
            subqueries: Vec::new(),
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
            correlation: None,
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

    fn scan(name: &str, filters: Vec<Expr>) -> Operator {
        Operator::Scan {
            source: ScanSource::Table(name.into()),
            filters,
        }
    }

    fn eq(left: Expr, right: Expr) -> Expr {
        Expr::Binary {
            op: BinaryOp::Eq,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    fn outer(c: u32, index: usize) -> Expr {
        Expr::OuterColumn {
            correlation: CorrelationId(c),
            index,
        }
    }

    fn join(join_type: JoinType, correlation: Option<u32>) -> Operator {
        Operator::Join {
            join_type,
            on: vec![],
            filter: vec![],
            correlation: correlation.map(CorrelationId),
        }
    }

    /// t joined to `u WHERE u.a = $c1.a`, dependent on t's rows.
    fn dependent_join() -> Plan {
        Plan {
            engine: "test".into(),
            nodes: vec![
                node(scan("t", vec![]), &[], vec![a(), b()], 10),
                node(
                    scan("u", vec![eq(Expr::Column(0), outer(1, 0))]),
                    &[],
                    vec![a(), b()],
                    4,
                ),
                node(
                    join(JoinType::Inner, Some(1)),
                    &[0, 1],
                    vec![a(), b(), a(), b()],
                    4,
                ),
            ],
            root: NodeId(2),
        }
    }

    /// `SELECT a, (SELECT max(u.a) FROM u WHERE u.a = t.a) FROM t`.
    fn correlated_subquery() -> Plan {
        let max = Expr::Function {
            name: "max".into(),
            args: vec![Expr::Column(0)],
            distinct: false,
        };
        let aggregate = Operator::Aggregate {
            group_by: vec![],
            aggregates: Some(vec![max]),
            grouping: Grouping::Single,
        };
        let projection = Operator::Projection {
            exprs: vec![
                Expr::Column(0),
                Expr::Subquery {
                    subquery: 0,
                    column: 0,
                },
            ],
        };
        let mut root = node(projection, &[2], vec![a(), a()], 10);
        root.subqueries = vec![SubqueryInput {
            input: NodeId(1),
            correlation: Some(CorrelationId(1)),
        }];
        Plan {
            engine: "test".into(),
            nodes: vec![
                node(
                    scan("u", vec![eq(Expr::Column(0), outer(1, 0))]),
                    &[],
                    vec![a(), b()],
                    4,
                ),
                node(aggregate, &[0], vec![a()], 10),
                node(scan("t", vec![]), &[], vec![a(), b()], 10),
                root,
            ],
            root: NodeId(3),
        }
    }

    /// `WITH RECURSIVE r(a) AS (VALUES (1) UNION ALL SELECT a FROM r WHERE a < 5)`.
    fn recursive() -> Plan {
        let lt = Expr::Binary {
            op: BinaryOp::Lt,
            left: Box::new(Expr::Column(0)),
            right: Box::new(Expr::Literal(Literal::Number("5".into()))),
        };
        let union = Operator::RecursiveUnion {
            id: RecursionId(1),
            mode: Some(RecursionMode::UnionAll),
        };
        Plan {
            engine: "test".into(),
            nodes: vec![
                node(Operator::Values, &[], vec![a()], 1),
                node(
                    Operator::WorkTable { id: RecursionId(1) },
                    &[],
                    vec![a()],
                    5,
                ),
                node(Operator::Filter { predicate: lt }, &[1], vec![a()], 4),
                node(union, &[0, 2], vec![a()], 5),
            ],
            root: NodeId(3),
        }
    }

    #[test]
    fn scopes() {
        use VerifyErrorKind as K;
        assert_eq!(verify(&dependent_join()), Ok(()));
        assert_eq!(verify(&correlated_subquery()), Ok(()));

        // A reference in input 0 of its own join.
        let mut plan = dependent_join();
        plan.nodes[0].op = scan("t", vec![eq(Expr::Column(0), outer(1, 0))]);
        assert_eq!(kinds(&plan), [K::Structure]);

        // A reference in a sibling of the scope.
        let mut plan = dependent_join();
        let fields = vec![a(), b(), a(), b()];
        let sibling = scan("v", vec![eq(Expr::Column(0), outer(1, 0))]);
        plan.nodes.push(node(sibling, &[], fields.clone(), 1));
        plan.nodes
            .push(node(Operator::Union { all: true }, &[2, 3], fields, 5));
        plan.root = NodeId(4);
        assert_eq!(kinds(&plan), [K::Structure]);

        // An undeclared correlation; an out-of-range outer column.
        let mut plan = dependent_join();
        plan.nodes[1].op = scan("u", vec![eq(Expr::Column(0), outer(2, 0))]);
        assert_eq!(kinds(&plan), [K::Structure]);
        let mut plan = dependent_join();
        plan.nodes[1].op = scan("u", vec![eq(Expr::Column(0), outer(1, 2))]);
        assert_eq!(kinds(&plan), [K::Schema]);

        // A duplicate declaration.
        let mut plan = correlated_subquery();
        let Operator::Projection { exprs } = &mut plan.nodes[3].op else {
            unreachable!()
        };
        exprs.push(Expr::Exists { subquery: 1 });
        plan.nodes[3].schema = Some(Arc::new(Schema::new(vec![a(), a(), a()])));
        plan.nodes
            .insert(3, node(scan("w", vec![]), &[], vec![a()], 1));
        plan.nodes[4].subqueries.push(SubqueryInput {
            input: NodeId(3),
            correlation: Some(CorrelationId(1)),
        });
        plan.root = NodeId(4);
        let found = kinds(&plan);
        assert!(!found.is_empty() && found.iter().all(|k| *k == K::Structure));

        // A correlated subtree shared through a Cte.
        let mut plan = correlated_subquery();
        plan.nodes
            .insert(2, node(Operator::Cte { name: None }, &[1], vec![a()], 10));
        plan.nodes[3].inputs.clear();
        plan.nodes[4].inputs = vec![NodeId(3)];
        plan.nodes[4].subqueries = vec![
            SubqueryInput {
                input: NodeId(2),
                correlation: Some(CorrelationId(1)),
            },
            SubqueryInput {
                input: NodeId(2),
                correlation: None,
            },
        ];
        plan.root = NodeId(4);
        assert_eq!(kinds(&plan), [K::Structure]);

        // A subquery index out of range.
        let mut plan = correlated_subquery();
        plan.nodes[3].subqueries.clear();
        assert!(kinds(&plan).contains(&K::Structure));

        // Dependent joins only where input 0 drives.
        for join_type in [JoinType::Right, JoinType::Full] {
            let mut plan = dependent_join();
            plan.nodes[2].op = join(join_type, Some(1));
            assert_eq!(kinds(&plan), [K::Structure], "{join_type:?}");
        }
    }

    #[test]
    fn set_operations_and_grouping() {
        use VerifyErrorKind as K;
        let mut plan = Plan {
            engine: "test".into(),
            nodes: vec![
                node(scan("t", vec![]), &[], vec![a()], 5),
                node(scan("u", vec![]), &[], vec![a()], 3),
                node(Operator::Except { all: true }, &[0, 1], vec![a()], 5),
            ],
            root: NodeId(2),
        };
        assert_eq!(verify(&plan), Ok(()));
        plan.nodes[2].stats.actual_rows = Some(Rows::Known(6));
        assert_eq!(kinds(&plan), [K::Stats]);

        let mut plan = Plan {
            engine: "test".into(),
            nodes: vec![
                node(scan("t", vec![]), &[], vec![a(), b()], 5),
                node(Operator::Distinct { on: None }, &[0], vec![a(), b()], 3),
            ],
            root: NodeId(1),
        };
        assert_eq!(verify(&plan), Ok(()));
        plan.nodes[1].schema = Some(Arc::new(Schema::new(vec![a()])));
        assert_eq!(kinds(&plan), [K::Schema]);

        let mut plan = correlated_subquery();
        let set = |sets: Grouping| Operator::Aggregate {
            group_by: vec![Expr::Column(1)],
            aggregates: Some(vec![]),
            grouping: sets,
        };
        plan.nodes[1].op = set(Grouping::Sets(vec![vec![0], vec![]]));
        plan.nodes[1].schema = Some(Arc::new(Schema::new(vec![b()])));
        assert_eq!(verify(&plan), Ok(()));
        plan.nodes[1].op = set(Grouping::Sets(vec![vec![1]]));
        assert_eq!(kinds(&plan), [K::Structure]);
        plan.nodes[1].op = set(Grouping::Unknown);
        assert_eq!(kinds(&plan), [K::Structure]);
    }

    #[test]
    fn recursions() {
        use VerifyErrorKind as K;
        assert_eq!(verify(&recursive()), Ok(()));

        // A work table outside its union's step.
        let mut plan = recursive();
        plan.nodes.push(node(
            Operator::WorkTable { id: RecursionId(1) },
            &[],
            vec![a()],
            5,
        ));
        plan.nodes
            .push(node(Operator::Union { all: true }, &[3, 4], vec![a()], 10));
        plan.root = NodeId(5);
        assert_eq!(kinds(&plan), [K::Structure]);

        // A duplicate recursion id.
        let mut plan = recursive();
        let union = plan.nodes[3].clone();
        plan.nodes.push(node(Operator::Values, &[], vec![a()], 1));
        plan.nodes.push(PlanNode {
            inputs: vec![NodeId(4), NodeId(2)],
            ..union
        });
        plan.nodes
            .push(node(Operator::Union { all: true }, &[3, 5], vec![a()], 10));
        plan.root = NodeId(6);
        assert!(kinds(&plan).contains(&K::Structure));

        // A step without a work table.
        let mut plan = recursive();
        plan.nodes[1].op = Operator::Values;
        assert_eq!(kinds(&plan), [K::Structure]);
    }
}
