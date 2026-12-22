//! Scalar expressions.

use arrow_schema::DataType;
use serde::{Deserialize, Serialize};

use crate::plan::CorrelationId;

/// A scalar expression, evaluated against a node's input row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    /// Index into the node's input row; for `Scan.filters`, into the scan's own output.
    Column(usize),
    /// A column known only by name; it couldn't be safely bound to an index.
    UnresolvedColumn(String),
    Literal(Literal),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Cast {
        expr: Box<Expr>,
        to: DataType,
    },
    /// Scalar or aggregate function call; `name` is lowercased unless the engine quoted it.
    Function {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
    },
    Window {
        func: Box<Expr>,
        partition_by: Vec<Expr>,
        order_by: Vec<SortExpr>,
    },
    /// Column `column` of subquery `subquery`'s single row; NULL if it has no rows.
    /// `subquery` indexes the node's [`crate::PlanNode::subqueries`].
    Subquery {
        subquery: usize,
        column: usize,
    },
    /// Whether subquery `subquery` returns any row.
    Exists {
        subquery: usize,
    },
    /// `left <op> ANY|ALL (column `column` of subquery `subquery`)`.
    Quantified {
        left: Box<Expr>,
        op: BinaryOp,
        quantifier: Quantifier,
        subquery: usize,
        column: usize,
    },
    /// `ARRAY(subquery)`: column 0 of every row of subquery `subquery`, as a list.
    ArraySubquery {
        subquery: usize,
    },
    /// Column `index` of the row bound to `correlation` by an enclosing scope: a dependent
    /// [`crate::Operator::Join`] or a correlated [`crate::SubqueryInput`].
    OuterColumn {
        correlation: CorrelationId,
        index: usize,
    },
    /// Engine text that couldn't be parsed.
    Opaque(String),
}

impl Expr {
    /// Calls `f` on this expression and every subexpression, parents first.
    pub(crate) fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Expr)) {
        f(self);
        match self {
            Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => expr.walk(f),
            Expr::Binary { left, right, .. } => {
                left.walk(f);
                right.walk(f);
            }
            Expr::Function { args, .. } => args.iter().for_each(|a| a.walk(f)),
            Expr::Window {
                func,
                partition_by,
                order_by,
            } => {
                func.walk(f);
                partition_by.iter().for_each(|e| e.walk(f));
                order_by.iter().for_each(|s| s.expr.walk(f));
            }
            Expr::Quantified { left, .. } => left.walk(f),
            Expr::Column(_)
            | Expr::UnresolvedColumn(_)
            | Expr::Literal(_)
            | Expr::Subquery { .. }
            | Expr::Exists { .. }
            | Expr::ArraySubquery { .. }
            | Expr::OuterColumn { .. }
            | Expr::Opaque(_) => {}
        }
    }

    /// Calls `f` on this expression and every subexpression, mutably.
    pub(crate) fn walk_mut(&mut self, f: &mut impl FnMut(&mut Expr)) {
        f(self);
        match self {
            Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => expr.walk_mut(f),
            Expr::Binary { left, right, .. } => {
                left.walk_mut(f);
                right.walk_mut(f);
            }
            Expr::Function { args, .. } => args.iter_mut().for_each(|a| a.walk_mut(f)),
            Expr::Window {
                func,
                partition_by,
                order_by,
            } => {
                func.walk_mut(f);
                partition_by.iter_mut().for_each(|e| e.walk_mut(f));
                order_by.iter_mut().for_each(|s| s.expr.walk_mut(f));
            }
            Expr::Quantified { left, .. } => left.walk_mut(f),
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quantifier {
    Any,
    All,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Literal {
    Null,
    Boolean(bool),
    /// Exact engine text.
    Number(String),
    Utf8(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
    IsNull,
    IsNotNull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    IsDistinctFrom,
    IsNotDistinctFrom,
    And,
    Or,
    Plus,
    Minus,
    Multiply,
    Divide,
    Modulo,
}

/// A sort key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortExpr {
    pub expr: Expr,
    pub ascending: bool,
    /// `None` = not reported by the engine.
    pub nulls_first: Option<bool>,
}
