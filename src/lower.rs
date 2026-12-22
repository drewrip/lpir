//! Lowering helpers shared by the adapters.

use std::sync::Arc;

use arrow_schema::{Schema, SchemaRef};

use crate::plan::{Rows, Stats};
use crate::schema::unknown_field;

/// `Unknown` for each figure in `stats`.
pub(crate) fn unknown(stats: Stats) -> Stats {
    Stats {
        estimated_rows: stats.estimated_rows.map(|_| Rows::Unknown),
        actual_rows: stats.actual_rows.map(|_| Rows::Unknown),
    }
}

/// The `Known` figures of `stats` (an exact derivation from them).
pub(crate) fn known(stats: Stats) -> Stats {
    let k = |r: Option<Rows>| r.filter(|r| matches!(r, Rows::Known(_)));
    Stats {
        estimated_rows: k(stats.estimated_rows),
        actual_rows: k(stats.actual_rows),
    }
}

/// For a lower node of an expansion: the exact figures where `exact` has them, otherwise
/// `Unknown` where the expanded operator reported a figure.
pub(crate) fn lower_stats(exact: Stats, reported: Stats) -> Stats {
    let (exact, unknown) = (known(exact), unknown(reported));
    Stats {
        estimated_rows: exact.estimated_rows.or(unknown.estimated_rows),
        actual_rows: exact.actual_rows.or(unknown.actual_rows),
    }
}

/// The sum of the figures if all are `Known`, else `None`.
pub(crate) fn sum(figures: impl IntoIterator<Item = Option<Rows>>) -> Option<Rows> {
    let mut total = 0u64;
    for figure in figures {
        match figure {
            Some(Rows::Known(n)) => total = total.checked_add(n)?,
            _ => return None,
        }
    }
    Some(Rows::Known(total))
}

/// A names-only schema: every field has an unknown type.
pub(crate) fn schema_of(names: Option<Vec<String>>) -> Option<SchemaRef> {
    names.map(|n| {
        Arc::new(Schema::new(
            n.into_iter().map(unknown_field).collect::<Vec<_>>(),
        ))
    })
}
