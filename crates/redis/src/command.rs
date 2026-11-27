//! Redis command tokenizing and reply-to-`QueryResult` shaping.

use anyhow::{Result, anyhow};
use blanco_core::{ColumnType, QueryResult, RedisBytes};
use fred::types::{Key, Value};

/// Split a command line into its arguments as `redis-cli` does. Double
/// quotes take the escapes `\n \r \t \b \a \xHH` and `\` before any other
/// character, single quotes only `\'`. A closing quote must end the
/// argument. Arguments are bytes, since `\xHH` can spell any byte.
pub fn tokenize(line: &str) -> Result<Vec<Vec<u8>>> {
    let unbalanced = || anyhow!(t!("redis.unbalanced_quotes"));
    let bytes = line.as_bytes();
    let mut position = 0;
    let mut args = Vec::new();
    loop {
        while position < bytes.len() && bytes[position].is_ascii_whitespace() {
            position += 1;
        }
        if position >= bytes.len() {
            return Ok(args);
        }
        let mut current = Vec::new();
        let mut in_double = false;
        let mut in_single = false;
        loop {
            let Some(&byte) = bytes.get(position) else {
                if in_double || in_single {
                    return Err(unbalanced());
                }
                break;
            };
            if in_double {
                match byte {
                    b'\\'
                        if position + 3 < bytes.len()
                            && bytes[position + 1] == b'x'
                            && bytes[position + 2].is_ascii_hexdigit()
                            && bytes[position + 3].is_ascii_hexdigit() =>
                    {
                        let digits = &line[position + 2..position + 4];
                        current.push(u8::from_str_radix(digits, 16).map_err(|_| unbalanced())?);
                        position += 3;
                    }
                    b'\\' if position + 1 < bytes.len() => {
                        position += 1;
                        current.push(match bytes[position] {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'b' => 0x08,
                            b'a' => 0x07,
                            other => other,
                        });
                    }
                    b'"' => {
                        if bytes
                            .get(position + 1)
                            .is_some_and(|next| !next.is_ascii_whitespace())
                        {
                            return Err(unbalanced());
                        }
                        position += 1;
                        break;
                    }
                    other => current.push(other),
                }
            } else if in_single {
                match byte {
                    b'\\' if bytes.get(position + 1) == Some(&b'\'') => {
                        position += 1;
                        current.push(b'\'');
                    }
                    b'\'' => {
                        if bytes
                            .get(position + 1)
                            .is_some_and(|next| !next.is_ascii_whitespace())
                        {
                            return Err(unbalanced());
                        }
                        position += 1;
                        break;
                    }
                    other => current.push(other),
                }
            } else {
                match byte {
                    byte if byte.is_ascii_whitespace() => break,
                    b'"' => in_double = true,
                    b'\'' => in_single = true,
                    other => current.push(other),
                }
            }
            position += 1;
        }
        args.push(current);
    }
}

/// Render a Redis map key (always a byte string) as a display string.
pub fn key_to_string(key: &Key) -> String {
    RedisBytes(key.as_bytes().to_vec()).display().into_owned()
}

/// The bytes of a string reply, `None` for anything else.
pub fn value_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Bytes(bytes) => Some(bytes.to_vec()),
        Value::String(text) => Some(text.as_bytes().to_vec()),
        Value::Integer(number) => Some(number.to_string().into_bytes()),
        Value::Double(number) => Some(number.to_string().into_bytes()),
        _ => None,
    }
}

/// Render a single Redis value as a display string, laid out as
/// `redis-cli` does for nested replies. `Null` becomes `None` (SQL NULL).
pub fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Integer(i) => Some(i.to_string()),
        Value::Double(d) => Some(d.to_string()),
        Value::Boolean(b) => Some(b.to_string()),
        Value::String(s) => Some(s.to_string()),
        Value::Bytes(b) => Some(RedisBytes(b.to_vec()).display().into_owned()),
        Value::Queued => Some("QUEUED".to_string()),
        Value::Array(_) | Value::Map(_) => Some(nested_text(value, 0)),
    }
}

/// `redis-cli`'s layout of a reply: numbered lines for arrays, nested
/// arrays indented under their number.
fn nested_text(value: &Value, indent: usize) -> String {
    let scalar = |value: &Value| match value {
        Value::Null => "(nil)".to_string(),
        Value::Array(items) if items.is_empty() => "(empty array)".to_string(),
        other => value_to_string(other).unwrap_or_default(),
    };
    let entries: Vec<(String, &Value)> = match value {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| (format!("{})", index + 1), item))
            .collect(),
        Value::Map(map) => map
            .iter()
            .map(|(key, value)| (format!("{}:", key_to_string(key)), value))
            .collect(),
        other => return scalar(other),
    };
    if entries.is_empty() {
        return "(empty array)".to_string();
    }
    let width = entries
        .iter()
        .map(|(label, _)| label.len())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (position, (label, item)) in entries.iter().enumerate() {
        let lead = if position == 0 { 0 } else { indent };
        let text = match item {
            Value::Array(items) if !items.is_empty() => nested_text(item, indent + width + 1),
            Value::Map(map) if !map.is_empty() => nested_text(item, indent + width + 1),
            other => scalar(other),
        };
        lines.push(format!("{:lead$}{label:>width$} {text}", ""));
    }
    lines.join("\n")
}

fn text_result(command: &str, columns: &[&str], rows: Vec<Vec<Option<String>>>) -> QueryResult {
    QueryResult {
        columns: columns.iter().map(|column| column.to_string()).collect(),
        column_types: vec![ColumnType::Text; columns.len()],
        rows,
        query_text: Some(command.to_string()),
        ..Default::default()
    }
}

/// The command name and, for container commands, the subcommand, upper
/// case.
fn command_words(command: &str) -> (String, String, Vec<String>) {
    let words: Vec<String> = tokenize(command)
        .unwrap_or_default()
        .into_iter()
        .map(|word| String::from_utf8_lossy(&word).to_ascii_uppercase())
        .collect();
    let name = words.first().cloned().unwrap_or_default();
    let subcommand = words.get(1).cloned().unwrap_or_default();
    (name, subcommand, words)
}

/// Shape an arbitrary Redis reply into a tabular `QueryResult` for the
/// console. Replies whose shape the command gives away read as tables
/// (`INFO`, `CLIENT LIST`, `SLOWLOG GET`, field/value and member/score
/// replies, `SCAN` pages). Otherwise scalars become a single `value` cell,
/// arrays one row per element and maps a `field`/`value` grid.
pub fn reply_to_query_result(command: &str, value: Value) -> QueryResult {
    let (name, subcommand, words) = command_words(command);
    let has_word = |word: &str| words.iter().skip(1).any(|candidate| candidate == word);
    match (name.as_str(), subcommand.as_str(), &value) {
        ("INFO", _, Value::String(_) | Value::Bytes(_)) => {
            return info_result(command, &value_to_string(&value).unwrap_or_default());
        }
        ("CLIENT", "LIST" | "INFO", Value::String(_) | Value::Bytes(_)) => {
            return client_list_result(command, &value_to_string(&value).unwrap_or_default());
        }
        ("SLOWLOG", "GET", Value::Array(_)) => return slowlog_result(command, &value),
        ("SCAN" | "SSCAN" | "HSCAN" | "ZSCAN", _, Value::Array(parts)) if parts.len() == 2 => {
            return scan_result(command, &name, parts, has_word("NOVALUES"));
        }
        ("XINFO", "GROUPS" | "CONSUMERS", Value::Array(_)) => {
            if let Some(result) = records_result(command, &value) {
                return result;
            }
        }
        ("XRANGE" | "XREVRANGE", _, Value::Array(_)) => {
            if let Some(result) = stream_result(command, &value) {
                return result;
            }
        }
        _ => {}
    }

    let pairs_reply = matches!(
        (name.as_str(), subcommand.as_str()),
        ("HGETALL", _)
            | ("CONFIG", "GET")
            | ("XINFO", "STREAM")
            | ("MEMORY", "STATS")
            | ("ACL", "GETUSER")
            | ("FT.INFO", _)
            | ("TS.INFO", _)
            | ("BF.INFO" | "CF.INFO" | "CMS.INFO" | "TOPK.INFO", _)
    ) || (name == "HRANDFIELD" && has_word("WITHVALUES"));
    let scores_reply = has_word("WITHSCORES")
        || matches!(
            name.as_str(),
            "ZPOPMIN" | "ZPOPMAX" | "BZPOPMIN" | "BZPOPMAX"
        );

    match value {
        Value::Array(items) if pairs_reply && items.len() % 2 == 0 && !items.is_empty() => {
            let rows = items
                .chunks_exact(2)
                .map(|pair| vec![value_to_string(&pair[0]), value_to_string(&pair[1])])
                .collect();
            text_result(command, &["field", "value"], rows)
        }
        Value::Array(items) if scores_reply && items.len() % 2 == 0 && !items.is_empty() => {
            let rows = items
                .chunks_exact(2)
                .map(|pair| vec![value_to_string(&pair[0]), value_to_string(&pair[1])])
                .collect();
            text_result(command, &["member", "score"], rows)
        }
        Value::Array(items) => {
            let rows = items
                .into_iter()
                .map(|item| vec![value_to_string(&item)])
                .collect::<Vec<_>>();
            text_result(command, &["value"], rows)
        }
        Value::Map(map) => {
            let rows = map
                .iter()
                .map(|(k, v)| vec![Some(key_to_string(k)), value_to_string(v)])
                .collect::<Vec<_>>();
            text_result(command, &["field", "value"], rows)
        }
        scalar => text_result(command, &["value"], vec![vec![value_to_string(&scalar)]]),
    }
}

/// `INFO`'s `# Section` headed `field:value` lines as rows.
fn info_result(command: &str, text: &str) -> QueryResult {
    let mut section = String::new();
    let mut rows = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('#') {
            section = name.trim().to_string();
        } else if let Some((field, value)) = line.split_once(':') {
            rows.push(vec![
                Some(section.clone()),
                Some(field.to_string()),
                Some(value.to_string()),
            ]);
        }
    }
    text_result(command, &["section", "field", "value"], rows)
}

/// The fields of `CLIENT LIST` a process list reads first, in the order
/// `Dialect::process_list_query` documents: id, user, database, state,
/// seconds and command. The rest follow in the server's order.
const CLIENT_LEADING_FIELDS: [&str; 6] = ["id", "user", "db", "flags", "idle", "cmd"];

/// `CLIENT LIST`'s lines of `field=value` pairs as rows.
fn client_list_result(command: &str, text: &str) -> QueryResult {
    let clients: Vec<Vec<(&str, &str)>> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.split_whitespace()
                .filter_map(|pair| pair.split_once('='))
                .collect()
        })
        .collect();
    let mut columns: Vec<&str> = CLIENT_LEADING_FIELDS.to_vec();
    for client in &clients {
        for (field, _) in client {
            if !columns.contains(field) {
                columns.push(field);
            }
        }
    }
    let rows = clients
        .iter()
        .map(|client| {
            columns
                .iter()
                .map(|column| {
                    client
                        .iter()
                        .find(|(field, _)| field == column)
                        .map(|(_, value)| value.to_string())
                })
                .collect()
        })
        .collect();
    text_result(command, &columns, rows)
}

/// `SLOWLOG GET`'s entries: id, start time, microseconds, the command and
/// the client that sent it.
fn slowlog_result(command: &str, value: &Value) -> QueryResult {
    let Value::Array(entries) = value else {
        return text_result(command, &["value"], Vec::new());
    };
    let rows = entries
        .iter()
        .filter_map(|entry| {
            let Value::Array(parts) = entry else {
                return None;
            };
            let cell = |index: usize| parts.get(index).and_then(value_to_string);
            let arguments = match parts.get(3) {
                Some(Value::Array(arguments)) => Some(
                    arguments
                        .iter()
                        .filter_map(value_bytes)
                        .map(|argument| blanco_core::quote_argument(&argument))
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            };
            let started = parts
                .get(1)
                .and_then(value_to_string)
                .and_then(|seconds| seconds.parse::<i64>().ok())
                .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
                .map(|time| time.to_rfc3339());
            Some(vec![cell(0), started, cell(2), arguments, cell(4), cell(5)])
        })
        .collect();
    text_result(
        command,
        &[
            "id",
            "started",
            "microseconds",
            "command",
            "client",
            "client_name",
        ],
        rows,
    )
}

/// A `SCAN` family page: the items, and the cursor to continue from on the
/// first row.
fn scan_result(command: &str, name: &str, parts: &[Value], no_values: bool) -> QueryResult {
    let cursor = value_to_string(&parts[0]);
    let items: &[Value] = match &parts[1] {
        Value::Array(items) => items,
        _ => &[],
    };
    let paired = matches!(name, "HSCAN" | "ZSCAN") && !no_values;
    let columns: &[&str] = match name {
        "HSCAN" if paired => &["next_cursor", "field", "value"],
        "ZSCAN" => &["next_cursor", "member", "score"],
        "HSCAN" => &["next_cursor", "field"],
        "SSCAN" => &["next_cursor", "member"],
        _ => &["next_cursor", "key"],
    };
    let mut rows: Vec<Vec<Option<String>>> = if paired {
        items
            .chunks_exact(2)
            .map(|pair| {
                vec![
                    Some(String::new()),
                    value_to_string(&pair[0]),
                    value_to_string(&pair[1]),
                ]
            })
            .collect()
    } else {
        items
            .iter()
            .map(|item| vec![Some(String::new()), value_to_string(item)])
            .collect()
    };
    match rows.first_mut() {
        Some(first) => first[0] = cursor,
        None => {
            let mut row = vec![None; columns.len()];
            row[0] = cursor;
            rows.push(row);
        }
    }
    text_result(command, columns, rows)
}

/// An array of flat `field value ...` records, as `XINFO GROUPS` gives, as
/// one row per record. `None` when the reply has another shape.
fn records_result(command: &str, value: &Value) -> Option<QueryResult> {
    let Value::Array(records) = value else {
        return None;
    };
    let mut columns: Vec<String> = Vec::new();
    let mut parsed = Vec::new();
    for record in records {
        let pairs: Vec<(String, Option<String>)> = match record {
            Value::Array(items) if items.len() % 2 == 0 => items
                .chunks_exact(2)
                .map(|pair| Some((value_to_string(&pair[0])?, value_to_string(&pair[1]))))
                .collect::<Option<_>>()?,
            Value::Map(map) => map
                .iter()
                .map(|(key, value)| (key_to_string(key), value_to_string(value)))
                .collect(),
            _ => return None,
        };
        for (field, _) in &pairs {
            if !columns.contains(field) {
                columns.push(field.clone());
            }
        }
        parsed.push(pairs);
    }
    let rows = parsed
        .iter()
        .map(|pairs| {
            columns
                .iter()
                .map(|column| {
                    pairs
                        .iter()
                        .find(|(field, _)| field == column)
                        .and_then(|(_, value)| value.clone())
                })
                .collect()
        })
        .collect();
    Some(QueryResult {
        column_types: vec![ColumnType::Text; columns.len()],
        columns,
        rows,
        query_text: Some(command.to_string()),
        ..Default::default()
    })
}

/// `XRANGE` entries as an id column and a column per field.
fn stream_result(command: &str, value: &Value) -> Option<QueryResult> {
    let Value::Array(entries) = value else {
        return None;
    };
    let mut columns = vec!["id".to_string()];
    let mut parsed = Vec::new();
    for entry in entries {
        let Value::Array(parts) = entry else {
            return None;
        };
        let id = value_to_string(parts.first()?)?;
        let fields: Vec<(String, Option<String>)> = match parts.get(1)? {
            Value::Array(items) => items
                .chunks_exact(2)
                .map(|pair| Some((value_to_string(&pair[0])?, value_to_string(&pair[1]))))
                .collect::<Option<_>>()?,
            Value::Map(map) => map
                .iter()
                .map(|(key, value)| (key_to_string(key), value_to_string(value)))
                .collect(),
            _ => return None,
        };
        for (field, _) in &fields {
            if !columns.contains(field) {
                columns.push(field.clone());
            }
        }
        parsed.push((id, fields));
    }
    let rows = parsed
        .into_iter()
        .map(|(id, fields)| {
            let mut row = vec![Some(id)];
            row.extend(columns.iter().skip(1).map(|column| {
                fields
                    .iter()
                    .find(|(field, _)| field == column)
                    .and_then(|(_, value)| value.clone())
            }));
            row
        })
        .collect();
    Some(QueryResult {
        column_types: vec![ColumnType::Text; columns.len()],
        columns,
        rows,
        query_text: Some(command.to_string()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        tokenize(line)
            .unwrap()
            .into_iter()
            .map(|word| String::from_utf8(word).unwrap())
            .collect()
    }

    #[test]
    fn tokenize_simple() {
        assert_eq!(words("GET foo"), vec!["GET", "foo"]);
        assert_eq!(words("  GET   foo  "), vec!["GET", "foo"]);
    }

    #[test]
    fn tokenize_quotes() {
        assert_eq!(
            words(r#"SET key "hello world""#),
            vec!["SET", "key", "hello world"]
        );
        assert_eq!(
            words("HSET h field 'a b'"),
            vec!["HSET", "h", "field", "a b"]
        );
        assert_eq!(words(r#"SET k 'it\'s'"#), vec!["SET", "k", "it's"]);
    }

    #[test]
    fn tokenize_reads_redis_cli_escapes() {
        assert_eq!(
            words(r#"SET k "a\nb\tc\"d\\e""#),
            vec!["SET", "k", "a\nb\tc\"d\\e"]
        );
        assert_eq!(
            tokenize(r#"SET k "\xff\x00A""#).unwrap()[2],
            vec![0xff, 0x00, b'A']
        );
        // Single quotes keep backslashes.
        assert_eq!(words(r"SET k '\n'"), vec!["SET", "k", "\\n"]);
    }

    #[test]
    fn tokenize_empty_quoted_arg() {
        assert_eq!(words(r#"SET k """#), vec!["SET", "k", ""]);
    }

    #[test]
    fn tokenize_unbalanced_errors() {
        assert!(tokenize(r#"SET k "open"#).is_err());
        assert!(tokenize(r#"SET k "closed"glued"#).is_err());
    }

    #[test]
    fn scalar_reply_single_cell() {
        let result = reply_to_query_result("GET k", Value::String("v".into()));
        assert_eq!(result.columns, vec!["value"]);
        assert_eq!(result.rows, vec![vec![Some("v".to_string())]]);
    }

    #[test]
    fn binary_reply_reads_as_hex() {
        let result = reply_to_query_result("GET k", Value::Bytes(vec![0xff, 0x01].into()));
        assert_eq!(result.rows, vec![vec![Some("0xff01".to_string())]]);
    }

    #[test]
    fn array_reply_one_row_each() {
        let value = Value::Array(vec![Value::String("a".into()), Value::String("b".into())]);
        let result = reply_to_query_result("LRANGE l 0 -1", value);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0], vec![Some("a".to_string())]);
    }

    #[test]
    fn nested_replies_read_like_redis_cli() {
        let value = Value::Array(vec![
            Value::String("a".into()),
            Value::Array(vec![Value::Integer(1), Value::Null]),
        ]);
        assert_eq!(
            value_to_string(&value).unwrap(),
            "1) a\n2) 1) 1\n   2) (nil)"
        );
    }

    #[test]
    fn field_value_replies_are_two_columns() {
        let value = Value::Array(vec![
            Value::String("name".into()),
            Value::String("Ada".into()),
            Value::String("age".into()),
            Value::String("36".into()),
        ]);
        let result = reply_to_query_result("hgetall user:1", value);
        assert_eq!(result.columns, vec!["field", "value"]);
        assert_eq!(
            result.rows[1],
            vec![Some("age".to_string()), Some("36".to_string())]
        );
    }

    #[test]
    fn scored_replies_are_member_and_score() {
        let value = Value::Array(vec![Value::String("a".into()), Value::String("1".into())]);
        let result = reply_to_query_result("ZRANGE z 0 -1 WITHSCORES", value);
        assert_eq!(result.columns, vec!["member", "score"]);
    }

    #[test]
    fn info_reads_as_sections() {
        let text = "# Server\r\nredis_version:7.4.0\r\n\r\n# Clients\r\nconnected_clients:3\r\n";
        let result = reply_to_query_result("INFO", Value::String(text.into()));
        assert_eq!(result.columns, vec!["section", "field", "value"]);
        assert_eq!(
            result.rows[1],
            vec![
                Some("Clients".to_string()),
                Some("connected_clients".to_string()),
                Some("3".to_string())
            ]
        );
    }

    #[test]
    fn client_list_leads_with_the_process_list_fields() {
        let text = "id=7 addr=127.0.0.1:5000 name=Blanco db=0 flags=N idle=4 cmd=client|list user=default\n";
        let result = reply_to_query_result("CLIENT LIST", Value::String(text.into()));
        assert_eq!(
            &result.columns[..6],
            &["id", "user", "db", "flags", "idle", "cmd"]
        );
        let session = blanco_core::ServerSession::from_row(&result.rows[0]).unwrap();
        assert_eq!(session.id, "7");
        assert_eq!(session.user.as_deref(), Some("default"));
        assert_eq!(session.query.as_deref(), Some("client|list"));
    }

    #[test]
    fn scan_pages_carry_their_cursor() {
        let value = Value::Array(vec![
            Value::String("17".into()),
            Value::Array(vec![Value::String("a".into()), Value::String("b".into())]),
        ]);
        let result = reply_to_query_result("SCAN 0", value);
        assert_eq!(result.columns, vec!["next_cursor", "key"]);
        assert_eq!(
            result.rows[0],
            vec![Some("17".to_string()), Some("a".to_string())]
        );
        assert_eq!(result.rows[1][0].as_deref(), Some(""));
    }
}
