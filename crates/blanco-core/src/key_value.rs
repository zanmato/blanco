//! Keys of a key/value store (Redis): their values, the pages a large value
//! is read in, and the edits the key inspector makes to them.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::binary;

/// The Redis type of a key, as reported by the `TYPE` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisType {
    String,
    List,
    Set,
    Hash,
    ZSet,
    Stream,
    /// A RedisJSON document (`ReJSON-RL`).
    Json,
    /// A type of a module Blanco has no view for, named in
    /// [`KeyValueResult::type_name`].
    Other,
    None,
}

impl RedisType {
    pub fn as_str(&self) -> &'static str {
        match self {
            RedisType::String => "string",
            RedisType::List => "list",
            RedisType::Set => "set",
            RedisType::Hash => "hash",
            RedisType::ZSet => "zset",
            RedisType::Stream => "stream",
            RedisType::Json => "json",
            RedisType::Other => "other",
            RedisType::None => "none",
        }
    }

    pub fn from_type_reply(reply: &str) -> Self {
        match reply {
            "string" => RedisType::String,
            "list" => RedisType::List,
            "set" => RedisType::Set,
            "hash" => RedisType::Hash,
            "zset" => RedisType::ZSet,
            "stream" => RedisType::Stream,
            "ReJSON-RL" => RedisType::Json,
            "none" | "" => RedisType::None,
            _ => RedisType::Other,
        }
    }

    /// Whether the inspector reads this type in pages.
    pub fn is_collection(&self) -> bool {
        matches!(
            self,
            RedisType::List
                | RedisType::Set
                | RedisType::Hash
                | RedisType::ZSet
                | RedisType::Stream
        )
    }
}

/// The bytes of a Redis string, field or member. Redis values are binary
/// safe, so text is only how bytes that happen to be UTF-8 are shown.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct RedisBytes(pub Vec<u8>);

impl RedisBytes {
    pub fn as_text(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    pub fn is_binary(&self) -> bool {
        self.as_text().is_none()
    }

    /// The text, or for bytes that are not UTF-8 the `0x` hex that binary
    /// cells of the result grid use.
    pub fn display(&self) -> Cow<'_, str> {
        match self.as_text() {
            Some(text) => Cow::Borrowed(text),
            None => Cow::Owned(binary::encode(&self.0)),
        }
    }

    /// The bytes for `text` typed over a value [`RedisBytes::display`]
    /// showed: hex notation again where the value was binary, so editing
    /// keeps it binary. `None` for binary text that is not hex.
    pub fn from_edited(text: &str, binary: bool) -> Option<Self> {
        if binary {
            binary::decode_lenient(text).map(Self)
        } else {
            Some(Self(text.as_bytes().to_vec()))
        }
    }

    /// The bytes quoted as `redis-cli` reads them, for a command shown to
    /// the user.
    pub fn quoted(&self) -> String {
        quote_argument(&self.0)
    }
}

impl From<&str> for RedisBytes {
    fn from(text: &str) -> Self {
        Self(text.as_bytes().to_vec())
    }
}

impl From<String> for RedisBytes {
    fn from(text: String) -> Self {
        Self(text.into_bytes())
    }
}

/// `bytes` as one `redis-cli` argument: bare when that reads back the same,
/// else double quoted with the escapes `redis-cli` understands.
pub fn quote_argument(bytes: &[u8]) -> String {
    let bare = !bytes.is_empty()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\'' | b'\\'));
    if bare {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut quoted = String::with_capacity(bytes.len() + 2);
    quoted.push('"');
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            for character in text.chars() {
                match character {
                    '"' => quoted.push_str("\\\""),
                    '\\' => quoted.push_str("\\\\"),
                    '\n' => quoted.push_str("\\n"),
                    '\r' => quoted.push_str("\\r"),
                    '\t' => quoted.push_str("\\t"),
                    character if character.is_control() => {
                        let mut buffer = [0; 4];
                        for byte in character.encode_utf8(&mut buffer).bytes() {
                            write!(quoted, "\\x{byte:02x}").ok();
                        }
                    }
                    character => quoted.push(character),
                }
            }
        }
        Err(_) => {
            for byte in bytes {
                match byte {
                    b'"' => quoted.push_str("\\\""),
                    b'\\' => quoted.push_str("\\\\"),
                    byte if byte.is_ascii_graphic() || *byte == b' ' => {
                        quoted.push(char::from(*byte))
                    }
                    byte => {
                        write!(quoted, "\\x{byte:02x}").ok();
                    }
                }
            }
        }
    }
    quoted.push('"');
    quoted
}

/// What a value turned out to hold once unpacked or decoded.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedValue {
    /// The layers found, outermost first (`gzip`, `JSON`).
    pub formats: Vec<&'static str>,
    pub text: String,
}

impl DecodedValue {
    pub fn label(&self) -> String {
        self.formats.join(" › ")
    }

    /// Whether the decoded text is the stored text with its JSON laid out,
    /// which can be edited and stored back as JSON.
    pub fn is_json_only(&self) -> bool {
        self.formats == ["JSON"]
    }
}

/// One string, field, member or value of a key, with what it decodes to.
#[derive(Debug, Clone, PartialEq)]
pub struct RedisElement {
    pub bytes: RedisBytes,
    pub decoded: Option<DecodedValue>,
}

impl RedisElement {
    pub fn plain(bytes: impl Into<RedisBytes>) -> Self {
        Self {
            bytes: bytes.into(),
            decoded: None,
        }
    }

    /// What the inspector shows: the decoded text where there is one.
    pub fn shown(&self) -> Cow<'_, str> {
        match &self.decoded {
            Some(decoded) => Cow::Borrowed(decoded.text.as_str()),
            None => self.bytes.display(),
        }
    }
}

/// One entry of a stream.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamEntry {
    pub id: String,
    pub fields: Vec<(RedisElement, RedisElement)>,
}

/// The value of a key, or the part of it read so far, shaped per its type.
#[derive(Debug, Clone, PartialEq)]
pub enum RedisValue {
    Str(RedisElement),
    List(Vec<RedisElement>),
    Hash(Vec<(RedisElement, RedisElement)>),
    Set(Vec<RedisElement>),
    /// Members with their scores, lowest score first.
    ZSet(Vec<(RedisElement, f64)>),
    Stream(Vec<StreamEntry>),
    /// The key does not exist, or holds a type Blanco cannot read.
    None,
}

impl RedisValue {
    /// Elements read: members, fields or entries, and 1 for a string.
    pub fn len(&self) -> usize {
        match self {
            RedisValue::Str(_) => 1,
            RedisValue::List(items) | RedisValue::Set(items) => items.len(),
            RedisValue::Hash(pairs) => pairs.len(),
            RedisValue::ZSet(members) => members.len(),
            RedisValue::Stream(entries) => entries.len(),
            RedisValue::None => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Add the next page of the same key to what was read before. A page of
    /// another shape replaces the value, which only happens when the key was
    /// replaced in between.
    pub fn append(&mut self, page: RedisValue) {
        match (self, page) {
            (RedisValue::List(items), RedisValue::List(more))
            | (RedisValue::Set(items), RedisValue::Set(more)) => items.extend(more),
            (RedisValue::Hash(pairs), RedisValue::Hash(more)) => pairs.extend(more),
            (RedisValue::ZSet(members), RedisValue::ZSet(more)) => members.extend(more),
            (RedisValue::Stream(entries), RedisValue::Stream(more)) => entries.extend(more),
            (this, page) => *this = page,
        }
    }
}

/// Inspection result for a single Redis key: its name, type, TTL and the
/// first page of its value. The TTL is in seconds; `None` means the key has
/// no expiry (-1) or does not exist (-2).
#[derive(Debug, Clone, PartialEq)]
pub struct KeyValueResult {
    pub key: String,
    pub key_type: RedisType,
    /// The server's name for the type, which for module types is the only
    /// name there is (`TSDB-TYPE`, `MBbloom--`).
    pub type_name: String,
    pub ttl: Option<i64>,
    pub value: RedisValue,
    /// Elements of a collection, or bytes of a string, the key holds.
    pub length: Option<u64>,
    /// Where the next page of the value starts, `None` once all of it is
    /// read. Opaque: hand it back to `Connection::read_key_page`.
    pub next_page: Option<String>,
    /// The internal encoding (`OBJECT ENCODING`: `listpack`, `hashtable`).
    pub encoding: Option<String>,
    /// Memory the key takes on the server (`MEMORY USAGE`).
    pub memory_bytes: Option<u64>,
}

/// One more page of a key's value.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyValuePage {
    pub value: RedisValue,
    pub next_page: Option<String>,
}

/// One page of keys from a key/value store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyListing {
    pub keys: Vec<String>,
    /// More keys match than `keys` holds.
    pub truncated: bool,
}

/// A change the key inspector makes to one key.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyEdit {
    /// Replace a string's value, keeping its TTL. With `only_new` the key
    /// must not exist yet.
    SetString {
        value: RedisBytes,
        only_new: bool,
    },
    /// Replace a RedisJSON document.
    SetJson {
        value: String,
    },
    HashSet {
        field: RedisBytes,
        value: RedisBytes,
    },
    /// Give a hash field another name and value at once.
    HashReplace {
        old_field: RedisBytes,
        field: RedisBytes,
        value: RedisBytes,
    },
    HashDelete {
        field: RedisBytes,
    },
    ListSet {
        index: i64,
        value: RedisBytes,
    },
    ListPush {
        value: RedisBytes,
        head: bool,
    },
    /// Remove the element at `index`, which holds `value` when the list was
    /// read. Refused when it no longer does, so a list another client
    /// changed meanwhile loses nothing it should not.
    ListRemove {
        index: i64,
        value: RedisBytes,
    },
    SetAdd {
        member: RedisBytes,
    },
    SetReplace {
        old: RedisBytes,
        member: RedisBytes,
    },
    SetRemove {
        member: RedisBytes,
    },
    ZSetAdd {
        member: RedisBytes,
        score: f64,
    },
    ZSetReplace {
        old: RedisBytes,
        member: RedisBytes,
        score: f64,
    },
    ZSetRemove {
        member: RedisBytes,
    },
    StreamAdd {
        fields: Vec<(RedisBytes, RedisBytes)>,
    },
    StreamDelete {
        id: String,
    },
    /// Rename the key, refused when `new_key` exists.
    Rename {
        new_key: String,
    },
    Delete,
}

impl KeyEdit {
    /// The commands the edit sends, in `redis-cli` syntax, for the write
    /// guard and for a confirmation to show.
    pub fn command_text(&self, key: &str) -> String {
        let key = quote_argument(key.as_bytes());
        let score = |score: &f64| score.to_string();
        match self {
            KeyEdit::SetString { value, only_new } => format!(
                "SET {key} {} {}",
                value.quoted(),
                if *only_new { "NX" } else { "KEEPTTL" }
            ),
            KeyEdit::SetJson { value } => {
                format!("JSON.SET {key} $ {}", quote_argument(value.as_bytes()))
            }
            KeyEdit::HashSet { field, value } => {
                format!("HSET {key} {} {}", field.quoted(), value.quoted())
            }
            KeyEdit::HashReplace {
                old_field,
                field,
                value,
            } => format!(
                "HDEL {key} {}\nHSET {key} {} {}",
                old_field.quoted(),
                field.quoted(),
                value.quoted()
            ),
            KeyEdit::HashDelete { field } => format!("HDEL {key} {}", field.quoted()),
            KeyEdit::ListSet { index, value } => format!("LSET {key} {index} {}", value.quoted()),
            KeyEdit::ListPush { value, head } => format!(
                "{} {key} {}",
                if *head { "LPUSH" } else { "RPUSH" },
                value.quoted()
            ),
            KeyEdit::ListRemove { index, .. } => {
                format!("LSET {key} {index} <marker>\nLREM {key} 1 <marker>")
            }
            KeyEdit::SetAdd { member } => format!("SADD {key} {}", member.quoted()),
            KeyEdit::SetReplace { old, member } => format!(
                "SREM {key} {}\nSADD {key} {}",
                old.quoted(),
                member.quoted()
            ),
            KeyEdit::SetRemove { member } => format!("SREM {key} {}", member.quoted()),
            KeyEdit::ZSetAdd {
                member,
                score: value,
            } => {
                format!("ZADD {key} {} {}", score(value), member.quoted())
            }
            KeyEdit::ZSetReplace {
                old,
                member,
                score: value,
            } => format!(
                "ZREM {key} {}\nZADD {key} {} {}",
                old.quoted(),
                score(value),
                member.quoted()
            ),
            KeyEdit::ZSetRemove { member } => format!("ZREM {key} {}", member.quoted()),
            KeyEdit::StreamAdd { fields } => {
                let mut command = format!("XADD {key} *");
                for (field, value) in fields {
                    write!(command, " {} {}", field.quoted(), value.quoted()).ok();
                }
                command
            }
            KeyEdit::StreamDelete { id } => format!("XDEL {key} {id}"),
            KeyEdit::Rename { new_key } => {
                format!("RENAMENX {key} {}", quote_argument(new_key.as_bytes()))
            }
            KeyEdit::Delete => format!("UNLINK {key}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_quote_only_where_needed() {
        assert_eq!(quote_argument(b"user:1"), "user:1");
        assert_eq!(quote_argument(b""), "\"\"");
        assert_eq!(quote_argument(b"a b"), "\"a b\"");
        assert_eq!(quote_argument(b"say \"hi\"\n"), "\"say \\\"hi\\\"\\n\"");
        assert_eq!(quote_argument(&[0xff, b'a', 0x00]), "\"\\xffa\\x00\"");
    }

    #[test]
    fn binary_bytes_show_and_edit_as_hex() {
        let bytes = RedisBytes(vec![0xde, 0xad, 0xbe, 0xef]);
        assert!(bytes.is_binary());
        assert_eq!(bytes.display(), "0xdeadbeef");
        assert_eq!(RedisBytes::from_edited("0xdeadbeef", true), Some(bytes));
        assert_eq!(RedisBytes::from_edited("not hex", true), None);
        assert_eq!(
            RedisBytes::from_edited("0x12", false),
            Some(RedisBytes::from("0x12"))
        );
    }

    #[test]
    fn pages_append_to_the_value() {
        let mut value = RedisValue::List(vec![RedisElement::plain("a")]);
        value.append(RedisValue::List(vec![RedisElement::plain("b")]));
        assert_eq!(value.len(), 2);
        value.append(RedisValue::Set(vec![RedisElement::plain("c")]));
        assert_eq!(value, RedisValue::Set(vec![RedisElement::plain("c")]));
    }

    #[test]
    fn edits_read_as_the_commands_they_send() {
        assert_eq!(
            KeyEdit::HashSet {
                field: "name".into(),
                value: "Ada Lovelace".into()
            }
            .command_text("user:1"),
            "HSET user:1 name \"Ada Lovelace\""
        );
        assert_eq!(
            KeyEdit::Rename {
                new_key: "new key".into()
            }
            .command_text("old"),
            "RENAMENX old \"new key\""
        );
    }
}
