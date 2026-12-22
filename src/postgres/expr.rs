//! PostgreSQL deparsed expressions (`((a > 1) AND (b = 'x'::text))`): a recursive-descent
//! parser and the type map.
//!
//! Any parse failure turns the whole input into [`Expr::Opaque`]; constructs that are
//! recognized but not represented (`CASE`, `FILTER`, ordered aggregates, row constructors,
//! `$n`, `PARTIAL f(…)`, unmappable casts, 17's `OVER (?)`) become `Opaque` locally.
//! Columns become `UnresolvedColumn("q.n")` with a normalized qualifier; subplan
//! references use global subplan indices (see [`Ctx::subplans`]) until binding.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use arrow_schema::{DataType, Field, IntervalUnit, TimeUnit};

use crate::expr::{BinaryOp, Expr, Literal, Quantifier, SortExpr, UnaryOp};

/// Parsing context of one node's expressions.
pub(crate) struct Ctx<'a> {
    /// Qualifier of unqualified column names.
    pub qualifier: Option<&'a str>,
    /// Subplan name (`"SubPlan 1"`, `"InitPlan 2"`) -> global subplan index.
    pub subplans: &'a HashMap<String, usize>,
    /// 18's window definitions by name (`w1`).
    pub windows: &'a HashMap<String, WindowDef>,
}

/// A named window definition: `w1 AS (PARTITION BY … ORDER BY … [frame])`.
#[derive(Clone)]
pub(crate) struct WindowDef {
    partition_by: Vec<Expr>,
    order_by: Vec<SortExpr>,
    /// A frame clause is printed (non-default frame).
    framed: bool,
}

/// A reference found by [`refs`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ref {
    /// A qualified column: qualifier and name.
    Column(String, String),
    /// A subplan name, e.g. `"SubPlan 1"`.
    Subplan(String),
}

/// Parses an expression; any failure yields `Opaque(text)`.
pub(crate) fn parse(text: &str, ctx: &Ctx) -> Expr {
    Parser::new(text, ctx)
        .and_then(|mut p| {
            let e = p.parse_or()?;
            p.at_end().then_some(e).ok_or(())
        })
        .unwrap_or_else(|()| opaque(text))
}

/// Parses a sort key: `expr [ASC|DESC] [NULLS FIRST|LAST]` or `expr USING <|>`. Missing
/// `NULLS` takes PostgreSQL's default (last for ascending). The expression may be
/// `Opaque`; a key whose direction can't be read is `Opaque` as a whole.
pub(crate) fn parse_sort(text: &str, ctx: &Ctx) -> SortExpr {
    let mut rest = text.trim();
    let mut nulls_first = None;
    if let Some(r) = strip_suffix_word(rest, "NULLS FIRST") {
        (rest, nulls_first) = (r, Some(true));
    } else if let Some(r) = strip_suffix_word(rest, "NULLS LAST") {
        (rest, nulls_first) = (r, Some(false));
    }
    let mut ascending = true;
    if let Some(r) = strip_suffix_word(rest, "ASC").or_else(|| strip_suffix_word(rest, "USING <")) {
        rest = r;
    } else if let Some(r) =
        strip_suffix_word(rest, "DESC").or_else(|| strip_suffix_word(rest, "USING >"))
    {
        (rest, ascending) = (r, false);
    } else if rest.contains(" USING ") {
        return SortExpr {
            expr: opaque(text),
            ascending: true,
            nulls_first: None,
        };
    }
    SortExpr {
        expr: parse(rest, ctx),
        ascending,
        nulls_first: Some(nulls_first.unwrap_or(!ascending)),
    }
}

fn strip_suffix_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let cut = text.len().checked_sub(word.len())?;
    let (head, tail) = (text.get(..cut)?, text.get(cut..)?);
    (tail.eq_ignore_ascii_case(word) && head.ends_with(char::is_whitespace))
        .then(|| head.trim_end())
}

/// Splits `text` into its top-level `AND` conjuncts, looking through enclosing
/// parentheses, so that each conjunct parses (or fails) on its own.
pub(crate) fn split_conjuncts(text: &str) -> Vec<&str> {
    let mut t = text.trim();
    loop {
        let parts = split_top_and(t);
        if parts.len() > 1 {
            return parts.into_iter().flat_map(split_conjuncts).collect();
        }
        match strip_outer_parens(t) {
            Some(inner) if split_top_and(inner.trim()).len() > 1 => t = inner.trim(),
            _ => return vec![t],
        }
    }
}

/// Splits at `AND` outside quotes and parentheses.
fn split_top_and(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let (mut depth, mut quote, mut start) = (0i32, None, 0);
    let word = |i: usize| {
        bytes
            .get(i..i + 3)
            .is_some_and(|w| w.eq_ignore_ascii_case(b"AND"))
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && bytes.get(i + 3).is_some_and(u8::is_ascii_whitespace)
    };
    for (i, &b) in bytes.iter().enumerate() {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(b),
            (None, b'(' | b'[') => depth += 1,
            (None, b')' | b']') => depth -= 1,
            (None, _) if depth == 0 && i >= start && word(i) => {
                parts.push(text[start..i].trim());
                start = i + 3;
            }
            _ => {}
        }
    }
    parts.push(text[start..].trim());
    parts
}

/// Parses a `Window` entry: `w1 AS (PARTITION BY … ORDER BY … [frame])`.
pub(crate) fn parse_window(text: &str, ctx: &Ctx) -> Option<(String, WindowDef)> {
    let mut p = Parser::new(text, ctx).ok()?;
    let Tok::Ident(name) = p.next().ok()? else {
        return None;
    };
    (p.eat_kw("AS") && p.eat_sym("(")).then_some(())?;
    let mut def = WindowDef {
        partition_by: Vec::new(),
        order_by: Vec::new(),
        framed: false,
    };
    if p.eat_kw("PARTITION") {
        p.eat_kw("BY").then_some(())?;
        loop {
            def.partition_by.push(p.parse_or().ok()?);
            if !p.eat_sym(",") {
                break;
            }
        }
    }
    if p.eat_kw("ORDER") {
        p.eat_kw("BY").then_some(())?;
        loop {
            def.order_by.push(p.parse_sort_item().ok()?);
            if !p.eat_sym(",") {
                break;
            }
        }
    }
    if !p.eat_sym(")") {
        def.framed = true;
        p.skip_to_close().ok()?;
    }
    p.at_end().then_some((name, def))
}

/// The column expression for `qualifier.name`.
pub(crate) fn column(qualifier: Option<&str>, name: &str) -> Expr {
    Expr::UnresolvedColumn(match qualifier {
        Some(q) => format!("{}.{}", quote_ident(q), quote_ident(name)),
        None => quote_ident(name),
    })
}

/// Splits a column's text back into qualifier and name.
pub(crate) fn split_column(text: &str) -> Option<(Option<String>, String)> {
    let toks = tokenize(text).ok()?;
    let ident = |t: &Token| match &t.tok {
        Tok::Ident(s) | Tok::Quoted(s) => Some(s.clone()),
        _ => None,
    };
    match toks.as_slice() {
        [n] => Some((None, ident(n)?)),
        [q, dot, n] if dot.tok == Tok::Sym(".") => Some((Some(ident(q)?), ident(n)?)),
        _ => None,
    }
}

/// Qualified column and subplan references in `text`, found token by token (so also inside
/// constructs that parse as `Opaque`).
pub(crate) fn refs(text: &str) -> Vec<Ref> {
    let Ok(toks) = tokenize(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let tok = |k: usize| toks.get(k).map(|t| &t.tok);
        let name = |k: usize| match tok(k) {
            Some(Tok::Ident(s) | Tok::Quoted(s)) => Some(s.clone()),
            _ => None,
        };
        match &t.tok {
            Tok::Ident(s) if s == "SubPlan" || s == "InitPlan" => {
                if let Some(Tok::Number(n)) = tok(i + 1) {
                    out.push(Ref::Subplan(format!("{s} {n}")));
                }
            }
            Tok::Sym(".") if i > 0 => {
                let before = i.checked_sub(2).and_then(tok);
                if let (Some(q), Some(n)) = (name(i - 1), name(i + 1))
                    && !matches!(before, Some(Tok::Sym("::" | ".")))
                    && tok(i + 2) != Some(&Tok::Sym("("))
                    && tok(i + 2) != Some(&Tok::Sym("."))
                {
                    out.push(Ref::Column(q, n));
                }
            }
            _ => {}
        }
    }
    out
}

/// Splits `text` at top-level commas (outside quotes and parentheses).
pub(crate) fn split_top_level(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut quote, mut start) = (0i32, None, 0);
    for (i, b) in text.bytes().enumerate() {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(b),
            (None, b'(' | b'[') => depth += 1,
            (None, b')' | b']') => depth -= 1,
            (None, b',') if depth == 0 => {
                parts.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(text[start..].trim());
    parts
}

/// The function name of a call `f(…)`, lowercased unless quoted.
pub(crate) fn call_name(text: &str) -> Option<String> {
    let toks = tokenize(text).ok()?;
    let mut name = match &toks.first()?.tok {
        Tok::Ident(s) => s.to_lowercase(),
        Tok::Quoted(s) => s.clone(),
        _ => return None,
    };
    let mut i = 1;
    while toks.get(i).map(|t| &t.tok) == Some(&Tok::Sym(".")) {
        match &toks.get(i + 1)?.tok {
            Tok::Ident(s) => name = format!("{name}.{}", s.to_lowercase()),
            Tok::Quoted(s) => name = format!("{name}.{s}"),
            _ => return None,
        }
        i += 2;
    }
    (toks.get(i)?.tok == Tok::Sym("(")).then_some(name)
}

/// The top-level conjuncts of `e`.
pub(crate) fn conjuncts(e: Expr) -> Vec<Expr> {
    match e {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            let mut out = conjuncts(*left);
            out.extend(conjuncts(*right));
            out
        }
        e => vec![e],
    }
}

/// `Opaque` with redundant outer parentheses removed, so that equal expressions printed
/// with different parenthesization compare equal.
fn opaque(text: &str) -> Expr {
    let mut t = text.trim();
    while let Some(inner) = strip_outer_parens(t) {
        t = inner.trim();
    }
    Expr::Opaque(t.to_string())
}

fn strip_outer_parens(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('(')?.strip_suffix(')')?;
    let (mut depth, mut quote) = (0i32, None);
    for b in inner.bytes() {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(b),
            (None, b'(') => depth += 1,
            (None, b')') => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    (depth == 0 && quote.is_none()).then_some(inner)
}

/// `name`, double-quoted unless it is a plain lowercase identifier.
fn quote_ident(name: &str) -> String {
    let plain = name.bytes().enumerate().all(|(i, b)| {
        b.is_ascii_lowercase() || b == b'_' || (i > 0 && (b.is_ascii_digit() || b == b'$'))
    });
    if plain && !name.is_empty() {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Window functions whose result doesn't depend on the frame.
const FRAME_INDEPENDENT: [&str; 8] = [
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
];

/// A parsed type name.
struct TypeName {
    /// Canonical name, e.g. `"double precision"`, `"timestamp with time zone"`.
    name: String,
    mods: Vec<u64>,
    array_depth: usize,
}

fn is_numeric_type(name: &str) -> bool {
    matches!(
        name,
        "smallint" | "integer" | "bigint" | "real" | "double precision" | "numeric"
    )
}

/// Maps a PostgreSQL type to Arrow; `None` if it has no mapping.
fn arrow_type(t: &TypeName) -> Option<DataType> {
    let base = match (t.name.as_str(), t.mods.as_slice()) {
        ("boolean", []) => DataType::Boolean,
        ("smallint", []) => DataType::Int16,
        ("integer", []) => DataType::Int32,
        ("bigint", []) => DataType::Int64,
        ("real", []) => DataType::Float32,
        ("double precision", []) => DataType::Float64,
        ("text" | "name", []) => DataType::Utf8,
        ("character varying" | "character" | "bpchar", [] | [_]) => DataType::Utf8,
        ("bytea", []) => DataType::Binary,
        ("date", []) => DataType::Date32,
        ("timestamp without time zone", []) => DataType::Timestamp(TimeUnit::Microsecond, None),
        ("timestamp with time zone", []) => {
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        }
        ("numeric", &[p, s]) if p <= 38 && s <= p => {
            DataType::Decimal128(u8::try_from(p).ok()?, i8::try_from(s).ok()?)
        }
        ("interval", []) => DataType::Interval(IntervalUnit::MonthDayNano),
        _ => return None,
    };
    Some((0..t.array_depth).fold(base, |t, _| {
        DataType::List(Arc::new(Field::new("item", t, true)))
    }))
}

/// Whether `s` is a plain decimal number (optionally signed, with an exponent).
fn is_number(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    let (mantissa, exponent) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((a, b)) => {
            (digits(a) || a.is_empty()) && (digits(b) || b.is_empty()) && a.len() + b.len() > 0
        }
        None => digits(mantissa),
    };
    let exponent_ok = exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    mantissa_ok && exponent_ok
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Quoted(String),
    Str(String),
    Number(String),
    /// `$n`.
    Param,
    Op(String),
    Sym(&'static str),
}

struct Token {
    tok: Tok,
    span: Range<usize>,
}

const OP_CHARS: &[u8] = b"+-*/<>=~!@#%^&|`?";

fn tokenize(text: &str) -> Result<Vec<Token>, ()> {
    let bytes = text.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let start = i;
        let tok = if b.is_ascii_whitespace() {
            i += 1;
            continue;
        } else if b == b'\'' || b == b'"' {
            let mut s = String::new();
            i += 1;
            loop {
                let close = text[i..].find(b as char).ok_or(())? + i;
                s.push_str(&text[i..close]);
                i = close + 1;
                if bytes.get(i) == Some(&b) {
                    s.push(b as char);
                    i += 1;
                } else {
                    break;
                }
            }
            if b == b'\'' {
                Tok::Str(s)
            } else {
                Tok::Quoted(s)
            }
        } else if b.is_ascii_digit() {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if matches!(bytes.get(i), Some(b'e' | b'E')) {
                let mut j = i + 1;
                if matches!(bytes.get(j), Some(b'+' | b'-')) {
                    j += 1;
                }
                if bytes.get(j).is_some_and(u8::is_ascii_digit) {
                    i = j;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            Tok::Number(text[start..i].to_string())
        } else if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || bytes[i] == b'$'
                    || bytes[i] >= 0x80)
            {
                i += 1;
            }
            // E'…' escape strings aren't decoded.
            if bytes.get(i) == Some(&b'\'') {
                return Err(());
            }
            Tok::Ident(text[start..i].to_string())
        } else if b == b'$' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == start + 1 {
                return Err(());
            }
            Tok::Param
        } else if text[i..].starts_with("::") {
            i += 2;
            Tok::Sym("::")
        } else if let Some(sym) = ["(", ")", ",", ".", "[", "]"]
            .into_iter()
            .find(|s| text[i..].starts_with(s))
        {
            i += 1;
            Tok::Sym(sym)
        } else if OP_CHARS.contains(&b) {
            while i < bytes.len() && OP_CHARS.contains(&bytes[i]) {
                i += 1;
            }
            Tok::Op(text[start..i].to_string())
        } else {
            return Err(());
        };
        toks.push(Token {
            tok,
            span: start..i,
        });
    }
    Ok(toks)
}

type PResult<T> = Result<T, ()>;

struct Parser<'s, 'c> {
    text: &'s str,
    toks: Vec<Token>,
    pos: usize,
    ctx: &'c Ctx<'c>,
}

fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn unary(op: UnaryOp, expr: Expr) -> Expr {
    Expr::Unary {
        op,
        expr: Box::new(expr),
    }
}

fn function(name: String, args: Vec<Expr>) -> Expr {
    Expr::Function {
        name,
        args,
        distinct: false,
    }
}

fn comparison(op: &str) -> Option<BinaryOp> {
    Some(match op {
        "=" => BinaryOp::Eq,
        "<>" | "!=" => BinaryOp::NotEq,
        "<" => BinaryOp::Lt,
        "<=" => BinaryOp::LtEq,
        ">" => BinaryOp::Gt,
        ">=" => BinaryOp::GtEq,
        _ => return None,
    })
}

impl<'s, 'c> Parser<'s, 'c> {
    fn new(text: &'s str, ctx: &'c Ctx<'c>) -> PResult<Self> {
        Ok(Parser {
            text,
            toks: tokenize(text)?,
            pos: 0,
            ctx,
        })
    }

    fn at_end(&self) -> bool {
        self.pos == self.toks.len()
    }

    fn peek(&self) -> Option<&Tok> {
        self.peek_at(0)
    }

    fn peek_at(&self, k: usize) -> Option<&Tok> {
        self.toks.get(self.pos + k).map(|t| &t.tok)
    }

    fn next(&mut self) -> PResult<Tok> {
        let t = self.toks.get(self.pos).ok_or(())?.tok.clone();
        self.pos += 1;
        Ok(t)
    }

    /// Start offset of the next token.
    fn start(&self) -> usize {
        self.toks
            .get(self.pos)
            .map_or(self.text.len(), |t| t.span.start)
    }

    /// End offset of the last consumed token.
    fn end(&self) -> usize {
        self.pos.checked_sub(1).map_or(0, |p| self.toks[p].span.end)
    }

    /// `Opaque` for the text from `start` to the last consumed token.
    fn opaque_from(&self, start: usize) -> Expr {
        opaque(&self.text[start..self.end()])
    }

    fn is_kw_at(&self, k: usize, kw: &str) -> bool {
        matches!(self.peek_at(k), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        let hit = self.is_kw_at(0, kw);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn eat_sym(&mut self, sym: &str) -> bool {
        let hit = matches!(self.peek(), Some(Tok::Sym(s)) if *s == sym);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn expect_sym(&mut self, sym: &str) -> PResult<()> {
        if self.eat_sym(sym) { Ok(()) } else { Err(()) }
    }

    /// Consumes tokens up to and including the `)` closing an already consumed `(`.
    fn skip_to_close(&mut self) -> PResult<()> {
        let mut depth = 1;
        while depth > 0 {
            match self.next()? {
                Tok::Sym("(") => depth += 1,
                Tok::Sym(")") => depth -= 1,
                _ => {}
            }
        }
        Ok(())
    }

    fn peek_op(&self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Op(op)) => Some(op),
            _ => None,
        }
    }

    fn parse_or(&mut self) -> PResult<Expr> {
        let mut e = self.parse_and()?;
        while self.eat_kw("OR") {
            e = binary(BinaryOp::Or, e, self.parse_and()?);
        }
        Ok(e)
    }

    fn parse_and(&mut self) -> PResult<Expr> {
        let mut e = self.parse_not()?;
        while self.eat_kw("AND") {
            e = binary(BinaryOp::And, e, self.parse_not()?);
        }
        Ok(e)
    }

    fn parse_not(&mut self) -> PResult<Expr> {
        if self.eat_kw("NOT") {
            return Ok(unary(UnaryOp::Not, self.parse_not()?));
        }
        self.parse_is()
    }

    fn parse_is(&mut self) -> PResult<Expr> {
        let mut e = self.parse_cmp()?;
        while self.eat_kw("IS") {
            let not = self.eat_kw("NOT");
            if self.eat_kw("NULL") {
                e = unary(
                    if not {
                        UnaryOp::IsNotNull
                    } else {
                        UnaryOp::IsNull
                    },
                    e,
                );
            } else if self.eat_kw("DISTINCT") && self.eat_kw("FROM") {
                let op = if not {
                    BinaryOp::IsNotDistinctFrom
                } else {
                    BinaryOp::IsDistinctFrom
                };
                e = binary(op, e, self.parse_cmp()?);
            } else {
                return Err(());
            }
        }
        Ok(e)
    }

    fn parse_cmp(&mut self) -> PResult<Expr> {
        let e = self.parse_other()?;
        let Some(op) = self.peek_op().and_then(comparison) else {
            return Ok(e);
        };
        let text = self.peek_op().unwrap_or_default().to_string();
        self.pos += 1;
        if let Some(array) = self.parse_array_quantifier(&text, &e)? {
            return Ok(array);
        }
        Ok(binary(op, e, self.parse_other()?))
    }

    /// `<left> <op> ANY|ALL (array)` after the operator.
    fn parse_array_quantifier(&mut self, op: &str, left: &Expr) -> PResult<Option<Expr>> {
        let quantifier = if self.is_kw_at(0, "ANY") {
            "any"
        } else if self.is_kw_at(0, "ALL") {
            "all"
        } else {
            return Ok(None);
        };
        if self.peek_at(1) != Some(&Tok::Sym("(")) {
            return Ok(None);
        }
        self.pos += 2;
        let array = self.parse_or()?;
        self.expect_sym(")")?;
        Ok(Some(function(
            format!("{op} {quantifier}"),
            vec![left.clone(), array],
        )))
    }

    /// Operators other than comparisons and arithmetic, e.g. `~~`, `||`, `@>`.
    fn parse_other(&mut self) -> PResult<Expr> {
        let mut e = self.parse_add()?;
        while let Some(op) = self.peek_op() {
            if comparison(op).is_some() || matches!(op, "+" | "-" | "*" | "/" | "%") {
                break;
            }
            let op = op.to_string();
            self.pos += 1;
            if let Some(array) = self.parse_array_quantifier(&op, &e)? {
                e = array;
                continue;
            }
            e = function(op, vec![e, self.parse_add()?]);
        }
        Ok(e)
    }

    fn parse_add(&mut self) -> PResult<Expr> {
        let mut e = self.parse_mul()?;
        loop {
            let op = match self.peek_op() {
                Some("+") => BinaryOp::Plus,
                Some("-") => BinaryOp::Minus,
                _ => return Ok(e),
            };
            self.pos += 1;
            e = binary(op, e, self.parse_mul()?);
        }
    }

    fn parse_mul(&mut self) -> PResult<Expr> {
        let mut e = self.parse_unary()?;
        loop {
            let op = match self.peek_op() {
                Some("*") => BinaryOp::Multiply,
                Some("/") => BinaryOp::Divide,
                Some("%") => BinaryOp::Modulo,
                _ => return Ok(e),
            };
            self.pos += 1;
            e = binary(op, e, self.parse_unary()?);
        }
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        if let Some(op) = self.peek_op() {
            let op = op.to_string();
            self.pos += 1;
            let e = self.parse_unary()?;
            return Ok(match op.as_str() {
                "-" => unary(UnaryOp::Neg, e),
                _ => function(op, vec![e]),
            });
        }
        let start = self.start();
        let mut e = self.parse_primary()?;
        while self.eat_sym("::") {
            let t = self.parse_type()?;
            e = match e {
                Expr::Literal(Literal::Utf8(s)) if is_numeric_type(&t.name) && is_number(&s) => {
                    if t.array_depth == 0 {
                        Expr::Literal(Literal::Number(s))
                    } else {
                        self.opaque_from(start)
                    }
                }
                e => match arrow_type(&t) {
                    Some(to) => Expr::Cast {
                        expr: Box::new(e),
                        to,
                    },
                    None => self.opaque_from(start),
                },
            };
        }
        Ok(e)
    }

    fn parse_type(&mut self) -> PResult<TypeName> {
        let mut name = match self.next()? {
            Tok::Ident(s) => s.to_lowercase(),
            Tok::Quoted(s) => s,
            _ => return Err(()),
        };
        while self.eat_sym(".") {
            match self.next()? {
                Tok::Ident(s) | Tok::Quoted(s) => name = format!("{name}.{s}"),
                _ => return Err(()),
            }
        }
        match name.as_str() {
            "double" if self.eat_kw("precision") => name.push_str(" precision"),
            "character" | "bit" if self.eat_kw("varying") => name.push_str(" varying"),
            _ => {}
        }
        let mut mods = Vec::new();
        if self.eat_sym("(") {
            loop {
                let Tok::Number(n) = self.next()? else {
                    return Err(());
                };
                mods.push(n.parse().map_err(|_| ())?);
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.expect_sym(")")?;
        }
        if matches!(name.as_str(), "timestamp" | "time") {
            for zone in ["with", "without"] {
                if self.eat_kw(zone) {
                    if !(self.eat_kw("time") && self.eat_kw("zone")) {
                        return Err(());
                    }
                    name = format!("{name} {zone} time zone");
                }
            }
        }
        let mut array_depth = 0;
        while self.eat_sym("[") {
            self.expect_sym("]")?;
            array_depth += 1;
        }
        Ok(TypeName {
            name,
            mods,
            array_depth,
        })
    }

    /// `(SubPlan n)`, `(hashed SubPlan n)` or `(InitPlan n)` after the `(`, with an
    /// optional `.colK`: the global subplan index and column.
    fn parse_subplan_ref(&mut self) -> PResult<(usize, usize)> {
        let index = self.parse_subplan_name()?;
        self.expect_sym(")")?;
        let mut column = 0;
        if self.eat_sym(".") {
            let Tok::Ident(col) = self.next()? else {
                return Err(());
            };
            let k: usize = col
                .strip_prefix("col")
                .and_then(|k| k.parse().ok())
                .ok_or(())?;
            column = k.checked_sub(1).ok_or(())?;
        }
        Ok((index, column))
    }

    /// `[hashed] SubPlan n` or `InitPlan n`: the global subplan index.
    fn parse_subplan_name(&mut self) -> PResult<usize> {
        self.eat_kw("hashed");
        let Tok::Ident(kind) = self.next()? else {
            return Err(());
        };
        let Tok::Number(n) = self.next()? else {
            return Err(());
        };
        self.ctx
            .subplans
            .get(&format!("{kind} {n}"))
            .copied()
            .ok_or(())
    }

    fn is_subplan_start(&self) -> bool {
        let k = usize::from(self.is_kw_at(0, "hashed"));
        self.is_kw_at(k, "SubPlan") || self.is_kw_at(k, "InitPlan")
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        let start = self.start();
        match self.next()? {
            Tok::Number(n) => Ok(Expr::Literal(Literal::Number(n))),
            Tok::Str(s) => Ok(Expr::Literal(Literal::Utf8(s))),
            Tok::Param => Ok(self.opaque_from(start)),
            Tok::Sym("(") if self.is_subplan_start() => {
                let (subquery, column) = self.parse_subplan_ref()?;
                Ok(Expr::Subquery { subquery, column })
            }
            Tok::Sym("(") => {
                let e = self.parse_or()?;
                if self.eat_sym(",") {
                    // A row constructor.
                    self.skip_to_close()?;
                    return Ok(self.opaque_from(start));
                }
                self.expect_sym(")")?;
                Ok(e)
            }
            Tok::Ident(s) => self.parse_ident(s, start),
            Tok::Quoted(s) => {
                if self.eat_sym("(") {
                    self.finish_call(s, start)
                } else {
                    self.finish_column(s)
                }
            }
            _ => Err(()),
        }
    }

    fn parse_ident(&mut self, s: String, start: usize) -> PResult<Expr> {
        let kw = s.to_ascii_uppercase();
        let paren = self.peek() == Some(&Tok::Sym("("));
        match kw.as_str() {
            "NULL" => Ok(Expr::Literal(Literal::Null)),
            "TRUE" => Ok(Expr::Literal(Literal::Boolean(true))),
            "FALSE" => Ok(Expr::Literal(Literal::Boolean(false))),
            "CASE" => {
                let mut depth = 1;
                while depth > 0 {
                    match self.next()? {
                        Tok::Ident(w) if w.eq_ignore_ascii_case("CASE") => depth += 1,
                        Tok::Ident(w) if w.eq_ignore_ascii_case("END") => depth -= 1,
                        _ => {}
                    }
                }
                Ok(self.opaque_from(start))
            }
            "EXISTS" | "ARRAY"
                if paren && {
                    let k = 1 + usize::from(self.is_kw_at(1, "hashed"));
                    self.is_kw_at(k, "SubPlan") || self.is_kw_at(k, "InitPlan")
                } =>
            {
                self.pos += 1;
                let subquery = self.parse_subplan_name()?;
                self.expect_sym(")")?;
                Ok(if kw == "EXISTS" {
                    Expr::Exists { subquery }
                } else {
                    Expr::ArraySubquery { subquery }
                })
            }
            "ANY" | "ALL" if paren => {
                self.pos += 1;
                let inner = self.parse_or()?;
                self.expect_sym(")")?;
                let quantifier = if kw == "ANY" {
                    Quantifier::Any
                } else {
                    Quantifier::All
                };
                Ok(match inner {
                    Expr::Binary { op, left, right }
                        if comparison_op(op) && matches!(*right, Expr::Subquery { .. }) =>
                    {
                        let Expr::Subquery { subquery, column } = *right else {
                            unreachable!()
                        };
                        Expr::Quantified {
                            left,
                            op,
                            quantifier,
                            subquery,
                            column,
                        }
                    }
                    _ => self.opaque_from(start),
                })
            }
            "ROW" if paren => {
                self.pos += 1;
                self.skip_to_close()?;
                Ok(self.opaque_from(start))
            }
            "PARTIAL" if matches!(self.peek(), Some(Tok::Ident(_) | Tok::Quoted(_))) => {
                self.parse_primary()?;
                Ok(self.opaque_from(start))
            }
            _ if paren => {
                self.pos += 1;
                self.finish_call(s.to_lowercase(), start)
            }
            _ if self.peek() == Some(&Tok::Sym(".")) && self.peek_at(2) == Some(&Tok::Sym("(")) => {
                // A qualified function name.
                self.pos += 1;
                let name = match self.next()? {
                    Tok::Ident(n) => format!("{}.{}", s.to_lowercase(), n.to_lowercase()),
                    Tok::Quoted(n) => format!("{}.{n}", s.to_lowercase()),
                    _ => return Err(()),
                };
                self.expect_sym("(")?;
                self.finish_call(name, start)
            }
            _ => self.finish_column(s),
        }
    }

    fn finish_column(&mut self, first: String) -> PResult<Expr> {
        if self.eat_sym(".") {
            let name = match self.next()? {
                Tok::Ident(s) | Tok::Quoted(s) => s,
                _ => return Err(()),
            };
            if self.peek() == Some(&Tok::Sym(".")) {
                return Err(());
            }
            return Ok(column(Some(&first), &name));
        }
        Ok(column(self.ctx.qualifier, &first))
    }

    /// Parses the rest of `name(…)` after the `(`, with any `FILTER`, `WITHIN GROUP` or
    /// `OVER` suffix.
    fn finish_call(&mut self, name: String, start: usize) -> PResult<Expr> {
        let distinct = self.eat_kw("DISTINCT");
        let mut args = Vec::new();
        let mut ordered = false;
        if self.peek_op() == Some("*") && self.peek_at(1) == Some(&Tok::Sym(")")) {
            self.pos += 2;
            if name != "count" || distinct {
                return Err(());
            }
            return self.finish_suffixes(function("count_star".into(), Vec::new()), start);
        }
        if !self.eat_sym(")") {
            loop {
                args.push(self.parse_or()?);
                if self.eat_sym(")") {
                    break;
                }
                if self.is_kw_at(0, "ORDER") {
                    // An ordered aggregate.
                    self.skip_to_close()?;
                    ordered = true;
                    break;
                }
                self.expect_sym(",")?;
            }
        }
        let call = Expr::Function {
            name,
            args,
            distinct,
        };
        let e = self.finish_suffixes(call, start)?;
        Ok(if ordered { self.opaque_from(start) } else { e })
    }

    fn finish_suffixes(&mut self, call: Expr, start: usize) -> PResult<Expr> {
        let mut opaque = false;
        if self.is_kw_at(0, "WITHIN") || self.is_kw_at(0, "FILTER") {
            self.pos += 1;
            self.eat_kw("GROUP");
            self.expect_sym("(")?;
            self.skip_to_close()?;
            opaque = true;
        }
        if !self.eat_kw("OVER") {
            return Ok(if opaque {
                self.opaque_from(start)
            } else {
                call
            });
        }
        if self.eat_sym("(") {
            // 17 prints `OVER (?)`.
            self.skip_to_close()?;
            return Ok(self.opaque_from(start));
        }
        let Tok::Ident(window) = self.next()? else {
            return Err(());
        };
        let def = self.ctx.windows.get(&window).ok_or(())?;
        let Expr::Function { name, .. } = &call else {
            unreachable!()
        };
        if opaque || (def.framed && !FRAME_INDEPENDENT.contains(&name.as_str())) {
            return Ok(self.opaque_from(start));
        }
        Ok(Expr::Window {
            func: Box::new(call),
            partition_by: def.partition_by.clone(),
            order_by: def.order_by.clone(),
        })
    }

    fn parse_sort_item(&mut self) -> PResult<SortExpr> {
        let start = self.start();
        let mut expr = self.parse_or()?;
        let mut ascending = !self.eat_kw("DESC");
        if ascending {
            self.eat_kw("ASC");
        }
        if self.eat_kw("USING") {
            match self.next()? {
                Tok::Op(op) if op == "<" => ascending = true,
                Tok::Op(op) if op == ">" => ascending = false,
                _ => expr = self.opaque_from(start),
            }
        }
        let nulls_first = if self.eat_kw("NULLS") {
            if self.eat_kw("FIRST") {
                true
            } else if self.eat_kw("LAST") {
                false
            } else {
                return Err(());
            }
        } else {
            !ascending
        };
        Ok(SortExpr {
            expr,
            ascending,
            nulls_first: Some(nulls_first),
        })
    }
}

fn comparison_op(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(text: &str) -> Expr {
        Expr::UnresolvedColumn(text.to_string())
    }

    fn num(n: &str) -> Expr {
        Expr::Literal(Literal::Number(n.to_string()))
    }

    fn utf8(s: &str) -> Expr {
        Expr::Literal(Literal::Utf8(s.to_string()))
    }

    fn cast(e: Expr, to: DataType) -> Expr {
        Expr::Cast {
            expr: Box::new(e),
            to,
        }
    }

    #[test]
    fn parses_deparsed_expressions() {
        use BinaryOp::*;
        let subplans = HashMap::from([("SubPlan 1".to_string(), 7), ("InitPlan 2".to_string(), 3)]);
        let mut windows = HashMap::new();
        let w = Ctx {
            qualifier: Some("t"),
            subplans: &subplans,
            windows: &windows,
        };
        let (name, def) = parse_window(
            "w1 AS (PARTITION BY t.b ORDER BY t.a ROWS UNBOUNDED PRECEDING)",
            &w,
        )
        .unwrap();
        assert!(def.framed);
        windows.insert(name, def);
        let ctx = Ctx {
            qualifier: Some("t"),
            subplans: &subplans,
            windows: &windows,
        };
        let decimal = DataType::Decimal128(15, 2);
        let list = DataType::List(Arc::new(Field::new("item", DataType::Int32, true)));
        let cases = [
            (
                "((t.a)::double precision > '1.5'::numeric)",
                binary(Gt, cast(col("t.a"), DataType::Float64), num("1.5")),
            ),
            (
                "('1995-03-15'::timestamp without time zone <= (l.d)::numeric(15,2))",
                binary(
                    LtEq,
                    cast(
                        utf8("1995-03-15"),
                        DataType::Timestamp(TimeUnit::Microsecond, None),
                    ),
                    cast(col("l.d"), decimal),
                ),
            ),
            (
                "((x.s)::character varying(25) = 'a''b'::bpchar)",
                binary(
                    Eq,
                    cast(col("x.s"), DataType::Utf8),
                    cast(utf8("a'b"), DataType::Utf8),
                ),
            ),
            (
                "(a = ANY ('{1,2}'::integer[]))",
                function("= any".into(), vec![col("t.a"), cast(utf8("{1,2}"), list)]),
            ),
            (
                "((p.p_type)::text ~~ '%BRASS'::text)",
                function(
                    "~~".into(),
                    vec![
                        cast(col("p.p_type"), DataType::Utf8),
                        cast(utf8("%BRASS"), DataType::Utf8),
                    ],
                ),
            ),
            ("count(*)", function("count_star".into(), vec![])),
            (
                "\"*SELECT* 2\".b IS NOT NULL",
                unary(UnaryOp::IsNotNull, col("\"*SELECT* 2\".b")),
            ),
            ("\"T\".\"A\"", col("\"T\".\"A\"")),
            (
                "(t.a > (SubPlan 1))",
                binary(
                    Gt,
                    col("t.a"),
                    Expr::Subquery {
                        subquery: 7,
                        column: 0,
                    },
                ),
            ),
            (
                "(NOT (ANY (t.a = (hashed SubPlan 1).col1)))",
                unary(
                    UnaryOp::Not,
                    Expr::Quantified {
                        left: Box::new(col("t.a")),
                        op: Eq,
                        quantifier: Quantifier::Any,
                        subquery: 7,
                        column: 0,
                    },
                ),
            ),
            (
                "((InitPlan 2).col2 OR EXISTS(SubPlan 1))",
                binary(
                    Or,
                    Expr::Subquery {
                        subquery: 3,
                        column: 1,
                    },
                    Expr::Exists { subquery: 7 },
                ),
            ),
            ("ARRAY(SubPlan 1)", Expr::ArraySubquery { subquery: 7 }),
            (
                "(row_number() OVER w1 <= 3)",
                binary(
                    LtEq,
                    Expr::Window {
                        func: Box::new(function("row_number".into(), vec![])),
                        partition_by: vec![col("t.b")],
                        order_by: vec![SortExpr {
                            expr: col("t.a"),
                            ascending: true,
                            nulls_first: Some(false),
                        }],
                    },
                    num("3"),
                ),
            ),
            // The frame matters for sum(), so the window is opaque.
            ("sum(a) OVER w1", Expr::Opaque("sum(a) OVER w1".into())),
            (
                "(row_number() OVER (?) <= 3)",
                binary(LtEq, Expr::Opaque("row_number() OVER (?)".into()), num("3")),
            ),
            (
                "(CASE WHEN (a > 1) THEN 1 ELSE 2 END + 1)",
                binary(
                    Plus,
                    Expr::Opaque("CASE WHEN (a > 1) THEN 1 ELSE 2 END".into()),
                    num("1"),
                ),
            ),
            ("PARTIAL sum(p.v)", Expr::Opaque("PARTIAL sum(p.v)".into())),
            (
                "SUBSTRING(c.p FROM 1 FOR 2)",
                Expr::Opaque("SUBSTRING(c.p FROM 1 FOR 2)".into()),
            ),
            (
                "('x'::regclass = 1)",
                binary(Eq, Expr::Opaque("'x'::regclass".into()), num("1")),
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(parse(text, &ctx), expected, "{text}");
        }

        let s = parse_sort("(count(*)) DESC", &ctx);
        assert_eq!(
            (s.expr, s.ascending, s.nulls_first),
            (function("count_star".into(), vec![]), false, Some(true))
        );
        assert_eq!(
            refs("(SUBSTRING(c.p FROM 1 FOR 2) = (InitPlan 2).col1) AND pg_catalog.f(x)"),
            [
                Ref::Column("c".into(), "p".into()),
                Ref::Subplan("InitPlan 2".into())
            ]
        );
    }
}
