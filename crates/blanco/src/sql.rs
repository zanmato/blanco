pub mod completion;
pub mod expand_star;
pub mod formatting;
pub mod functions;
pub mod signature_help;

pub use completion::SqlCompletionProvider;
pub use formatting::SqruffService;
pub use signature_help::SqlSignatureHelpProvider;
pub use sql_parser::{
    extract_command_at_cursor, extract_statement_info, extract_statement_info_with_styles,
};

use std::collections::HashSet;
use std::ops::Range;
use std::sync::{LazyLock, Mutex, PoisonError};

use blanco_core::{DatabaseType, SqlGrammar};
use gpui_component::highlighter::{LanguageConfig, LanguageRegistry};
use ropey::Rope;

/// Byte range of the SQL statement the cursor sits in.
///
/// `cursor` is a UTF-8 byte offset into `text`. This is the "active
/// statement": what Run executes, what the linter is pointed at, and what the
/// editor frames with its statement outline. Returns `None` when the parser
/// finds no statement in the buffer at all.
pub fn active_statement_range(
    grammar: SqlGrammar,
    text: &Rope,
    cursor: usize,
) -> Option<Range<usize>> {
    extract_statement_info(grammar, text, cursor).map(|info| info.byte_range)
}

/// Register the generic SQL grammar for the code editor's syntax highlighting.
///
/// gpui-component is built without its bundled `tree-sitter-sql` feature, so we
/// register the grammars of `tree-sitter-sql-polyglot`, the same ones our
/// statement parser uses. Only the ANSI grammar is registered up front, for
/// SQL that belongs to no backend. A backend's grammar is registered by
/// [`highlight_language`] when the first editor for it opens.
pub fn register_languages() {
    ensure_registered(SqlGrammar::Ansi);
}

/// The highlighter language for buffers of `db_type`, registered on first use.
pub fn highlight_language(db_type: DatabaseType) -> &'static str {
    let language = db_type.editor_language();
    if let Some(grammar) = SqlGrammar::from_language_name(language) {
        ensure_registered(grammar);
    }
    language
}

/// The highlighter language of `grammar`, registered on first use.
pub fn grammar_language(grammar: SqlGrammar) -> &'static str {
    ensure_registered(grammar);
    grammar.language_name()
}

fn ensure_registered(grammar: SqlGrammar) {
    // Every registration bumps the registry's generation, which invalidates
    // highlight caches, so a grammar is registered once rather than per editor.
    static REGISTERED: LazyLock<Mutex<HashSet<SqlGrammar>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    let mut registered = REGISTERED.lock().unwrap_or_else(PoisonError::into_inner);
    if !registered.insert(grammar) {
        return;
    }
    let name = grammar.language_name();
    let registry = LanguageRegistry::singleton();
    // CockroachDB's grammar extends PostgreSQL's, so the injection query
    // names the same nodes in both.
    let (injection_languages, injections) =
        if matches!(grammar, SqlGrammar::PostgreSql | SqlGrammar::CockroachDb) {
            static PLPGSQL: std::sync::Once = std::sync::Once::new();
            PLPGSQL.call_once(|| {
                registry.register(
                    "plpgsql",
                    &LanguageConfig::new(
                        "plpgsql",
                        tree_sitter_plpgsql::LANGUAGE.into(),
                        vec![],
                        tree_sitter_plpgsql::HIGHLIGHTS_QUERY,
                        "",
                        "",
                    ),
                );
            });
            (
                vec!["plpgsql".into()],
                include_str!("sql/postgres_injections.scm"),
            )
        } else {
            (vec![], "")
        };
    registry.register(
        name,
        &LanguageConfig::new(
            name,
            sql_parser::language(grammar),
            injection_languages,
            sql_parser::highlights_query(grammar),
            injections,
            "",
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{HighlightStyle, rgb};
    use gpui_base::input::HighlightStyleResolver;
    use gpui_component::highlighter::SyntaxHighlighter;

    struct TestColors;

    impl HighlightStyleResolver for TestColors {
        fn style(&self, name: &str) -> Option<HighlightStyle> {
            let color = match name {
                "keyword" => rgb(0xff0000),
                "string" => rgb(0x00ff00),
                "comment" => rgb(0x0000ff),
                "variable" => rgb(0xff00ff),
                _ => return None,
            };
            Some(HighlightStyle {
                color: Some(color.into()),
                ..Default::default()
            })
        }
    }

    #[test]
    fn plpgsql_is_injected_only_into_code_bodies() {
        let sql = r#"
DO $$BEGIN rAiSe NOTICE 'hello'; SELECT col FROM foo; END$$;
DO $body$BEGIN /* outer /* nested */ SELECT */ PERFORM $txt$RAISE$txt$; END$body$ LANGUAGE PLPGSQL;
DO LANGUAGE "plpgsql" $x$BEGIN PERFORM 1; END$x$;
CREATE FUNCTION f() RETURNS integer LANGUAGE plpgsql AS $f$BEGIN RETURN 1; END$f$;
CREATE PROCEDURE p() AS $$BEGIN RAISE WARNING 'hi'; END$$ LANGUAGE plpgsql;
DO LANGUAGE plpython3u $$raise Exception('no injection')$$;
DO $$raise Exception('explicit tail')$$ LANGUAGE plpython3u;
SELECT $$BEGIN SELECT ordinary_literal; END$$;
CREATE FUNCTION s() RETURNS integer AS $$SELECT sql_body$$ LANGUAGE sql;
CREATE FUNCTION q() RETURNS void AS $BODY$BEGIN RAISE INFO 'quoted'; END$BODY$ LANGUAGE 'PLpgSQL' VOLATILE;
DO LANGUAGE 'plpgsql' $$BEGIN PERFORM 2; END$$;
CREATE FUNCTION t() RETURNS integer AS $$SELECT quoted_sql$$ LANGUAGE 'sql';
"#;
        for db_type in [DatabaseType::PostgreSQL, DatabaseType::CockroachDb] {
            let mut highlighter = SyntaxHighlighter::new(highlight_language(db_type));
            highlighter.update(None, &Rope::from_str(sql), None);
            let styles = highlighter.styles(&(0..sql.len()), &TestColors);
            assert_styles(sql, &styles, db_type);
        }
    }

    fn assert_styles(sql: &str, styles: &[(Range<usize>, HighlightStyle)], db_type: DatabaseType) {
        for (marker, kind) in [
            ("rAiSe", "keyword"),
            ("SELECT col", "keyword"),
            ("col FROM", "variable"),
            ("/* outer", "comment"),
            ("SELECT */", "comment"),
            ("RAISE$txt$", "string"),
            ("PERFORM 1", "keyword"),
            ("RETURN 1", "keyword"),
            ("RAISE WARNING", "keyword"),
            ("raise Exception('no", "string"),
            ("raise Exception('explicit", "string"),
            ("SELECT ordinary_literal", "string"),
            ("SELECT sql_body", "string"),
            ("$$BEGIN rAiSe", "string"),
            ("RAISE INFO 'quoted'", "keyword"),
            ("PERFORM 2", "keyword"),
            ("SELECT quoted_sql", "string"),
        ] {
            let start = sql.find(marker).unwrap();
            let style = styles
                .iter()
                .find(|(range, _)| range.contains(&start))
                .map(|(_, style)| *style);
            assert_eq!(
                style,
                TestColors.style(kind),
                "incorrect style at {marker} for {db_type:?}"
            );
        }
    }
}
