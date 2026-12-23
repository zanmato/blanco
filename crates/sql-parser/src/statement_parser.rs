use blanco_core::{ParamStyles, SqlGrammar};
use ropey::Rope;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use tree_sitter::{Language, Node, Parser};

/// Parameter style in SQL query
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParameterStyle {
    Positional(usize), // $1, $2, etc.
    Named(String),     // :name, @name, etc.
}

/// A parameter found in a SQL query
#[derive(Clone, Debug)]
pub struct QueryParameter {
    pub style: ParameterStyle,
    pub raw_text: String,   // Original text from query (e.g., "$1", ":user_id")
    pub byte_offset: usize, // Byte offset of the parameter in the original query
}

/// Information about an extracted SQL statement
#[derive(Debug, Clone)]
pub struct StatementInfo {
    pub text: String,
    pub byte_range: Range<usize>,
    pub parameters: Vec<QueryParameter>,
}

/// SQL statement parser using tree-sitter for accurate statement extraction
struct SqlStatementParser {
    parser: Parser,
}

/// Stands in for the identifier the user is about to type, see
/// [`with_cursor_placeholder`].
const CURSOR_PLACEHOLDER: &str = "__blanco_cursor__";

/// The tree-sitter language of `grammar`.
pub fn language(grammar: SqlGrammar) -> Language {
    use tree_sitter_sql_polyglot as polyglot;
    match grammar {
        SqlGrammar::Ansi => polyglot::LANGUAGE.into(),
        SqlGrammar::PostgreSql => polyglot::LANGUAGE_POSTGRES.into(),
        SqlGrammar::MariaDb => polyglot::LANGUAGE_MARIADB.into(),
        SqlGrammar::Sqlite => polyglot::LANGUAGE_SQLITE.into(),
        SqlGrammar::TSql => polyglot::LANGUAGE_TSQL.into(),
        SqlGrammar::ClickHouse => polyglot::LANGUAGE_CLICKHOUSE.into(),
        SqlGrammar::DuckDb => polyglot::LANGUAGE_DUCKDB.into(),
        SqlGrammar::CockroachDb => polyglot::LANGUAGE_COCKROACHDB.into(),
    }
}

/// The highlight query of `grammar`: the base captures plus the dialect's
/// own, so it compiles against that dialect's language.
pub fn highlights_query(grammar: SqlGrammar) -> &'static str {
    use tree_sitter_sql_polyglot as polyglot;
    match grammar {
        SqlGrammar::Ansi => polyglot::HIGHLIGHTS_QUERY,
        SqlGrammar::PostgreSql => polyglot::HIGHLIGHTS_QUERY_POSTGRES,
        SqlGrammar::MariaDb => polyglot::HIGHLIGHTS_QUERY_MARIADB,
        SqlGrammar::Sqlite => polyglot::HIGHLIGHTS_QUERY_SQLITE,
        SqlGrammar::TSql => polyglot::HIGHLIGHTS_QUERY_TSQL,
        SqlGrammar::ClickHouse => polyglot::HIGHLIGHTS_QUERY_CLICKHOUSE,
        SqlGrammar::DuckDb => polyglot::HIGHLIGHTS_QUERY_DUCKDB,
        SqlGrammar::CockroachDb => polyglot::HIGHLIGHTS_QUERY_COCKROACHDB,
    }
}

// One parser per grammar and thread, created the first time the thread parses
// that grammar, so a dialect nobody uses never gets one.
thread_local! {
    // `set_language` only fails on a tree-sitter ABI mismatch, which is a build
    // defect rather than a runtime condition. Keep the error instead of
    // panicking so a broken grammar degrades to "no statement detected" on the
    // editor keystroke path rather than tearing down the thread.
    static TLS_PARSERS: RefCell<HashMap<SqlGrammar, Result<SqlStatementParser, String>>> =
        RefCell::new(HashMap::new());
}

/// Run `f` against this thread's parser for `grammar`, returning `None` when
/// the parser failed to initialize.
fn with_parser<T>(
    grammar: SqlGrammar,
    f: impl FnOnce(&mut SqlStatementParser) -> Option<T>,
) -> Option<T> {
    TLS_PARSERS.with_borrow_mut(|parsers| {
        let parser = parsers.entry(grammar).or_insert_with(|| {
            let parser = SqlStatementParser::new(grammar);
            if let Err(error) = &parser {
                tracing::error!("Failed to create the {grammar:?} SQL parser: {error}");
            }
            parser
        });
        f(parser.as_mut().ok()?)
    })
}

impl SqlStatementParser {
    /// Create a new SQL statement parser
    fn new(grammar: SqlGrammar) -> Result<Self, String> {
        let mut parser = Parser::new();
        parser
            .set_language(&language(grammar))
            .map_err(|e| format!("Failed to set SQL language: {}", e))?;

        Ok(Self { parser })
    }

    /// Extract the SQL statement at the given cursor byte position
    pub fn extract_statement_at_cursor(
        &mut self,
        text: &Rope,
        cursor_byte_pos: usize,
        styles: ParamStyles,
    ) -> Option<StatementInfo> {
        // Convert Rope to string. as_str() only works if the rope is contiguous,
        // so we need to iterate over chunks for non-contiguous ropes.
        let text_str: String = text.chunks().collect();

        let tree = self.parser.parse(&text_str, None)?;
        let root_node = tree.root_node();

        // Find all statement nodes
        let mut statements = Vec::new();
        self.collect_statements(root_node, &mut statements);

        // Find the statement that contains or is closest to the cursor
        let mut best_statement = None;
        let mut best_distance = usize::MAX;

        for statement in statements {
            let range = statement.byte_range();

            // If cursor is inside the statement, return it immediately
            if range.contains(&cursor_byte_pos) {
                let statement_text = text.slice(range.clone()).to_string();
                // Extract parameters and adjust their offsets to be relative to the statement text
                let mut parameters =
                    self.extract_parameters_from_node(statement, &text_str, styles);
                // Adjust byte offsets to be relative to the statement text (not the full text)
                for param in &mut parameters {
                    param.byte_offset = param.byte_offset.saturating_sub(range.start);
                }
                return Some(StatementInfo {
                    text: statement_text,
                    byte_range: range,
                    parameters,
                });
            }

            // Calculate distance from cursor to this statement
            let distance = if cursor_byte_pos < range.start {
                range.start - cursor_byte_pos
            } else {
                cursor_byte_pos - range.end
            };

            // Keep track of the closest statement
            if distance < best_distance {
                best_distance = distance;
                best_statement = Some(statement);
            }
        }

        // Return the closest statement (if any)
        if let Some(statement) = best_statement {
            let range = statement.byte_range();
            let statement_text = text.slice(range.clone()).to_string();
            // Extract parameters and adjust their offsets to be relative to the statement text
            let mut parameters = self.extract_parameters_from_node(statement, &text_str, styles);
            // Adjust byte offsets to be relative to the statement text (not the full text)
            for param in &mut parameters {
                param.byte_offset = param.byte_offset.saturating_sub(range.start);
            }
            Some(StatementInfo {
                text: statement_text,
                byte_range: range,
                parameters,
            })
        } else {
            None
        }
    }

    /// Collect all statement nodes from the tree
    fn collect_statements<'a>(&self, node: Node<'a>, statements: &mut Vec<Node<'a>>) {
        // Error recovery can leave an unfinished statement (`WITH x AS (...)`
        // without its body) as an ERROR at the top level that still holds
        // complete inner statements. Taking the ERROR as the statement runs
        // the whole text the user wrote rather than the CTE body alone. An
        // ERROR holding no statement is a stray token (the `.` of `FROM s.`)
        // and stays out, so the statement before it keeps the cursor.
        let unfinished_statement = node.kind() == "ERROR"
            && node
                .parent()
                .is_some_and(|parent| parent.kind() == "program")
            && self.holds_statement(node);
        if unfinished_statement || self.is_statement_node(node.kind()) {
            statements.push(node);
        }

        // Recursively check children
        for i in 0.. {
            if let Some(child) = node.child(i) {
                self.collect_statements(child, statements);
            } else {
                break;
            }
        }
    }

    fn holds_statement(&self, node: Node) -> bool {
        (0..node.child_count() as u32)
            .filter_map(|i| node.child(i))
            .any(|child| self.is_statement_node(child.kind()) || self.holds_statement(child))
    }

    /// Check if a node kind represents a SQL statement
    fn is_statement_node(&self, kind: &str) -> bool {
        matches!(
            kind,
            "statement"
                | "select_statement"
                | "insert_statement"
                | "update_statement"
                | "delete_statement"
                | "create_statement"
                | "drop_statement"
                | "alter_statement"
                | "truncate_statement"
                | "merge_statement"
                | "transaction_statement"
                | "compound_statement"
        )
    }

    /// Extract parameters from a statement node
    fn extract_parameters_from_node(
        &self,
        node: tree_sitter::Node,
        text: &str,
        styles: ParamStyles,
    ) -> Vec<QueryParameter> {
        let mut parameters = Vec::new();
        self.collect_parameters(node, text, styles, &mut parameters);

        // Sort by byte offset ascending for user display (in order of appearance)
        parameters.sort_by_key(|p| p.byte_offset);

        // Assign sequential positional indices to bare `?` parameters (Positional(0)).
        // Each `?` should get a unique index ($1, $2, ...) so the parameter form
        // creates a separate input for each one.
        let mut question_mark_index = 1usize;
        for param in &mut parameters {
            if param.style == ParameterStyle::Positional(0) {
                param.style = ParameterStyle::Positional(question_mark_index);
                question_mark_index += 1;
            }
        }

        parameters
    }

    /// Recursively collect parameters from the AST
    fn collect_parameters<'a>(
        &self,
        node: tree_sitter::Node<'a>,
        text: &str,
        styles: ParamStyles,
        parameters: &mut Vec<QueryParameter>,
    ) {
        // Check if this node represents a parameter
        if let Some(param) = self.try_parse_parameter(node, text, styles) {
            // Deduplicate by byte offset, each position can only have one parameter
            let already_seen = parameters
                .iter()
                .any(|p| p.byte_offset == param.byte_offset);

            if !already_seen {
                parameters.push(param);
            }
        }

        // Recursively check children
        for i in 0.. {
            if let Some(child) = node.child(i) {
                self.collect_parameters(child, text, styles, parameters);
            } else {
                break;
            }
        }
    }

    /// Try to parse a node as a parameter
    fn try_parse_parameter(
        &self,
        node: tree_sitter::Node,
        text: &str,
        styles: ParamStyles,
    ) -> Option<QueryParameter> {
        let kind = node.kind();
        let byte_range = node.byte_range();

        // Clamp the byte range to the text length to avoid panic
        // This handles edge cases where tree-sitter returns ranges extending beyond text
        let end = byte_range.end.min(text.len());
        let start = byte_range.start.min(end);
        let node_text = &text[start..end];

        // Check for tree-sitter parameter node types
        if kind == "positional_parameter" || kind == "bind_parameter" {
            return self.parse_parameter_text(node_text, start, styles);
        }

        // Fallback: check for dollar-number pattern or named parameter patterns in text
        if let Some(param) = self.parse_parameter_text(node_text, start, styles) {
            return Some(param);
        }

        None
    }

    /// Parse parameter text into a QueryParameter, honoring the dialect's
    /// enabled placeholder styles. A token like `?` is a bind parameter in
    /// MySQL/SQLite but a jsonb operator in Postgres, so styles the dialect does
    /// not use are rejected here rather than prompting the user for a value.
    fn parse_parameter_text(
        &self,
        text: &str,
        byte_offset: usize,
        styles: ParamStyles,
    ) -> Option<QueryParameter> {
        let trimmed = text.trim();

        // Standalone ? parameter (JDBC style)
        if trimmed == "?" {
            if !styles.question_mark {
                return None;
            }
            return Some(QueryParameter {
                style: ParameterStyle::Positional(0),
                raw_text: trimmed.to_string(),
                byte_offset,
            });
        }

        // Positional parameter: $1, $2, etc.
        if let Some(rest) = trimmed.strip_prefix('$')
            && rest.chars().next().is_some_and(|c| c.is_ascii_digit())
            && let Ok(index) = rest.parse::<usize>()
        {
            if !styles.dollar_number {
                return None;
            }
            return Some(QueryParameter {
                style: ParameterStyle::Positional(index),
                raw_text: trimmed.to_string(),
                byte_offset,
            });
        }

        // Named parameter: :name, @name, etc. (?name is also supported as named)
        if let Some(prefix) = trimmed.chars().next()
            && (prefix == ':' || prefix == '@' || prefix == '?')
        {
            let allowed = match prefix {
                ':' => styles.colon_named,
                '@' => styles.at_named,
                '?' => styles.question_mark,
                _ => false,
            };
            if !allowed {
                return None;
            }
            let name = trimmed[1..].to_string();
            if !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphabetic() || c == '_')
            {
                return Some(QueryParameter {
                    style: ParameterStyle::Named(name),
                    raw_text: trimmed.to_string(),
                    byte_offset,
                });
            }
        }

        None
    }
}

/// Extract statement info at cursor position using thread-local parser.
///
/// Recognizes every placeholder style. Use [`extract_statement_info_with_styles`]
/// when the active dialect is known, so dialect operators (e.g. Postgres jsonb
/// `?`) are not mistaken for bind parameters.
///
/// # Arguments
/// * `text` - Full SQL text
/// * `cursor_pos` - Cursor position in characters (not bytes)
///
/// # Returns
/// The statement info, or None if no statement found
pub fn extract_statement_info(
    grammar: SqlGrammar,
    text: &Rope,
    cursor_pos: usize,
) -> Option<StatementInfo> {
    extract_statement_info_with_styles(grammar, text, cursor_pos, ParamStyles::all())
}

/// Extract statement info at cursor position, recognizing only the placeholder
/// styles enabled in `styles`.
pub fn extract_statement_info_with_styles(
    grammar: SqlGrammar,
    text: &Rope,
    cursor_pos: usize,
    styles: ParamStyles,
) -> Option<StatementInfo> {
    with_parser(grammar, |parser| {
        parser.extract_statement_at_cursor(text, cursor_pos, styles)
    })
}

/// Report whether the parse tree of `sql` contains a node of any of the given
/// tree-sitter kinds (e.g. `"keyword_drop"`). Keywords inside string literals
/// and comments are not nodes, so they never match. Returns `None` when the
/// text could not be parsed cleanly (parser unavailable or syntax errors), so
/// callers can fall back to a conservative textual check instead of trusting a
/// partial tree.
pub fn contains_node_kind(grammar: SqlGrammar, sql: &str, kinds: &[&str]) -> Option<bool> {
    fn walk(node: Node, kinds: &[&str]) -> bool {
        if kinds.contains(&node.kind()) {
            return true;
        }
        let mut cursor = node.walk();
        node.children(&mut cursor).any(|child| walk(child, kinds))
    }

    with_parser(grammar, |parser| {
        let tree = parser.parser.parse(sql, None)?;
        let root_node = tree.root_node();
        if root_node.has_error() {
            return None;
        }
        Some(walk(root_node, kinds))
    })
}

/// Byte ranges of the keyword tokens of `sql` that lie within `within`, in
/// order. The grammar names every keyword, type name and keyword literal
/// (`NULL`, `TRUE`) `keyword_*`, and nothing else, so string literals,
/// identifiers quoted or not, function names and comments are left out. A
/// statement still being typed parses with errors, and its keywords are
/// found inside them too. `None` when the grammar's parser is unavailable.
pub fn keyword_ranges(
    grammar: SqlGrammar,
    sql: &str,
    within: Range<usize>,
) -> Option<Vec<Range<usize>>> {
    fn walk(node: Node, within: &Range<usize>, ranges: &mut Vec<Range<usize>>) {
        let range = node.byte_range();
        if range.end <= within.start || range.start >= within.end {
            return;
        }
        if node.kind().starts_with("keyword_") {
            if range.start >= within.start && range.end <= within.end {
                ranges.push(range);
            }
            return;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk(child, within, ranges);
        }
    }

    with_parser(grammar, |parser| {
        let tree = parser.parser.parse(sql, None)?;
        let mut ranges = Vec::new();
        walk(tree.root_node(), &within, &mut ranges);
        Some(ranges)
    })
}

/// Extract the single line-oriented command at the cursor for non-SQL backends
/// (e.g. Redis), where statements are one-per-line rather than `;`-delimited and
/// there is no grammar to parse. Returns the trimmed text of the line containing
/// `cursor_byte_pos`, or `None` if that line is blank.
pub fn extract_command_at_cursor(text: &str, cursor_byte_pos: usize) -> Option<String> {
    let cursor = cursor_byte_pos.min(text.len());

    // Walk line spans (including their trailing newline) until we find the one
    // that contains the cursor. A cursor sitting exactly on a newline belongs to
    // the line it terminates.
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        let line_end = line_start + line.len();
        if cursor < line_end || line_end == text.len() {
            let trimmed = line.trim();
            return if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        line_start = line_end;
    }
    None
}

/// The SQL clause the cursor is currently in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlClause {
    Select,
    From,
    Where,
    Join,
    Set,
    OrderBy,
    GroupBy,
    Having,
    Insert,
    Update,
    Delete,
    Values,
    On,
}

/// Table alias information extracted from the AST
#[derive(Debug, Clone)]
pub struct TableAlias {
    pub table_name: String,
    pub alias: String,
}

/// Completion context extracted from tree-sitter AST
#[derive(Debug, Clone)]
pub struct CompletionContext {
    pub current_word: String,
    pub clause: Option<SqlClause>,
    pub table_aliases: Vec<TableAlias>,
    pub is_dot_notation: bool,
    pub dot_table_name: Option<String>,
    /// CTEs and derived tables (subqueries) referenced in the FROM clauses
    /// visible at the cursor, innermost query first.
    pub derived_relations: Vec<DerivedRelation>,
    /// Names of the CTEs the statement defines, in definition order.
    pub cte_names: Vec<String>,
    /// The innermost function call whose argument list contains the cursor,
    /// for signature help.
    pub enclosing_call: Option<EnclosingCall>,
}

/// A CTE or derived table (subquery in FROM) as a FROM clause references it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedRelation {
    /// The name the statement refers to it by: the alias, else the CTE name.
    pub name: String,
    /// Columns its select list names.
    pub columns: Vec<String>,
    /// Tables whose every column it selects with `*` or `t.*`, as written
    /// (possibly schema-qualified).
    pub all_columns_of: Vec<String>,
}

/// A function invocation whose parentheses surround the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnclosingCall {
    /// The unqualified function name as written (quotes stripped).
    pub name: String,
    /// Zero-based index of the argument the cursor is in.
    pub argument_index: usize,
    /// Byte offset of the opening parenthesis.
    pub open_paren: usize,
}

/// Extract completion context at cursor position using tree-sitter.
/// This replaces the hand-rolled parser in `completion/context.rs` with
/// an AST-based approach that correctly handles strings, comments, and
/// nested queries.
pub fn extract_completion_context(
    grammar: SqlGrammar,
    text: &Rope,
    cursor_byte_pos: usize,
) -> Option<CompletionContext> {
    with_parser(grammar, |parser| {
        let text_str: String = text.chunks().collect();
        let tree = parser.parser.parse(&text_str, None)?;
        let root_node = tree.root_node();

        // Find the statement containing the cursor
        let mut statements = Vec::new();
        parser.collect_statements(root_node, &mut statements);

        let statement_node = find_statement_at_cursor(&statements, cursor_byte_pos, root_node);

        let statement_range = if let Some(node) = statement_node {
            node.byte_range()
        } else {
            0..text_str.len()
        };

        let search_root = statement_node.unwrap_or(root_node);

        // Detect dot notation by checking if cursor is right after or within "identifier."
        let (is_dot_notation, dot_table_name) = detect_dot_notation(&text_str, cursor_byte_pos);

        // Extract current word by scanning backwards from cursor
        let current_word = extract_current_word_from_text(&text_str, cursor_byte_pos);

        let placeholder = current_word
            .is_empty()
            .then(|| with_cursor_placeholder(&text_str, cursor_byte_pos))
            .flatten()
            .and_then(|text| Some((parser.parser.parse(&text, None)?, text)));
        let scope = match &placeholder {
            Some((placeholder_tree, placeholder_text)) => relations_in_scope(
                parser,
                placeholder_tree.root_node(),
                placeholder_text,
                cursor_byte_pos,
                cursor_byte_pos,
            ),
            None => relations_in_scope(
                parser,
                root_node,
                &text_str,
                cursor_byte_pos,
                cursor_byte_pos.saturating_sub(1),
            ),
        };

        // Determine clause. Strategies in priority order:
        // 1. Check ERROR nodes near cursor for trailing keywords (incomplete SQL like
        //    "SELECT * FROM users WHERE " where WHERE is in an ERROR node)
        // 2. Walk the AST within the statement (works for complete SQL and also
        //    when cursor is just past the statement end in the same clause)
        // 3. Keyword scan as a last resort (scoped to statement text to avoid
        //    picking up keywords from string literals in other statements)
        let clamped_pos = cursor_byte_pos.min(search_root.byte_range().end);
        let clause = find_clause_in_error_nodes(root_node, &text_str, cursor_byte_pos)
            .or_else(|| determine_clause(search_root, &text_str, clamped_pos))
            .or_else(|| {
                let scan_start = statement_range.start;
                let scan_end = cursor_byte_pos.min(text_str.len());
                if scan_end > scan_start {
                    determine_clause_from_keywords(
                        &text_str[scan_start..scan_end],
                        scan_end - scan_start,
                    )
                } else {
                    None
                }
            });

        // While the user is typing the tree usually has ERROR nodes around the
        // cursor, and an unclosed `f(` never produces an `invocation` node, so
        // fall back to a textual scan when the AST cannot answer.
        let enclosing_call = find_enclosing_call(search_root, &text_str, cursor_byte_pos)
            .or_else(|| scan_enclosing_call(&text_str, statement_range.start, cursor_byte_pos));

        Some(CompletionContext {
            current_word,
            clause,
            table_aliases: scope.table_aliases,
            is_dot_notation,
            dot_table_name,
            derived_relations: scope.derived_relations,
            cte_names: scope.cte_names,
            enclosing_call,
        })
    })
}

/// Find the statement node containing the cursor, or the closest one
fn find_statement_at_cursor<'a>(
    statements: &[Node<'a>],
    cursor_byte_pos: usize,
    root_node: Node<'a>,
) -> Option<Node<'a>> {
    // First check if cursor is directly inside a statement
    for &statement in statements {
        let range = statement.byte_range();
        if range.start <= cursor_byte_pos && cursor_byte_pos <= range.end {
            return Some(statement);
        }
    }

    // Check ERROR nodes at the root level that might contain partial statements
    for i in 0..root_node.child_count() as u32 {
        if let Some(child) = root_node.child(i) {
            let range = child.byte_range();
            if range.start <= cursor_byte_pos && cursor_byte_pos <= range.end {
                // If the cursor is in an ERROR node, find the nearest statement before it
                if child.kind() == "ERROR" {
                    return statements
                        .iter()
                        .filter(|s| s.byte_range().end <= cursor_byte_pos)
                        .max_by_key(|s| s.byte_range().end)
                        .copied();
                }
            }
        }
    }

    // Find closest statement
    let mut best: Option<Node<'a>> = None;
    let mut best_distance = usize::MAX;
    for &statement in statements {
        let range = statement.byte_range();
        let distance = if cursor_byte_pos < range.start {
            range.start - cursor_byte_pos
        } else {
            cursor_byte_pos - range.end
        };
        if distance < best_distance {
            best_distance = distance;
            best = Some(statement);
        }
    }
    best
}

/// A table a statement reads from, with its alias when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    /// The table as written, quotes removed per part (`public.users`).
    pub table_name: String,
    pub alias: Option<String>,
}

/// The tables named in the FROM and JOIN clauses of the statement at
/// `cursor_byte_pos`, in order. Tables of subqueries and CTEs are left out:
/// they are not what the statement's own select list reads.
pub fn extract_relations(
    grammar: SqlGrammar,
    text: &Rope,
    cursor_byte_pos: usize,
) -> Vec<Relation> {
    with_parser(grammar, |parser| {
        let text_str: String = text.chunks().collect();
        let tree = parser.parser.parse(&text_str, None)?;
        let root_node = tree.root_node();
        let mut statements = Vec::new();
        parser.collect_statements(root_node, &mut statements);
        let search_root =
            find_statement_at_cursor(&statements, cursor_byte_pos, root_node).unwrap_or(root_node);
        let mut relations = Vec::new();
        collect_relations(search_root, &text_str, true, &mut relations);
        Some(relations)
    })
    .unwrap_or_default()
}

fn collect_relations(node: Node, source: &str, is_root: bool, out: &mut Vec<Relation>) {
    if !is_root && matches!(node.kind(), "subquery" | "cte") {
        return;
    }
    if node.kind() == "relation" {
        let mut table_name = None;
        let mut alias = None;
        for i in 0..node.child_count() as u32 {
            let Some(child) = node.child(i) else {
                continue;
            };
            let range = child.byte_range();
            if range.end > source.len() {
                continue;
            }
            match child.kind() {
                "object_reference" => {
                    table_name = Some(normalize_object_reference(&source[range]));
                }
                "identifier" => alias = Some(strip_identifier_quotes(&source[range]).to_string()),
                _ => {}
            }
        }
        if let Some(table_name) = table_name {
            out.push(Relation { table_name, alias });
        }
    }
    for i in 0..node.child_count() as u32 {
        if let Some(child) = node.child(i) {
            collect_relations(child, source, false, out);
        }
    }
}

/// Text of a node.
fn node_text<'a>(node: Node, source: &'a str) -> &'a str {
    let range = node.byte_range();
    source.get(range).unwrap_or("")
}

/// First direct child of the given kind.
fn first_child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    (0..node.child_count() as u32)
        .filter_map(|i| node.child(i))
        .find(|child| child.kind() == kind)
}

/// The text of the last `identifier` descendant in document order. For a column
/// projection this is the column name (`a`), the qualified name's tail (`t.a` ->
/// `a`), or the alias (`x AS y` -> `y`).
fn last_identifier_text(node: Node, source: &str) -> Option<String> {
    let mut found: Option<String> = None;
    collect_last_identifier(node, source, &mut found);
    found
}

fn collect_last_identifier(node: Node, source: &str, found: &mut Option<String>) {
    if node.kind() == "identifier" {
        *found = Some(node_text(node, source).to_string());
    }
    for i in 0..node.child_count() as u32 {
        if let Some(child) = node.child(i) {
            collect_last_identifier(child, source, found);
        }
    }
}

/// Find the `select` clause node belonging directly to `node`'s query, without
/// descending into nested subqueries or CTEs.
fn find_select_clause<'a>(node: Node<'a>) -> Option<Node<'a>> {
    for i in 0..node.child_count() as u32 {
        let Some(child) = node.child(i) else { continue };
        match child.kind() {
            "select" => return Some(child),
            "subquery" | "cte" => continue,
            _ => {
                if let Some(found) = find_select_clause(child) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Whether `name` is the identifier [`with_cursor_placeholder`] inserted.
fn is_cursor_placeholder(name: &str) -> bool {
    ident_eq(name, CURSOR_PLACEHOLDER)
}

/// `source` with [`CURSOR_PLACEHOLDER`] inserted at the cursor. Typing `u.` or
/// leaving a select list empty breaks the statement apart, and tree-sitter
/// then drops the FROM clause into ERROR nodes that hold no relations. With an
/// identifier where the user is about to type one, the statement parses whole.
fn with_cursor_placeholder(source: &str, cursor_byte_pos: usize) -> Option<String> {
    let before = source.get(..cursor_byte_pos)?;
    let after = source.get(cursor_byte_pos..)?;
    Some(format!("{before}{CURSOR_PLACEHOLDER}{after}"))
}

/// The relations visible at the cursor and the statement's CTEs.
#[derive(Default)]
struct ScopeRelations {
    table_aliases: Vec<TableAlias>,
    derived_relations: Vec<DerivedRelation>,
    cte_names: Vec<String>,
}

/// Collect what completion needs to know about the relations of the statement
/// at `cursor_byte_pos`. `anchor` is a byte inside the token at the cursor.
fn relations_in_scope(
    parser: &SqlStatementParser,
    root: Node,
    source: &str,
    cursor_byte_pos: usize,
    anchor: usize,
) -> ScopeRelations {
    let mut statements = Vec::new();
    parser.collect_statements(root, &mut statements);
    let statement = find_statement_at_cursor(&statements, cursor_byte_pos, root).unwrap_or(root);

    let mut cte_definitions = Vec::new();
    collect_cte_definitions(statement, source, &mut cte_definitions);

    let mut scope = ScopeRelations::default();
    for block in scope_blocks(statement, anchor) {
        let mut relations = Vec::new();
        collect_relation_nodes(block, &mut relations);
        for relation in relations {
            let Some(resolved) = resolve_relation(relation, source, &cte_definitions) else {
                continue;
            };
            if let Some(table_name) = resolved.table_name {
                scope.table_aliases.push(TableAlias {
                    table_name,
                    alias: resolved.name.clone(),
                });
            }
            if let Some(derived) = resolved.derived
                && !scope
                    .derived_relations
                    .iter()
                    .any(|existing| existing.name == derived.name)
            {
                scope.derived_relations.push(derived);
            }
        }
    }
    scope.cte_names = cte_definitions
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    scope
}

/// The queries whose FROM relations are visible at `anchor`, innermost first.
/// A subquery in a WHERE or select list sees the relations of the queries
/// around it; a CTE body and a derived table see only their own.
fn scope_blocks<'a>(statement: Node<'a>, anchor: usize) -> Vec<Node<'a>> {
    let mut blocks = Vec::new();
    let mut current = statement.descendant_for_byte_range(anchor, anchor + 1);
    while let Some(node) = current {
        match node.kind() {
            "statement" => blocks.push(node),
            "subquery" => {
                blocks.push(node);
                if node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "relation")
                {
                    break;
                }
            }
            "cte" => break,
            _ => {}
        }
        if node.id() == statement.id() {
            break;
        }
        current = node.parent();
    }
    if blocks.is_empty() {
        blocks.push(statement);
    }
    blocks
}

/// The relations in `node`'s own FROM, UPDATE and DELETE clauses, leaving out
/// those of nested subqueries and CTE bodies.
fn collect_relation_nodes<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
    for i in 0..node.child_count() as u32 {
        let Some(child) = node.child(i) else { continue };
        match child.kind() {
            "cte" | "subquery" => {}
            "relation" => out.push(child),
            // `DELETE FROM t` names its table without a `relation` node.
            "object_reference" if node.kind() == "from" => out.push(child),
            _ => collect_relation_nodes(child, out),
        }
    }
}

/// A relation as the statement refers to it.
struct ResolvedRelation {
    /// The alias, or the table or CTE name when there is none.
    name: String,
    /// The schema-qualified name of a table or CTE, `None` for a subquery.
    table_name: Option<String>,
    /// The columns of a CTE or subquery.
    derived: Option<DerivedRelation>,
}

fn resolve_relation(
    node: Node,
    source: &str,
    cte_definitions: &[DerivedRelation],
) -> Option<ResolvedRelation> {
    let (object_reference, alias) = if node.kind() == "object_reference" {
        (Some(node), None)
    } else {
        let alias = node
            .child_by_field_name("alias")
            .map(|alias| strip_identifier_quotes(node_text(alias, source)).to_string())
            .filter(|alias| !is_cursor_placeholder(alias));
        (first_child_of_kind(node, "object_reference"), alias)
    };

    if let Some(object_reference) = object_reference {
        let table_name = normalize_object_reference(node_text(object_reference, source));
        if table_name.is_empty() || is_cursor_placeholder(&table_name) {
            return None;
        }
        let name = alias.unwrap_or_else(|| {
            table_name
                .rsplit('.')
                .next()
                .unwrap_or(&table_name)
                .to_string()
        });
        let derived = cte_definitions
            .iter()
            .find(|definition| ident_eq(&definition.name, &table_name))
            .map(|definition| DerivedRelation {
                name: name.clone(),
                ..definition.clone()
            });
        return Some(ResolvedRelation {
            name,
            table_name: Some(table_name),
            derived,
        });
    }

    let subquery = first_child_of_kind(node, "subquery")?;
    let name = alias?;
    let (columns, all_columns_of) = projection(subquery, source, cte_definitions);
    Some(ResolvedRelation {
        derived: Some(DerivedRelation {
            name: name.clone(),
            columns,
            all_columns_of,
        }),
        name,
        table_name: None,
    })
}

/// Map each CTE definition to its columns, in definition order so a CTE can
/// select `*` from the ones before it.
fn collect_cte_definitions(node: Node, source: &str, out: &mut Vec<DerivedRelation>) {
    if node.kind() == "cte"
        && let Some(name_node) = first_child_of_kind(node, "identifier")
    {
        let name = node_text(name_node, source).to_string();
        if !is_cursor_placeholder(&name) {
            let mut tree_cursor = node.walk();
            let listed: Vec<String> = node
                .children_by_field_name("argument", &mut tree_cursor)
                .map(|argument| node_text(argument, source).to_string())
                .filter(|column| !is_cursor_placeholder(column))
                .collect();
            let (columns, all_columns_of) = if listed.is_empty() {
                projection(node, source, out)
            } else {
                (listed, Vec::new())
            };
            out.push(DerivedRelation {
                name,
                columns,
                all_columns_of,
            });
        }
    }
    for i in 0..node.child_count() as u32 {
        if let Some(child) = node.child(i) {
            collect_cte_definitions(child, source, out);
        }
    }
}

/// The columns the query rooted at `node` (a `cte` or `subquery`) projects:
/// the names it selects, and the tables it selects every column of with `*`.
fn projection(
    node: Node,
    source: &str,
    cte_definitions: &[DerivedRelation],
) -> (Vec<String>, Vec<String>) {
    let mut columns = Vec::new();
    let mut all_columns_of = Vec::new();
    let Some(select_expression) = find_select_clause(node)
        .and_then(|select| first_child_of_kind(select, "select_expression"))
    else {
        return (columns, all_columns_of);
    };

    for i in 0..select_expression.child_count() as u32 {
        let Some(term) = select_expression.child(i) else {
            continue;
        };
        if term.kind() != "term" {
            continue;
        }
        let Some(value) = term.child_by_field_name("value") else {
            continue;
        };
        if value.kind() == "all_fields" {
            let qualifier = first_child_of_kind(value, "object_reference")
                .map(|reference| normalize_object_reference(node_text(reference, source)));
            expand_all_fields(
                node,
                source,
                cte_definitions,
                qualifier.as_deref(),
                &mut columns,
                &mut all_columns_of,
            );
        } else if let Some(name) = projected_name(term, value, source)
            && !is_cursor_placeholder(&name)
        {
            columns.push(name);
        }
    }
    (columns, all_columns_of)
}

/// The name a select-list term gets: its alias, the column it reads, or the
/// function it calls, as PostgreSQL names them. Other expressions get a name
/// no one types (`?column?`), so they are left out.
fn projected_name(term: Node, value: Node, source: &str) -> Option<String> {
    if let Some(alias) = term.child_by_field_name("alias") {
        return Some(node_text(alias, source).to_string());
    }
    match value.kind() {
        "field" => value
            .child_by_field_name("name")
            .map(|name| node_text(name, source).to_string()),
        "invocation" => first_child_of_kind(value, "object_reference")
            .and_then(|reference| reference.child_by_field_name("name"))
            .map(|name| node_text(name, source).to_string()),
        _ => None,
    }
}

/// Resolve a `*` (or `qualifier.*`) in the select list of `node` to the
/// relations of its FROM clause.
fn expand_all_fields(
    node: Node,
    source: &str,
    cte_definitions: &[DerivedRelation],
    qualifier: Option<&str>,
    columns: &mut Vec<String>,
    all_columns_of: &mut Vec<String>,
) {
    let mut relations = Vec::new();
    collect_relation_nodes(node, &mut relations);
    for relation in relations {
        let Some(resolved) = resolve_relation(relation, source, cte_definitions) else {
            continue;
        };
        if let Some(qualifier) = qualifier
            && !ident_eq(qualifier, &resolved.name)
            && resolved
                .table_name
                .as_deref()
                .is_none_or(|table_name| !ident_eq(qualifier, table_name))
        {
            continue;
        }
        match (resolved.derived, resolved.table_name) {
            (Some(derived), _) => {
                columns.extend(derived.columns);
                all_columns_of.extend(derived.all_columns_of);
            }
            (None, Some(table_name)) => all_columns_of.push(table_name),
            (None, None) => {}
        }
    }
}

/// Normalize a possibly-quoted, possibly schema-qualified object reference by
/// quote-stripping each dot-separated part (`[dbo].[Order]` -> `dbo.Order`,
/// `"public"."Users"` -> `public.Users`) so it matches the cache's unquoted,
/// dotted keys.
fn normalize_object_reference(reference: &str) -> String {
    reference
        .split('.')
        .map(strip_identifier_quotes)
        .collect::<Vec<_>>()
        .join(".")
}

/// Strip a single pair of surrounding SQL quote characters from an identifier:
/// double quotes (ANSI/PostgreSQL), backticks (MySQL), or square brackets
/// (MSSQL, `[dbo]`). Quoted identifiers preserve case and may contain characters
/// the bare-word scanner stops on, so callers normalize by removing the quotes
/// before matching against the metadata cache (whose keys are stored unquoted).
pub fn strip_identifier_quotes(ident: &str) -> &str {
    let bytes = ident.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if matches!((first, last), (b'"', b'"') | (b'`', b'`') | (b'[', b']')) {
            return &ident[1..ident.len() - 1];
        }
    }
    ident
}

/// Case-insensitive equality for SQL identifiers. Unquoted identifiers are
/// case-folded by every supported engine, so alias/CTE/schema matching must
/// ignore case (`FROM Users u ... u.` should resolve). Surrounding quotes are
/// stripped first so `"Users"` and `users` compare equal at the boundary where
/// the cache already holds unquoted names.
pub fn ident_eq(a: &str, b: &str) -> bool {
    strip_identifier_quotes(a).eq_ignore_ascii_case(strip_identifier_quotes(b))
}

/// Scan backwards from `end` over the bytes to the start of the identifier that
/// ends there, understanding the three quoting styles. A trailing closing quote
/// (`"`, `` ` ``, `]`) consumes back to its matching opening quote; otherwise a
/// bare run of `[A-Za-z0-9_]` is consumed. Returns the start index (== `end`
/// when there is no identifier immediately before `end`).
fn identifier_start(bytes: &[u8], end: usize) -> usize {
    if end == 0 {
        return 0;
    }
    let closing = bytes[end - 1];
    let opening = match closing {
        b'"' => Some(b'"'),
        b'`' => Some(b'`'),
        b']' => Some(b'['),
        _ => None,
    };
    if let Some(open) = opening {
        // Walk back to the matching opening quote.
        let mut pos = end - 1;
        while pos > 0 && bytes[pos - 1] != open {
            pos -= 1;
        }
        // Include the opening quote itself if found.
        return pos.saturating_sub(1);
    }

    let mut pos = end;
    while pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
        pos -= 1;
    }
    pos
}

/// Detect dot notation by scanning backwards from cursor.
/// Returns (is_dot, optional_table_name). The returned table name is
/// quote-stripped so quoted identifiers (`"Order".`, `` `tbl`. ``, `[dbo].`)
/// resolve against the unquoted cache keys.
fn detect_dot_notation(text: &str, cursor_byte_pos: usize) -> (bool, Option<String>) {
    let before_cursor = &text[..cursor_byte_pos.min(text.len())];
    let trimmed = before_cursor.as_bytes();

    // Skip the partial word being typed after the dot (bare or quoted).
    let pos = identifier_start(trimmed, trimmed.len());

    // Check if there's a dot immediately before it.
    if pos > 0 && trimmed[pos - 1] == b'.' {
        let dot_pos = pos - 1;
        // Extract the (possibly quoted) identifier before the dot.
        let ident_start = identifier_start(trimmed, dot_pos);
        if ident_start < dot_pos {
            let table_name = std::str::from_utf8(&trimmed[ident_start..dot_pos])
                .ok()
                .map(|s| strip_identifier_quotes(s).to_string());
            return (true, table_name);
        }
        return (true, None);
    }

    (false, None)
}

/// Extract the current word being typed at cursor position.
fn extract_current_word_from_text(text: &str, cursor_byte_pos: usize) -> String {
    let before = &text[..cursor_byte_pos.min(text.len())];
    for (byte_offset, ch) in before.char_indices().rev() {
        if !(ch.is_alphanumeric() || ch == '_') {
            let start = byte_offset + ch.len_utf8();
            return before[start..].to_string();
        }
    }
    before.to_string()
}

/// Determine the SQL clause at the cursor position by walking the AST.
fn determine_clause(root: Node, source: &str, cursor_byte_pos: usize) -> Option<SqlClause> {
    // Find the deepest named node at (or just before) the cursor position
    let node = find_deepest_node_at(root, cursor_byte_pos);

    // Walk up from that node to find the enclosing clause
    let mut current = Some(node);
    while let Some(node) = current {
        let clause = match node.kind() {
            "select" => Some(SqlClause::Select),
            "from" => {
                // "from" contains "where", "join", etc. as children.
                // Check if cursor is in a more specific child clause.
                if let Some(specific) = find_specific_clause_in_from(node, source, cursor_byte_pos)
                {
                    Some(specific)
                } else {
                    Some(SqlClause::From)
                }
            }
            // DuckDB's `FROM t SELECT ...` holds its relations, the select
            // list and the later clauses as direct children.
            "from_first_select" => {
                if let Some(specific) = find_specific_clause_in_from(node, source, cursor_byte_pos)
                {
                    Some(specific)
                } else if (0..node.child_count() as u32)
                    .filter_map(|i| node.child(i))
                    .any(|child| {
                        child.kind() == "keyword_select" && child.end_byte() <= cursor_byte_pos
                    })
                {
                    Some(SqlClause::Select)
                } else {
                    Some(SqlClause::From)
                }
            }
            "where" => Some(SqlClause::Where),
            "join" => {
                // Check if we're in the ON part
                if is_cursor_in_on_clause(node, cursor_byte_pos) {
                    Some(SqlClause::On)
                } else {
                    Some(SqlClause::Join)
                }
            }
            "order_by" => Some(SqlClause::OrderBy),
            "group_by" => Some(SqlClause::GroupBy),
            "having" => Some(SqlClause::Having),
            "insert" => Some(SqlClause::Insert),
            "update" => {
                // Check if we're in the SET part
                if is_cursor_after_keyword(source, node, "SET", cursor_byte_pos) {
                    Some(SqlClause::Set)
                } else {
                    Some(SqlClause::Update)
                }
            }
            "delete" => Some(SqlClause::Delete),
            "values" => Some(SqlClause::Values),
            "set" => Some(SqlClause::Set),
            _ => None,
        };

        if clause.is_some() {
            return clause;
        }
        current = node.parent();
    }

    None
}

/// Check ERROR nodes at the root level for trailing SQL keywords.
/// When typing incomplete SQL like "SELECT * FROM users WHERE ", tree-sitter
/// puts trailing keywords in ERROR nodes separate from the statement node.
fn find_clause_in_error_nodes(
    root_node: Node,
    source: &str,
    cursor_byte_pos: usize,
) -> Option<SqlClause> {
    let mut best_clause: Option<SqlClause> = None;
    let mut best_pos: usize = 0;

    for i in 0..root_node.child_count() as u32 {
        if let Some(child) = root_node.child(i) {
            // Only look at ERROR nodes that are at or before the cursor
            if child.kind() != "ERROR" || child.byte_range().start > cursor_byte_pos {
                continue;
            }
            // Scan keyword children within the ERROR node
            for j in 0..child.child_count() as u32 {
                if let Some(kw_node) = child.child(j) {
                    let range = kw_node.byte_range();
                    if range.start > cursor_byte_pos || range.end > source.len() {
                        continue;
                    }
                    if range.start >= best_pos {
                        let clause = match kw_node.kind() {
                            "keyword_select" => Some(SqlClause::Select),
                            "keyword_from" => Some(SqlClause::From),
                            "keyword_where" => Some(SqlClause::Where),
                            "keyword_join" => Some(SqlClause::Join),
                            "keyword_inner" | "keyword_left" | "keyword_right" => {
                                Some(SqlClause::Join)
                            }
                            "keyword_on" => Some(SqlClause::On),
                            "keyword_having" => Some(SqlClause::Having),
                            "keyword_set" => Some(SqlClause::Set),
                            "keyword_and" | "keyword_or" => {
                                // AND/OR don't change the clause, skip
                                None
                            }
                            _ => None,
                        };
                        if let Some(c) = clause {
                            best_pos = range.start;
                            best_clause = Some(c);
                        }
                    }
                }
            }
        }
    }

    best_clause
}

/// Walk up from the node at the cursor to the innermost `invocation` whose
/// parentheses contain the cursor, counting the commas before it.
fn find_enclosing_call(root: Node, source: &str, cursor_byte_pos: usize) -> Option<EnclosingCall> {
    let mut node = root.descendant_for_byte_range(cursor_byte_pos, cursor_byte_pos)?;
    loop {
        if node.kind() == "invocation"
            && let Some(call) = call_from_invocation(node, source, cursor_byte_pos)
        {
            return Some(call);
        }
        node = node.parent()?;
    }
}

fn call_from_invocation(node: Node, source: &str, cursor_byte_pos: usize) -> Option<EnclosingCall> {
    let mut cursor = node.walk();
    let mut open_paren = None;
    let mut close_paren = None;
    let mut name = None;
    for child in node.children(&mut cursor) {
        match child.kind() {
            "object_reference" if name.is_none() => {
                name = last_identifier_text(child, source)
                    .map(|text| strip_identifier_quotes(&text).to_string());
            }
            "(" if open_paren.is_none() => open_paren = Some(child.start_byte()),
            ")" => close_paren = Some(child.start_byte()),
            _ => {}
        }
    }
    let open_paren = open_paren?;
    if cursor_byte_pos <= open_paren {
        return None;
    }
    if close_paren.is_some_and(|close| cursor_byte_pos > close) {
        return None;
    }
    // Error recovery can drop a trailing `,` from the node when the last
    // argument is still empty, so count the commas in the text instead.
    let argument_index = call_tokens(source, open_paren + 1, cursor_byte_pos)
        .into_iter()
        .fold(
            (0usize, 0usize),
            |(depth, commas), (_, token)| match token {
                CallToken::Open => (depth + 1, commas),
                CallToken::Close => (depth.saturating_sub(1), commas),
                CallToken::Comma if depth == 0 => (depth, commas + 1),
                CallToken::Comma => (depth, commas),
            },
        )
        .1;
    Some(EnclosingCall {
        name: name?,
        argument_index,
        open_paren,
    })
}

#[derive(Clone, Copy)]
enum CallToken {
    Open,
    Close,
    Comma,
}

/// The parentheses and commas in `source[start..end]` that are not inside a
/// string literal, quoted identifier or comment. Tokenised forwards because a
/// backwards scan cannot tell an opening quote from a closing one.
fn call_tokens(source: &str, start: usize, end: usize) -> Vec<(usize, CallToken)> {
    let end = end.min(source.len());
    let start = start.min(end);
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = start;
    while index < end {
        let byte = bytes[index];
        match byte {
            b'\'' | b'"' | b'`' => {
                index += 1;
                while index < end && bytes[index] != byte {
                    index += 1;
                }
                index += 1;
            }
            b'[' => {
                while index < end && bytes[index] != b']' {
                    index += 1;
                }
                index += 1;
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                while index < end && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < end && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                    index += 1;
                }
                index += 2;
            }
            b'(' => {
                tokens.push((index, CallToken::Open));
                index += 1;
            }
            b')' => {
                tokens.push((index, CallToken::Close));
                index += 1;
            }
            b',' => {
                tokens.push((index, CallToken::Comma));
                index += 1;
            }
            _ => index += 1,
        }
    }
    tokens
}

/// Keywords that take a parenthesised list but are not function calls, so an
/// unclosed `IN (` or `VALUES (` must not produce signature help.
const NON_CALL_KEYWORDS: &[&str] = &[
    "IN",
    "VALUES",
    "EXISTS",
    "OVER",
    "AS",
    "FROM",
    "SELECT",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "ON",
    "JOIN",
    "BY",
    "SET",
    "INTO",
    "UNION",
    "ALL",
    "ANY",
    "SOME",
    "THEN",
    "ELSE",
    "WHEN",
    "CASE",
    "INSERT",
    "UPDATE",
    "DELETE",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "RETURNING",
    "WITH",
    "USING",
    "BETWEEN",
    "LIKE",
    "ILIKE",
    "IS",
    "DISTINCT",
    "PARTITION",
    "FILTER",
    "WITHIN",
    "GROUP",
    "ORDER",
    "TABLE",
    "INDEX",
    "VIEW",
    "REFERENCES",
    "CHECK",
    "PRIMARY",
    "KEY",
    "UNIQUE",
    "FOREIGN",
    "CONSTRAINT",
    "DEFAULT",
    "LATERAL",
];

/// Textual fallback for [`find_enclosing_call`]: scan backwards from the cursor
/// to the nearest unbalanced `(` preceded by an identifier, skipping string
/// literals, quoted identifiers and comments. Counts the top-level commas
/// between that paren and the cursor.
fn scan_enclosing_call(
    source: &str,
    statement_start: usize,
    cursor_byte_pos: usize,
) -> Option<EnclosingCall> {
    let tokens = call_tokens(source, statement_start, cursor_byte_pos);
    let bytes = source.as_bytes();

    let mut depth = 0usize;
    let mut commas = 0usize;
    for (offset, token) in tokens.iter().rev() {
        match token {
            CallToken::Close => depth += 1,
            CallToken::Comma if depth == 0 => commas += 1,
            CallToken::Comma => {}
            CallToken::Open if depth > 0 => depth -= 1,
            CallToken::Open => {
                let name_end = source[..*offset].trim_end().len();
                let name_start = identifier_start(bytes, name_end);
                let name = strip_identifier_quotes(&source[name_start..name_end]);
                if name.is_empty()
                    || NON_CALL_KEYWORDS
                        .iter()
                        .any(|keyword| keyword.eq_ignore_ascii_case(name))
                {
                    // Not a call: a grouping or keyword paren. Keep looking
                    // outward, resetting the argument count for that level.
                    commas = 0;
                    continue;
                }
                let name = name.rsplit('.').next().unwrap_or(name).to_string();
                return Some(EnclosingCall {
                    name,
                    argument_index: commas,
                    open_paren: *offset,
                });
            }
        }
    }
    None
}

/// Find the deepest named node at or just before the cursor position.
fn find_deepest_node_at(node: Node, cursor_byte_pos: usize) -> Node {
    let mut best = node;
    for i in 0..node.child_count() as u32 {
        if let Some(child) = node.child(i) {
            let range = child.byte_range();
            // Allow nodes that start at or before cursor and end at or after cursor,
            // or nodes that end just before cursor (for trailing whitespace cases)
            if range.start <= cursor_byte_pos && cursor_byte_pos <= range.end {
                best = find_deepest_node_at(child, cursor_byte_pos);
            } else if range.end <= cursor_byte_pos && range.end + 1 >= cursor_byte_pos {
                // Cursor is right after this node
                if child.is_named() {
                    best = child;
                }
            }
        }
    }
    best
}

/// Within a "from" node, check for more specific child clauses.
fn find_specific_clause_in_from(
    from_node: Node,
    _source: &str,
    cursor_byte_pos: usize,
) -> Option<SqlClause> {
    for i in 0..from_node.child_count() as u32 {
        if let Some(child) = from_node.child(i) {
            let range = child.byte_range();
            if range.start <= cursor_byte_pos && cursor_byte_pos <= range.end {
                match child.kind() {
                    "where" => return Some(SqlClause::Where),
                    "join" => {
                        if is_cursor_in_on_clause(child, cursor_byte_pos) {
                            return Some(SqlClause::On);
                        }
                        return Some(SqlClause::Join);
                    }
                    "order_by" => return Some(SqlClause::OrderBy),
                    "group_by" => return Some(SqlClause::GroupBy),
                    "having" => return Some(SqlClause::Having),
                    _ => {
                        // Recurse for nested structures
                        if let Some(clause) =
                            find_specific_clause_in_from(child, _source, cursor_byte_pos)
                        {
                            return Some(clause);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Check if cursor is within the ON part of a JOIN
fn is_cursor_in_on_clause(join_node: Node, cursor_byte_pos: usize) -> bool {
    for i in 0..join_node.child_count() as u32 {
        if let Some(child) = join_node.child(i)
            && child.kind() == "keyword_on"
            && cursor_byte_pos > child.byte_range().end
        {
            return true;
        }
    }
    false
}

/// Check if cursor is after a specific keyword within a node
fn is_cursor_after_keyword(
    source: &str,
    node: Node,
    keyword: &str,
    cursor_byte_pos: usize,
) -> bool {
    let node_text = &source[node.byte_range()];
    if let Some(kw_offset) = keyword_positions(node_text, keyword).next() {
        let absolute_offset = node.byte_range().start + kw_offset + keyword.len();
        return cursor_byte_pos >= absolute_offset;
    }
    false
}

/// The byte offsets at which `keyword` (upper case) stands in `text` as a
/// whole word, ignoring case. The text is upper cased only in ASCII so the
/// offsets stay those of `text`: full upper casing changes the length of
/// letters such as 'ΐ'.
fn keyword_positions<'a>(text: &'a str, keyword: &'a str) -> impl Iterator<Item = usize> + 'a {
    // Letters of any script belong to a name (`fromÅr`), while a
    // non-breaking space or other symbol ends it.
    fn is_word_char(character: char) -> bool {
        character.is_alphanumeric() || character == '_'
    }
    let upper = text.to_ascii_uppercase();
    upper
        .match_indices(keyword)
        .map(|(position, _)| position)
        .collect::<Vec<_>>()
        .into_iter()
        .filter(move |&position| {
            let after = position + keyword.len();
            text[..position]
                .chars()
                .next_back()
                .is_none_or(|character| !is_word_char(character))
                && text[after..]
                    .chars()
                    .next()
                    .is_none_or(|character| !is_word_char(character))
        })
}

/// Fallback clause detection from raw text when AST has ERROR nodes.
/// Scans for the last SQL keyword before cursor position.
fn determine_clause_from_keywords(source: &str, cursor_byte_pos: usize) -> Option<SqlClause> {
    let mut end = cursor_byte_pos.min(source.len());
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    let text = &source[..end];

    // Keywords to search for, ordered by multi-word first
    const CLAUSE_KEYWORDS: &[(&str, SqlClause)] = &[
        ("ORDER BY", SqlClause::OrderBy),
        ("GROUP BY", SqlClause::GroupBy),
        ("INNER JOIN", SqlClause::Join),
        ("LEFT JOIN", SqlClause::Join),
        ("RIGHT JOIN", SqlClause::Join),
        ("OUTER JOIN", SqlClause::Join),
        ("SELECT", SqlClause::Select),
        ("FROM", SqlClause::From),
        ("WHERE", SqlClause::Where),
        ("JOIN", SqlClause::Join),
        ("HAVING", SqlClause::Having),
        ("SET", SqlClause::Set),
        ("UPDATE", SqlClause::Update),
        ("INSERT", SqlClause::Insert),
        ("DELETE", SqlClause::Delete),
        ("INTO", SqlClause::Insert),
        ("VALUES", SqlClause::Values),
        ("ON", SqlClause::On),
    ];

    let mut best_pos: Option<usize> = None;
    let mut best_clause: Option<SqlClause> = None;

    for (keyword, clause) in CLAUSE_KEYWORDS {
        if let Some(pos) = keyword_positions(text, keyword).last()
            && best_pos.is_none_or(|bp| pos > bp)
        {
            best_pos = Some(pos);
            best_clause = Some(*clause);
        }
    }

    best_clause
}

#[cfg(test)]
mod tests {
    use super::*;
    use blanco_core::DatabaseType;

    fn keywords(grammar: SqlGrammar, sql: &str) -> Vec<&str> {
        keyword_ranges(grammar, sql, 0..sql.len())
            .expect("parser")
            .into_iter()
            .map(|range| &sql[range])
            .collect()
    }

    #[test]
    fn keyword_ranges_leave_out_names_literals_and_comments() {
        let sql = "select count(*) as Total, 'select' from \"From\" f \
                   where f.Name is not null and f.ok = true -- select\n";
        assert_eq!(
            keywords(SqlGrammar::PostgreSql, sql),
            [
                "select", "as", "from", "where", "is", "not", "null", "and", "true"
            ]
        );
        // Type names are keywords too.
        assert_eq!(
            keywords(
                SqlGrammar::PostgreSql,
                "create table t (at timestamp with time zone not null)"
            ),
            [
                "create",
                "table",
                "timestamp",
                "with",
                "time",
                "zone",
                "not",
                "null"
            ]
        );
        assert_eq!(
            keywords(SqlGrammar::MariaDb, "select `select`, ifnull(a, 0) from t"),
            ["select", "from"]
        );
        assert_eq!(
            keywords(SqlGrammar::TSql, "select top 5 [Top] from t with (nolock)"),
            ["select", "top", "from", "with", "nolock"]
        );
        assert_eq!(
            keywords(SqlGrammar::DuckDb, "from t select a qualify a = 1"),
            ["from", "select", "qualify"]
        );
    }

    #[test]
    fn keyword_ranges_stay_within_the_range_and_survive_errors() {
        let sql = "select 1; select a from t";
        let second = sql.find("select a").expect("second statement");
        let ranges =
            keyword_ranges(SqlGrammar::PostgreSql, sql, second..sql.len()).expect("parser");
        let found: Vec<&str> = ranges.iter().map(|range| &sql[range.clone()]).collect();
        assert_eq!(found, ["select", "from"]);
        assert!(ranges.iter().all(|range| range.start >= second));

        // A keyword the range cuts through is left alone.
        assert_eq!(
            keyword_ranges(SqlGrammar::PostgreSql, sql, 2..sql.len()).expect("parser")[0],
            second..second + "select".len()
        );

        // MariaDB's grammar does not parse ON DUPLICATE KEY UPDATE without a
        // VALUES list, yet the words still come out as keywords.
        let unfinished = "insert into t select 1 on duplicate key update";
        assert_eq!(
            keywords(SqlGrammar::MariaDb, unfinished),
            [
                "insert",
                "into",
                "select",
                "on",
                "duplicate",
                "key",
                "update"
            ]
        );
    }

    #[test]
    fn every_highlights_query_compiles_against_its_grammar() {
        for grammar in SqlGrammar::ALL {
            if let Err(error) =
                tree_sitter::Query::new(&language(grammar), highlights_query(grammar))
            {
                panic!("{grammar:?}: {error}");
            }
        }
    }

    #[test]
    fn duckdb_from_first_clauses() {
        let sql = "FROM selections SELECT b WHERE a = 1";
        let clause_at = |marker: &str| {
            let text = Rope::from_str(sql);
            let cursor = sql.find(marker).expect("marker") + marker.len();
            extract_completion_context(SqlGrammar::DuckDb, &text, cursor)
                .and_then(|context| context.clause)
        };
        assert_eq!(clause_at("selec"), Some(SqlClause::From));
        assert_eq!(clause_at("SELECT b"), Some(SqlClause::Select));
        assert_eq!(clause_at("a ="), Some(SqlClause::Where));
    }

    fn clause_at_marker(sql: &str) -> Option<SqlClause> {
        let cursor = sql.find('|').expect("marker");
        let text = Rope::from_str(&sql.replace('|', ""));
        extract_completion_context(SqlGrammar::PostgreSql, &text, cursor)
            .and_then(|context| context.clause)
    }

    #[test]
    fn clause_detection_survives_letters_that_grow_in_upper_case() {
        clause_at_marker("WITH x AS (SELECT 'ΐΐΐΐΐΐΐΐ' FROM |");
        clause_at_marker("foo 'ΐΐΐΐΐΐΐΐΐΐΐΐ' INTO |");
        assert_eq!(
            determine_clause_from_keywords("SELECT 'ΐΐΐΐ' FROM ", 24),
            Some(SqlClause::From)
        );
    }

    #[test]
    fn keywords_inside_names_are_not_clauses() {
        assert_eq!(
            clause_at_marker("UPDATE assets | SET a = 1"),
            clause_at_marker("UPDATE things | SET a = 1")
        );
        assert_eq!(
            clause_at_marker("UPDATE settings | SET a = 1"),
            clause_at_marker("UPDATE things | SET a = 1")
        );
        assert_eq!(
            determine_clause_from_keywords("SELECT a FROM t WHERE offset_set = ", 35),
            Some(SqlClause::Where)
        );
        let after_non_breaking_space = "SELECT a FROM t WHERE\u{a0}";
        assert_eq!(
            determine_clause_from_keywords(
                after_non_breaking_space,
                after_non_breaking_space.len()
            ),
            Some(SqlClause::Where)
        );
        let inside_name = "SELECT a FROM t WHEREår ";
        assert_eq!(
            determine_clause_from_keywords(inside_name, inside_name.len()),
            Some(SqlClause::From)
        );
    }

    fn create_test_parser() -> SqlStatementParser {
        SqlStatementParser::new(SqlGrammar::PostgreSql).expect("Failed to create test parser")
    }

    /// Enclosing call at the `|` marker in `sql`, as (name, argument index).
    fn enclosing_call_at(sql: &str) -> Option<(String, usize)> {
        let cursor = sql.find('|').expect("marker");
        let text = Rope::from_str(&sql.replace('|', ""));
        extract_completion_context(SqlGrammar::PostgreSql, &text, cursor)
            .expect("context")
            .enclosing_call
            .map(|call| (call.name, call.argument_index))
    }

    #[test]
    fn enclosing_call_complete_invocation() {
        assert_eq!(
            enclosing_call_at("SELECT SPLIT_PART(a, ',', |) FROM t"),
            Some(("SPLIT_PART".into(), 2))
        );
        assert_eq!(
            enclosing_call_at("SELECT SPLIT_PART(|a, ',', 1) FROM t"),
            Some(("SPLIT_PART".into(), 0))
        );
    }

    #[test]
    fn enclosing_call_incomplete_invocation() {
        assert_eq!(
            enclosing_call_at("SELECT SPLIT_PART(|"),
            Some(("SPLIT_PART".into(), 0))
        );
        assert_eq!(
            enclosing_call_at("SELECT SPLIT_PART(name, |"),
            Some(("SPLIT_PART".into(), 1))
        );
        assert_eq!(
            enclosing_call_at("SELECT * FROM users WHERE split_part(email, '@', | "),
            Some(("split_part".into(), 2))
        );
    }

    #[test]
    fn enclosing_call_nested_and_string_commas() {
        assert_eq!(
            enclosing_call_at("SELECT COALESCE(NULLIF(a, |), b) FROM t"),
            Some(("NULLIF".into(), 1))
        );
        assert_eq!(
            enclosing_call_at("SELECT COALESCE(NULLIF(a, b), |) FROM t"),
            Some(("COALESCE".into(), 1))
        );
        assert_eq!(
            enclosing_call_at("SELECT f('a,b', |"),
            Some(("f".into(), 1))
        );
        assert_eq!(
            enclosing_call_at("SELECT f(\"x,y\", (1, 2), |"),
            Some(("f".into(), 2))
        );
    }

    #[test]
    fn enclosing_call_outside_or_keyword_parens() {
        assert_eq!(enclosing_call_at("SELECT f(a) |FROM t"), None);
        assert_eq!(enclosing_call_at("SELECT |f(a) FROM t"), None);
        assert_eq!(enclosing_call_at("SELECT * FROM t WHERE id IN (1, |"), None);
        assert_eq!(enclosing_call_at("INSERT INTO t VALUES (1, |"), None);
        assert_eq!(
            enclosing_call_at("SELECT * FROM t WHERE (a = 1 AND |"),
            None
        );
        assert_eq!(
            enclosing_call_at("SELECT * FROM t WHERE id IN (SELECT lower(|"),
            Some(("lower".into(), 0))
        );
    }

    #[test]
    fn enclosing_call_schema_qualified_and_quoted() {
        assert_eq!(
            enclosing_call_at("SELECT public.myfn(|"),
            Some(("myfn".into(), 0))
        );
        assert_eq!(
            enclosing_call_at("SELECT public.myfn(1, |) FROM t"),
            Some(("myfn".into(), 1))
        );
        assert_eq!(
            enclosing_call_at("SELECT \"MyFn\"(|"),
            Some(("MyFn".into(), 0))
        );
    }

    #[test]
    fn strip_identifier_quotes_handles_all_dialects() {
        assert_eq!(strip_identifier_quotes("\"Order\""), "Order");
        assert_eq!(strip_identifier_quotes("`tbl`"), "tbl");
        assert_eq!(strip_identifier_quotes("[dbo]"), "dbo");
        assert_eq!(strip_identifier_quotes("plain"), "plain");
        // Mismatched or single char left untouched.
        assert_eq!(strip_identifier_quotes("\""), "\"");
        assert_eq!(strip_identifier_quotes("[t\""), "[t\"");
    }

    #[test]
    fn ident_eq_is_case_and_quote_insensitive() {
        assert!(ident_eq("Users", "users"));
        assert!(ident_eq("\"Users\"", "users"));
        assert!(ident_eq("u", "U"));
        assert!(!ident_eq("users", "orders"));
    }

    #[test]
    fn detect_dot_notation_handles_quoted_identifiers() {
        // Double-quoted (ANSI/Postgres)
        let text = "SELECT * FROM \"Order\".";
        assert_eq!(
            detect_dot_notation(text, text.len()),
            (true, Some("Order".to_string()))
        );
        // Backtick (MySQL) with a partial column typed after the dot
        let text = "SELECT `tbl`.na";
        assert_eq!(
            detect_dot_notation(text, text.len()),
            (true, Some("tbl".to_string()))
        );
        // Bracketed (MSSQL)
        let text = "SELECT [T].";
        assert_eq!(
            detect_dot_notation(text, text.len()),
            (true, Some("T".to_string()))
        );
        // Bare identifier still works
        let text = "SELECT u.";
        assert_eq!(
            detect_dot_notation(text, text.len()),
            (true, Some("u".to_string()))
        );
        // No dot
        let text = "SELECT foo";
        assert_eq!(detect_dot_notation(text, text.len()), (false, None));
    }

    #[test]
    fn command_at_cursor_returns_line_under_cursor() {
        let text = "GET foo\nHGETALL bar\nLRANGE q 0 -1\n";
        // Cursor on the second line (byte offset within "HGETALL bar").
        let cursor = text.find("bar").unwrap();
        assert_eq!(
            extract_command_at_cursor(text, cursor),
            Some("HGETALL bar".to_string())
        );
    }

    #[test]
    fn command_at_cursor_trims_and_skips_blank_lines() {
        let text = "  GET foo  \n\nSET k v\n";
        assert_eq!(
            extract_command_at_cursor(text, 0),
            Some("GET foo".to_string())
        );
        // Cursor on the blank middle line yields nothing.
        let blank = text.find("\n\n").unwrap() + 1;
        assert_eq!(extract_command_at_cursor(text, blank), None);
    }

    #[test]
    fn command_at_cursor_handles_cursor_past_end() {
        let text = "PING";
        assert_eq!(
            extract_command_at_cursor(text, 999),
            Some("PING".to_string())
        );
    }

    /// Helper to convert character position to byte position for tests
    fn char_to_byte_pos(text: &Rope, char_pos: usize) -> usize {
        if char_pos < text.len_chars() {
            text.char_to_byte_idx(char_pos)
        } else {
            text.len()
        }
    }

    #[test]
    fn test_simple_select() {
        let mut parser = create_test_parser();
        let text = Rope::from_str("SELECT * FROM users;");
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 10),
            ParamStyles::all(),
        );

        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT * FROM users");
    }

    #[test]
    fn test_insert_with_semicolon_in_string() {
        let mut parser = create_test_parser();
        let text = Rope::from_str("INSERT INTO orders (a) VALUES ('hello;');");
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 25),
            ParamStyles::all(),
        );

        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "INSERT INTO orders (a) VALUES ('hello;')");
    }

    #[test]
    fn test_multiple_statements() {
        let mut parser = create_test_parser();
        let text = Rope::from_str(
            "SELECT * FROM table1; INSERT INTO table2 (col) VALUES ('test;'); UPDATE table3 SET col = 'value';",
        );

        // Test cursor in first statement
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 10),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        assert!(
            result
                .unwrap()
                .text
                .trim()
                .starts_with("SELECT * FROM table1")
        );

        // Test cursor in second statement
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 50),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(
            info.text.trim(),
            "INSERT INTO table2 (col) VALUES ('test;')"
        );

        // Test cursor in third statement
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 85),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert!(info.text.trim().starts_with("UPDATE table3"));
    }

    #[test]
    fn test_comments_with_semicolons() {
        let mut parser = create_test_parser();
        let text = Rope::from_str("SELECT * FROM users -- This comment has a semicolon;");
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 15),
            ParamStyles::all(),
        );

        assert!(result.is_some());
        let info = result.unwrap();
        // Should extract the SELECT statement part
        assert!(info.text.trim().contains("SELECT * FROM users"));
        // Comment may or may not be included depending on tree-sitter parsing
        // The important part is that the comment semicolon doesn't break statement detection
    }

    #[test]
    fn test_incomplete_statement() {
        let mut parser = create_test_parser();
        let text = Rope::from_str("SELECT * FROM users WHERE id = 1");
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );

        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT * FROM users WHERE id = 1");
    }

    #[test]
    fn test_empty_text() {
        let mut parser = create_test_parser();
        let text = Rope::from_str("");
        let result = parser.extract_statement_at_cursor(&text, 0, ParamStyles::all());
        assert!(result.is_none());
    }

    #[test]
    fn test_cursor_before_semicolon() {
        let mut parser = create_test_parser();
        let text = Rope::from_str("SELECT * FROM users;");

        // Position cursor just before the semicolon (after 'users')
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 18),
            ParamStyles::all(),
        );
        assert!(
            result.is_some(),
            "Should extract statement when cursor is before semicolon"
        );
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT * FROM users");

        // Also test at the semicolon position
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 19),
            ParamStyles::all(),
        );
        assert!(
            result.is_some(),
            "Should extract statement when cursor is at semicolon position"
        );
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT * FROM users");
    }

    #[test]
    fn test_cursor_before_semicolon_with_whitespace() {
        let mut parser = create_test_parser();
        let text = Rope::from_str("SELECT * FROM users   ;");

        // Position cursor at the first space after 'users'
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 16),
            ParamStyles::all(),
        );
        assert!(
            result.is_some(),
            "Should extract statement when cursor is before whitespace and semicolon"
        );
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT * FROM users");
    }

    #[test]
    fn test_unicode_statement() {
        let mut parser = create_test_parser();
        // Test with Unicode characters (emoji and non-ASCII) in a valid SQL statement
        let text = Rope::from_str("SELECT * FROM testing WHERE text_col = '🏠';");

        // Position cursor in the middle of the statement
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );

        assert!(
            result.is_some(),
            "Should extract statement with Unicode characters"
        );
        let info = result.unwrap();

        assert!(info.byte_range.start < info.byte_range.end);
        assert_eq!(
            info.text.trim(),
            "SELECT * FROM testing WHERE text_col = '🏠'"
        );
    }

    #[test]
    fn test_multiline_statements() {
        let mut parser = create_test_parser();
        let text = Rope::from_str(
            "INSERT INTO orders (a)
VALUES ('hello;');

SELECT * FROM users; -- some comment

DELETE FROM users WHERE id = 1;",
        );

        // Test cursor on first line (INSERT)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 5),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(
            info.text.trim().replace('\n', " "),
            "INSERT INTO orders (a) VALUES ('hello;')"
        );

        // Test cursor on second line (VALUES part of INSERT)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 30),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(
            info.text.trim().replace('\n', " "),
            "INSERT INTO orders (a) VALUES ('hello;')"
        );

        // Test cursor on third line (empty line after INSERT semicolon)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 40),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        // The INSERT statement is still the closest at this position
        assert!(info.text.trim().contains("INSERT INTO orders"));

        // Test cursor on fourth line (SELECT)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 45),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT * FROM users");

        // Test cursor on fifth line (comment after SELECT)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 60),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        // Should still return the SELECT statement even with cursor in comment
        assert!(info.text.trim().contains("SELECT * FROM users"));

        // Test cursor on sixth line (empty line before DELETE)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 80),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "DELETE FROM users WHERE id = 1");

        // Test cursor on seventh line (DELETE)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 85),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "DELETE FROM users WHERE id = 1");
    }

    #[test]
    fn test_mixed_formatting_statements() {
        let mut parser = create_test_parser();
        // Test statements with various formatting styles
        let text = Rope::from_str(
            "  CREATE TABLE test (
            id INTEGER PRIMARY KEY,
            name TEXT
        );  -- Create test table

        UPDATE test SET name = 'test' WHERE id = 1;

        DROP TABLE test;",
        );

        // Test cursor in CREATE (first line)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 4),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        // Multi-line CREATE statement may not include the semicolon
        assert!(info.text.trim().starts_with("CREATE TABLE test"));

        // Test cursor in CREATE (middle)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 30),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert!(info.text.trim().starts_with("CREATE TABLE test"));

        // Test cursor in UPDATE
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 120),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(
            info.text.trim(),
            "UPDATE test SET name = 'test' WHERE id = 1"
        );

        // Test cursor in DROP
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 175),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "DROP TABLE test");
    }

    #[test]
    fn test_no_whitespace_between_statements() {
        let mut parser = create_test_parser();
        // Test statements with minimal whitespace
        let text =
            Rope::from_str("SELECT a FROM b;INSERT INTO c VALUES (1);DELETE FROM d WHERE e = 2;");

        // Test cursor in SELECT
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 5),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT a FROM b");

        // Test cursor in INSERT (position 20)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "INSERT INTO c VALUES (1)");

        // Test cursor in DELETE (position 45, well into DELETE)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 45),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "DELETE FROM d WHERE e = 2");
    }

    #[test]
    fn test_update_with_uuid_string() {
        let mut parser = create_test_parser();
        // This query caused a panic: byte index 177 is out of bounds
        // The issue was that tree-sitter returned a node with byte range extending beyond text length
        let text = Rope::from_str(
            "UPDATE alternative_images ai SET updated_at = NOW() WHERE id = 'f893fd7a-45a2-4747-a726-5561bb4735ec'",
        );

        // Test cursor at various positions in the statement
        for cursor_pos in [0, 10, 30, 50, 70, 90, text.len().saturating_sub(1)] {
            let result = parser.extract_statement_at_cursor(
                &text,
                char_to_byte_pos(&text, cursor_pos),
                ParamStyles::all(),
            );
            assert!(
                result.is_some(),
                "Should extract statement at cursor position {}",
                cursor_pos
            );
            let info = result.unwrap();
            assert_eq!(
                info.text.trim(),
                "UPDATE alternative_images ai SET updated_at = NOW() WHERE id = 'f893fd7a-45a2-4747-a726-5561bb4735ec'"
            );

            // Should have no parameters
            assert!(info.parameters.is_empty());
        }
    }

    #[test]
    fn test_parameter_extraction_with_special_characters() {
        let mut parser = create_test_parser();
        // Test that single character named params don't panic
        // Note: :a is NOT recognized as a parameter by tree-sitter SQL grammar
        let text = Rope::from_str("SELECT * FROM users WHERE name = :a");

        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.text.trim(), "SELECT * FROM users WHERE name = :a");
        // tree-sitter doesn't classify :a as a parameter node
        assert_eq!(info.parameters.len(), 0);

        // Test with positional parameter (PostgreSQL style)
        // Note: $1 IS recognized as a positional_parameter by tree-sitter
        let text = Rope::from_str("SELECT * FROM users WHERE id = $1");
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        // PostgreSQL $1 IS recognized
        assert_eq!(info.parameters.len(), 1);
        assert_eq!(info.parameters[0].raw_text, "$1");
        matches!(info.parameters[0].style, ParameterStyle::Positional(1));

        // Test with multiple parameters
        let text = Rope::from_str("SELECT * FROM users WHERE id = $1 AND name = $2");
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.parameters.len(), 2);
        // Parameters are sorted in ascending byte offset order (for user display)
        assert_eq!(info.parameters[0].raw_text, "$1");
        assert_eq!(info.parameters[1].raw_text, "$2");
        // Verify byte offsets are in ascending order
        assert!(info.parameters[0].byte_offset < info.parameters[1].byte_offset);
    }

    #[test]
    fn test_parameter_extraction_bound_parameter() {
        let mut parser = create_test_parser();
        // Test with ? style parameter
        // Note: ? IS recognized as a bind_parameter by tree-sitter SQL grammar
        let text = Rope::from_str("SELECT * FROM users WHERE id = ?");

        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        // ? IS recognized as a bind_parameter
        assert_eq!(info.parameters.len(), 1);
        assert_eq!(info.parameters[0].raw_text, "?");
        // ? parameters get sequential positional indices starting at 1
        assert_eq!(info.parameters[0].style, ParameterStyle::Positional(1));

        // Test with multiple ? parameters
        let text = Rope::from_str("SELECT * FROM users WHERE id = ? AND name = ?");
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 20),
            ParamStyles::all(),
        );
        assert!(result.is_some());
        let info = result.unwrap();
        // Multiple ? are recognized as separate bind_parameter nodes with sequential indices
        assert_eq!(info.parameters.len(), 2);
        assert_eq!(info.parameters[0].style, ParameterStyle::Positional(1));
        assert_eq!(info.parameters[1].style, ParameterStyle::Positional(2));
    }

    #[test]
    fn statements_from_the_grammar_fork_parse_cleanly() {
        for sql in [
            "DROP TRIGGER product_change_trigger_products ON products;",
            "DROP TABLE a, b;",
            "BEGIN;",
            "ROLLBACK TO SAVEPOINT before_change;",
            "GRANT SELECT ON products TO reporting;",
            "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO NOTHING;",
            "SELECT a FROM t ORDER BY a NULLS FIRST FOR UPDATE SKIP LOCKED;",
        ] {
            assert_eq!(
                contains_node_kind(SqlGrammar::PostgreSql, sql, &["ERROR"]),
                Some(false),
                "expected a clean parse of {sql}"
            );
        }
    }

    #[test]
    fn test_select_above_cte() {
        for grammar in [SqlGrammar::MariaDb, SqlGrammar::PostgreSql] {
            assert_select_above_cte(grammar);
        }
    }

    fn assert_select_above_cte(grammar: SqlGrammar) {
        let mut parser = SqlStatementParser::new(grammar).expect("Failed to create test parser");
        let text = Rope::from_str(
            "SELECT * FROM ps_customer
WHERE id_shop = 3
ORDER BY date_add DESC
LIMIT 100;


WITH customer_addresses AS (
    SELECT
        c.id_customer,
        JSON_ARRAYAGG(
            JSON_OBJECT(
                'ID', UUID_v7(),
                'OrganizationName', a.company
            )
        ) AS addresses
    FROM ps_customer c
    INNER JOIN ps_orders o ON o.id_customer = c.id_customer
    LEFT JOIN ps_address a ON a.id_customer = c.id_customer AND a.deleted = 0
    WHERE c.email IS NOT NULL AND c.email != ''
    GROUP BY c.id_customer
)",
        );

        // Test cursor inside the first SELECT statement (position 10)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 10),
            ParamStyles::all(),
        );
        assert!(
            result.is_some(),
            "Should extract first SELECT when cursor is inside it, even with CTE below"
        );
        let info = result.unwrap();
        assert!(info.text.trim().contains("SELECT * FROM ps_customer"));

        // Test cursor at different positions in first statement
        for cursor_pos in [30, 50, 70] {
            let result = parser.extract_statement_at_cursor(
                &text,
                char_to_byte_pos(&text, cursor_pos),
                ParamStyles::all(),
            );
            assert!(
                result.is_some(),
                "Should extract first SELECT at cursor position {}",
                cursor_pos
            );
            let info = result.unwrap();
            assert!(info.text.trim().contains("SELECT * FROM ps_customer"));
        }

        // Test cursor inside the WITH/CTE statement (position around 150)
        let result = parser.extract_statement_at_cursor(
            &text,
            char_to_byte_pos(&text, 150),
            ParamStyles::all(),
        );
        assert!(
            result.is_some(),
            "Should extract CTE statement when cursor is inside it"
        );
        let info = result.unwrap();
        assert!(info.text.trim().contains("WITH customer_addresses"));
    }

    #[test]
    fn test_postgres_jsonb_question_mark_not_a_parameter() {
        let mut parser = create_test_parser();
        // In Postgres, `?` is the jsonb key-exists operator, not a placeholder.
        let text = Rope::from_str("SELECT * FROM events WHERE data ? 'key'");

        let pg = DatabaseType::PostgreSQL.parameter_styles();
        let result = parser.extract_statement_at_cursor(&text, char_to_byte_pos(&text, 10), pg);
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(
            info.parameters.len(),
            0,
            "Postgres `?` jsonb operator must not be treated as a parameter"
        );

        // The same text under a `?`-using dialect (e.g. MySQL) still detects it.
        let mysql = DatabaseType::MySQL.parameter_styles();
        let result = parser.extract_statement_at_cursor(&text, char_to_byte_pos(&text, 10), mysql);
        let info = result.unwrap();
        assert_eq!(info.parameters.len(), 1);
        assert_eq!(info.parameters[0].raw_text, "?");
    }

    #[test]
    fn test_postgres_dollar_parameter_still_detected() {
        let mut parser = create_test_parser();
        // `$1` remains a valid Postgres placeholder even with `?` disabled.
        let text = Rope::from_str("SELECT * FROM users WHERE id = $1");

        let pg = DatabaseType::PostgreSQL.parameter_styles();
        let result = parser.extract_statement_at_cursor(&text, char_to_byte_pos(&text, 20), pg);
        let info = result.unwrap();
        assert_eq!(info.parameters.len(), 1);
        assert_eq!(info.parameters[0].raw_text, "$1");
    }

    #[test]
    fn test_mysql_dollar_number_not_a_parameter() {
        let mut parser = create_test_parser();
        // MySQL has no `$1` positional placeholders, so it must not be detected.
        let text = Rope::from_str("SELECT * FROM users WHERE id = $1");

        let mysql = DatabaseType::MySQL.parameter_styles();
        let result = parser.extract_statement_at_cursor(&text, char_to_byte_pos(&text, 20), mysql);
        let info = result.unwrap();
        assert_eq!(info.parameters.len(), 0);
    }

    #[test]
    fn test_postgres_jsonb_question_mark_with_dollar_parameter() {
        let mut parser = create_test_parser();
        // Mixing a jsonb `?` operator with a real `$1` placeholder: only `$1`
        // should be surfaced as a parameter.
        let text = Rope::from_str("SELECT * FROM events WHERE data ? 'key' AND id = $1");

        let pg = DatabaseType::PostgreSQL.parameter_styles();
        let result = parser.extract_statement_at_cursor(&text, char_to_byte_pos(&text, 10), pg);
        let info = result.unwrap();
        assert_eq!(info.parameters.len(), 1);
        assert_eq!(info.parameters[0].raw_text, "$1");
    }

    #[test]
    fn relations_of_the_statement_without_subqueries() {
        let sql = "SELECT 1;\nSELECT * FROM public.\"Users\" u JOIN orders ON true \
                   WHERE u.id IN (SELECT x FROM other)";
        let rope = Rope::from_str(sql);
        let relations = extract_relations(SqlGrammar::PostgreSql, &rope, sql.find('*').unwrap());
        assert_eq!(
            relations,
            [
                Relation {
                    table_name: "public.Users".into(),
                    alias: Some("u".into()),
                },
                Relation {
                    table_name: "orders".into(),
                    alias: None,
                },
            ]
        );
    }
}
