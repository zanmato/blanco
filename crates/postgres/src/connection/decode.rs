//! Row value decoding helpers for [`PostgresConnection`].
//!
//! Each `handle_*_type` method takes a row and column index and returns the
//! string representation of that cell, with `None` meaning SQL NULL. The
//! top-level entry point is `convert_row_value_to_string`, which routes by
//! `ColumnType` to the per-type handlers.

use blanco_core::ColumnType;
use sqlx::{Row, ValueRef};

use super::PostgresConnection;

pub(super) fn format_pg_interval(interval: sqlx::postgres::types::PgInterval) -> String {
    let mut parts: Vec<String> = Vec::new();
    let years = interval.months / 12;
    let months = interval.months % 12;
    if years != 0 {
        parts.push(format!(
            "{} {}",
            years,
            if years == 1 { "year" } else { "years" }
        ));
    }
    if months != 0 {
        parts.push(format!(
            "{} {}",
            months,
            if months == 1 { "mon" } else { "mons" }
        ));
    }
    if interval.days != 0 {
        parts.push(format!(
            "{} {}",
            interval.days,
            if interval.days == 1 { "day" } else { "days" }
        ));
    }

    if interval.microseconds != 0 || parts.is_empty() {
        let negative = interval.microseconds < 0;
        let total = interval.microseconds.unsigned_abs();
        let micros_per_second: u64 = 1_000_000;
        let micros_per_minute: u64 = 60 * micros_per_second;
        let micros_per_hour: u64 = 60 * micros_per_minute;
        let hours = total / micros_per_hour;
        let minutes = (total % micros_per_hour) / micros_per_minute;
        let seconds = (total % micros_per_minute) / micros_per_second;
        let micros = total % micros_per_second;
        let time = if micros == 0 {
            format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
        } else {
            format!("{:02}:{:02}:{:02}.{:06}", hours, minutes, seconds, micros)
                .trim_end_matches('0')
                .to_string()
        };
        parts.push(if negative { format!("-{}", time) } else { time });
    }

    parts.join(" ")
}

/// EWKB bytes as the uppercase hex PostGIS itself writes and reads.
fn hex_text(bytes: &[u8]) -> String {
    blanco_core::binary::encode(bytes)
        .trim_start_matches("0x")
        .to_ascii_uppercase()
}

impl PostgresConnection {
    /// Extract the base type from an array type (e.g., "TEXT[]" -> Some("TEXT"))
    fn extract_base_array_type(array_type: &str) -> Option<&str> {
        array_type.strip_suffix("[]")
    }

    /// Check if a value is NULL without attempting type conversion.
    ///
    /// Returns `true` only when the wire value is definitively NULL. If we
    /// cannot even acquire the raw value, treat the cell as non-NULL so the
    /// decoder still gets a chance and we don't silently turn decode errors
    /// into NULLs.
    fn is_null_value(row: &sqlx::postgres::PgRow, column_index: usize) -> bool {
        match row.try_get_raw(column_index) {
            Ok(raw_value) => raw_value.is_null(),
            Err(_) => false,
        }
    }

    /// Read the column's raw bytes as text. Used as a last-chance decoder
    /// for non-NULL values that none of the typed decoders handled. Returns
    /// `Some(string)` if the bytes are valid UTF-8, or a visible
    /// `[!type: ...]` marker carrying a hex preview otherwise. Never
    /// returns `None` for a non-NULL value, so a real SQL NULL and a decode
    /// failure are always distinguishable in the UI.
    fn as_text_or_marker(
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_type: &str,
    ) -> Option<String> {
        let raw_value = match row.try_get_raw(column_index) {
            Ok(v) => v,
            Err(e) => {
                return Some(format!("[!{column_type}: cannot read raw value: {e}]"));
            }
        };
        if raw_value.is_null() {
            return None;
        }
        if let Ok(text) = raw_value.as_str() {
            return Some(text.to_string());
        }
        match raw_value.as_bytes() {
            Ok(bytes) => match std::str::from_utf8(bytes) {
                Ok(s) => Some(s.to_string()),
                Err(_) => {
                    let hex_preview: String = bytes
                        .iter()
                        .take(20)
                        .map(|b| format!("{:02x}", b))
                        .collect();
                    Some(format!(
                        "[!{column_type}: {} bytes, hex {}{}]",
                        bytes.len(),
                        hex_preview,
                        if bytes.len() > 20 { "..." } else { "" }
                    ))
                }
            },
            Err(e) => Some(format!("[!{column_type}: cannot read bytes: {e}]")),
        }
    }

    /// Map PostgreSQL type name to ColumnType enum.
    ///
    /// The set of types here is the result of comparing what
    /// `pg_catalog.pg_type` exposes against what we used to handle. Many
    /// PostgreSQL types (network, geometric, ranges, ts*, regX OID aliases,
    /// xml, bit strings, jsonpath, pg_lsn, etc.) come back over the wire as
    /// readable text. Mapping them to `Text` (rather than `Unknown`) routes
    /// them through the string decoder, which is fast and avoids a
    /// "unknown column type" warning per row.
    pub(super) fn map_postgres_type(type_name: &str) -> ColumnType {
        blanco_core::DatabaseType::PostgreSQL
            .dialect()
            .column_type(type_name)
    }

    /// Handle array types with proper base type detection. Text results
    /// carry the array as the server writes it, quoting and NULL elements
    /// included, and are kept as they are. Binary results (parameterised
    /// runs) are decoded by element type and written in the same form.
    fn handle_array_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_type: &str,
    ) -> Option<String> {
        if let Ok(raw_value) = row.try_get_raw(column_index) {
            if raw_value.is_null() {
                return None;
            }
            if raw_value.format() == sqlx::postgres::PgValueFormat::Text
                && let Ok(text) = raw_value.as_str()
            {
                return Some(text.to_string());
            }
        }

        let base_type = Self::extract_base_array_type(column_type);
        let decoded = match base_type {
            Some("text") | Some("varchar") | Some("char") | Some("BPCHAR") | Some("TEXT")
            | Some("VARCHAR") | Some("CHAR") | Some("NAME") => {
                Self::array_text::<String>(row, column_index, |text| quote_array_element(text))
            }
            Some("int4") | Some("integer") | Some("int") | Some("INT4") => {
                Self::array_text::<i32>(row, column_index, i32::to_string)
            }
            Some("int8") | Some("bigint") | Some("INT8") => {
                Self::array_text::<i64>(row, column_index, i64::to_string)
            }
            Some("int2") | Some("smallint") | Some("INT2") => {
                Self::array_text::<i16>(row, column_index, i16::to_string)
            }
            Some("float4") | Some("real") | Some("FLOAT4") => {
                Self::array_text::<f32>(row, column_index, f32::to_string)
            }
            Some("float8") | Some("double precision") | Some("FLOAT8") => {
                Self::array_text::<f64>(row, column_index, f64::to_string)
            }
            Some("bool") | Some("boolean") | Some("BOOL") => {
                Self::array_text::<bool>(row, column_index, bool::to_string)
            }
            Some("uuid") | Some("UUID") => {
                Self::array_text::<uuid::Uuid>(row, column_index, uuid::Uuid::to_string)
            }
            _ => None,
        };
        if let Some(text) = decoded {
            return text;
        }

        tracing::warn!(
            "Array column type '{}' couldn't be converted to any supported array type",
            column_type
        );
        Self::as_text_or_marker(row, column_index, column_type)
    }

    /// A one dimensional array of `T` in PostgreSQL's text form, `None` when
    /// the column does not decode as one.
    fn array_text<T>(
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        element_text: impl Fn(&T) -> String,
    ) -> Option<Option<String>>
    where
        for<'r> Vec<Option<T>>: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
    {
        let elements = row
            .try_get::<Option<Vec<Option<T>>>, _>(column_index)
            .ok()?;
        Some(elements.map(|elements| {
            let elements: Vec<String> = elements
                .iter()
                .map(|element| {
                    element
                        .as_ref()
                        .map_or_else(|| "NULL".to_string(), &element_text)
                })
                .collect();
            format!("{{{}}}", elements.join(","))
        }))
    }

    fn handle_uuid_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        _column_type: &str,
    ) -> Option<String> {
        if let Ok(val) = row.try_get::<Option<uuid::Uuid>, _>(column_index) {
            val.map(|v| v.to_string())
        } else {
            None
        }
    }

    fn handle_string_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_type: &str,
    ) -> Option<String> {
        if let Ok(val) = row.try_get::<Option<String>, _>(column_index) {
            return val;
        }
        // Many types route to ColumnType::Text but sqlx doesn't have a typed
        // String decoder for them (xml, inet, point, ranges, ...). Fall back
        // to reading raw bytes so they still display.
        Self::as_text_or_marker(row, column_index, column_type)
    }

    fn handle_bool_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        _column_type: &str,
    ) -> Option<String> {
        if let Ok(val) = row.try_get::<Option<bool>, _>(column_index) {
            val.map(|v| v.to_string())
        } else {
            None
        }
    }

    fn handle_integer_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        raw_type: &str,
    ) -> Option<String> {
        match raw_type.to_lowercase().as_str() {
            "smallint" | "int2" | "smallserial" => {
                if let Ok(val) = row.try_get::<Option<i16>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
            "integer" | "int" | "int4" | "serial" => {
                if let Ok(val) = row.try_get::<Option<i32>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
            "bigint" | "int8" | "bigserial" => {
                if let Ok(val) = row.try_get::<Option<i64>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
            _ => {
                if let Ok(val) = row.try_get::<Option<i16>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
                if let Ok(val) = row.try_get::<Option<i32>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
                if let Ok(val) = row.try_get::<Option<i64>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
        }
        None
    }

    fn handle_numeric_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        raw_type: &str,
    ) -> Option<String> {
        match raw_type.to_lowercase().as_str() {
            "real" | "float4" => {
                if let Ok(val) = row.try_get::<Option<f32>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
            "double precision" | "float8" => {
                if let Ok(val) = row.try_get::<Option<f64>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
            "numeric" | "decimal" | "money" => {
                if let Ok(val) = row.try_get::<Option<rust_decimal::Decimal>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
            _ => {
                if let Ok(val) = row.try_get::<Option<rust_decimal::Decimal>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
                if let Ok(val) = row.try_get::<Option<f64>, _>(column_index) {
                    return val.map(|v| v.to_string());
                }
            }
        }
        None
    }

    fn handle_timestamp_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        raw_type: &str,
    ) -> Option<String> {
        match raw_type.to_lowercase().as_str() {
            "timestamptz" => {
                if let Ok(val) =
                    row.try_get::<Option<chrono::DateTime<chrono::Local>>, _>(column_index)
                {
                    return val.map(|v| v.to_rfc3339());
                }
            }
            "timestamp" => {
                if let Ok(val) = row.try_get::<Option<chrono::NaiveDateTime>, _>(column_index) {
                    return val.map(|v| v.format("%Y-%m-%d %H:%M:%S%.f").to_string());
                }
            }
            "date" => {
                if let Ok(val) = row.try_get::<Option<chrono::NaiveDate>, _>(column_index) {
                    return val.map(|v| v.format("%Y-%m-%d").to_string());
                }
            }
            "time" => {
                if let Ok(val) = row.try_get::<Option<chrono::NaiveTime>, _>(column_index) {
                    return val.map(|v| v.format("%H:%M:%S%.f").to_string());
                }
            }
            "timetz" => {
                if let Ok(val) = row.try_get::<Option<
                    sqlx::postgres::types::PgTimeTz<chrono::NaiveTime, chrono::FixedOffset>,
                >, _>(column_index)
                {
                    return val.map(|v| format!("{}{}", v.time.format("%H:%M:%S%.f"), v.offset));
                }
            }
            "interval" => {
                // sqlx's PgInterval decoder only handles the binary protocol, but
                // `raw_sql` queries come back in text mode. Read the raw value and
                // fall back to the binary decoder when needed.
                if let Ok(raw_value) = row.try_get_raw(column_index) {
                    if raw_value.is_null() {
                        return None;
                    }
                    if let Ok(text) = raw_value.as_str() {
                        return Some(text.to_string());
                    }
                }
                if let Ok(val) =
                    row.try_get::<Option<sqlx::postgres::types::PgInterval>, _>(column_index)
                {
                    return val.map(format_pg_interval);
                }
            }
            _ => {}
        }
        // `infinity`, years beyond chrono's range and types not named above
        // show as the server wrote them rather than as NULL.
        Self::as_text_or_marker(row, column_index, raw_type)
    }

    fn handle_json_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        _column_type: &str,
    ) -> Option<String> {
        if let Ok(val) = row.try_get::<Option<serde_json::Value>, _>(column_index) {
            return val.map(|v| {
                if v.is_string() {
                    v.as_str().unwrap_or("").to_string()
                } else {
                    v.to_string()
                }
            });
        }
        self.try_string_conversion(row, column_index, "json")
    }

    fn try_string_conversion(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_type: &str,
    ) -> Option<String> {
        if let Ok(val) = row.try_get::<Option<String>, _>(column_index) {
            return val;
        }

        match column_type {
            "regclass" => {
                if let Ok(oid_val) = row.try_get::<Option<i32>, _>(column_index) {
                    return oid_val.map(|oid| format!("OID:{}", oid));
                }
                if let Ok(oid_val) = row.try_get::<i32, _>(column_index) {
                    return Some(format!("OID:{}", oid_val));
                }
            }
            _ => {
                if let Ok(val) = row.try_get::<String, _>(column_index) {
                    return Some(val);
                }
            }
        }

        tracing::warn!("Failed to convert column type '{}' to string", column_type);
        None
    }

    fn handle_unknown_type(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_type: &str,
    ) -> Option<String> {
        Self::as_text_or_marker(row, column_index, column_type)
    }

    /// The bytes of a `bytea` value as hex. Its raw text is no use: in the
    /// binary protocol those are the bytes themselves, which only read as
    /// text when they happen to be UTF-8.
    fn handle_binary_type(
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_type: &str,
    ) -> Option<String> {
        match row.try_get::<Option<Vec<u8>>, _>(column_index) {
            Ok(bytes) => bytes.map(|bytes| blanco_core::binary::encode(&bytes)),
            Err(_) => Self::as_text_or_marker(row, column_index, column_type),
        }
    }

    /// A PostGIS value as EWKT. PostGIS sends EWKB, as hex in the text
    /// protocol and as the bytes themselves in the binary one. Shapes the
    /// decoder does not know (curves, surfaces) keep their hex, which PostGIS
    /// reads back just the same.
    fn handle_geometry_type(
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_type: &str,
    ) -> Option<String> {
        let raw_value = row.try_get_raw(column_index).ok()?;
        let bytes = raw_value.as_bytes().ok()?;
        let ewkt = match raw_value.format() {
            sqlx::postgres::PgValueFormat::Text => {
                blanco_core::binary::decode_lenient(std::str::from_utf8(bytes).ok()?)
                    .and_then(|ewkb| blanco_core::geometry::ewkb_to_ewkt(&ewkb))
            }
            sqlx::postgres::PgValueFormat::Binary => blanco_core::geometry::ewkb_to_ewkt(bytes),
        };
        ewkt.or_else(|| match raw_value.format() {
            sqlx::postgres::PgValueFormat::Text => {
                Self::as_text_or_marker(row, column_index, column_type)
            }
            sqlx::postgres::PgValueFormat::Binary => Some(hex_text(bytes)),
        })
    }

    /// Convert a PostgreSQL row value to string representation. `None` means SQL NULL.
    pub(super) fn convert_row_value_to_string(
        &self,
        row: &sqlx::postgres::PgRow,
        column_index: usize,
        column_types: &[ColumnType],
        raw_column_types: &[String],
    ) -> Option<String> {
        let column_type = column_types
            .get(column_index)
            .copied()
            .unwrap_or(ColumnType::Unknown);

        let raw_type = raw_column_types
            .get(column_index)
            .map(|s| s.as_str())
            .unwrap_or("");

        if Self::is_null_value(row, column_index) {
            return None;
        }

        let decoded = match column_type {
            ColumnType::Array => self.handle_array_type(row, column_index, raw_type),
            ColumnType::Integer | ColumnType::UnsignedInteger => {
                self.handle_integer_type(row, column_index, raw_type)
            }
            ColumnType::Numeric => self.handle_numeric_type(row, column_index, raw_type),
            ColumnType::Boolean => self.handle_bool_type(row, column_index, raw_type),
            ColumnType::Text => self.handle_string_type(row, column_index, raw_type),
            ColumnType::DateTime => self.handle_timestamp_type(row, column_index, raw_type),
            ColumnType::Uuid => self.handle_uuid_type(row, column_index, raw_type),
            ColumnType::Json => self.handle_json_type(row, column_index, raw_type),
            ColumnType::Binary => Self::handle_binary_type(row, column_index, raw_type),
            ColumnType::Geometry => Self::handle_geometry_type(row, column_index, raw_type),
            // Read as text, as the server writes it.
            ColumnType::KeyValue | ColumnType::Unknown => {
                self.handle_unknown_type(row, column_index, raw_type)
            }
        };

        // The cell is known to be non-NULL (we checked above). If a typed
        // decoder returned None it means the typed decode failed — fall back
        // to raw text so we never conflate decode failure with SQL NULL.
        decoded.or_else(|| Self::as_text_or_marker(row, column_index, raw_type))
    }
}

/// A text array element as PostgreSQL writes it: in double quotes, with
/// backslashes and double quotes escaped.
fn quote_array_element(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod array_element_tests {
    use super::quote_array_element;

    #[test]
    fn text_elements_escape_quotes_and_backslashes() {
        assert_eq!(quote_array_element(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_array_element(r"a\b"), r#""a\\b""#);
    }
}
