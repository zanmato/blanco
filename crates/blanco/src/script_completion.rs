//! Completion provider for JavaScript script tabs.
//!
//! The injected `db` and `console` objects are the API a script tab has that
//! isn't plain JavaScript, and they are documented nowhere the editor can
//! reach, so they are what is worth completing: their members, and the fields
//! of what `db.query` and `db.transaction` return, also through a variable
//! holding one. `scripting::completion` tells what a `.` is made on.
//!
//! Everything else (user objects, JS builtins) is left alone, since offering
//! members of a value nothing is known about would be guessing.

use anyhow::Result;
use gpui::{App, Task, Window};
use gpui_component::input::{CompletionProvider, Rope, RopeExt};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    Documentation, MarkupContent, MarkupKind, Range, TextEdit,
};
use scripting::completion::{MemberTarget, ValueKind, member_target};

/// A member of one of the completable objects.
struct Member {
    name: &'static str,
    kind: CompletionItemKind,
    detail: &'static str,
    /// Looked up when the item is built, as the locale is chosen at startup.
    documentation_key: &'static str,
}

const DB_MEMBERS: &[Member] = &[
    Member {
        name: "query",
        kind: CompletionItemKind::METHOD,
        detail: "query(sql, params?) -> QueryResult",
        documentation_key: "completion.script.query",
    },
    Member {
        name: "execute",
        kind: CompletionItemKind::METHOD,
        detail: "execute(sql, params?) -> number",
        documentation_key: "completion.script.execute",
    },
    Member {
        name: "transaction",
        kind: CompletionItemKind::METHOD,
        detail: "transaction(statements) -> { rowsAffected, operationsExecuted }",
        documentation_key: "completion.script.transaction",
    },
    Member {
        name: "display",
        kind: CompletionItemKind::METHOD,
        detail: "display(value) -> void",
        documentation_key: "completion.script.display",
    },
];

const CONSOLE_MEMBERS: &[Member] = &[
    Member {
        name: "log",
        kind: CompletionItemKind::METHOD,
        detail: "log(...values) -> void",
        documentation_key: "completion.script.console_log",
    },
    Member {
        name: "warn",
        kind: CompletionItemKind::METHOD,
        detail: "warn(...values) -> void",
        documentation_key: "completion.script.console_warn",
    },
    Member {
        name: "error",
        kind: CompletionItemKind::METHOD,
        detail: "error(...values) -> void",
        documentation_key: "completion.script.console_error",
    },
];

const TRANSACTION_MEMBERS: &[Member] = &[
    Member {
        name: "rowsAffected",
        kind: CompletionItemKind::FIELD,
        detail: "number",
        documentation_key: "completion.script.transaction_rows_affected",
    },
    Member {
        name: "operationsExecuted",
        kind: CompletionItemKind::FIELD,
        detail: "number",
        documentation_key: "completion.script.operations_executed",
    },
];

const RESULT_MEMBERS: &[Member] = &[
    Member {
        name: "rows",
        kind: CompletionItemKind::FIELD,
        detail: "Array<{ [column: string]: string | null }>",
        documentation_key: "completion.script.rows",
    },
    Member {
        name: "columns",
        kind: CompletionItemKind::FIELD,
        detail: "Array<string>",
        documentation_key: "completion.script.columns",
    },
    Member {
        name: "rowsAffected",
        kind: CompletionItemKind::FIELD,
        detail: "number",
        documentation_key: "completion.script.rows_affected",
    },
    Member {
        name: "executionTimeMs",
        kind: CompletionItemKind::FIELD,
        detail: "number | null",
        documentation_key: "completion.script.execution_time_ms",
    },
];

fn member_takes_parameters(member: &Member) -> bool {
    matches!(member.name, "query" | "execute")
}

/// The set of members to offer at the cursor.
enum Candidates {
    Db,
    Console,
    QueryResult,
    TransactionResult,
    None,
}

impl From<ValueKind> for Candidates {
    fn from(kind: ValueKind) -> Self {
        match kind {
            ValueKind::Db => Candidates::Db,
            ValueKind::Console => Candidates::Console,
            ValueKind::QueryResult => Candidates::QueryResult,
            ValueKind::TransactionResult => Candidates::TransactionResult,
        }
    }
}

pub struct ScriptCompletionProvider {
    /// Bind parameters are a SQL notion; on key/value backends they fail at the
    /// driver, so the docs say so rather than letting a script find out at run
    /// time.
    supports_bind_parameters: bool,
    /// The backend of the tab, which decides the snippets offered. A snippet's
    /// own editor has none.
    database_type: Option<database::DatabaseType>,
}

impl ScriptCompletionProvider {
    pub fn new(db_type: database::DatabaseType) -> Self {
        Self {
            supports_bind_parameters: db_type.supports_sql(),
            database_type: Some(db_type),
        }
    }

    /// For snippets, which aren't bound to a connection. Documents the general
    /// API, bind parameters included, since the snippet may end up anywhere.
    pub fn for_snippet() -> Self {
        Self {
            supports_bind_parameters: true,
            database_type: None,
        }
    }
}

/// Strip a trailing balanced `(...)` or `[...]` group from `text`, returning
/// the remainder. Used to step back over a call's arguments when resolving what
/// a member access is being performed on.
fn strip_trailing_group(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let (open, close) = match bytes.last()? {
        b')' => (b'(', b')'),
        b']' => (b'[', b']'),
        _ => return None,
    };

    let mut depth = 0usize;
    for (index, byte) in bytes.iter().enumerate().rev() {
        if *byte == close {
            depth += 1;
        } else if *byte == open {
            depth -= 1;
            if depth == 0 {
                return Some(&text[..index]);
            }
        }
    }
    None
}

/// Decide what the `.` before the cursor is a member access on, for a script
/// oxc cannot parse even with the brackets before the cursor closed.
///
/// A small textual walk: it recognises `db.` and expressions that end in a
/// `db.query(...)` call, including chained indexing like
/// `db.query(sql).rows[0]` (which yields a row object, not a result, so it
/// completes nothing).
fn classify(before_dot: &str) -> Candidates {
    let trimmed = before_dot.trim_end();

    // `db.query(...)` (possibly with whitespace around the call) is the only
    // expression whose type is known.
    if let Some(head) = strip_trailing_group(trimmed) {
        let head = head.trim_end();
        if head.ends_with("db.query") && is_standalone_db(head, head.len() - "db.query".len()) {
            return Candidates::QueryResult;
        }
        return Candidates::None;
    }

    if trimmed.ends_with("db") && is_standalone_db(trimmed, trimmed.len() - 2) {
        return Candidates::Db;
    }

    Candidates::None
}

/// Guard against matching the `db` inside a longer identifier such as
/// `mydb.` or `a.db.`.
fn is_standalone_db(text: &str, db_start: usize) -> bool {
    match text[..db_start].chars().next_back() {
        None => true,
        Some(previous) => !(previous.is_alphanumeric() || previous == '_' || previous == '$'),
    }
}

/// From the buffer text and cursor byte offset, work out which members to
/// offer, the partial identifier under the cursor, and the byte offset its
/// replacement starts at. Kept rope-free so it can be unit-tested directly.
fn analyze(text: &str, offset: usize) -> (Candidates, &str, usize) {
    let offset = offset.min(text.len());
    let left = &text[..offset];

    let word_start = left
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
        .len();
    let current_word = &left[word_start..];

    let start = offset - current_word.len();
    let candidates = match member_target(text, offset) {
        MemberTarget::Value(kind) => kind.into(),
        MemberTarget::Unknown => Candidates::None,
        MemberTarget::Unparsed => match left[..word_start].strip_suffix('.') {
            Some(before_dot) => classify(before_dot),
            None => Candidates::None,
        },
    };
    (candidates, current_word, start)
}

fn matches_prefix(candidate: &str, needle: &str) -> bool {
    needle.is_empty() || candidate.starts_with(needle)
}

fn build_items(
    candidates: Candidates,
    current_word: &str,
    range: Range,
    supports_bind_parameters: bool,
) -> Vec<CompletionItem> {
    let members = match candidates {
        Candidates::Db => DB_MEMBERS,
        Candidates::Console => CONSOLE_MEMBERS,
        Candidates::QueryResult => RESULT_MEMBERS,
        Candidates::TransactionResult => TRANSACTION_MEMBERS,
        Candidates::None => return Vec::new(),
    };

    members
        .iter()
        .filter(|member| matches_prefix(member.name, current_word))
        .map(|member| {
            let mut documentation = t!(member.documentation_key).into_owned();
            if !supports_bind_parameters && member_takes_parameters(member) {
                documentation.push_str("\n\n");
                documentation.push_str(&t!("completion.script.no_bind_parameters"));
            }

            CompletionItem {
                label: member.name.to_string(),
                kind: Some(member.kind),
                detail: Some(member.detail.to_string()),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: documentation,
                })),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    range,
                    member.name.to_string(),
                ))),
                insert_text: Some(member.name.to_string()),
                ..Default::default()
            }
        })
        .collect()
}

impl CompletionProvider for ScriptCompletionProvider {
    fn completions(
        &self,
        rope: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let text = rope.slice(0..rope.len()).to_string();
        let (candidates, current_word, start) = analyze(&text, offset);
        let end = start + current_word.len();
        let range = Range::new(rope.offset_to_position(start), rope.offset_to_position(end));

        let snippets = crate::snippet_completion::SnippetTriggers::for_editor(
            app_database::EditorKind::Script,
            self.database_type,
            cx,
        );
        // A member after `.` is never a snippet.
        let mut items = if text[..start].ends_with('.') {
            Vec::new()
        } else {
            crate::snippet_completion::snippet_completions(&snippets, rope, offset)
        };
        items.extend(build_items(
            candidates,
            current_word,
            range,
            self.supports_bind_parameters,
        ));
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        // `.` opens the member list; identifier characters narrow it.
        // A deletion arrives as empty text and never opens the list.
        new_text == "."
            || (!new_text.is_empty() && new_text.chars().all(|c| c.is_alphanumeric() || c == '_'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::Position;

    #[test]
    fn a_word_after_a_wide_character_is_the_word_typed() {
        let text = "const unit = \"°C";
        let (_, word, start) = analyze(text, text.len());
        assert_eq!(word, "C");
        assert_eq!(&text[start..], "C");
    }

    /// The completion tables are written by hand, so they must name exactly
    /// the methods the engine installs on `db` and `console`.
    #[test]
    fn host_object_members_match_the_engine() {
        // Every object inherits these from Object.prototype.
        const INHERITED: &[&str] = &[
            "constructor",
            "__proto__",
            "toString",
            "toLocaleString",
            "valueOf",
            "hasOwnProperty",
            "isPrototypeOf",
            "propertyIsEnumerable",
            "__defineGetter__",
            "__defineSetter__",
            "__lookupGetter__",
            "__lookupSetter__",
        ];
        for (object, members) in [("db", DB_MEMBERS), ("console", CONSOLE_MEMBERS)] {
            let mut engine: Vec<String> = scripting::lint::host_object_members(object)
                .into_iter()
                .filter(|member| !INHERITED.contains(&member.as_str()))
                .collect();
            engine.sort();
            let mut table: Vec<&str> = members.iter().map(|member| member.name).collect();
            table.sort();
            assert_eq!(engine, table, "{object}");
        }
    }

    #[test]
    fn every_member_has_documentation() {
        let backend = crate::_rust_i18n_backend();
        for member in [
            DB_MEMBERS,
            CONSOLE_MEMBERS,
            RESULT_MEMBERS,
            TRANSACTION_MEMBERS,
        ]
        .into_iter()
        .flatten()
        {
            let key = member.documentation_key;
            assert!(backend.translate("en", key).is_some(), "missing {key}");
        }
    }

    fn labels(text: &str) -> Vec<String> {
        let (candidates, current_word, _start) = analyze(text, text.len());
        let range = Range::new(Position::new(0, 0), Position::new(0, 0));
        build_items(candidates, current_word, range, true)
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    #[test]
    fn db_offers_its_methods() {
        let items = labels("db.");
        assert_eq!(items, vec!["query", "execute", "transaction", "display"]);
    }

    #[test]
    fn db_prefix_filters_methods() {
        assert_eq!(labels("db.q"), vec!["query"]);
        assert_eq!(labels("const x = db.di"), vec!["display"]);
    }

    #[test]
    fn query_results_offer_their_fields() {
        let items = labels(r#"db.query("SELECT 1")."#);
        assert!(items.contains(&"rows".to_string()));
        assert!(items.contains(&"columns".to_string()));
        assert!(items.contains(&"rowsAffected".to_string()));
    }

    #[test]
    fn query_results_complete_through_a_stored_call() {
        let items = labels("const result = db.query(sql, [a, b]).ro");
        assert_eq!(items, vec!["rows", "rowsAffected"]);
    }

    #[test]
    fn row_access_offers_nothing() {
        // A row object's keys are the query's columns, which are not knowable
        // without running it.
        assert!(labels(r#"db.query("SELECT 1").rows[0]."#).is_empty());
    }

    #[test]
    fn unrelated_identifiers_are_not_completed() {
        assert!(labels("mydb.").is_empty());
        assert!(labels("other.db2.").is_empty());
        assert!(labels("const total = ").is_empty());
    }

    #[test]
    fn console_offers_its_methods() {
        assert_eq!(labels("console."), vec!["log", "warn", "error"]);
        assert_eq!(labels("if (ok) {\n  console.w"), vec!["warn"]);
    }

    #[test]
    fn variables_holding_results_offer_their_fields() {
        let script = "const result = db.query('SELECT 1');\nfor (const row of result.ro";
        assert_eq!(labels(script), vec!["rows", "rowsAffected"]);
        let script = "const outcome = db.transaction(['DELETE FROM t']);\noutcome.";
        assert_eq!(labels(script), vec!["rowsAffected", "operationsExecuted"]);
    }

    #[test]
    fn dots_in_comments_and_strings_offer_nothing() {
        assert!(labels("// db.").is_empty());
        assert!(labels("const text = 'db.").is_empty());
    }

    #[test]
    fn db_completes_after_punctuation_and_newlines() {
        assert!(!labels("if (db.").is_empty());
        assert!(!labels("const a = 1;\ndb.").is_empty());
    }

    #[test]
    fn replacement_starts_at_the_partial_identifier() {
        let text = "db.que";
        let (_candidates, current_word, start) = analyze(text, text.len());
        assert_eq!(current_word, "que");
        assert_eq!(start, text.len() - 3);
    }

    #[test]
    fn backends_without_bind_parameters_say_so() {
        let range = Range::new(Position::new(0, 0), Position::new(0, 0));
        let (candidates, current_word, _) = analyze("db.q", 4);
        let items = build_items(candidates, current_word, range, false);
        let documentation = match items[0].documentation.as_ref() {
            Some(Documentation::MarkupContent(markup)) => markup.value.clone(),
            other => panic!("unexpected documentation: {other:?}"),
        };
        assert!(documentation.contains("no bind parameters"));
    }
}
