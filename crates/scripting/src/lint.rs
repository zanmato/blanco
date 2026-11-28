//! Lints a script without running it.
//!
//! The script is parsed with oxc as a classic script, the way QuickJS
//! evaluates it. Syntax errors are errors. A name that is neither declared in
//! the script nor a global of the engine is a warning, since it throws a
//! ReferenceError when the script runs, and so is a member the `db` or
//! `console` object does not have, which throws a TypeError once called.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::OnceLock;

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::Expression;
use oxc_diagnostics::{OxcDiagnostic, Severity};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::UnaryOperator;

use crate::{ScriptGlobals, script_globals};

/// A problem found in a script, at a byte range of its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptDiagnostic {
    pub range: Range<usize>,
    pub problem: Problem,
}

/// What is wrong. The editor words the problems Blanco finds itself, so they
/// follow the interface language, while oxc's own messages pass through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// A syntax or scoping error oxc reports.
    Error(String),
    /// A warning oxc reports.
    Warning(String),
    /// A name that is not declared and is not a global.
    Undefined(String),
    /// A member a host object does not have.
    UnknownMember { object: String, member: String },
}

impl Problem {
    pub fn is_error(&self) -> bool {
        matches!(self, Problem::Error(_))
    }
}

/// Every problem in `source`, in source order.
pub fn lint_script(source: &str) -> Vec<ScriptDiagnostic> {
    if source.trim().is_empty() {
        return Vec::new();
    }

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::script()).parse();
    let mut diagnostics: Vec<ScriptDiagnostic> = parsed
        .diagnostics
        .iter()
        .map(|diagnostic| from_oxc(diagnostic, source))
        .collect();
    // After a syntax error the tree is partial, and names in the part that
    // was lost would show as undefined.
    if !diagnostics.is_empty() {
        return diagnostics;
    }

    let built = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .with_build_nodes(true)
        .build(&parsed.program);
    diagnostics.extend(
        built
            .diagnostics
            .iter()
            .map(|diagnostic| from_oxc(diagnostic, source)),
    );

    if let Some(globals) = known_globals() {
        undefined_names(&built.semantic, globals, source, &mut diagnostics);
        unknown_members(&built.semantic, globals, source, &mut diagnostics);
    }

    diagnostics.sort_by_key(|diagnostic| diagnostic.range.start);
    diagnostics
}

fn undefined_names(
    semantic: &Semantic,
    globals: &ScriptGlobals,
    source: &str,
    diagnostics: &mut Vec<ScriptDiagnostic>,
) {
    let scoping = semantic.scoping();
    for (name, references) in scoping.root_unresolved_references() {
        if globals.names.contains(name.as_str()) {
            continue;
        }
        for &reference in references {
            let node = scoping.get_reference(reference).node_id();
            // `typeof name` is how a script tests for a global, and it does
            // not throw.
            if matches!(
                semantic.nodes().parent_kind(node),
                AstKind::UnaryExpression(expression) if expression.operator == UnaryOperator::Typeof
            ) {
                continue;
            }
            diagnostics.push(ScriptDiagnostic {
                range: byte_range(semantic.nodes().get_node(node).span(), source),
                problem: Problem::Undefined(name.to_string()),
            });
        }
    }
}

/// `db.qurey(...)` and the like, on the host objects themselves. A script
/// that declares its own `db` is left alone, and so is a member it assigns.
fn unknown_members(
    semantic: &Semantic,
    globals: &ScriptGlobals,
    source: &str,
    diagnostics: &mut Vec<ScriptDiagnostic>,
) {
    let scoping = semantic.scoping();
    for node in semantic.nodes().iter() {
        let AstKind::StaticMemberExpression(expression) = node.kind() else {
            continue;
        };
        let Expression::Identifier(object) = &expression.object else {
            continue;
        };
        let Some(members) = globals.members.get(object.name.as_str()) else {
            continue;
        };
        let declared_in_script = object
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id())
            .is_some();
        if declared_in_script || members.contains(expression.property.name.as_str()) {
            continue;
        }
        if matches!(
            semantic.nodes().parent_kind(node.id()),
            AstKind::AssignmentExpression(assignment) if assignment.left.span() == expression.span
        ) {
            continue;
        }
        diagnostics.push(ScriptDiagnostic {
            range: byte_range(expression.property.span, source),
            problem: Problem::UnknownMember {
                object: object.name.to_string(),
                member: expression.property.name.to_string(),
            },
        });
    }
}

/// The engine's globals, read once. None when the engine cannot be set up,
/// so names are not checked rather than all reported.
fn known_globals() -> Option<&'static ScriptGlobals> {
    static GLOBALS: OnceLock<Option<ScriptGlobals>> = OnceLock::new();
    GLOBALS
        .get_or_init(|| {
            script_globals()
                .inspect_err(|error| {
                    tracing::error!("failed to read the script globals: {error:#}")
                })
                .ok()
        })
        .as_ref()
}

fn from_oxc(diagnostic: &OxcDiagnostic, source: &str) -> ScriptDiagnostic {
    let span = diagnostic
        .labels
        .iter()
        .find(|label| label.primary())
        .or_else(|| diagnostic.labels.first())
        .map(|label| label.span())
        .unwrap_or_default();
    let message = diagnostic.message.to_string();
    ScriptDiagnostic {
        range: byte_range(span, source),
        problem: if diagnostic.severity == Severity::Error {
            Problem::Error(message)
        } else {
            Problem::Warning(message)
        },
    }
}

/// The bytes of `span`, at least one character wide so the editor has
/// something to underline, and on character boundaries.
fn byte_range(span: Span, source: &str) -> Range<usize> {
    let floor = |mut offset: usize| {
        offset = offset.min(source.len());
        while !source.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    };
    let start = floor(span.start as usize);
    let mut end = floor(span.end as usize);
    if end <= start {
        end = source[start..]
            .chars()
            .next()
            .map_or(start, |character| start + character.len_utf8());
    }
    start..end
}

/// The members a host object has, for completion to offer and tests to
/// compare against. Empty when the engine cannot be set up.
pub fn host_object_members(object: &str) -> HashSet<String> {
    known_globals()
        .and_then(|globals| globals.members.get(object))
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problems(source: &str) -> Vec<(&str, Problem)> {
        lint_script(source)
            .into_iter()
            .map(|diagnostic| (&source[diagnostic.range], diagnostic.problem))
            .collect()
    }

    #[test]
    fn a_valid_script_has_no_problems() {
        let source = r#"
            const result = db.query("SELECT id FROM users WHERE id = ?", [1]);
            for (const row of result.rows) console.log(row.id);
            db.execute("DELETE FROM users");
            db.transaction(["SELECT 1"]);
            db.display(result);
            console.warn(JSON.stringify({ when: new Date(), n: Math.max(1, 2) }));
            if (typeof missing === "undefined") console.error("no");
            while (true) { break; }
        "#;
        assert_eq!(problems(source), vec![]);
    }

    #[test]
    fn every_syntax_error_is_an_error_at_its_place() {
        let diagnostics = lint_script("const a = 1;\nconst x = ;");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].problem.is_error());
        assert_eq!(diagnostics[0].range.start, "const a = 1;\nconst x = ".len());
    }

    #[test]
    fn a_redeclaration_is_an_error() {
        let diagnostics = lint_script("let a = 1;\nlet a = 2;");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].problem.is_error());
    }

    #[test]
    fn unknown_names_are_reported_at_each_use() {
        assert_eq!(
            problems("consle.log(rows);\nrows.length;"),
            vec![
                ("consle", Problem::Undefined("consle".into())),
                ("rows", Problem::Undefined("rows".into())),
                ("rows", Problem::Undefined("rows".into())),
            ]
        );
    }

    #[test]
    fn members_the_host_objects_lack_are_reported() {
        assert_eq!(
            problems("db.qurey('SELECT 1');\nconsole.info('x');\ndb.query.call(db, 'x');"),
            vec![
                (
                    "qurey",
                    Problem::UnknownMember {
                        object: "db".into(),
                        member: "qurey".into()
                    }
                ),
                (
                    "info",
                    Problem::UnknownMember {
                        object: "console".into(),
                        member: "info".into()
                    }
                ),
            ]
        );
    }

    #[test]
    fn a_db_of_the_script_or_an_assigned_member_is_left_alone() {
        assert_eq!(problems("const db = {};\ndb.anything;"), vec![]);
        assert_eq!(problems("db.helper = () => 1;"), vec![]);
    }

    #[test]
    fn ranges_fall_on_characters() {
        let source = "const å = 'ö'; nope;";
        assert_eq!(
            problems(source),
            vec![("nope", Problem::Undefined("nope".into()))]
        );
    }

    #[test]
    fn the_host_objects_are_read_from_the_engine() {
        let members = host_object_members("db");
        for method in ["query", "execute", "transaction", "display"] {
            assert!(members.contains(method), "{members:?}");
        }
    }
}
