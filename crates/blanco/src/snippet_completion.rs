//! Snippets offered in completion by their trigger word. The snippets panel
//! keeps [`SnippetTriggers`] current, and the SQL and script completion
//! providers add the snippets whose trigger starts with the word being typed.

use std::sync::Arc;

use app_database::{EditorKind, SnippetData};
use database::DatabaseType;
use gpui::{App, Global};
use gpui_component::input::{Rope, RopeExt};
use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, Documentation, InsertTextFormat,
    MarkupContent, MarkupKind, Range, TextEdit,
};

/// The saved snippets that have a trigger word.
#[derive(Default)]
pub struct SnippetTriggers(Arc<Vec<SnippetData>>);

impl Global for SnippetTriggers {}

impl SnippetTriggers {
    /// Replace the catalog with the triggered snippets among `snippets`.
    pub fn set(snippets: &[SnippetData], cx: &mut App) {
        let triggered = snippets
            .iter()
            .filter(|snippet| !snippet.is_group && snippet.trigger.is_some())
            .cloned()
            .collect();
        cx.set_global(Self(Arc::new(triggered)));
    }

    /// Every snippet with a trigger.
    pub fn all(cx: &App) -> Vec<SnippetData> {
        cx.try_global::<Self>()
            .map(|triggers| triggers.0.as_ref().clone())
            .unwrap_or_default()
    }

    /// The triggered snippets meant for editors of `kind` on `database_type`.
    /// An editor bound to no connection, as a snippet's own, gets them all.
    pub fn for_editor(
        kind: EditorKind,
        database_type: Option<DatabaseType>,
        cx: &App,
    ) -> Vec<SnippetData> {
        cx.try_global::<Self>()
            .map(|triggers| {
                triggers
                    .0
                    .iter()
                    .filter(|snippet| snippet.kind == kind && offered_in(snippet, database_type))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Whether `snippet`'s trigger works on `database_type`: it names no types,
/// or that one.
pub fn offered_in(snippet: &SnippetData, database_type: Option<DatabaseType>) -> bool {
    match database_type {
        Some(database_type) => {
            snippet.trigger_database_types.is_empty()
                || snippet.trigger_database_types.contains(&database_type)
        }
        None => true,
    }
}

/// Whether `character` can be part of a trigger. A trigger starts with a
/// letter or `_`, and `-` may join its words, as in `ten-ago`.
pub fn is_trigger_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '-'
}

/// The trigger being typed at the end of `before_cursor`. It reaches back
/// across `-`, which ends the word the rest of completion sees, so `ten-a`
/// still narrows to `ten-ago`. Leading dashes belong to what came before,
/// such as a `--` comment or a minus sign.
fn typed_trigger(before_cursor: &str) -> &str {
    let start = before_cursor
        .char_indices()
        .rev()
        .find(|(_, character)| !is_trigger_character(*character))
        .map_or(0, |(index, character)| index + character.len_utf8());
    before_cursor[start..].trim_start_matches('-')
}

/// Completion items for the snippets whose trigger starts with what is typed
/// before `offset`, each replacing all of it.
pub fn snippet_completions(
    snippets: &[SnippetData],
    rope: &Rope,
    offset: usize,
) -> Vec<CompletionItem> {
    let offset = offset.min(rope.len());
    let before_cursor = rope.slice(0..offset).to_string();
    let typed = typed_trigger(&before_cursor);
    let range = Range::new(
        rope.offset_to_position(offset - typed.len()),
        rope.offset_to_position(offset),
    );
    snippet_items(snippets, typed, range)
}

/// Completion items for the snippets whose trigger starts with
/// `current_word`, ignoring case. Nothing is offered for an empty word, so
/// snippets do not crowd every list.
fn snippet_items(
    snippets: &[SnippetData],
    current_word: &str,
    range: Range,
) -> Vec<CompletionItem> {
    if current_word.is_empty() {
        return Vec::new();
    }
    let needle = current_word.to_lowercase();
    snippets
        .iter()
        .filter_map(|snippet| {
            let trigger = snippet.trigger.as_deref()?;
            trigger
                .to_lowercase()
                .starts_with(&needle)
                .then(|| CompletionItem {
                    label: trigger.to_string(),
                    kind: Some(CompletionItemKind::SNIPPET),
                    detail: Some(snippet.name.clone()),
                    documentation: Some(Documentation::MarkupContent(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: format!("```\n{}\n```", snippet.content),
                    })),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                        range,
                        snippet.content.clone(),
                    ))),
                    insert_text_format: Some(InsertTextFormat::SNIPPET),
                    filter_text: Some(trigger.to_string()),
                    sort_text: Some(format!("0{}", trigger.to_lowercase())),
                    ..Default::default()
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::Position;

    fn snippet(trigger: &str, content: &str) -> SnippetData {
        SnippetData {
            id: Some(1),
            name: format!("{trigger} snippet"),
            content: content.to_string(),
            kind: EditorKind::Query,
            parent_id: None,
            is_group: false,
            position: 0,
            trigger: Some(trigger.to_string()),
            trigger_database_types: Vec::new(),
        }
    }

    #[test]
    fn test_snippet_items_match_the_trigger_prefix() {
        let snippets = [
            snippet("selc", "SELECT COUNT(*) FROM $1"),
            snippet("upd", "UPDATE $1 SET $0"),
        ];
        let range = Range::new(Position::new(0, 0), Position::new(0, 3));

        let items = snippet_items(&snippets, "SEL", range);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "selc");
        assert_eq!(items[0].detail.as_deref(), Some("selc snippet"));
        assert_eq!(items[0].insert_text_format, Some(InsertTextFormat::SNIPPET));
        assert_eq!(
            items[0].text_edit,
            Some(CompletionTextEdit::Edit(TextEdit::new(
                range,
                "SELECT COUNT(*) FROM $1".to_string()
            )))
        );

        assert!(snippet_items(&snippets, "", range).is_empty());
        assert!(snippet_items(&snippets, "zz", range).is_empty());
    }

    #[test]
    fn a_limited_trigger_is_offered_only_in_its_database_types() {
        let mut limited = snippet("bloat", "SELECT 1");
        limited.trigger_database_types = vec![DatabaseType::PostgreSQL, DatabaseType::CockroachDb];
        assert!(offered_in(&limited, Some(DatabaseType::PostgreSQL)));
        assert!(offered_in(&limited, Some(DatabaseType::CockroachDb)));
        assert!(!offered_in(&limited, Some(DatabaseType::SQLite)));
        assert!(
            offered_in(&limited, None),
            "a snippet's own editor, bound to no connection, offers every trigger"
        );

        let everywhere = snippet("sel", "SELECT 1");
        assert!(offered_in(&everywhere, Some(DatabaseType::SQLite)));
    }

    #[test]
    fn a_typed_trigger_reaches_back_across_dashes() {
        assert_eq!(typed_trigger("SELECT ten-a"), "ten-a");
        assert_eq!(typed_trigger("x - ten"), "ten");
        assert_eq!(typed_trigger("--ten"), "ten");
        assert_eq!(typed_trigger("(sel"), "sel");
        assert_eq!(typed_trigger("SELECT "), "");

        let snippets = [snippet("ten-ago", "now() - interval '10 minutes'")];
        let rope = Rope::from("SELECT ten-a");
        let items = snippet_completions(&snippets, &rope, rope.len());
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].text_edit,
            Some(CompletionTextEdit::Edit(TextEdit::new(
                Range::new(Position::new(0, 7), Position::new(0, 12)),
                "now() - interval '10 minutes'".to_string()
            ))),
            "the whole of ten-a is replaced"
        );
    }
}
