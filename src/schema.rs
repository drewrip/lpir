//! Unknown-type fields.
//!
//! A field whose type is unknown is `DataType::Null` with metadata
//! `ARROW:extension:name = "lpir.unknown"`. A plain `DataType::Null` field is a real
//! NULL-typed column.

use std::collections::HashMap;

use arrow_schema::{DataType, Field};

const EXTENSION_NAME_KEY: &str = "ARROW:extension:name";
const UNKNOWN: &str = "lpir.unknown";

/// A nullable field with the given name and an unknown type.
pub fn unknown_field(name: impl Into<String>) -> Field {
    Field::new(name, DataType::Null, true).with_metadata(HashMap::from([(
        EXTENSION_NAME_KEY.to_string(),
        UNKNOWN.to_string(),
    )]))
}

/// Whether the field's type is unknown (see [`unknown_field`]).
pub fn is_unknown(field: &Field) -> bool {
    field.data_type() == &DataType::Null
        && field.metadata().get(EXTENSION_NAME_KEY).map(String::as_str) == Some(UNKNOWN)
}
