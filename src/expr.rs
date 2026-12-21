//! Scalar expressions.

use arrow_schema::DataType;
use serde::{Deserialize, Serialize};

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
    /// Engine text that couldn't be parsed.
    Opaque(String),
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
