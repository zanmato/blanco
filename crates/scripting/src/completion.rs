//! What a member access at the cursor is made on, so the editor can offer the
//! members of that value.
//!
//! The script is parsed with oxc, with the identifier under the cursor
//! replaced by a placeholder, since `db.` alone does not parse. A variable is
//! followed to its initializer when it is never assigned again, so
//! `const result = db.query(...)` makes `result.` a query result.

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{BindingPattern, Expression};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::SourceType;

/// A value whose members are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Db,
    Console,
    /// What `db.query` returns.
    QueryResult,
    /// What `db.transaction` returns.
    TransactionResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberTarget {
    /// The access is made on a value of this kind.
    Value(ValueKind),
    /// The script parsed, and the cursor is not after a member access on a
    /// value with known members, or not after a member access at all.
    Unknown,
    /// The script does not parse far enough to tell.
    Unparsed,
}

const PLACEHOLDER: &str = "__blanco_member__";

/// Variables initialized from variables are followed this far, which also ends
/// a declaration that refers to itself.
const MAX_DEPTH: usize = 16;

/// What the member access whose property holds byte `offset` of `source` is
/// made on.
pub fn member_target(source: &str, offset: usize) -> MemberTarget {
    let mut offset = offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let word_start = source[..offset].trim_end_matches(is_identifier).len();
    let prefix = &source[..word_start];
    if !prefix.ends_with('.') {
        return MemberTarget::Unknown;
    }
    // A `.` in a comment or a string is no member access.
    let Some(open) = open_brackets(prefix) else {
        return MemberTarget::Unknown;
    };
    let word_end = source[offset..]
        .find(|character: char| !is_identifier(character))
        .map_or(source.len(), |index| offset + index);

    match resolve(
        &format!("{prefix}{PLACEHOLDER}{}", &source[word_end..]),
        word_start,
    ) {
        Resolution::Found(target) => return target,
        Resolution::Missing {
            parsed_cleanly: true,
        } => return MemberTarget::Unknown,
        Resolution::Missing { .. } => {}
    }
    // oxc stops at the first syntax error, and while a script is typed that
    // is usually a bracket the cursor sits inside. The text up to the cursor,
    // with those brackets closed, holds everything the access depends on.
    for statement_ends in [false, true] {
        let closed = format!("{prefix}{PLACEHOLDER}{}", closers(&open, statement_ends));
        if let Resolution::Found(target) = resolve(&closed, word_start) {
            return target;
        }
    }
    MemberTarget::Unparsed
}

fn is_identifier(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$')
}

enum Resolution {
    Found(MemberTarget),
    Missing { parsed_cleanly: bool },
}

/// Parses `source` and finds the member access whose property starts at
/// `property_start`.
fn resolve(source: &str, property_start: usize) -> Resolution {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::script()).parse();
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);
    let semantic = &built.semantic;

    let access = semantic.nodes().iter().find_map(|node| match node.kind() {
        AstKind::StaticMemberExpression(expression)
            if expression.property.span.start as usize == property_start =>
        {
            Some(expression)
        }
        _ => None,
    });
    match access {
        Some(expression) => Resolution::Found(match kind_of(&expression.object, semantic, 0) {
            Some(kind) => MemberTarget::Value(kind),
            None => MemberTarget::Unknown,
        }),
        None => Resolution::Missing {
            parsed_cleanly: parsed.diagnostics.is_empty(),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bracket {
    Parenthesis,
    Square,
    Brace,
    /// `${` in a template literal.
    Substitution,
}

/// The brackets still open at the end of `text`, innermost last, or None when
/// the text ends inside a comment, a string or the text of a template.
/// Regular expression literals are not told from division, as scripts rarely
/// hold one with a bracket or quote in it before the cursor.
fn open_brackets(text: &str) -> Option<Vec<Bracket>> {
    let mut open = Vec::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '/' if characters.peek() == Some(&'/') => {
                characters.find(|&next| next == '\n')?;
            }
            '/' if characters.peek() == Some(&'*') => {
                characters.next();
                let mut previous = ' ';
                characters.find(|&next| {
                    let ends = previous == '*' && next == '/';
                    previous = next;
                    ends
                })?;
            }
            '\'' | '"' => loop {
                match characters.next()? {
                    '\\' => {
                        characters.next()?;
                    }
                    next if next == character => break,
                    _ => {}
                }
            },
            '`' => {
                if template_text(&mut characters)? {
                    open.push(Bracket::Substitution);
                }
            }
            '(' => open.push(Bracket::Parenthesis),
            '[' => open.push(Bracket::Square),
            '{' => open.push(Bracket::Brace),
            ')' | ']' | '}' => {
                let closed = match character {
                    ')' => Bracket::Parenthesis,
                    ']' => Bracket::Square,
                    _ if open.last() == Some(&Bracket::Substitution) => Bracket::Substitution,
                    _ => Bracket::Brace,
                };
                if open.last() == Some(&closed) {
                    open.pop();
                }
                if closed == Bracket::Substitution && template_text(&mut characters)? {
                    open.push(Bracket::Substitution);
                }
            }
            _ => {}
        }
    }
    Some(open)
}

/// Reads the text of a template up to its end, true when it stopped at a
/// `${` instead. None when the text runs out first.
fn template_text(characters: &mut std::iter::Peekable<std::str::Chars>) -> Option<bool> {
    loop {
        match characters.next()? {
            '\\' => {
                characters.next()?;
            }
            '`' => return Some(false),
            '$' if characters.peek() == Some(&'{') => {
                characters.next();
                return Some(true);
            }
            _ => {}
        }
    }
}

/// What closes `open`. With `statement_ends`, a `;` ends the statement before
/// each closing brace and at the end, which an `if (` or an unfinished
/// statement in a block needs but an object literal does not take.
fn closers(open: &[Bracket], statement_ends: bool) -> String {
    let mut text = String::new();
    for bracket in open.iter().rev() {
        if statement_ends && *bracket == Bracket::Brace {
            text.push(';');
        }
        text.push_str(match bracket {
            Bracket::Parenthesis => ")",
            Bracket::Square => "]",
            Bracket::Brace => "}",
            Bracket::Substitution => "}`",
        });
    }
    if statement_ends {
        text.push(';');
    }
    text
}

fn kind_of(expression: &Expression, semantic: &Semantic, depth: usize) -> Option<ValueKind> {
    if depth > MAX_DEPTH {
        return None;
    }
    match expression.without_parentheses() {
        Expression::Identifier(identifier) => {
            let scoping = semantic.scoping();
            let reference = scoping.get_reference(identifier.reference_id.get()?);
            let Some(symbol) = reference.symbol_id() else {
                return match identifier.name.as_str() {
                    "db" => Some(ValueKind::Db),
                    "console" => Some(ValueKind::Console),
                    _ => None,
                };
            };
            // A variable assigned again may hold anything by the time the
            // member is read.
            if scoping.symbol_is_mutated(symbol) {
                return None;
            }
            let AstKind::VariableDeclarator(declarator) = semantic
                .nodes()
                .get_node(scoping.symbol_declaration(symbol))
                .kind()
            else {
                return None;
            };
            let BindingPattern::BindingIdentifier(binding) = &declarator.id else {
                return None;
            };
            if binding.symbol_id.get() != Some(symbol) {
                return None;
            }
            kind_of(declarator.init.as_ref()?, semantic, depth + 1)
        }
        Expression::CallExpression(call) => {
            let Expression::StaticMemberExpression(callee) = call.callee.without_parentheses()
            else {
                return None;
            };
            match (
                kind_of(&callee.object, semantic, depth + 1)?,
                callee.property.name.as_str(),
            ) {
                (ValueKind::Db, "query") => Some(ValueKind::QueryResult),
                (ValueKind::Db, "transaction") => Some(ValueKind::TransactionResult),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_character_before_the_cursor_is_stepped_over() {
        assert_eq!(target("const unit = \"°C"), MemberTarget::Unknown);
    }

    /// The target at the end of `source`.
    fn target(source: &str) -> MemberTarget {
        member_target(source, source.len())
    }

    #[test]
    fn host_objects_are_known() {
        assert_eq!(target("db."), MemberTarget::Value(ValueKind::Db));
        assert_eq!(target("db.qu"), MemberTarget::Value(ValueKind::Db));
        assert_eq!(target("console."), MemberTarget::Value(ValueKind::Console));
        assert_eq!(target("if (db?."), MemberTarget::Value(ValueKind::Db));
    }

    #[test]
    fn calls_on_db_are_followed() {
        assert_eq!(
            target("db.query('SELECT 1')."),
            MemberTarget::Value(ValueKind::QueryResult)
        );
        assert_eq!(
            target("(db.transaction(['SELECT 1']))."),
            MemberTarget::Value(ValueKind::TransactionResult)
        );
        assert_eq!(
            target("db.execute('DELETE FROM t')."),
            MemberTarget::Unknown
        );
    }

    #[test]
    fn variables_are_followed_to_their_initializer() {
        assert_eq!(
            target("const result = db.query('SELECT 1');\nconst same = result;\nsame."),
            MemberTarget::Value(ValueKind::QueryResult)
        );
        assert_eq!(
            target("function f() {\n  let outcome = db.transaction([]);\n  return outcome.ro"),
            MemberTarget::Value(ValueKind::TransactionResult)
        );
        assert_eq!(
            target("const log = console;\nlog."),
            MemberTarget::Value(ValueKind::Console)
        );
    }

    #[test]
    fn the_cursor_may_sit_inside_the_member() {
        let source = "const r = db.query('x');\nr.rows.length;";
        let offset = source.find("rows").map(|index| index + 2);
        assert_eq!(
            offset.map(|offset| member_target(source, offset)),
            Some(MemberTarget::Value(ValueKind::QueryResult))
        );
    }

    #[test]
    fn the_next_line_does_not_join_the_access() {
        let source = "const r = db.query('x');\nr.\nconsole.log(r);";
        let offset = source.find("r.\n").map(|index| index + 2);
        assert_eq!(
            offset.map(|offset| member_target(source, offset)),
            Some(MemberTarget::Value(ValueKind::QueryResult))
        );
    }

    #[test]
    fn values_that_may_change_or_are_the_scripts_own_are_unknown() {
        assert_eq!(
            target("let r = db.query('x');\nr = {};\nr."),
            MemberTarget::Unknown
        );
        assert_eq!(target("const db = {};\ndb."), MemberTarget::Unknown);
        assert_eq!(
            target("const { rows } = db.query('x');\nrows."),
            MemberTarget::Unknown
        );
        assert_eq!(target("db.query('x').rows[0]."), MemberTarget::Unknown);
        assert_eq!(target("mydb."), MemberTarget::Unknown);
        assert_eq!(target("const a = a;\na."), MemberTarget::Unknown);
    }

    #[test]
    fn text_outside_code_is_unknown() {
        assert_eq!(target("// db."), MemberTarget::Unknown);
        assert_eq!(target("const text = 'db."), MemberTarget::Unknown);
        assert_eq!(target("/* db."), MemberTarget::Unknown);
        assert_eq!(target("const text = `db."), MemberTarget::Unknown);
        assert_eq!(target("const total = "), MemberTarget::Unknown);
    }

    #[test]
    fn unclosed_brackets_before_the_cursor_are_closed() {
        assert_eq!(
            target("const r = db.query('x');\nfor (const row of r."),
            MemberTarget::Value(ValueKind::QueryResult)
        );
        assert_eq!(
            target("const r = db.query('x');\nif (r.rows.length) {\n  db.display({ count: r."),
            MemberTarget::Value(ValueKind::QueryResult)
        );
        assert_eq!(
            target("const r = db.query('x');\nconsole.log(`${r.rows.length} and ${r."),
            MemberTarget::Value(ValueKind::QueryResult)
        );
        assert_eq!(
            target("const r = db.query('x'); // (\nconst s = ')';\n[r."),
            MemberTarget::Value(ValueKind::QueryResult)
        );
    }

    #[test]
    fn a_broken_script_is_not_taken_for_one_without_the_access() {
        assert_ne!(target("const = ;\ndb."), MemberTarget::Unknown);
    }
}
