//! Per-version JSON formats, read into a version-independent [`RawNode`] tree.

use serde_json::{Map, Value};

use super::Error;

/// What differs between PostgreSQL versions' plan formats.
pub(crate) struct FormatSpec {
    /// 17: `SetOp` reads an `Append` of `Subquery Scan`s that add a flag column; 18: `SetOp`
    /// has its two inputs as direct children.
    pub setop_append: bool,
    /// 18 prints `Window` definitions and `OVER wN`; 17 prints `OVER (?)`.
    pub window_defs: bool,
}

/// PostgreSQL 17.
pub(crate) const PG_17: FormatSpec = FormatSpec {
    setop_append: true,
    window_defs: false,
};

/// PostgreSQL 18.
pub(crate) const PG_18: FormatSpec = FormatSpec {
    setop_append: false,
    window_defs: true,
};

/// One plan node, version-independent.
pub(crate) struct RawNode {
    /// `Node Type`.
    pub node_type: String,
    /// Every key except `Node Type` and `Plans`.
    pub fields: Map<String, Value>,
    /// Children with an `Outer`, `Inner`, `Member` or `Subquery` relationship, in order.
    pub inputs: Vec<RawNode>,
    /// `InitPlan` and `SubPlan` children, in order.
    pub subplans: Vec<Subplan>,
    /// `round(Actual Rows × Actual Loops)`; `None` without ANALYZE.
    pub actual_rows: Option<u64>,
    /// `Plan Rows` (per execution); `None` with `COSTS OFF`.
    pub estimated_rows: Option<u64>,
    /// JSON-pointer-style location in the input.
    pub path: String,
}

/// An `InitPlan` or `SubPlan` child.
pub(crate) struct Subplan {
    /// `Subplan Name`, e.g. `"SubPlan 1"`, `"InitPlan 2"`, `"CTE c"`.
    pub name: String,
    pub node: RawNode,
}

/// A read plan: its root node and whether it was explained with `VERBOSE`.
pub(crate) struct RawPlan {
    pub root: RawNode,
    pub verbose: bool,
}

pub(crate) fn format_error(path: &str, message: impl Into<String>) -> Error {
    Error::Format {
        path: path.to_string(),
        message: message.into(),
    }
}

/// Reads `[{"Plan": …, …}]`.
pub(crate) fn read(json: &str) -> Result<RawPlan, Error> {
    let value: Value = serde_json::from_str(json)?;
    let [envelope] = value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| format_error("", "expected an array"))?
    else {
        return Err(format_error("", "expected exactly one element"));
    };
    let plan = envelope
        .get("Plan")
        .ok_or_else(|| format_error("/0", "missing \"Plan\""))?;
    let mut verbose = false;
    let root = read_node(plan, "/0/Plan", &mut verbose)?;
    Ok(RawPlan { root, verbose })
}

fn read_node(value: &Value, path: &str, verbose: &mut bool) -> Result<RawNode, Error> {
    let obj = value
        .as_object()
        .ok_or_else(|| format_error(path, "expected an object"))?;
    let invalid = |key: &str| format_error(path, format!("missing or invalid {key:?}"));
    let node_type = obj
        .get("Node Type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("Node Type"))?
        .to_string();
    *verbose |= obj.contains_key("Output");
    let estimated_rows = match obj.get("Plan Rows") {
        None => None,
        Some(v) => Some(count(v).ok_or_else(|| invalid("Plan Rows"))?),
    };
    let actual_rows = match obj.get("Actual Loops") {
        None => None,
        Some(loops) => {
            let loops = loops.as_u64().ok_or_else(|| invalid("Actual Loops"))?;
            let rows = obj
                .get("Actual Rows")
                .and_then(Value::as_f64)
                .filter(|r| r.is_finite() && *r >= 0.0)
                .ok_or_else(|| invalid("Actual Rows"))?;
            // Hundredths are exact for both 17's integers and 18's two decimals.
            let hundredths = (rows * 100.0).round() as u128;
            let total = (hundredths * u128::from(loops) + 50) / 100;
            Some(u64::try_from(total).map_err(|_| invalid("Actual Rows"))?)
        }
    };
    let mut inputs = Vec::new();
    let mut subplans = Vec::new();
    match obj.get("Plans") {
        None => {}
        Some(Value::Array(children)) => {
            for (i, child) in children.iter().enumerate() {
                let child_path = format!("{path}/Plans/{i}");
                let relationship = child
                    .get("Parent Relationship")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format_error(&child_path, "missing \"Parent Relationship\""))?;
                let node = read_node(child, &child_path, verbose)?;
                match relationship {
                    "Outer" | "Inner" | "Member" | "Subquery" => inputs.push(node),
                    "InitPlan" | "SubPlan" => {
                        let name = node
                            .fields
                            .get("Subplan Name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| format_error(&child_path, "missing \"Subplan Name\""))?
                            .to_string();
                        subplans.push(Subplan { name, node });
                    }
                    other => {
                        return Err(format_error(
                            &child_path,
                            format!("unknown parent relationship {other:?}"),
                        ));
                    }
                }
            }
        }
        Some(_) => return Err(invalid("Plans")),
    }
    let mut fields = obj.clone();
    fields.remove("Node Type");
    fields.remove("Plans");
    Ok(RawNode {
        node_type,
        fields,
        inputs,
        subplans,
        actual_rows,
        estimated_rows,
        path: path.to_string(),
    })
}

/// A non-negative row count, rounded.
fn count(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f.round() as u64)
    })
}
