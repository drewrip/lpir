//! Text rendering of plans and expressions.
//!
//! A plan renders as an indented tree from the root, one line per node:
//! `@<id> <Operator>: <args> [est=<n> rows=<n>] <- <origin>`. `None` figures are omitted
//! and `Unknown` renders as `?`. A `Cte` already printed renders as `@<id> (shared)`.
//! Subquery inputs render below a node's inputs as `subquery[k] ($cN):` (correlation only
//! if correlated), with the subquery's tree below.
//!
//! Columns render as `name@i` when the input schema is known, otherwise `#i`; outer
//! columns as `$cN.name@i` / `$cN#i`; subquery columns as `$sub[k].name@i` /
//! `$sub[k]#i`. Unreported aggregates, window expressions and `Distinct` keys render as
//! `?`.

use std::collections::HashMap;
use std::fmt::{self, Write};

use crate::expr::{BinaryOp, Expr, Literal, Quantifier, SortExpr, UnaryOp};
use crate::plan::{
    CorrelationId, Fetch, Grouping, JoinCondition, NodeId, Operator, Origin, Plan, PlanNode,
    RecursionMode, Rows, ScanSource, Stats,
};

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut printed = vec![false; self.nodes.len()];
        let outer = self.bound_rows();
        self.write_node(f, self.root, None, 0, &mut printed, &outer)
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_expr(f, self, Ctx::default())
    }
}

type Cols<'a> = Option<Vec<&'a str>>;
type Outer<'a> = HashMap<CorrelationId, Cols<'a>>;

/// Names available when rendering one expression.
#[derive(Clone, Copy, Default)]
struct Ctx<'a> {
    /// The row `Column`s index.
    cols: Option<&'a [&'a str]>,
    /// Per subquery input: its output names.
    subs: &'a [Cols<'a>],
    /// Per correlation: the bound row's names.
    outer: Option<&'a Outer<'a>>,
}

impl<'a> Ctx<'a> {
    fn with_cols(self, cols: Option<&'a [&'a str]>) -> Self {
        Ctx { cols, ..self }
    }
}

impl Plan {
    fn write_node(
        &self,
        f: &mut fmt::Formatter<'_>,
        id: NodeId,
        parent: Option<NodeId>,
        depth: usize,
        printed: &mut [bool],
        outer: &Outer<'_>,
    ) -> fmt::Result {
        let indent = "  ".repeat(depth);
        // Inputs must have smaller ids; anything else would not terminate.
        let valid = id.0 < self.nodes.len() && parent.is_none_or(|p| id < p);
        if !valid {
            return writeln!(f, "{indent}@{} (invalid)", id.0);
        }
        let node = self.node(id);
        if matches!(node.op, Operator::Cte { .. }) && printed[id.0] {
            return writeln!(f, "{indent}@{} (shared)", id.0);
        }
        printed[id.0] = true;
        let mut args = String::new();
        self.write_args(&mut args, node, id, outer)?;
        write!(f, "{indent}@{} {}", id.0, op_name(&node.op))?;
        if !args.is_empty() {
            write!(f, ": {args}")?;
        }
        write_stats(f, &node.stats)?;
        writeln!(f, " <- {}", OriginFmt(&node.origin))?;
        for &input in &node.inputs {
            self.write_node(f, input, Some(id), depth + 1, printed, outer)?;
        }
        for (k, sub) in node.subqueries.iter().enumerate() {
            write!(f, "{indent}  subquery[{k}]")?;
            if let Some(c) = sub.correlation {
                write!(f, " ($c{})", c.0)?;
            }
            writeln!(f, ":")?;
            self.write_node(f, sub.input, Some(id), depth + 2, printed, outer)?;
        }
        Ok(())
    }

    /// Field names of `ids` concatenated, if all are known.
    fn cols(&self, ids: &[NodeId]) -> Cols<'_> {
        let mut cols = Vec::new();
        for id in ids {
            let schema = self.nodes.get(id.0)?.schema.as_ref()?;
            cols.extend(schema.fields().iter().map(|f| f.name().as_str()));
        }
        Some(cols)
    }

    /// The names of the row each correlation binds.
    fn bound_rows(&self) -> Outer<'_> {
        let mut outer = HashMap::new();
        for (i, node) in self.nodes.iter().enumerate() {
            if let Operator::Join {
                correlation: Some(c),
                ..
            } = node.op
            {
                outer.insert(c, self.cols(&node.inputs[..1.min(node.inputs.len())]));
            }
            let eval = match node.op {
                Operator::Scan { .. } => vec![NodeId(i)],
                _ => node.inputs.clone(),
            };
            for s in &node.subqueries {
                if let Some(c) = s.correlation {
                    outer.insert(c, self.cols(&eval));
                }
            }
        }
        outer
    }

    fn write_args(
        &self,
        s: &mut String,
        node: &PlanNode,
        id: NodeId,
        outer: &Outer<'_>,
    ) -> fmt::Result {
        let row = self.cols(&node.inputs);
        let subs: Vec<Cols<'_>> = node
            .subqueries
            .iter()
            .map(|q| self.cols(&[q.input]))
            .collect();
        let ctx = Ctx {
            cols: row.as_deref(),
            subs: &subs,
            outer: Some(outer),
        };
        match &node.op {
            Operator::Scan { source, filters } => {
                match source {
                    ScanSource::Table(t) => write!(s, "table {t}")?,
                    ScanSource::Function(n) => write!(s, "function {n}")?,
                    ScanSource::RowsFrom(names) if names.is_empty() => s.push_str("rows from ?"),
                    ScanSource::RowsFrom(names) => write!(s, "rows from {}", names.join(", "))?,
                }
                let own = self.cols(&[id]);
                if let Some(own) = &own {
                    write!(s, " [{}]", own.join(", "))?;
                }
                if !filters.is_empty() {
                    s.push_str(" filters=");
                    write_list(s, filters, ctx.with_cols(own.as_deref()))?;
                }
            }
            Operator::Cte { name } => s.push_str(name.as_deref().unwrap_or("")),
            Operator::Projection { exprs } => write_exprs(s, exprs, ctx)?,
            Operator::Window { exprs } => write_opt_exprs(s, exprs.as_deref(), ctx)?,
            Operator::Distinct { on } => write_opt_exprs(s, on.as_deref(), ctx)?,
            Operator::Filter { predicate } | Operator::InexactFilter { predicate } => {
                write_expr(s, predicate, ctx)?
            }
            Operator::Aggregate {
                group_by,
                aggregates,
                grouping,
            } => {
                s.push_str("group_by=");
                write_list(s, group_by, ctx)?;
                match grouping {
                    Grouping::Single => {}
                    Grouping::Unknown => s.push_str(" sets=?"),
                    Grouping::Sets(sets) => {
                        s.push_str(" sets=[");
                        for (k, set) in sets.iter().enumerate() {
                            if k > 0 {
                                s.push_str(", ");
                            }
                            s.push('(');
                            for (j, &g) in set.iter().enumerate() {
                                if j > 0 {
                                    s.push_str(", ");
                                }
                                match group_by.get(g) {
                                    Some(e) => write_expr(s, e, ctx)?,
                                    None => write!(s, "#{g}?")?,
                                }
                            }
                            s.push(')');
                        }
                        s.push(']');
                    }
                }
                s.push_str(" aggregates=");
                match aggregates {
                    Some(aggregates) => write_list(s, aggregates, ctx)?,
                    None => s.push('?'),
                }
            }
            Operator::Sort { order_by } => write_sorts(s, order_by, ctx)?,
            Operator::Limit { offset, fetch } => {
                let mut parts = Vec::new();
                if let Some(o) = offset {
                    parts.push(format!("offset={o}"));
                }
                match fetch {
                    Some(Fetch::Rows(n)) => parts.push(format!("fetch={n}")),
                    Some(Fetch::Percent(p)) => parts.push(format!("fetch={p}%")),
                    None => {}
                }
                s.push_str(&parts.join(" "));
            }
            Operator::Sample { method } => s.push_str(method),
            Operator::TableFunction { name } => s.push_str(name),
            Operator::Join {
                join_type,
                on,
                filter,
                correlation,
            } => {
                write!(s, "{join_type:?}")?;
                if let Some(c) = correlation {
                    write!(s, " dependent $c{}", c.0)?;
                }
                self.write_conditions(s, node, on, ctx)?;
                if !filter.is_empty() {
                    s.push_str(" filter=");
                    write_list(s, filter, ctx)?;
                }
            }
            Operator::AsOfJoin { join_type, on } => {
                write!(s, "{join_type:?}")?;
                self.write_conditions(s, node, on, ctx)?;
            }
            Operator::Union { all } | Operator::Intersect { all } | Operator::Except { all } => {
                s.push_str(if *all { "all" } else { "distinct" })
            }
            Operator::RecursiveUnion { id, mode } => {
                let mode = match mode {
                    Some(RecursionMode::UnionAll) => "all",
                    Some(RecursionMode::Union) => "distinct",
                    None => "?",
                };
                write!(s, "$r{} {mode}", id.0)?;
            }
            Operator::WorkTable { id } => write!(s, "$r{}", id.0)?,
            Operator::Values | Operator::Empty | Operator::Unnest => {}
        }
        Ok(())
    }

    fn write_conditions(
        &self,
        s: &mut String,
        node: &PlanNode,
        on: &[JoinCondition],
        ctx: Ctx<'_>,
    ) -> fmt::Result {
        if on.is_empty() {
            return Ok(());
        }
        let left = node.inputs.first().and_then(|&i| self.cols(&[i]));
        let right = node.inputs.get(1).and_then(|&i| self.cols(&[i]));
        s.push_str(" on=[");
        for (k, c) in on.iter().enumerate() {
            if k > 0 {
                s.push_str(", ");
            }
            write_operand(s, &c.left, ctx.with_cols(left.as_deref()))?;
            write!(s, " {} ", op_symbol(c.op))?;
            write_operand(s, &c.right, ctx.with_cols(right.as_deref()))?;
        }
        s.push(']');
        Ok(())
    }
}

fn op_name(op: &Operator) -> &'static str {
    match op {
        Operator::Scan { .. } => "Scan",
        Operator::Values => "Values",
        Operator::Empty => "Empty",
        Operator::Cte { .. } => "Cte",
        Operator::Projection { .. } => "Projection",
        Operator::Filter { .. } => "Filter",
        Operator::InexactFilter { .. } => "InexactFilter",
        Operator::Aggregate { .. } => "Aggregate",
        Operator::Window { .. } => "Window",
        Operator::Sort { .. } => "Sort",
        Operator::Limit { .. } => "Limit",
        Operator::Sample { .. } => "Sample",
        Operator::Unnest => "Unnest",
        Operator::TableFunction { .. } => "TableFunction",
        Operator::Distinct { .. } => "Distinct",
        Operator::Join { .. } => "Join",
        Operator::AsOfJoin { .. } => "AsOfJoin",
        Operator::Union { .. } => "Union",
        Operator::Intersect { .. } => "Intersect",
        Operator::Except { .. } => "Except",
        Operator::RecursiveUnion { .. } => "RecursiveUnion",
        Operator::WorkTable { .. } => "WorkTable",
    }
}

fn write_stats(f: &mut impl Write, stats: &Stats) -> fmt::Result {
    let fig = |r: Rows| match r {
        Rows::Known(n) => n.to_string(),
        Rows::Unknown => "?".to_string(),
    };
    let parts: Vec<String> = [("est", stats.estimated_rows), ("rows", stats.actual_rows)]
        .into_iter()
        .filter_map(|(k, r)| r.map(|r| format!("{k}={}", fig(r))))
        .collect();
    if parts.is_empty() {
        Ok(())
    } else {
        write!(f, " [{}]", parts.join(" "))
    }
}

struct OriginFmt<'a>(&'a Origin);

impl fmt::Display for OriginFmt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Origin::Synthesized { expanded_from } => write!(f, "synthesized from {expanded_from}"),
            Origin::Engine { sources, expanded } => {
                for (i, s) in sources.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(&s.name)?;
                    if s.elided {
                        f.write_str("(elided)")?;
                    }
                }
                if *expanded {
                    f.write_str(" (expanded)")?;
                }
                Ok(())
            }
        }
    }
}

fn write_list(f: &mut impl Write, exprs: &[Expr], ctx: Ctx<'_>) -> fmt::Result {
    f.write_char('[')?;
    write_exprs(f, exprs, ctx)?;
    f.write_char(']')
}

fn write_exprs(f: &mut impl Write, exprs: &[Expr], ctx: Ctx<'_>) -> fmt::Result {
    for (i, e) in exprs.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write_expr(f, e, ctx)?;
    }
    Ok(())
}

/// Expressions, or `?` if not reported.
fn write_opt_exprs(f: &mut impl Write, exprs: Option<&[Expr]>, ctx: Ctx<'_>) -> fmt::Result {
    match exprs {
        Some(exprs) => write_exprs(f, exprs, ctx),
        None => f.write_char('?'),
    }
}

fn write_sorts(f: &mut impl Write, sorts: &[SortExpr], ctx: Ctx<'_>) -> fmt::Result {
    for (i, s) in sorts.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write_expr(f, &s.expr, ctx)?;
        f.write_str(if s.ascending { " ASC" } else { " DESC" })?;
        match s.nulls_first {
            Some(true) => f.write_str(" NULLS FIRST")?,
            Some(false) => f.write_str(" NULLS LAST")?,
            None => {}
        }
    }
    Ok(())
}

fn op_symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "!=",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::IsDistinctFrom => "IS DISTINCT FROM",
        BinaryOp::IsNotDistinctFrom => "IS NOT DISTINCT FROM",
        BinaryOp::And => "AND",
        BinaryOp::Or => "OR",
        BinaryOp::Plus => "+",
        BinaryOp::Minus => "-",
        BinaryOp::Multiply => "*",
        BinaryOp::Divide => "/",
        BinaryOp::Modulo => "%",
    }
}

/// Writes an operand, parenthesized if it is itself an operator expression.
fn write_operand(f: &mut impl Write, e: &Expr, ctx: Ctx<'_>) -> fmt::Result {
    if matches!(
        e,
        Expr::Binary { .. } | Expr::Unary { .. } | Expr::Quantified { .. }
    ) {
        f.write_char('(')?;
        write_expr(f, e, ctx)?;
        f.write_char(')')
    } else {
        write_expr(f, e, ctx)
    }
}

/// `{prefix}.name@i`, or `{prefix}#i` if the name is unknown.
fn write_ref(f: &mut impl Write, prefix: &str, names: Option<&[&str]>, i: usize) -> fmt::Result {
    match names.and_then(|c| c.get(i)) {
        Some(name) => write!(f, "{prefix}.{name}@{i}"),
        None => write!(f, "{prefix}#{i}"),
    }
}

fn write_expr(f: &mut impl Write, e: &Expr, ctx: Ctx<'_>) -> fmt::Result {
    let cols = ctx.cols;
    let sub = |k: usize| ctx.subs.get(k).and_then(|c| c.as_deref());
    match e {
        Expr::Column(i) => match cols.and_then(|c| c.get(*i)) {
            Some(name) => write!(f, "{name}@{i}"),
            None => write!(f, "#{i}"),
        },
        Expr::OuterColumn { correlation, index } => {
            let names = ctx
                .outer
                .and_then(|o| o.get(correlation))
                .and_then(|c| c.as_deref());
            write_ref(f, &format!("$c{}", correlation.0), names, *index)
        }
        Expr::Subquery { subquery, column } => {
            write_ref(f, &format!("$sub[{subquery}]"), sub(*subquery), *column)
        }
        Expr::Exists { subquery } => write!(f, "EXISTS($sub[{subquery}])"),
        Expr::ArraySubquery { subquery } => write!(f, "ARRAY($sub[{subquery}])"),
        Expr::Quantified {
            left,
            op,
            quantifier,
            subquery,
            column,
        } => {
            write_operand(f, left, ctx)?;
            let q = match quantifier {
                Quantifier::Any => "ANY",
                Quantifier::All => "ALL",
            };
            write!(f, " {} {q}(", op_symbol(*op))?;
            write_ref(f, &format!("$sub[{subquery}]"), sub(*subquery), *column)?;
            f.write_char(')')
        }
        Expr::UnresolvedColumn(name) => f.write_str(name),
        Expr::Literal(Literal::Null) => f.write_str("NULL"),
        Expr::Literal(Literal::Boolean(b)) => f.write_str(if *b { "TRUE" } else { "FALSE" }),
        Expr::Literal(Literal::Number(n)) => f.write_str(n),
        Expr::Literal(Literal::Utf8(s)) => write!(f, "'{}'", s.replace('\'', "''")),
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => {
                f.write_str("NOT ")?;
                write_operand(f, expr, ctx)
            }
            UnaryOp::Neg => {
                f.write_char('-')?;
                write_operand(f, expr, ctx)
            }
            UnaryOp::IsNull => {
                write_operand(f, expr, ctx)?;
                f.write_str(" IS NULL")
            }
            UnaryOp::IsNotNull => {
                write_operand(f, expr, ctx)?;
                f.write_str(" IS NOT NULL")
            }
        },
        Expr::Binary { op, left, right } => {
            write_operand(f, left, ctx)?;
            write!(f, " {} ", op_symbol(*op))?;
            write_operand(f, right, ctx)
        }
        Expr::Cast { expr, to } => {
            f.write_str("CAST(")?;
            write_expr(f, expr, ctx)?;
            write!(f, " AS {to})")
        }
        Expr::Function {
            name,
            args,
            distinct,
        } => {
            write!(f, "{name}(")?;
            if *distinct {
                f.write_str("DISTINCT ")?;
            }
            write_exprs(f, args, ctx)?;
            f.write_char(')')
        }
        Expr::Window {
            func,
            partition_by,
            order_by,
        } => {
            write_expr(f, func, ctx)?;
            f.write_str(" OVER (")?;
            if !partition_by.is_empty() {
                f.write_str("PARTITION BY ")?;
                write_exprs(f, partition_by, ctx)?;
                if !order_by.is_empty() {
                    f.write_char(' ')?;
                }
            }
            if !order_by.is_empty() {
                f.write_str("ORDER BY ")?;
                write_sorts(f, order_by, ctx)?;
            }
            f.write_char(')')
        }
        Expr::Opaque(text) => write!(f, "{text:?}"),
    }
}
