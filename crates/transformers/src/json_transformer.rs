use crate::{BinaryEncoding, DataTransformer, SelectedTableData, TransformError};
use blanco_core::ColumnType;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct JsonTransformer {
    first_row: AtomicBool,
    binary: BinaryEncoding,
}

impl JsonTransformer {
    pub fn new() -> Self {
        Self {
            first_row: AtomicBool::new(true),
            binary: BinaryEncoding::default(),
        }
    }

    /// How binary columns are written.
    pub fn binary_encoding(mut self, binary: BinaryEncoding) -> Self {
        self.binary = binary;
        self
    }

    fn json_value(&self, value: Option<&str>, column_type: &ColumnType) -> JsonCell {
        match (value, column_type) {
            // Bytes are a string in either encoding, never a number that
            // happens to read like their digits.
            (Some(value), ColumnType::Binary) => {
                JsonCell::string(&self.binary.apply(value, Some(column_type)))
            }
            _ => convert_to_json_value(value, column_type),
        }
    }
}

impl DataTransformer for JsonTransformer {
    fn format_name(&self) -> &'static str {
        "JSON"
    }

    fn transform_selected_data(&self, data: &SelectedTableData) -> Result<String, TransformError> {
        if !data.has_selection() {
            return Err(TransformError::EmptySelection);
        }

        let mut json_objects = Vec::with_capacity(data.selected_rows.len());

        // If we have selected rows, export complete rows
        if !data.selected_rows.is_empty() {
            for row in &data.selected_rows {
                let mut obj = HashMap::new();
                for cell in &row.cells {
                    if let Some(col_name) = &cell.column_name {
                        let column_type = cell.column_type.unwrap_or(ColumnType::Text);
                        let json_value = self.json_value(cell.value.as_deref(), &column_type);
                        obj.insert(col_name.clone(), json_value);
                    }
                }
                json_objects.push(obj);
            }
        }

        // Serialize to JSON
        serde_json::to_string_pretty(&json_objects)
            .map_err(|e| TransformError::FormatError(e.to_string()))
    }

    fn initialize_stream(
        &self,
        _columns: &[String],
        _column_types: &[ColumnType],
    ) -> Result<String, TransformError> {
        // Start JSON array
        Ok("[\n".to_string())
    }

    fn transform_stream_row(
        &self,
        row_data: &[Option<String>],
        columns: &[String],
        column_types: &[ColumnType],
    ) -> Result<String, TransformError> {
        let mut obj = std::collections::HashMap::new();

        for (i, value) in row_data.iter().enumerate() {
            if let Some(col_name) = columns.get(i) {
                let column_type = column_types.get(i).copied().unwrap_or(ColumnType::Text);
                let json_value = self.json_value(value.as_deref(), &column_type);
                obj.insert(col_name.clone(), json_value);
            }
        }

        // Format as pretty-printed JSON with proper indentation
        let json_str = serde_json::to_string_pretty(&obj)
            .map_err(|e| TransformError::FormatError(e.to_string()))?;

        // Estimate capacity with indentation
        let estimated_capacity = json_str.len() + (json_str.lines().count() * 2) + 10;
        let mut output = String::with_capacity(estimated_capacity);

        // Add comma separator if this is not the first row
        if self
            .first_row
            .compare_exchange(true, false, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            output.push_str(",\n");
        }

        // Add indentation to each line
        for (i, line) in json_str.lines().enumerate() {
            if i > 0 {
                output.push('\n');
            }
            output.push_str("  ");
            output.push_str(line);
        }

        Ok(output)
    }

    fn finalize_stream(&self) -> Result<String, TransformError> {
        // End JSON array
        Ok("\n]".to_string())
    }

    fn transform_header_row(&self, _columns: &[String]) -> Result<String, TransformError> {
        // JSON doesn't need headers as a separate row
        Ok(String::new())
    }
}

/// Convert a database value to JSON. Numbers and JSON documents are written
/// as the text the server returned rather than through `serde_json::Value`,
/// whose `f64` would change the digits of large integers and decimals.
fn convert_to_json_value(value: Option<&str>, column_type: &ColumnType) -> JsonCell {
    let value = match value {
        Some(v) => v,
        None => return JsonCell::Value(serde_json::Value::Null),
    };

    match column_type {
        ColumnType::Boolean => JsonCell::Value(parse_boolean(value)),
        ColumnType::Integer | ColumnType::Numeric => {
            parse_numeric(value).unwrap_or_else(|| infer_json_type(value))
        }
        ColumnType::Json => parse_json(value).unwrap_or_else(|| infer_json_type(value)),
        // Exported as the text the server returned.
        ColumnType::KeyValue => JsonCell::string(value),
        // Hex EWKB can read like a number.
        ColumnType::Geometry => JsonCell::string(value),
        _ => infer_json_type(value),
    }
}

/// One exported value: the server's own JSON text, or a value made from it.
#[derive(Debug, serde::Serialize)]
#[serde(untagged)]
enum JsonCell {
    Verbatim(Box<RawValue>),
    Value(serde_json::Value),
}

impl JsonCell {
    fn string(value: &str) -> Self {
        Self::Value(serde_json::Value::String(value.to_string()))
    }
}

/// Parse string as boolean value
fn parse_boolean(value: &str) -> serde_json::Value {
    let lower_value = value.to_lowercase();
    match lower_value.as_str() {
        "true" | "1" | "t" | "yes" | "y" | "on" => serde_json::Value::Bool(true),
        "false" | "0" | "f" | "no" | "n" | "off" => serde_json::Value::Bool(false),
        _ => serde_json::Value::String(value.to_string()),
    }
}

/// The value as a JSON number, digit for digit, when it is written as one.
fn parse_numeric(value: &str) -> Option<JsonCell> {
    let raw = RawValue::from_string(value.to_string()).ok()?;
    raw.get()
        .starts_with(|character: char| character == '-' || character.is_ascii_digit())
        .then_some(JsonCell::Verbatim(raw))
}

/// The value as it is, when it is a JSON document.
fn parse_json(value: &str) -> Option<JsonCell> {
    RawValue::from_string(value.to_string())
        .ok()
        .map(JsonCell::Verbatim)
}

/// Infer JSON type from value content when column type hint is not available
fn infer_json_type(value: &str) -> JsonCell {
    if let Some(parsed) = parse_json(value) {
        return parsed;
    }

    let lower_value = value.to_lowercase();
    match lower_value.as_str() {
        "true" | "false" => JsonCell::Value(parse_boolean(value)),
        _ => JsonCell::string(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The JSON text a cell is written as.
    fn text(cell: JsonCell) -> String {
        serde_json::to_string(&cell).unwrap_or_default()
    }

    fn written<T: serde::Serialize>(expected: T) -> String {
        serde_json::to_string(&expected).unwrap_or_default()
    }

    #[test]
    fn test_parse_boolean() {
        assert_eq!(parse_boolean("true"), json!(true));
        assert_eq!(parse_boolean("false"), json!(false));
        assert_eq!(parse_boolean("1"), json!(true));
        assert_eq!(parse_boolean("0"), json!(false));
        assert_eq!(parse_boolean("yes"), json!(true));
        assert_eq!(parse_boolean("no"), json!(false));
        assert_eq!(parse_boolean("on"), json!(true));
        assert_eq!(parse_boolean("off"), json!(false));
        assert_eq!(parse_boolean("invalid"), json!("invalid"));
    }

    #[test]
    fn test_parse_numeric() {
        let numeric = |value: &str| parse_numeric(value).map(text);
        assert_eq!(numeric("123").as_deref(), Some("123"));
        assert_eq!(numeric("-42").as_deref(), Some("-42"));
        assert_eq!(numeric("45.67").as_deref(), Some("45.67"));
        assert_eq!(numeric("-2.71").as_deref(), Some("-2.71"));
        assert_eq!(numeric("not_a_number"), None);
        assert_eq!(numeric("inf"), None);
        assert_eq!(numeric("NaN"), None);
        assert_eq!(numeric("\"12\""), None, "a JSON string is not a number");
        assert_eq!(numeric("007"), None, "JSON numbers have no leading zeros");
    }

    #[test]
    fn test_parse_json() {
        let document = |value: &str| parse_json(value).map(text);
        assert_eq!(
            document(r#"{"key": "value"}"#).as_deref(),
            Some(r#"{"key": "value"}"#)
        );
        assert_eq!(document("[1, 2, 3]").as_deref(), Some("[1, 2, 3]"));
        assert_eq!(document("true").as_deref(), Some("true"));
        assert_eq!(document("invalid json"), None);
    }

    #[test]
    fn test_infer_json_type() {
        // JSON strings
        assert_eq!(
            text(infer_json_type(r#"{"key": "value"}"#)),
            r#"{"key": "value"}"#
        );
        assert_eq!(text(infer_json_type(r#"[1, 2, 3]"#)), "[1, 2, 3]");

        // Numbers
        assert_eq!(text(infer_json_type("123")), written(json!(123)));
        assert_eq!(text(infer_json_type("-45.67")), written(json!(-45.67)));

        // Booleans
        assert_eq!(text(infer_json_type("true")), written(json!(true)));
        assert_eq!(text(infer_json_type("false")), written(json!(false)));

        // Strings (fallback)
        assert_eq!(
            text(infer_json_type("hello world")),
            written(json!("hello world"))
        );
        assert_eq!(text(infer_json_type("123abc")), written(json!("123abc"))); // Looks numeric but isn't
    }

    #[test]
    fn test_convert_to_json_value_with_column_types() {
        // NULL values
        assert_eq!(
            text(convert_to_json_value(None, &ColumnType::Text)),
            written(serde_json::Value::Null)
        );

        // Typed numeric values
        assert_eq!(
            text(convert_to_json_value(Some("123"), &ColumnType::Integer)),
            written(json!(123))
        );
        assert_eq!(
            text(convert_to_json_value(Some("45.67"), &ColumnType::Numeric)),
            written(json!(45.67))
        );

        // Typed boolean values
        assert_eq!(
            text(convert_to_json_value(Some("true"), &ColumnType::Boolean)),
            written(json!(true))
        );
        assert_eq!(
            text(convert_to_json_value(Some("0"), &ColumnType::Boolean)),
            written(json!(false))
        );

        // JSON columns
        assert_eq!(
            text(convert_to_json_value(
                Some(r#"{"a": 1}"#),
                &ColumnType::Json
            )),
            r#"{"a": 1}"#
        );
        assert_eq!(
            text(convert_to_json_value(Some(r#"[1,2,3]"#), &ColumnType::Json)),
            "[1,2,3]"
        );

        // Text columns with type inference
        assert_eq!(
            text(convert_to_json_value(Some("123"), &ColumnType::Text)),
            written(json!(123))
        ); // Inferred as number
        assert_eq!(
            text(convert_to_json_value(Some("hello"), &ColumnType::Text)),
            written(json!("hello"))
        );

        // A literal text "NULL" should be treated as the string "NULL", not as null
        assert_eq!(
            text(convert_to_json_value(Some("NULL"), &ColumnType::Text)),
            written(json!("NULL"))
        );
    }

    #[test]
    fn numbers_keep_every_digit() {
        assert_eq!(
            text(convert_to_json_value(
                Some("123456789012345678901234567890"),
                &ColumnType::Integer
            )),
            "123456789012345678901234567890"
        );
        assert_eq!(
            text(convert_to_json_value(
                Some("12345678901234567.0123456789"),
                &ColumnType::Numeric
            )),
            "12345678901234567.0123456789"
        );
        assert_eq!(
            text(convert_to_json_value(Some("1.50"), &ColumnType::Numeric)),
            "1.50",
            "the scale the server wrote stays"
        );
        assert_eq!(
            text(convert_to_json_value(Some("NaN"), &ColumnType::Numeric)),
            r#""NaN""#
        );
        assert_eq!(
            text(convert_to_json_value(
                Some(r#"{"id": 9007199254740993}"#),
                &ColumnType::Json
            )),
            r#"{"id": 9007199254740993}"#
        );
    }

    #[test]
    fn exported_rows_keep_large_numbers() -> Result<(), TransformError> {
        let transformer = JsonTransformer::new();
        let columns = ["amount".to_string()];
        let row = transformer.transform_stream_row(
            &[Some("98765432109876543210.123456789".to_string())],
            &columns,
            &[ColumnType::Numeric],
        )?;
        assert!(
            row.contains(r#""amount": 98765432109876543210.123456789"#),
            "{row}"
        );
        Ok(())
    }
}
