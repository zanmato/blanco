//! The key inspector's reads and edits: a key's value read a page at a
//! time, so a hash with a million fields neither stalls the server nor the
//! app, and the edits made to it.

use anyhow::{Result, anyhow, bail};
use blanco_core::{
    KeyEdit, KeyValuePage, KeyValueResult, RedisBytes, RedisElement, RedisType, RedisValue,
    StreamEntry,
};
use fred::prelude::*;
use fred::types::{ClusterHash, CustomCommand};

use crate::command::{value_bytes, value_to_string};
use crate::connection::RedisConnection;
use crate::decode;

/// Elements read per page of a collection.
const PAGE_SIZE: u64 = 500;

/// Strings up to this size are read whole and decoded. Larger ones are read
/// in pages of [`STRING_PAGE_BYTES`] and shown as stored.
const STRING_WHOLE_LIMIT: u64 = 4 * 1024 * 1024;
const STRING_PAGE_BYTES: u64 = 1024 * 1024;

/// Removes the list element at an index only while it still holds the value
/// the inspector showed, by swapping in a marker no one else wrote and
/// removing that. Answers -1 when the element changed meanwhile.
const LIST_REMOVE_SCRIPT: &str = "\
if redis.call('LINDEX', KEYS[1], ARGV[1]) ~= ARGV[2] then return -1 end
redis.call('LSET', KEYS[1], ARGV[1], ARGV[3])
return redis.call('LREM', KEYS[1], 1, ARGV[3])";

/// Where a page starts, written into the opaque token the inspector hands
/// back.
enum PageStart {
    /// An index into a list or sorted set, or a byte offset into a string.
    Offset(u64),
    /// A `HSCAN` or `SSCAN` cursor.
    Cursor(String),
    /// The first stream id the page may hold.
    StreamId(String),
}

impl PageStart {
    fn token(&self) -> String {
        match self {
            PageStart::Offset(offset) => format!("offset:{offset}"),
            PageStart::Cursor(cursor) => format!("cursor:{cursor}"),
            PageStart::StreamId(id) => format!("id:{id}"),
        }
    }

    fn parse(token: &str) -> Result<Self> {
        let invalid = || anyhow!(t!("redis.invalid_page"));
        let (kind, value) = token.split_once(':').ok_or_else(invalid)?;
        Ok(match kind {
            "offset" => PageStart::Offset(value.parse().map_err(|_| invalid())?),
            "cursor" => PageStart::Cursor(value.to_string()),
            "id" => PageStart::StreamId(value.to_string()),
            _ => return Err(invalid()),
        })
    }
}

fn bytes_argument(bytes: &RedisBytes) -> Value {
    Value::Bytes(bytes.0.clone().into())
}

fn element_bytes(value: &Value) -> Vec<u8> {
    value_bytes(value).unwrap_or_default()
}

/// Field/value pairs of a reply, as a RESP2 flat array or a RESP3 map.
fn pairs(value: Value) -> Vec<(Vec<u8>, Vec<u8>)> {
    match value {
        Value::Map(map) => map
            .iter()
            .map(|(key, value)| (key.as_bytes().to_vec(), element_bytes(value)))
            .collect(),
        Value::Array(items) => items
            .chunks_exact(2)
            .map(|pair| (element_bytes(&pair[0]), element_bytes(&pair[1])))
            .collect(),
        _ => Vec::new(),
    }
}

/// The items of a `SCAN` family page and the cursor after it.
fn scan_page(reply: Value) -> (String, Value) {
    match reply {
        Value::Array(mut parts) if parts.len() == 2 => {
            let items = parts.pop().unwrap_or(Value::Null);
            let cursor = parts
                .pop()
                .as_ref()
                .and_then(value_to_string)
                .unwrap_or_else(|| "0".to_string());
            (cursor, items)
        }
        _ => ("0".to_string(), Value::Null),
    }
}

/// The id right after stream entry `id`, where the next page starts.
/// `XRANGE` takes an exclusive `(id` only from Redis 6.2.
fn next_stream_id(id: &str) -> Option<String> {
    let (milliseconds, sequence) = id.split_once('-')?;
    let milliseconds: u64 = milliseconds.parse().ok()?;
    let sequence: u64 = sequence.parse().ok()?;
    Some(match sequence.checked_add(1) {
        Some(sequence) => format!("{milliseconds}-{sequence}"),
        None => format!("{}-0", milliseconds.checked_add(1)?),
    })
}

impl RedisConnection {
    pub(crate) async fn catalog_command(&self, name: &str, args: Vec<Value>) -> Result<Value> {
        let command = CustomCommand::new(name.to_string(), ClusterHash::FirstKey, false);
        self.catalog
            .custom(command, args)
            .await
            .map_err(|error| anyhow!("{error}"))
    }

    async fn key_command(&self, name: &str, key: &str, args: Vec<Value>) -> Result<Value> {
        let mut all = Vec::with_capacity(args.len() + 1);
        all.push(Value::from(key));
        all.extend(args);
        self.catalog_command(name, all).await
    }

    /// A count the server answers with, `None` when the command fails or is
    /// unknown to it.
    async fn optional_count(&self, name: &str, key: &str, args: Vec<Value>) -> Option<u64> {
        match self.key_command(name, key, args).await {
            Ok(Value::Integer(count)) => u64::try_from(count).ok(),
            Ok(_) => None,
            Err(error) => {
                tracing::debug!("{name} {key} failed: {error:#}");
                None
            }
        }
    }

    pub(crate) async fn inspect(&self, key: &str) -> Result<KeyValueResult> {
        let type_name =
            value_to_string(&self.key_command("TYPE", key, Vec::new()).await?).unwrap_or_default();
        let key_type = RedisType::from_type_reply(&type_name);

        // TTL in seconds: -1 = no expiry, -2 = key missing; both map to None.
        let ttl = match self.key_command("TTL", key, Vec::new()).await? {
            Value::Integer(seconds) if seconds >= 0 => Some(seconds),
            _ => None,
        };
        let encoding = match key_type {
            RedisType::None => None,
            _ => self
                .catalog_command("OBJECT", vec!["ENCODING".into(), key.into()])
                .await
                .ok()
                .as_ref()
                .and_then(value_to_string),
        };
        let memory_bytes = match key_type {
            RedisType::None => None,
            _ => match self
                .catalog_command("MEMORY", vec!["USAGE".into(), key.into()])
                .await
            {
                Ok(Value::Integer(bytes)) => u64::try_from(bytes).ok(),
                _ => None,
            },
        };
        let length_command = match key_type {
            RedisType::String => Some("STRLEN"),
            RedisType::List => Some("LLEN"),
            RedisType::Set => Some("SCARD"),
            RedisType::Hash => Some("HLEN"),
            RedisType::ZSet => Some("ZCARD"),
            RedisType::Stream => Some("XLEN"),
            RedisType::Json | RedisType::Other | RedisType::None => None,
        };
        let length = match length_command {
            Some(command) => self.optional_count(command, key, Vec::new()).await,
            None => None,
        };

        let (value, next_page) = match key_type {
            RedisType::String if length.is_some_and(|length| length > STRING_WHOLE_LIMIT) => {
                let page = self.read_page(key, key_type, PageStart::Offset(0)).await?;
                (page.value, page.next_page)
            }
            RedisType::String => {
                let reply = self.key_command("GET", key, Vec::new()).await?;
                (
                    RedisValue::Str(decode::element(element_bytes(&reply))),
                    None,
                )
            }
            RedisType::Json => {
                let reply = self.key_command("JSON.GET", key, Vec::new()).await?;
                let text = value_to_string(&reply).unwrap_or_default();
                (RedisValue::Str(decode::element(text.into_bytes())), None)
            }
            RedisType::List | RedisType::ZSet => {
                let page = self.read_page(key, key_type, PageStart::Offset(0)).await?;
                (page.value, page.next_page)
            }
            RedisType::Set | RedisType::Hash => {
                let page = self
                    .read_page(key, key_type, PageStart::Cursor("0".to_string()))
                    .await?;
                (page.value, page.next_page)
            }
            RedisType::Stream => {
                let page = self
                    .read_page(key, key_type, PageStart::StreamId("-".to_string()))
                    .await?;
                (page.value, page.next_page)
            }
            RedisType::Other | RedisType::None => (RedisValue::None, None),
        };

        Ok(KeyValueResult {
            key: key.to_string(),
            key_type,
            type_name,
            ttl,
            value,
            length,
            next_page,
            encoding,
            memory_bytes,
        })
    }

    pub(crate) async fn page(
        &self,
        key: &str,
        key_type: RedisType,
        token: &str,
    ) -> Result<KeyValuePage> {
        self.read_page(key, key_type, PageStart::parse(token)?)
            .await
    }

    async fn read_page(
        &self,
        key: &str,
        key_type: RedisType,
        start: PageStart,
    ) -> Result<KeyValuePage> {
        let page = PAGE_SIZE as i64;
        match (key_type, start) {
            (RedisType::String, PageStart::Offset(offset)) => {
                let end = offset + STRING_PAGE_BYTES - 1;
                let reply = self
                    .key_command(
                        "GETRANGE",
                        key,
                        vec![(offset as i64).into(), (end as i64).into()],
                    )
                    .await?;
                let bytes = element_bytes(&reply);
                let next = (bytes.len() as u64 == STRING_PAGE_BYTES)
                    .then(|| PageStart::Offset(end + 1).token());
                Ok(KeyValuePage {
                    value: RedisValue::Str(RedisElement::plain(RedisBytes(bytes))),
                    next_page: next,
                })
            }
            (RedisType::List, PageStart::Offset(offset)) => {
                let start = offset as i64;
                let reply = self
                    .key_command("LRANGE", key, vec![start.into(), (start + page - 1).into()])
                    .await?;
                let items: Vec<RedisElement> = match reply {
                    Value::Array(items) => items
                        .iter()
                        .map(|item| decode::element(element_bytes(item)))
                        .collect(),
                    _ => Vec::new(),
                };
                let next = (items.len() as u64 == PAGE_SIZE)
                    .then(|| PageStart::Offset(offset + PAGE_SIZE).token());
                Ok(KeyValuePage {
                    value: RedisValue::List(items),
                    next_page: next,
                })
            }
            (RedisType::ZSet, PageStart::Offset(offset)) => {
                let start = offset as i64;
                let reply = self
                    .key_command(
                        "ZRANGE",
                        key,
                        vec![start.into(), (start + page - 1).into(), "WITHSCORES".into()],
                    )
                    .await?;
                let members: Vec<(RedisElement, f64)> = match reply {
                    // RESP3 answers each member as a [member, score] pair.
                    Value::Array(items)
                        if items
                            .first()
                            .is_some_and(|item| matches!(item, Value::Array(_))) =>
                    {
                        items
                            .into_iter()
                            .filter_map(|item| match item {
                                Value::Array(pair) if pair.len() == 2 => Some((
                                    decode::element(element_bytes(&pair[0])),
                                    value_to_string(&pair[1])?.parse().ok()?,
                                )),
                                _ => None,
                            })
                            .collect()
                    }
                    other => pairs(other)
                        .into_iter()
                        .map(|(member, score)| {
                            let score = String::from_utf8_lossy(&score).parse().unwrap_or(0.0);
                            (decode::element(member), score)
                        })
                        .collect(),
                };
                let next = (members.len() as u64 == PAGE_SIZE)
                    .then(|| PageStart::Offset(offset + PAGE_SIZE).token());
                Ok(KeyValuePage {
                    value: RedisValue::ZSet(members),
                    next_page: next,
                })
            }
            (RedisType::Hash, PageStart::Cursor(cursor)) => {
                let reply = self
                    .key_command(
                        "HSCAN",
                        key,
                        vec![cursor.into(), "COUNT".into(), page.into()],
                    )
                    .await?;
                let (cursor, items) = scan_page(reply);
                let fields = pairs(items)
                    .into_iter()
                    .map(|(field, value)| {
                        (
                            RedisElement::plain(RedisBytes(field)),
                            decode::element(value),
                        )
                    })
                    .collect();
                Ok(KeyValuePage {
                    value: RedisValue::Hash(fields),
                    next_page: (cursor != "0").then(|| PageStart::Cursor(cursor).token()),
                })
            }
            (RedisType::Set, PageStart::Cursor(cursor)) => {
                let reply = self
                    .key_command(
                        "SSCAN",
                        key,
                        vec![cursor.into(), "COUNT".into(), page.into()],
                    )
                    .await?;
                let (cursor, items) = scan_page(reply);
                let members = match items {
                    Value::Array(items) => items
                        .iter()
                        .map(|item| decode::element(element_bytes(item)))
                        .collect(),
                    _ => Vec::new(),
                };
                Ok(KeyValuePage {
                    value: RedisValue::Set(members),
                    next_page: (cursor != "0").then(|| PageStart::Cursor(cursor).token()),
                })
            }
            (RedisType::Stream, PageStart::StreamId(start)) => {
                let reply = self
                    .key_command(
                        "XRANGE",
                        key,
                        vec![start.into(), "+".into(), "COUNT".into(), page.into()],
                    )
                    .await?;
                let entries = parse_stream_entries(reply);
                let next = if entries.len() as u64 == PAGE_SIZE {
                    entries
                        .last()
                        .and_then(|entry| next_stream_id(&entry.id))
                        .map(|id| PageStart::StreamId(id).token())
                } else {
                    None
                };
                Ok(KeyValuePage {
                    value: RedisValue::Stream(entries),
                    next_page: next,
                })
            }
            _ => bail!(t!("redis.invalid_page")),
        }
    }

    pub(crate) async fn edit(&self, key: &str, edit: &KeyEdit) -> Result<()> {
        let bytes = bytes_argument;
        match edit {
            KeyEdit::SetString { value, only_new } => {
                let condition = if *only_new { "NX" } else { "KEEPTTL" };
                let reply = self
                    .key_command("SET", key, vec![bytes(value), condition.into()])
                    .await?;
                if *only_new && reply == Value::Null {
                    bail!(t!("redis.key_exists", key = key));
                }
            }
            KeyEdit::SetJson { value } => {
                self.key_command("JSON.SET", key, vec!["$".into(), value.as_str().into()])
                    .await?;
            }
            KeyEdit::HashSet { field, value } => {
                self.key_command("HSET", key, vec![bytes(field), bytes(value)])
                    .await?;
            }
            KeyEdit::HashReplace {
                old_field,
                field,
                value,
            } if old_field == field => {
                self.key_command("HSET", key, vec![bytes(field), bytes(value)])
                    .await?;
            }
            KeyEdit::HashReplace {
                old_field,
                field,
                value,
            } => {
                self.transaction(
                    key,
                    vec![
                        ("HDEL", vec![bytes(old_field)]),
                        ("HSET", vec![bytes(field), bytes(value)]),
                    ],
                )
                .await?;
            }
            KeyEdit::HashDelete { field } => {
                self.key_command("HDEL", key, vec![bytes(field)]).await?;
            }
            KeyEdit::ListSet { index, value } => {
                self.key_command("LSET", key, vec![(*index).into(), bytes(value)])
                    .await?;
            }
            KeyEdit::ListPush { value, head } => {
                let command = if *head { "LPUSH" } else { "RPUSH" };
                self.key_command(command, key, vec![bytes(value)]).await?;
            }
            KeyEdit::ListRemove { index, value } => {
                let marker = format!(
                    "__blanco_removed_{}_{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|elapsed| elapsed.as_nanos())
                        .unwrap_or_default()
                );
                let reply = self
                    .catalog_command(
                        "EVAL",
                        vec![
                            LIST_REMOVE_SCRIPT.into(),
                            1.into(),
                            key.into(),
                            (*index).into(),
                            bytes(value),
                            marker.as_str().into(),
                        ],
                    )
                    .await?;
                if reply == Value::Integer(-1) {
                    bail!(t!("redis.list_element_changed"));
                }
            }
            KeyEdit::SetAdd { member } => {
                self.key_command("SADD", key, vec![bytes(member)]).await?;
            }
            KeyEdit::SetReplace { old, member } if old == member => {}
            KeyEdit::SetReplace { old, member } => {
                self.transaction(
                    key,
                    vec![("SREM", vec![bytes(old)]), ("SADD", vec![bytes(member)])],
                )
                .await?;
            }
            KeyEdit::SetRemove { member } => {
                self.key_command("SREM", key, vec![bytes(member)]).await?;
            }
            KeyEdit::ZSetAdd { member, score } => {
                self.key_command("ZADD", key, vec![(*score).into(), bytes(member)])
                    .await?;
            }
            KeyEdit::ZSetReplace { old, member, score } => {
                self.transaction(
                    key,
                    vec![
                        ("ZREM", vec![bytes(old)]),
                        ("ZADD", vec![(*score).into(), bytes(member)]),
                    ],
                )
                .await?;
            }
            KeyEdit::ZSetRemove { member } => {
                self.key_command("ZREM", key, vec![bytes(member)]).await?;
            }
            KeyEdit::StreamAdd { fields } => {
                let mut args = vec![Value::from("*")];
                for (field, value) in fields {
                    args.push(bytes(field));
                    args.push(bytes(value));
                }
                self.key_command("XADD", key, args).await?;
            }
            KeyEdit::StreamDelete { id } => {
                self.key_command("XDEL", key, vec![id.as_str().into()])
                    .await?;
            }
            KeyEdit::Rename { new_key } => {
                let reply = self
                    .key_command("RENAMENX", key, vec![new_key.as_str().into()])
                    .await?;
                if reply == Value::Integer(0) {
                    bail!(t!("redis.key_exists", key = new_key));
                }
            }
            KeyEdit::Delete => {
                // UNLINK frees the memory in the background, which matters
                // for a large key. Servers before 4.0 only have DEL.
                if let Err(error) = self.key_command("UNLINK", key, Vec::new()).await {
                    tracing::debug!("UNLINK failed, falling back to DEL: {error:#}");
                    self.key_command("DEL", key, Vec::new()).await?;
                }
            }
        }
        Ok(())
    }

    /// Run commands on `key` as one `MULTI`/`EXEC`, so an edit that removes
    /// and adds happens whole or not at all.
    async fn transaction(&self, key: &str, commands: Vec<(&str, Vec<Value>)>) -> Result<()> {
        let transaction = self.catalog.multi();
        for (name, args) in commands {
            let mut all = Vec::with_capacity(args.len() + 1);
            all.push(Value::from(key));
            all.extend(args);
            let command = CustomCommand::new(name.to_string(), ClusterHash::FirstKey, false);
            let _queued: Value = transaction
                .custom(command, all)
                .await
                .map_err(|error| anyhow!("{error}"))?;
        }
        transaction
            .exec::<Value>(true)
            .await
            .map_err(|error| anyhow!("{error}"))?;
        Ok(())
    }
}

/// Parse an `XRANGE` reply: an array of `[id, [f1, v1, f2, v2, ...]]` entries.
fn parse_stream_entries(value: Value) -> Vec<StreamEntry> {
    let Value::Array(entries) = value else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|entry| {
            let Value::Array(parts) = entry else {
                return None;
            };
            let mut parts = parts.into_iter();
            let id = value_to_string(&parts.next()?).unwrap_or_default();
            let fields = parts
                .next()
                .map(pairs)
                .unwrap_or_default()
                .into_iter()
                .map(|(field, value)| {
                    (
                        RedisElement::plain(RedisBytes(field)),
                        decode::element(value),
                    )
                })
                .collect();
            Some(StreamEntry { id, fields })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_tokens_round_trip() {
        for start in [
            PageStart::Offset(500),
            PageStart::Cursor("1234".to_string()),
            PageStart::StreamId("1700000000000-3".to_string()),
        ] {
            assert_eq!(
                PageStart::parse(&start.token()).unwrap().token(),
                start.token()
            );
        }
        assert!(PageStart::parse("nonsense").is_err());
    }

    #[test]
    fn the_next_stream_page_starts_after_the_last_id() {
        assert_eq!(next_stream_id("5-0").as_deref(), Some("5-1"));
        assert_eq!(
            next_stream_id(&format!("5-{}", u64::MAX)).as_deref(),
            Some("6-0")
        );
        assert_eq!(next_stream_id("garbage"), None);
    }
}
