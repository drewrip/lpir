//! Text rendering of plans and expressions.
//!
//! A plan renders as an indented tree from the root, one line per node:
//! `@<id> <Operator>: <args> [est=<n> rows=<n>] <- <origin>`. `None` figures are omitted
//! and `Unknown` renders as `?`. A `Cte` already printed renders as `@<id> (shared)`.
//! Columns render as `name@i` when the input schema is known, otherwise `#i`.

use std::fmt::{self, Write};

use crate::expr::{BinaryOp, Expr, Literal, SortExpr, UnaryOp};
use crate::plan::{
    Fetch, JoinCondition, NodeId, Operator, Origin, Plan, PlanNode, Rows, ScanSource, Stats,
};

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut printed = vec![false; self.nodes.len()];
        self.write_node(f, self.root, None, 0, &mut printed)
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_expr(f, self, None)
    }
}

type Cols<'a> = Option<Vec<&'a str>>;

impl Plan {
    fn write_node(
        &self,
        f: &mut fmt::Formatter<'_>,
        id: NodeId,
        parent: Option<NodeId>,
        depth: usize,
        printed: &mut [bool],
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
        self.write_args(&mut args, node, id)?;
        write!(f, "{indent}@{} {}", id.0, op_name(&node.op))?;
        if !args.is_empty() {
            write!(f, ": {args}")?;
        }
        write_stats(f, &node.stats)?;
        writeln!(f, " <- {}", OriginFmt(&node.origin))?;
        for &input in &node.inputs {
            self.write_node(f, input, Some(id), depth + 1, printed)?;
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

    fn write_args(&self, s: &mut String, node: &PlanNode, id: NodeId) -> fmt::Result {
        let row = self.cols(&node.inputs);
        let row = row.as_deref();
        match &node.op {
            Operator::Scan { source, filters } => {
                match source {
                    ScanSource::Table(t) => write!(s, "table {t}")?,
                    ScanSource::Function(n) => write!(s, "function {n}")?,
                }
                let own = self.cols(&[id]);
                if let Some(own) = &own {
                    write!(s, " [{}]", own.join(", "))?;
                }
                if !filters.is_empty() {
                    s.push_str(" filters=");
                    write_list(s, filters, own.as_deref())?;
                }
            }
            Operator::Cte { name } => s.push_str(name.as_deref().unwrap_or("")),
            Operator::Projection { exprs } | Operator::Window { exprs } => {
                write_exprs(s, exprs, row)?
            }
            Operator::Filter { predicate } | Operator::InexactFilter { predicate } => {
                write_expr(s, predicate, row)?
            }
            Operator::Aggregate {
                group_by,
                aggregates,
            } => {
                s.push_str("group_by=");
                write_list(s, group_by, row)?;
                s.push_str(" aggregates=");
                write_list(s, aggregates, row)?;
            }
            Operator::Sort { order_by } => write_sorts(s, order_by, row)?,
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
            } => {
                write!(s, "{join_type:?}")?;
                self.write_conditions(s, node, on)?;
                if !filter.is_empty() {
                    s.push_str(" filter=");
                    write_list(s, filter, row)?;
                }
            }
            Operator::AsOfJoin { join_type, on } => {
                write!(s, "{join_type:?}")?;
                self.write_conditions(s, node, on)?;
            }
            Operator::Union { all } => s.push_str(if *all { "all" } else { "distinct" }),
            Operator::Values | Operator::Empty | Operator::Unnest | Operator::PositionalJoin => {}
        }
        Ok(())
    }

    fn write_conditions(
        &self,
        s: &mut String,
        node: &PlanNode,
        on: &[JoinCondition],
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
            write_operand(s, &c.left, left.as_deref())?;
            write!(s, " {} ", op_symbol(c.op))?;
            write_operand(s, &c.right, right.as_deref())?;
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
        Operator::Join { .. } => "Join",
        Operator::AsOfJoin { .. } => "AsOfJoin",
        Operator::PositionalJoin => "PositionalJoin",
        Operator::Union { .. } => "Union",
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

fn write_list(f: &mut impl Write, exprs: &[Expr], cols: Option<&[&str]>) -> fmt::Result {
    f.write_char('[')?;
    write_exprs(f, exprs, cols)?;
    f.write_char(']')
}

fn write_exprs(f: &mut impl Write, exprs: &[Expr], cols: Option<&[&str]>) -> fmt::Result {
    for (i, e) in exprs.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write_expr(f, e, cols)?;
    }
    Ok(())
}

fn write_sorts(f: &mut impl Write, sorts: &[SortExpr], cols: Option<&[&str]>) -> fmt::Result {
    for (i, s) in sorts.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write_expr(f, &s.expr, cols)?;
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
fn write_operand(f: &mut impl Write, e: &Expr, cols: Option<&[&str]>) -> fmt::Result {
    if matches!(e, Expr::Binary { .. } | Expr::Unary { .. }) {
        f.write_char('(')?;
        write_expr(f, e, cols)?;
        f.write_char(')')
    } else {
        write_expr(f, e, cols)
    }
}

fn write_expr(f: &mut impl Write, e: &Expr, cols: Option<&[&str]>) -> fmt::Result {
    match e {
        Expr::Column(i) => match cols.and_then(|c| c.get(*i)) {
            Some(name) => write!(f, "{name}@{i}"),
            None => write!(f, "#{i}"),
        },
        Expr::UnresolvedColumn(name) => f.write_str(name),
        Expr::Literal(Literal::Null) => f.write_str("NULL"),
        Expr::Literal(Literal::Boolean(b)) => f.write_str(if *b { "TRUE" } else { "FALSE" }),
        Expr::Literal(Literal::Number(n)) => f.write_str(n),
        Expr::Literal(Literal::Utf8(s)) => write!(f, "'{}'", s.replace('\'', "''")),
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => {
                f.write_str("NOT ")?;
                write_operand(f, expr, cols)
            }
            UnaryOp::Neg => {
                f.write_char('-')?;
                write_operand(f, expr, cols)
            }
            UnaryOp::IsNull => {
                write_operand(f, expr, cols)?;
                f.write_str(" IS NULL")
            }
            UnaryOp::IsNotNull => {
                write_operand(f, expr, cols)?;
                f.write_str(" IS NOT NULL")
            }
        },
        Expr::Binary { op, left, right } => {
            write_operand(f, left, cols)?;
            write!(f, " {} ", op_symbol(*op))?;
            write_operand(f, right, cols)
        }
        Expr::Cast { expr, to } => {
            f.write_str("CAST(")?;
            write_expr(f, expr, cols)?;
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
            write_exprs(f, args, cols)?;
            f.write_char(')')
        }
        Expr::Window {
            func,
            partition_by,
            order_by,
        } => {
            write_expr(f, func, cols)?;
            f.write_str(" OVER (")?;
            if !partition_by.is_empty() {
                f.write_str("PARTITION BY ")?;
                write_exprs(f, partition_by, cols)?;
                if !order_by.is_empty() {
                    f.write_char(' ')?;
                }
            }
            if !order_by.is_empty() {
                f.write_str("ORDER BY ")?;
                write_sorts(f, order_by, cols)?;
            }
            f.write_char(')')
        }
        Expr::Opaque(text) => write!(f, "{text:?}"),
    }
}
