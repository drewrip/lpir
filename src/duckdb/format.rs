//! Per-version JSON formats, read into a version-independent [`RawNode`] tree.

use serde_json::{Map, Value};

use super::Error;

/// What differs between DuckDB versions' plan formats.
pub(crate) struct FormatSpec {
    /// Key of the ANALYZE operator list on the root object.
    analyze_root_key: &'static str,
    /// Operator name key in ANALYZE nodes.
    name_key: &'static str,
    /// Actual rows key in ANALYZE nodes.
    rows_key: &'static str,
    /// Non-SQL wrapper operators, dropped.
    wrappers: &'static [&'static str],
    /// Operators whose reported rows aren't output rows.
    non_output_rows: &'static [&'static str],
}

/// DuckDB 1.5.
pub(crate) const DUCKDB_1_5: FormatSpec = FormatSpec {
    analyze_root_key: "children",
    name_key: "operator_name",
    rows_key: "operator_cardinality",
    wrappers: &["EXPLAIN_ANALYZE"],
    non_output_rows: &["LEFT_DELIM_JOIN", "RIGHT_DELIM_JOIN", "DELIM_SCAN", "CTE"],
};

/// DuckDB 2.0.
pub(crate) const DUCKDB_2_0: FormatSpec = FormatSpec {
    analyze_root_key: "operator",
    name_key: "name",
    rows_key: "intermediate_rows",
    wrappers: &["RESULT_COLLECTOR", "EXPLAIN_ANALYZE"],
    non_output_rows: &["UNION", "CTE"],
};

/// One engine operator, version-independent.
pub(crate) struct RawNode {
    pub name: String,
    pub extra_info: Map<String, Value>,
    pub children: Vec<RawNode>,
    /// `None` without ANALYZE, or for operators whose rows aren't output rows.
    pub actual_rows: Option<u64>,
    /// JSON-pointer-style location in the input.
    pub path: String,
}

pub(crate) fn format_error(path: &str, message: impl Into<String>) -> Error {
    Error::Format {
        path: path.to_string(),
        message: message.into(),
    }
}

/// Reads EXPLAIN (an array) or EXPLAIN ANALYZE (an object) JSON into its root operator,
/// with wrappers dropped.
pub(crate) fn read(json: &str, spec: &FormatSpec) -> Result<RawNode, Error> {
    let value: Value = serde_json::from_str(json)?;
    let (ops, path, analyze) = match &value {
        Value::Array(ops) => (ops, String::new(), false),
        Value::Object(root) => match root.get(spec.analyze_root_key) {
            Some(Value::Array(ops)) => (ops, format!("/{}", spec.analyze_root_key), true),
            _ => {
                return Err(format_error(
                    "",
                    format!(
                        "expected an operator list under {:?}",
                        spec.analyze_root_key
                    ),
                ));
            }
        },
        _ => return Err(format_error("", "expected an array or an object")),
    };
    let mut roots = Vec::with_capacity(ops.len());
    for (i, op) in ops.iter().enumerate() {
        let mut node = read_node(op, &format!("{path}/{i}"), spec, analyze)?;
        while spec.wrappers.contains(&node.name.as_str()) {
            if node.children.len() != 1 {
                return Err(format_error(
                    &node.path,
                    format!("wrapper {} must have exactly one child", node.name),
                ));
            }
            node = node.children.remove(0);
        }
        roots.push(node);
    }
    if roots.len() != 1 {
        return Err(format_error(
            &path,
            format!("expected exactly one root operator, found {}", roots.len()),
        ));
    }
    Ok(roots.remove(0))
}

fn read_node(
    value: &Value,
    path: &str,
    spec: &FormatSpec,
    analyze: bool,
) -> Result<RawNode, Error> {
    let obj = value
        .as_object()
        .ok_or_else(|| format_error(path, "expected an object"))?;
    let missing = |key: &str| format_error(path, format!("missing or invalid {key:?}"));
    let name_key = if analyze { spec.name_key } else { "name" };
    let name = obj
        .get(name_key)
        .and_then(Value::as_str)
        .ok_or_else(|| missing(name_key))?
        .to_string();
    let extra_info = obj
        .get("extra_info")
        .and_then(Value::as_object)
        .ok_or_else(|| missing("extra_info"))?
        .clone();
    let children = match obj.get("children") {
        None => Vec::new(),
        Some(Value::Array(children)) => children
            .iter()
            .enumerate()
            .map(|(i, c)| read_node(c, &format!("{path}/children/{i}"), spec, analyze))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(missing("children")),
    };
    let actual_rows = if analyze {
        let rows = obj
            .get(spec.rows_key)
            .and_then(Value::as_u64)
            .ok_or_else(|| missing(spec.rows_key))?;
        (!spec.non_output_rows.contains(&name.as_str())).then_some(rows)
    } else {
        None
    };
    Ok(RawNode {
        name,
        extra_info,
        children,
        actual_rows,
        path: path.to_string(),
    })
}
