//! Conservative classification of statements into reads and writes, used to
//! enforce read-only connections and to confirm writes on production
//! connections. The classifier errs on the side of "write": anything it does
//! not positively recognise as a read is treated as a write, so an unknown
//! statement is blocked on a read-only connection rather than let through.

use crate::DatabaseType;
use crate::dialect::{HashComments, Lexing};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementAccess {
    Read,
    Write,
}

/// Leading keywords that never modify data. `WITH` is handled separately
/// because a CTE can feed an INSERT/UPDATE/DELETE.
const SQL_READ_KEYWORDS: &[&str] = &[
    "SELECT",
    "SHOW",
    "EXPLAIN",
    "DESCRIBE",
    "DESC",
    "VALUES",
    "TABLE",
    "USE",
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "END",
    "SET",
    "RESET",
    "CHECKPOINT",
    "ANALYZE",
    // Only drops the session's own state (temporary tables, prepared
    // statements), which `transaction_control_kinds` reports for agents
    // sharing the session.
    "DISCARD",
    "EXISTS",
    // DuckDB's reads: a query may start with its FROM clause, and SUMMARIZE,
    // PIVOT and UNPIVOT are queries.
    "FROM",
    "SUMMARIZE",
    "PIVOT",
    "UNPIVOT",
];

/// Keywords that mark a data-modifying CTE body.
const SQL_WRITE_KEYWORDS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "UPSERT", "CREATE", "ALTER", "DROP",
    "TRUNCATE", "COPY", "IMPORT",
];

/// Write keywords that are also functions (`replace(text, from, to)`,
/// `truncate(number, digits)`, MySQL's `insert(text, ...)`). None of their
/// statements has a parenthesis right after the keyword, except a `MERGE`
/// action's `INSERT (...)`, where `MERGE` itself already counts.
const SQL_WRITE_KEYWORDS_AND_FUNCTIONS: &[&str] = &["INSERT", "REPLACE", "TRUNCATE"];

/// Words an executable comment may hold and still read: modifiers of a SELECT,
/// which neither start a statement nor write.
const EXECUTABLE_COMMENT_READ_WORDS: &[&str] = &[
    "SQL_NO_CACHE",
    "SQL_CACHE",
    "SQL_CALC_FOUND_ROWS",
    "SQL_SMALL_RESULT",
    "SQL_BIG_RESULT",
    "SQL_BUFFER_RESULT",
    "HIGH_PRIORITY",
    "STRAIGHT_JOIN",
];

/// Words that start a statement which may write, beyond the write keywords,
/// looked for where a read may hold another statement: anywhere on SQL
/// Server, which needs no `;` between statements, so `SELECT 1 EXEC sp_x`
/// runs both, and in a `BEGIN ... END` block.
const EMBEDDED_STATEMENT_VERBS: &[&str] = &[
    "EXEC",
    "EXECUTE",
    "CALL",
    "GRANT",
    "REVOKE",
    "DENY",
    "KILL",
    "DBCC",
    "SHUTDOWN",
    "RECONFIGURE",
    "BACKUP",
    "RESTORE",
    "BULK",
    "DISABLE",
    "ENABLE",
    "WRITETEXT",
    "UPDATETEXT",
    "RECEIVE",
    "SEND",
    "MOVE",
    "SETUSER",
    "ADD",
    "CONVERSATION",
    "DIALOG",
];

/// Whether the write keyword at `index` names no statement: `FOR UPDATE`
/// locks rows, a qualified word (`dbo.Import`) is a name, and on SQL Server
/// the keywords that start no T-SQL statement are names.
fn names_no_statement(words: &[Word], index: usize, rules: Rules) -> bool {
    let word = &words[index];
    let locks_rows = word.text == "UPDATE"
        && !rules.statements_without_separator
        && matches!(words[index - 1].text.as_str(), "FOR" | "KEY");
    locks_rows
        || word.after == Some('.')
        || word.followed_by == Some('.')
        || (rules.statements_without_separator
            && NOT_SQL_SERVER_STATEMENTS.contains(&word.text.as_str()))
}

/// Write keywords that start no T-SQL statement, so are names on SQL Server
/// (`REPLACE(a, 'x', 'y')`, a `Call` table).
const NOT_SQL_SERVER_STATEMENTS: &[&str] = &["CALL", "COPY", "IMPORT", "UPSERT", "REPLACE"];

/// Whether the unreserved verb at `index` starts a statement there, by the
/// word its statement needs beside it: `SEND ON CONVERSATION`, `MOVE
/// CONVERSATION`, `ENABLE TRIGGER`, `ADD SIGNATURE`, `BEGIN DIALOG`, `END
/// CONVERSATION`, `RECEIVE TOP (1)` or `RECEIVE *`. Anywhere else such a word
/// is a name (`SELECT Enable, Send FROM Settings`).
fn starts_statement_in_context(words: &[Word], index: usize) -> bool {
    let word = &words[index];
    let previous = words[index - 1].text.as_str();
    let next = words.get(index + 1).map(|next| next.text.as_str());
    match word.text.as_str() {
        "SEND" => next == Some("ON"),
        // `OPENROWSET(BULK 'file', ...)` reads a file.
        "BULK" => next == Some("INSERT"),
        "MOVE" => next == Some("CONVERSATION"),
        "ENABLE" | "DISABLE" => next == Some("TRIGGER"),
        "ADD" => matches!(next, Some("SIGNATURE" | "COUNTERSIGNATURE")),
        "CONVERSATION" | "DIALOG" => matches!(previous, "BEGIN" | "END"),
        "RECEIVE" => next == Some("TOP") || word.followed_by == Some('*'),
        _ => true,
    }
}

/// The words of SQL Server's transaction statements, which it runs wherever
/// they stand in a batch (`SELECT 1 COMMIT`). `BEGIN` counts when `TRAN`,
/// `TRANSACTION` or `DISTRIBUTED` follows, since alone it opens a block.
const SQL_SERVER_TRANSACTION_WORDS: &[&str] = &["COMMIT", "ROLLBACK", "SAVE"];

/// Words that start the statement after a `WITH` clause's CTEs.
const MAIN_STATEMENT_VERBS: &[&str] = &["SELECT", "VALUES", "TABLE", "FROM"];

/// Words of a `WITH` clause after which a name follows: a CTE's, or a
/// column of a `SEARCH` or `CYCLE` clause (`CYCLE n SET values USING path`).
const WITH_NAME_POSITIONS: &[&str] = &[
    "WITH",
    "RECURSIVE",
    "BY",
    "SET",
    "USING",
    "CYCLE",
    "TO",
    "DEFAULT",
];

/// The statements SQL Server reads with. Any other first word of a batch
/// may be a procedure it calls without `EXEC` (`Reset 'x'`), so only these
/// count as reads there.
const SQL_SERVER_READ_KEYWORDS: &[&str] = &[
    "SELECT",
    "DECLARE",
    "PRINT",
    // Control flow and cursors, reserved words, so no procedure's name. The
    // statements they hold are looked for anywhere in the batch.
    "IF",
    "ELSE",
    "WHILE",
    "BREAK",
    "CONTINUE",
    "RETURN",
    "THROW",
    "RAISERROR",
    "OPEN",
    "FETCH",
    "CLOSE",
    "DEALLOCATE",
    "SET",
    "USE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "END",
    "CHECKPOINT",
];

/// SQLite pragmas that only read when given an argument (`PRAGMA
/// table_info(users)`). Any other pragma with an argument or a value sets
/// something, as DuckDB's `PRAGMA create_fts_index(...)` does.
const READING_PRAGMAS: &[&str] = &[
    "TABLE_INFO",
    "TABLE_XINFO",
    "TABLE_LIST",
    "INDEX_LIST",
    "INDEX_INFO",
    "INDEX_XINFO",
    "FOREIGN_KEY_LIST",
    "FOREIGN_KEY_CHECK",
    "INTEGRITY_CHECK",
    "QUICK_CHECK",
    "STORAGE_INFO",
    "SHOW",
];

/// Pragmas that write without an argument.
const WRITING_PRAGMAS: &[&str] = &["OPTIMIZE", "INCREMENTAL_VACUUM"];

/// Read keywords whose statements cannot hold another statement, so a write
/// keyword in them is a name (`SHOW CREATE TABLE`, `SHOW GRANTS`).
const SELF_CONTAINED_READ_KEYWORDS: &[&str] = &["SHOW"];

/// Scopes in a `SET` that change the server rather than the session (MySQL's
/// `SET GLOBAL`, `SET PERSIST`, `SET @@GLOBAL.x`), right after `SET`, after a
/// `,` that starts another assignment or after `@@`.
const SET_SERVER_WORDS: &[&str] = &["GLOBAL", "PERSIST", "PERSIST_ONLY"];

/// Words right after `SET` that store something: `SET PASSWORD`, `SET
/// DEFAULT ROLE`.
const SET_STORING_WORDS: &[&str] = &["PASSWORD", "DEFAULT"];

/// Words right after `RESET` that discard server state (MySQL's binary logs,
/// replica state, persisted variables, query cache) rather than a session
/// setting.
const RESET_SERVER_WORDS: &[&str] = &["MASTER", "SLAVE", "REPLICA", "BINARY", "PERSIST", "QUERY"];

/// Leading keywords of statements that begin, end or roll back a
/// transaction. They do not write by themselves, but they act on whatever
/// transaction the session holds.
const TRANSACTION_CONTROL_KEYWORDS: &[&str] = &[
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "END",
    "SAVEPOINT",
    "RELEASE",
];

/// What the classifier needs to know of a backend's SQL.
#[derive(Clone, Copy)]
struct Rules {
    /// The ways the server may lex a statement. A statement counts as a
    /// write when it is one in any of them, so a write cannot hide in what
    /// one reading takes for a string or a comment.
    lexings: &'static [Lexing],
    statements_without_separator: bool,
    go_batches: bool,
    read_keywords: &'static [&'static str],
}

impl Rules {
    fn of(driver: DatabaseType) -> Self {
        let dialect = driver.dialect();
        Self {
            lexings: dialect.lexings(),
            statements_without_separator: dialect.runs_statements_without_separator(),
            go_batches: dialect.separates_batches_with_go(),
            // SQL Server is the backend that calls a procedure named by a
            // batch's first word, as it is the one without separators.
            read_keywords: if dialect.runs_statements_without_separator() {
                SQL_SERVER_READ_KEYWORDS
            } else {
                SQL_READ_KEYWORDS
            },
        }
    }
}

/// The kind of write a statement with an unrecognised executable comment is.
const EXECUTABLE_COMMENT_KIND: &str = "/*! ... */";

/// Redis commands that only read. Everything else (SET, DEL, HSET, FLUSHALL,
/// CONFIG SET, EVAL, ...) counts as a write.
const REDIS_READ_COMMANDS: &[&str] = &[
    "GET",
    "MGET",
    "GETRANGE",
    "STRLEN",
    "GETBIT",
    "BITCOUNT",
    "BITPOS",
    "EXISTS",
    "TYPE",
    "TTL",
    "PTTL",
    "EXPIRETIME",
    "PEXPIRETIME",
    "KEYS",
    "SCAN",
    "RANDOMKEY",
    "DBSIZE",
    "INFO",
    "PING",
    "ECHO",
    "TIME",
    "SELECT",
    "DUMP",
    "OBJECT",
    "MEMORY",
    "LASTSAVE",
    "ROLE",
    "LOLWUT",
    "HELLO",
    "AUTH",
    "HGET",
    "HMGET",
    "HGETALL",
    "HKEYS",
    "HVALS",
    "HLEN",
    "HEXISTS",
    "HSCAN",
    "HSTRLEN",
    "HRANDFIELD",
    "LRANGE",
    "LLEN",
    "LINDEX",
    "LPOS",
    "SMEMBERS",
    "SISMEMBER",
    "SMISMEMBER",
    "SCARD",
    "SSCAN",
    "SRANDMEMBER",
    "SINTER",
    "SINTERCARD",
    "SUNION",
    "SDIFF",
    "ZRANGE",
    "ZRANGEBYSCORE",
    "ZREVRANGE",
    "ZREVRANGEBYSCORE",
    "ZRANGEBYLEX",
    "ZREVRANGEBYLEX",
    "ZCARD",
    "ZCOUNT",
    "ZLEXCOUNT",
    "ZSCORE",
    "ZMSCORE",
    "ZRANK",
    "ZREVRANK",
    "ZSCAN",
    "ZRANDMEMBER",
    "ZINTER",
    "ZINTERCARD",
    "ZUNION",
    "ZDIFF",
    "XRANGE",
    "XREVRANGE",
    "XLEN",
    "XREAD",
    "XINFO",
    "XPENDING",
    "PFCOUNT",
    "GEOPOS",
    "GEODIST",
    "GEOHASH",
    "GEOSEARCH",
    "GEORADIUS_RO",
    "GEORADIUSBYMEMBER_RO",
    "COMMAND",
    "CLIENT",
    "CONFIG",
    "SLOWLOG",
    "LATENCY",
    "MONITOR",
    "WAIT",
    "TOUCH",
    "SORT_RO",
    "BITFIELD_RO",
    "EVAL_RO",
    "EVALSHA_RO",
    "FCALL_RO",
    "SUBSCRIBE",
    "PSUBSCRIBE",
    "SSUBSCRIBE",
    "PUBSUB",
];

/// Sub-commands of otherwise read-only container commands that do write.
const REDIS_WRITE_SUBCOMMANDS: &[(&str, &str)] = &[
    ("CONFIG", "SET"),
    ("CONFIG", "REWRITE"),
    ("CONFIG", "RESETSTAT"),
    ("CLIENT", "KILL"),
    ("CLIENT", "PAUSE"),
    ("CLIENT", "SETNAME"),
    ("CLIENT", "UNBLOCK"),
    ("MEMORY", "PURGE"),
    ("OBJECT", "FREQ"),
    ("SLOWLOG", "RESET"),
    ("LATENCY", "RESET"),
    ("XINFO", "CONSUMERS"),
];

pub fn classify(driver: DatabaseType, text: &str) -> StatementAccess {
    if write_kinds(driver, text).is_empty() {
        StatementAccess::Read
    } else {
        StatementAccess::Write
    }
}

/// Whether `text` holds an executable comment that may do anything. Its code
/// cannot be read as part of the statement around it, since a version decides
/// whether the server runs it: in `/*!999999 SELECT */ DELETE FROM t` the
/// SELECT is skipped and the DELETE runs.
pub fn runs_unrecognised_comment(driver: DatabaseType, text: &str) -> bool {
    if !driver.dialect().runs_executable_comments() {
        return false;
    }
    let mut found = false;
    for lexing in Rules::of(driver).lexings {
        scan_with_comments(
            text,
            lexing,
            |_, _| {},
            |comment| found |= !executable_comment_reads(comment),
        );
    }
    found
}

/// Whether the block comment with this text between its delimiters is an
/// ordinary one or holds only known modifiers of a read.
fn executable_comment_reads(comment: &str) -> bool {
    let Some(code) = comment
        .strip_prefix('!')
        .or_else(|| comment.strip_prefix("M!"))
    else {
        return true;
    };
    code.trim_start_matches(|c: char| c.is_ascii_digit())
        .split_whitespace()
        .all(|word| EXECUTABLE_COMMENT_READ_WORDS.contains(&word.to_ascii_uppercase().as_str()))
}

/// The distinct kinds of write in `text`, in order of appearance: the leading
/// keyword of each writing SQL statement (`INSERT`, `CREATE`, `DO`, ...), the
/// write keyword inside a data-modifying CTE, or the Redis command (`SET`,
/// `CONFIG SET`). An executable comment that is not known to read comes last,
/// as `/*! ... */`. Empty when `text` only reads.
pub fn write_kinds(driver: DatabaseType, text: &str) -> Vec<String> {
    let mut kinds: Vec<String> = if driver.dialect().supports_sql() {
        let rules = Rules::of(driver);
        sent_texts(driver, text)
            .iter()
            .flat_map(|text| {
                rules.lexings.iter().flat_map(move |lexing| {
                    executed_statements(text, lexing, rules)
                        .iter()
                        .filter_map(|statement| sql_write_kind(statement, lexing, rules))
                        .collect::<Vec<_>>()
                })
            })
            .collect()
    } else {
        text.lines().filter_map(redis_write_kind).collect()
    };
    if runs_unrecognised_comment(driver, text) {
        kinds.push(EXECUTABLE_COMMENT_KIND.to_string());
    }
    let mut distinct = Vec::with_capacity(kinds.len());
    for kind in kinds {
        if !distinct.contains(&kind) {
            distinct.push(kind);
        }
    }
    distinct
}

/// The leading keywords of the statements in `text` that begin, end or roll
/// back a transaction (`BEGIN`, `COMMIT`, ...), distinct and in order. Empty
/// for Redis, whose `MULTI` and `EXEC` already count as writes.
pub fn transaction_control_kinds(driver: DatabaseType, text: &str) -> Vec<String> {
    if !driver.dialect().supports_sql() {
        return Vec::new();
    }
    let rules = Rules::of(driver);
    let mut kinds: Vec<String> = Vec::new();
    for text in sent_texts(driver, text) {
        for lexing in rules.lexings {
            for statement in executed_statements(&text, lexing, rules) {
                let words = keywords(&statement, lexing);
                let words = inner_statement(&words);
                if let Some(kind) = implicit_commit_kind(&words, &statement)
                    && !kinds.contains(&kind)
                {
                    kinds.push(kind);
                }
                let leading = words.first().filter(|first| {
                    TRANSACTION_CONTROL_KEYWORDS.contains(&first.text.as_str())
                        && !opens_or_closes_block(words, rules)
                });
                let found = leading.into_iter().chain(
                    words
                        .iter()
                        .enumerate()
                        .skip(1)
                        .filter(|_| rules.statements_without_separator)
                        .filter(|(index, word)| {
                            SQL_SERVER_TRANSACTION_WORDS.contains(&word.text.as_str())
                                || (word.text == "BEGIN"
                                    && words.get(index + 1).is_some_and(|next| {
                                        matches!(
                                            next.text.as_str(),
                                            "TRAN" | "TRANSACTION" | "DISTRIBUTED"
                                        )
                                    }))
                        })
                        .map(|(_, word)| word),
                );
                for word in found {
                    if !kinds.contains(&word.text) {
                        kinds.push(word.text.clone());
                    }
                }
            }
        }
    }
    kinds
}

/// Whether a leading `BEGIN` or `END` opens or closes a block rather than a
/// transaction: SQL Server's `BEGIN TRY` and `END CATCH`, and on SQL Server
/// every `BEGIN` without `TRAN`, `TRANSACTION` or `DISTRIBUTED` and every
/// `END`.
fn opens_or_closes_block(words: &[Word], rules: Rules) -> bool {
    let first = words[0].text.as_str();
    let second = words.get(1).map(|second| second.text.as_str());
    if !matches!(first, "BEGIN" | "END") {
        return false;
    }
    if matches!(second, Some("TRY" | "CATCH")) {
        return true;
    }
    rules.statements_without_separator
        && !(first == "BEGIN" && matches!(second, Some("TRAN" | "TRANSACTION" | "DISTRIBUTED")))
}

/// The statement MariaDB's `SET STATEMENT ... FOR` runs, or `words` itself.
fn inner_statement(words: &[Word]) -> &[Word] {
    let is_set_statement = words.first().is_some_and(|first| first.text == "SET")
        && words
            .get(1)
            .is_some_and(|second| second.text == "STATEMENT");
    if !is_set_statement {
        return words;
    }
    let depth = words[0].depth;
    match words
        .iter()
        .position(|word| word.text == "FOR" && word.depth == depth)
    {
        Some(statement) => &words[statement + 1..],
        None => words,
    }
}

/// A MySQL statement that commits the session's open transaction although
/// it starts with a read keyword: `SET autocommit = 1`, `ANALYZE TABLE`.
fn implicit_commit_kind(words: &[Word], statement: &str) -> Option<String> {
    let first = words.first()?;
    let second = words.get(1).map(|word| word.text.as_str());
    match first.text.as_str() {
        // MySQL also takes the name quoted (``SET `autocommit` = 1``).
        "SET" if !assigned_values(&statement.to_ascii_lowercase(), "autocommit").is_empty() => {
            Some("SET AUTOCOMMIT".to_string())
        }
        // Drops the temporary tables of the session an agent shares.
        "DISCARD" => Some("DISCARD".to_string()),
        // CockroachDB commits the open transaction to report its timestamp.
        "SHOW" if second == Some("COMMIT") => Some("SHOW COMMIT TIMESTAMP".to_string()),
        "ANALYZE"
            if matches!(
                second,
                Some("TABLE" | "TABLES" | "NO_WRITE_TO_BINLOG" | "LOCAL")
            ) =>
        {
            Some("ANALYZE TABLE".to_string())
        }
        _ => None,
    }
}

/// `text`, and where the driver sends it as the statements Blanco's own
/// splitter cuts it into, those too: each is sent as it is, so a statement
/// the splitter finds counts even where the server's reading of the whole
/// would not.
fn sent_texts(driver: DatabaseType, text: &str) -> Vec<String> {
    let mut texts = vec![text.to_string()];
    let dialect = driver.dialect();
    if dialect.runs_scripts_split_by_blanco() {
        // Even one piece may differ from the text, when the splitter drops
        // what it reads as a comment.
        texts.extend(crate::statement_stream::split_script(dialect, text));
    }
    texts
}

/// The statements of `sql` that the server executes. SQL Server only
/// compiles the statements between `SET SHOWPLAN_ALL ON` (or `_TEXT`, `_XML`)
/// and the matching `OFF`, to show their estimated plan.
fn executed_statements(sql: &str, lexing: &Lexing, rules: Rules) -> Vec<String> {
    let statements = split_statements(sql, lexing, rules);
    let mut showplan = false;
    statements
        .iter()
        .filter(|statement| {
            let words = keywords(&statement.text, lexing);
            // The server refuses the switch unless it is alone in its batch,
            // and the driver runs the next batch all the same.
            let alone = statements
                .iter()
                .filter(|other| other.batch == statement.batch)
                .count()
                == 1;
            // Anything beyond the three words makes the switch fail to
            // compile, and the statements after it run.
            let switches_showplan = alone
                && words.len() == 3
                && words[0].text == "SET"
                && matches!(
                    words[1].text.as_str(),
                    "SHOWPLAN_ALL" | "SHOWPLAN_TEXT" | "SHOWPLAN_XML"
                )
                && matches!(words[2].text.as_str(), "ON" | "OFF")
                && code_text(&statement.text, lexing)
                    .split_whitespace()
                    .count()
                    == 3;
            if switches_showplan {
                showplan = words[2].text == "ON";
                return true;
            }
            !showplan
        })
        .map(|statement| statement.text.clone())
        .collect()
}

fn sql_write_kind(statement: &str, lexing: &Lexing, rules: Rules) -> Option<String> {
    let words = keywords(statement, lexing);
    let Some(first) = words.first() else {
        // Only quoted names and symbols, such as SQL Server's call of a
        // procedure without `EXEC` (`[dbo].[purge] 'x'`).
        return statement
            .split_whitespace()
            .next()
            .map(|token| token.chars().take(40).collect());
    };
    // On SQL Server a statement that starts with a quoted name calls that
    // procedure (`[dbo].[purge] 'x' SELECT 1`).
    if rules.statements_without_separator && first.after.is_some_and(|symbol| symbol != '(') {
        return statement
            .split_whitespace()
            .next()
            .map(|token| token.chars().take(40).collect());
    }
    // Blanco's sessions send and read UTF-8. Under a multibyte client
    // encoding such as SJIS a backslash or backtick may end a character and
    // escape or close nothing, so no reading of later statements is certain.
    if first.text == "SET" {
        let code = code_text(statement, lexing);
        if changes_client_encoding(&code) {
            return Some("SET NAMES".to_string());
        }
        if changes_string_reading(&code) {
            return Some("SET SQL_MODE".to_string());
        }
    }
    match first.text.as_str() {
        "PRAGMA" if !rules.statements_without_separator => pragma_write_kind(&words, statement),
        _ => words_write_kind(&words, rules),
    }
}

/// `PRAGMA name` reads a setting and `PRAGMA name = value` changes it. With
/// an argument (`PRAGMA name(value)`) a pragma reads only when it is one of
/// [`READING_PRAGMAS`], since the same form sets a value (`PRAGMA
/// user_version(7)`).
fn pragma_write_kind(words: &[Word], statement: &str) -> Option<String> {
    // A quoted name (`PRAGMA "user_version" = 5`) shows no word to judge.
    if words[0]
        .followed_by
        .is_some_and(|symbol| matches!(symbol, '"' | '[' | '`' | '\''))
    {
        return Some("PRAGMA".to_string());
    }
    // `PRAGMA main.table_info(users)` names a schema first.
    let mut name = words.get(1)?;
    if name.followed_by == Some('.') {
        let Some(after_schema) = words.get(2) else {
            return Some("PRAGMA".to_string());
        };
        name = after_schema;
        // A quoted name after the schema (`PRAGMA main."user_version"(5)`).
        if name.after != Some('.') {
            return Some("PRAGMA".to_string());
        }
    }
    let takes_argument = name.followed_by == Some('(');
    let writes = statement.contains('=')
        || WRITING_PRAGMAS.contains(&name.text.as_str())
        || (takes_argument && !READING_PRAGMAS.contains(&name.text.as_str()));
    writes.then(|| "PRAGMA".to_string())
}

fn words_write_kind(words: &[Word], rules: Rules) -> Option<String> {
    let first = &words.first()?.text;
    let second = words.get(1).map(|word| word.text.as_str());
    if rules.statements_without_separator
        && first != "WITH"
        && !rules.read_keywords.contains(&first.as_str())
    {
        return Some(first.clone());
    }
    match first.as_str() {
        // PostgreSQL's `COMMIT PREPARED 'id'` finishes another session's
        // prepared transaction.
        "COMMIT" | "ROLLBACK" if second == Some("PREPARED") => Some(format!("{first} PREPARED")),
        // `EXPLAIN ANALYZE`, `EXPLAIN (ANALYZE, ...)` and MariaDB's
        // `ANALYZE <statement>` execute the statement they explain, so they
        // write when it does. `ANALYZE table` only gathers statistics.
        // MySQL's `DESCRIBE` and `DESC` are `EXPLAIN` too, and PostgreSQL
        // also spells it `ANALYSE`.
        "EXPLAIN" | "ANALYZE" | "ANALYSE" | "DESCRIBE" | "DESC" => {
            // The statement explained follows the options: words in
            // parentheses, the bare option words and `FORMAT = value`.
            let depth = words[0].depth;
            let inner = words
                .iter()
                .skip(1)
                .position(|word| {
                    // `EXPLAIN (SELECT 1) UNION (SELECT 2)`
                    let parenthesised_query = word.depth == depth + 1
                        && word.after == Some('(')
                        && is_statement_verb(&word.text);
                    parenthesised_query
                        || word.depth == depth
                            && word.after != Some('=')
                            && !matches!(
                                word.text.as_str(),
                                "ANALYZE"
                                    | "ANALYSE"
                                    | "VERBOSE"
                                    | "FORMAT"
                                    | "EXTENDED"
                                    | "PARTITIONS"
                            )
                })
                .map(|position| position + 1);
            let is_analyze = |word: &Word| matches!(word.text.as_str(), "ANALYZE" | "ANALYSE");
            let options = &words[1..inner.unwrap_or(words.len())];
            // PostgreSQL also takes an option's name quoted (`EXPLAIN
            // ("analyze") DELETE ...`), which no word shows.
            let quoted_option = inner.is_some_and(|inner| {
                words[inner].after == Some(')')
                    && words[inner].quotes_before > words[0].quotes_before
            });
            // A leading `ANALYZE` runs only MariaDB's `ANALYZE <statement>`;
            // `ANALYZE users` gathers statistics.
            let executes = if is_analyze(&words[0]) {
                inner.is_some_and(|inner| is_statement_verb(&words[inner].text))
            } else {
                options.iter().any(is_analyze) || quoted_option
            };
            if !executes {
                return None;
            }
            let Some(inner) = inner else {
                return Some(first.clone());
            };
            let statement = &words[inner..];
            // DuckDB runs `EXPLAIN ANALYZE COMMIT` too.
            if TRANSACTION_CONTROL_KEYWORDS.contains(&statement[0].text.as_str()) {
                return Some(statement[0].text.clone());
            }
            words_write_kind(statement, rules)
        }
        // CockroachDB's `SHOW JOBS SELECT ...` takes a query, which may
        // read from `[DELETE ... RETURNING id]`.
        keyword if SELF_CONTAINED_READ_KEYWORDS.contains(&keyword) => {
            embedded_write_kind(words, rules)
        }
        // MariaDB's anonymous block runs the statement after `ATOMIC`,
        // whatever its verb.
        "BEGIN"
            if second == Some("NOT")
                && words.get(2).is_some_and(|third| third.text == "ATOMIC") =>
        {
            words_write_kind(&words[3..], rules).or_else(|| embedded_write_kind(words, rules))
        }
        // Other words after `BEGIN` start a block too, as in MariaDB's
        // `sql_mode=ORACLE`, unless they spell a transaction or SQL Server's
        // `TRY` and `CATCH`.
        "BEGIN"
            if second.is_some_and(|second| {
                !matches!(
                    second,
                    "WORK"
                        | "TRANSACTION"
                        | "AS"
                        | "PRIORITY"
                        | "TRAN"
                        | "ISOLATION"
                        | "READ"
                        | "DEFERRABLE"
                        | "NOT"
                        | "DEFERRED"
                        | "IMMEDIATE"
                        | "EXCLUSIVE"
                        | "DISTRIBUTED"
                        | "TRY"
                        | "CATCH"
                )
            }) =>
        {
            words_write_kind(&words[1..], rules).or_else(|| embedded_write_kind(words, rules))
        }
        "WITH" => main_statement_write_kind(words, rules)
            .or_else(|| embedded_write_kind(words, rules))
            .or_else(|| nested_with_write_kind(words, rules)),
        keyword if rules.read_keywords.contains(&keyword) => {
            read_statement_write_kind(words, rules)
                .or_else(|| embedded_write_kind(words, rules))
                .or_else(|| nested_with_write_kind(words, rules))
        }
        _ => Some(first.clone()),
    }
}

/// The write of the statement after a `WITH` clause, the first word outside
/// the CTEs' parentheses that starts a statement. A CTE's name or a column
/// of its `SEARCH` and `CYCLE` clauses (`SET seq`) is not one.
fn main_statement_write_kind(words: &[Word], rules: Rules) -> Option<String> {
    let depth = words.first()?.depth;
    // PostgreSQL takes `BY`, `SET` and the like as column names too (`SET
    // by DELETE ...`), and such a name is no position for another name.
    let mut previous_is_name = false;
    let index = words.iter().enumerate().skip(1).position(|(index, word)| {
        let previous = words[index - 1].text.as_str();
        // A quoted name (`USING "path"`) is the name itself.
        let quoted_name_between = word.quotes_before > words[index - 1].quotes_before;
        let after_position = WITH_NAME_POSITIONS.contains(&previous)
            && !quoted_name_between
            && (!previous_is_name || (previous == "RECURSIVE" && index == 2));
        let names_a_cte = word.after == Some(',') || after_position;
        previous_is_name = names_a_cte;
        word.depth == depth
            && !names_a_cte
            && (MAIN_STATEMENT_VERBS.contains(&word.text.as_str())
                || (word.is_write_keyword() && !names_no_statement(words, index, rules)))
    })? + 1;
    let main = &words[index..];
    if MAIN_STATEMENT_VERBS.contains(&main[0].text.as_str()) {
        None
    } else {
        words_write_kind(main, rules)
    }
}

/// The write of the main statement of a `WITH` clause inside the statement,
/// such as a CTE's own `WITH` whose `CYCLE ... USING path` is followed by a
/// `DELETE`.
fn nested_with_write_kind(words: &[Word], rules: Rules) -> Option<String> {
    words
        .iter()
        .enumerate()
        .skip(1)
        // A clause's own `WITH` opens a parenthesis (`AS (WITH ...`). Elsewhere
        // it is part of a type or hint (`timestamp with time zone`, `WITH
        // ORDINALITY`, `WITH (NOLOCK)`).
        .filter(|(_, word)| word.text == "WITH" && word.after == Some('('))
        .find_map(|(index, _)| main_statement_write_kind(&words[index..], rules))
}

/// The write a statement led by a read keyword makes by itself: `SET
/// GLOBAL`, `SET PASSWORD`, `RESET MASTER`, or the statement MariaDB's `SET
/// STATEMENT ... FOR` runs.
fn read_statement_write_kind(words: &[Word], rules: Rules) -> Option<String> {
    let first = words.first()?.text.as_str();
    let second = words.get(1).map(|word| word.text.as_str());
    match first {
        "SET" if second == Some("STATEMENT") => {
            let depth = words[0].depth;
            let statement = words
                .iter()
                .position(|word| word.text == "FOR" && word.depth == depth)?
                + 1;
            words_write_kind(&words[statement..], rules)
        }
        "SET" => {
            let server_scope = words.iter().enumerate().skip(1).find(|(index, word)| {
                SET_SERVER_WORDS.contains(&word.text.as_str())
                    && (*index == 1 || matches!(word.after, Some(',' | '@')))
            });
            if let Some((_, word)) = server_scope {
                return Some(format!("SET {}", word.text));
            }
            second
                .filter(|word| SET_STORING_WORDS.contains(word))
                .map(|word| format!("SET {word}"))
        }
        "RESET" => second
            .filter(|word| RESET_SERVER_WORDS.contains(word))
            .map(|word| format!("RESET {word}")),
        _ => None,
    }
}

/// A write inside a statement led by a read keyword: a data-modifying CTE,
/// `SELECT ... INTO` (a new table or a file), or another statement run with
/// it, as SQL Server does without a `;` and in `BEGIN ... END` blocks.
fn embedded_write_kind(words: &[Word], rules: Rules) -> Option<String> {
    // Elsewhere a statement within a read can only be a CTE's body, inside
    // its parentheses, or the statement after the CTEs, after their last
    // `)`. Anywhere else a write keyword is a name (`SELECT copy FROM t`).
    let anywhere = rules.statements_without_separator || words[0].text == "BEGIN";
    words.iter().enumerate().skip(1).find_map(|(index, word)| {
        let text = word.text.as_str();
        let next = words.get(index + 1).map(|next| next.text.as_str());
        let writes = match text {
            // `SELECT ... INTO @total` only sets a session variable.
            // DuckDB's `UNPIVOT t ON a, b INTO NAME k VALUE v` names columns,
            // and a temporary table (`INTO #scratch`, `INTO TEMP scratch`)
            // lasts only as long as the session, so it counts as a read.
            "INTO" => {
                !matches!(word.followed_by, Some('@' | '#'))
                    && !matches!(next, Some("NAME" | "TEMP" | "TEMPORARY"))
            }
            // `FOR UPDATE` and `FOR NO KEY UPDATE` lock the rows a SELECT
            // reads. SQL Server has no such clause, and in a block it may
            // end MariaDB's `SET STATEMENT ... FOR`.
            "UPDATE" if !anywhere && matches!(words[index - 1].text.as_str(), "FOR" | "KEY") => {
                false
            }
            // ClickHouse's `merge()` table function, and SQL Server's `MERGE
            // JOIN` and `OPTION (MERGE UNION)` hints.
            "MERGE" if word.followed_by == Some('(') || matches!(next, Some("JOIN" | "UNION")) => {
                false
            }
            // CockroachDB also runs a statement in `[...]` as a data source
            // (`SELECT * FROM [DELETE FROM t RETURNING 1]`).
            // A word qualified by or qualifying another (`dbo.Import`,
            // `Call.Id`) is a name.
            _ if word.after == Some('.') || word.followed_by == Some('.') => false,
            _ if rules.statements_without_separator
                && NOT_SQL_SERVER_STATEMENTS.contains(&text) =>
            {
                false
            }
            _ if word.is_write_keyword() => anywhere || matches!(word.after, Some('(' | ')' | '[')),
            _ => {
                anywhere
                    && EMBEDDED_STATEMENT_VERBS.contains(&text)
                    && starts_statement_in_context(words, index)
            }
        };
        writes.then(|| word.text.clone())
    })
}

/// A keyword that starts the statement an `EXPLAIN` or `ANALYZE` wraps.
fn is_statement_verb(word: &str) -> bool {
    SQL_WRITE_KEYWORDS.contains(&word)
        || matches!(
            word,
            "SELECT" | "WITH" | "VALUES" | "TABLE" | "FROM" | "EXECUTE"
        )
}

fn redis_write_kind(line: &str) -> Option<String> {
    // The driver runs the arguments `redis-cli` would read, quotes and
    // escapes taken off, so `CONFIG "SET"` is `CONFIG SET`. A line it cannot
    // read is refused there, and counts as a write here.
    let Some(arguments) = crate::redis_command::arguments(line) else {
        return Some(line.split_whitespace().next()?.to_ascii_uppercase());
    };
    let mut parts = arguments
        .into_iter()
        .map(|argument| String::from_utf8_lossy(&argument).to_ascii_uppercase());
    let command = parts.next()?;
    if !REDIS_READ_COMMANDS.contains(&command.as_str()) {
        return Some(command);
    }
    let subcommand = parts.next()?;
    REDIS_WRITE_SUBCOMMANDS
        .iter()
        .any(|(c, s)| *c == command && *s == subcommand)
        .then(|| format!("{command} {subcommand}"))
}

/// A bare word of a statement.
struct Word {
    /// In upper case.
    text: String,
    /// The character before the word, with whitespace and comments skipped,
    /// unless that ends another word. A quote stands for a quoted region.
    after: Option<char>,
    /// The character after the word, likewise.
    followed_by: Option<char>,
    /// How many parentheses are open where the word stands.
    depth: usize,
    /// How many quoted regions come before the word in its statement.
    quotes_before: usize,
}

impl Word {
    fn is_write_keyword(&self) -> bool {
        let text = self.text.as_str();
        let is_call =
            self.followed_by == Some('(') && SQL_WRITE_KEYWORDS_AND_FUNCTIONS.contains(&text);
        SQL_WRITE_KEYWORDS.contains(&text) && !is_call
    }
}

/// The bare words of a statement, without strings, quoted identifiers and
/// comments, so keywords inside literals do not count.
fn keywords(statement: &str, lexing: &Lexing) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    let mut in_word = false;
    let mut only_space_since_word = false;
    let mut symbol: Option<char> = None;
    let mut in_quote = false;
    let mut depth = 0usize;
    let mut quotes = 0usize;
    scan(statement, lexing, |c, inside| {
        if !inside && (c.is_ascii_alphanumeric() || c == '_') {
            let c = c.to_ascii_uppercase();
            // A number ends where SQL Server's lexer ends it, which then
            // reads `SELECT 1DELETE FROM t` as two statements.
            let ends_number = |word: &Word| !continues_number(&word.text, c);
            match words.last_mut() {
                Some(word) if in_word && !ends_number(word) => word.text.push(c),
                _ => words.push(Word {
                    text: c.to_string(),
                    after: symbol.take(),
                    followed_by: None,
                    depth,
                    quotes_before: quotes,
                }),
            }
            in_word = true;
            in_quote = false;
            only_space_since_word = true;
            return;
        }
        in_word = false;
        if !inside && c.is_whitespace() {
            in_quote = false;
            return;
        }
        // A quoted region is one symbol, its opening quote, so the table in
        // SQL Server's `INSERT [users] (name)` does not make it a call.
        if inside && in_quote {
            return;
        }
        if inside {
            quotes += 1;
        }
        in_quote = inside;
        if !inside {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if only_space_since_word && let Some(word) = words.last_mut() {
            word.followed_by = Some(c);
        }
        symbol = Some(c);
        only_space_since_word = false;
    });
    words
}

/// Walk `sql` reporting each character together with whether it sits inside
/// a string literal, quoted identifier, comment or dollar quoted body, as
/// `lexing` reads them. Quoted regions are reported with `inside == true`
/// (delimiters included); comments are replaced by a single space.
fn scan(sql: &str, lexing: &Lexing, visit: impl FnMut(char, bool)) {
    scan_with_comments(sql, lexing, visit, |_| {})
}

/// A character that may continue a name, where a `$` does not start a
/// dollar quote and an `E` before a quote is not an escape string's.
/// PostgreSQL takes every non-ASCII character for a letter.
fn is_name_character(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii()
}

/// `scan`, also reporting the text between the delimiters of each block
/// comment.
fn scan_with_comments(
    sql: &str,
    lexing: &Lexing,
    mut visit: impl FnMut(char, bool),
    mut block_comment: impl FnMut(&str),
) {
    let mut chars = sql.chars().peekable();
    // The two characters before `c` where it starts, to tell `E'...'`.
    let mut previous = ' ';
    let mut before_previous = ' ';
    while let Some(c) = chars.next() {
        let quote_closer = match c {
            '\'' | '"' => Some(c),
            '`' if lexing.backticks => Some('`'),
            '[' if lexing.brackets => Some(']'),
            _ => None,
        };
        let starts_line_comment = match c {
            '-' => {
                chars.peek() == Some(&'-')
                    && (!lexing.dash_comment_needs_space || {
                        let mut ahead = chars.clone();
                        ahead.next();
                        ahead
                            .next()
                            // MySQL checks one byte, so a non-ASCII space does not count.
                            .is_none_or(|after| {
                                after.is_ascii_whitespace() || after.is_ascii_control()
                            })
                    })
            }
            '#' => match lexing.hash_comments {
                HashComments::Never => false,
                HashComments::Always => true,
                HashComments::BeforeSpaceOrBang => matches!(chars.peek(), Some(' ' | '!')),
            },
            '/' => lexing.slash_comments && chars.peek() == Some(&'/'),
            _ => false,
        };
        if let Some(closer) = quote_closer {
            let escape_string = c == '\''
                && lexing.escape_string_prefixes.contains(&previous)
                && !is_name_character(before_previous);
            let escapes = escape_string || lexing.escaping_quotes.contains(&c);
            visit(c, true);
            while let Some(inner) = chars.next() {
                visit(inner, true);
                if escapes && inner == '\\' {
                    if let Some(escaped) = chars.next() {
                        visit(escaped, true);
                    }
                    continue;
                }
                if inner == closer {
                    // A doubled closer (`''`, `]]`) stands for itself.
                    if chars.peek() == Some(&closer) {
                        if let Some(doubled) = chars.next() {
                            visit(doubled, true);
                        }
                        continue;
                    }
                    // PostgreSQL joins a string continued on a later line
                    // (`E'a'` newline `'\''`) to it, still escaping.
                    if escape_string && let Some(gap) = string_continuation(&chars) {
                        for between in gap.chars() {
                            chars.next();
                            visit(between, true);
                        }
                        continue;
                    }
                    break;
                }
            }
        } else if starts_line_comment {
            // The line break stays, since a SQL Server `GO` on the next
            // line separates batches.
            let ended_line = chars.by_ref().any(|inner| {
                inner == '\n' || (lexing.carriage_return_ends_line_comment && inner == '\r')
            });
            visit(if ended_line { '\n' } else { ' ' }, false);
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut comment = String::new();
            let mut depth = 1usize;
            let mut last = ' ';
            while let Some(inner) = chars.next() {
                if last == '*' && inner == '/' {
                    depth -= 1;
                    if depth == 0 {
                        comment.pop();
                        break;
                    }
                    last = ' ';
                } else if lexing.nested_block_comments && last == '/' && inner == '*' {
                    depth += 1;
                    last = ' ';
                } else {
                    last = inner;
                }
                comment.push(inner);
            }
            block_comment(&comment);
            visit(' ', false);
        } else if lexing.tcl_variables
            && matches!(c, '$' | '@' | ':' | '#')
            // Only `$` belongs to a name (`a$b`); `@a(...)` is a variable
            // right after a word too.
            && (c != '$' || !is_name_character(previous))
            && let Some(variable) = tcl_variable(chars.clone())
        {
            visit(c, true);
            for _ in 0..variable {
                if let Some(inner) = chars.next() {
                    visit(inner, true);
                }
            }
        } else if c == '$' && lexing.dollar_quotes && !is_name_character(previous) {
            // Dollar quoting: `$tag$ ... $tag$`, the tag empty or a name.
            // Anything else starting with `$` (a positional parameter)
            // passes through.
            let mut ahead = chars.clone();
            let mut tag = String::from("$");
            let mut is_dollar_quote = false;
            while let Some(next) = ahead.next() {
                if next == '$' {
                    tag.push('$');
                    is_dollar_quote = true;
                    break;
                }
                let starts_name = tag.len() > 1 || !next.is_ascii_digit();
                if next != '$' && is_name_character(next) && starts_name {
                    tag.push(next);
                } else {
                    break;
                }
            }
            if is_dollar_quote {
                chars = ahead;
                for tag_char in tag.chars() {
                    visit(tag_char, true);
                }
                let mut body = String::new();
                for inner in chars.by_ref() {
                    visit(inner, true);
                    body.push(inner);
                    if body.ends_with(&tag) {
                        break;
                    }
                }
            } else {
                visit(c, false);
            }
        } else {
            visit(c, false);
        }
        before_previous = previous;
        previous = c;
    }
}

/// The length in characters, after its sigil, of a SQLite Tcl variable
/// starting at `rest`: a name, then `(` and everything up to whitespace or a
/// `)`. `None` for anything else, an ordinary variable included.
fn tcl_variable(rest: std::iter::Peekable<std::str::Chars>) -> Option<usize> {
    let mut length = 0;
    let mut name = 0;
    let mut rest = rest;
    while let Some(c) = rest.next() {
        length += 1;
        if c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii() {
            name += 1;
        } else if c == ':' && rest.peek() == Some(&':') {
            rest.next();
            length += 1;
        } else if c == '(' && name > 0 {
            for inner in rest.by_ref() {
                if inner.is_whitespace() {
                    break;
                }
                length += 1;
                if inner == ')' {
                    break;
                }
            }
            return Some(length);
        } else {
            return None;
        }
    }
    None
}

/// Whether a `SET` switches the session's client encoding to one that is
/// not known to keep ASCII bytes whole: MySQL's `SET NAMES`, `SET CHARACTER
/// SET`, `SET CHARSET` and `character_set_client` or `character_set_connection`,
/// PostgreSQL's `client_encoding`. Read from the statement's code with its
/// quotes dropped, so `SET NAMES 'utf8mb4'` names its character set.
fn changes_client_encoding(code: &str) -> bool {
    let unquoted = code.to_ascii_lowercase().replace(['\'', '"', '`'], " ");
    let tokens: Vec<&str> = unquoted
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')'))
        .flat_map(|token| {
            // `=` stands on its own, also when written against a name.
            let mut parts = Vec::new();
            let mut rest = token;
            while let Some(position) = rest.find('=') {
                parts.push(&rest[..position]);
                parts.push("=");
                rest = &rest[position + 1..];
            }
            parts.push(rest);
            parts
        })
        .filter(|token| !token.is_empty())
        .collect();
    let value_after = |index: usize| tokens.get(index).copied();
    let statement_value = match (tokens.get(1).copied(), tokens.get(2).copied()) {
        (Some("names" | "charset"), _) => Some(value_after(2)),
        (Some("character"), Some("set")) => Some(value_after(3)),
        _ => None,
    };
    let assigned_values = tokens.iter().enumerate().filter_map(|(index, token)| {
        let variable = token
            .trim_start_matches("@@")
            .trim_start_matches("session.")
            .trim_start_matches("local.")
            .trim_start_matches("global.");
        let assigned = matches!(tokens.get(index + 1).copied(), Some("=" | "to"));
        (!token.starts_with('@') || token.starts_with("@@")).then_some(())?;
        (assigned
            && matches!(
                variable,
                "character_set_client" | "character_set_connection" | "client_encoding"
            ))
        .then(|| value_after(index + 2))
    });
    statement_value
        .into_iter()
        .chain(assigned_values)
        .any(|value| {
            !value.is_some_and(|value| {
                let single_byte_family =
                    ["latin", "win125", "cp125", "iso_8859", "iso8859", "koi8"]
                        .iter()
                        .any(|family| value.starts_with(family));
                single_byte_family
                    || matches!(
                        value,
                        "utf8"
                            | "utf8mb3"
                            | "utf8mb4"
                            | "utf-8"
                            | "unicode"
                            | "latin1"
                            | "ascii"
                            | "sql_ascii"
                            | "binary"
                            | "default"
                    )
            })
        })
}

/// The text after each assignment to the system variable `variable` in
/// `code` (`= x`, `:= x`, `TO x`), the name also quoted or scoped
/// (`@@session.sql_mode`). Part of a longer name (`@old_sql_mode`) and a
/// user variable (`@sql_mode`) are other variables.
fn assigned_values<'code>(code: &'code str, variable: &str) -> Vec<&'code str> {
    code.match_indices(variable)
        .filter_map(|(start, name)| {
            let before = &code[..start];
            let previous = before.chars().next_back();
            let user_variable = before.ends_with('@') && !before.ends_with("@@");
            if user_variable
                || previous.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
            {
                return None;
            }
            let rest = code[start + name.len()..]
                .trim_start_matches(['`', '"'])
                .trim_start();
            let value = rest
                .strip_prefix(":=")
                .or_else(|| rest.strip_prefix('='))
                .or_else(|| rest.strip_prefix("to "))?;
            Some(value.trim_start())
        })
        .collect()
}

/// Whether a `SET` changes how the session reads quotes and backslashes,
/// which the guard reads as the server does by default: MySQL's `sql_mode`
/// given `NO_BACKSLASH_ESCAPES`, `ANSI_QUOTES` or `ANSI`, or a value that is
/// no literal (`@saved`), and PostgreSQL's `standard_conforming_strings`
/// set to anything but on.
fn changes_string_reading(code: &str) -> bool {
    let lowercase = code.to_ascii_lowercase();
    let assigned_values = |variable: &str| assigned_values(&lowercase, variable);
    let sql_mode = assigned_values("sql_mode").into_iter().any(|value| {
        let literal = value.starts_with(['\'', '"']) || value.starts_with("default");
        let mode = value.split([';', '\n']).next().unwrap_or_default();
        !literal
            || mode.contains("no_backslash_escapes")
            || mode.contains("ansi_quotes")
            || mode
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|part| part == "ansi")
    });
    let conforming = assigned_values("standard_conforming_strings")
        .into_iter()
        .any(|value| {
            let setting = value
                .trim_start_matches(['\'', '"'])
                .split(|c: char| !c.is_ascii_alphanumeric())
                .next()
                .unwrap_or_default();
            !matches!(setting, "on" | "true" | "yes" | "1" | "default")
        });
    sql_mode || conforming
}

/// Whether `c` continues the word `word` when the word is a number, as
/// T-SQL lexes numbers: digits with one exponent mark (`1E5`), or `0x` and
/// hex digits. A word that is no number continues with any name character.
fn continues_number(word: &str, c: char) -> bool {
    if !word.starts_with(|first: char| first.is_ascii_digit()) {
        return true;
    }
    if let Some(hex) = word.strip_prefix("0X") {
        return c.is_ascii_hexdigit() && hex.chars().all(|digit| digit.is_ascii_hexdigit());
    }
    if word == "0" && c == 'X' {
        return true;
    }
    c.is_ascii_digit() || (c == 'E' && !word.contains('E'))
}

/// What lies between a string and its continuation on a later line, up to
/// and including the continuation's opening quote: horizontal whitespace, a
/// line break, then whitespace and `--` comments, as PostgreSQL's scanner
/// reads it. `None` when the string is not continued.
fn string_continuation(rest: &std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    let mut ahead = rest.clone();
    let mut gap = String::new();
    let mut line_break = false;
    while let Some(&c) = ahead.peek() {
        match c {
            '\n' => line_break = true,
            ' ' | '\t' | '\r' | '\u{c}' => {}
            '-' if line_break => {
                let mut dashes = ahead.clone();
                dashes.next();
                if dashes.peek() != Some(&'-') {
                    return None;
                }
                for comment in ahead.by_ref() {
                    gap.push(comment);
                    if comment == '\n' {
                        break;
                    }
                }
                continue;
            }
            '\'' if line_break => {
                gap.push(c);
                return Some(gap);
            }
            _ => return None,
        }
        gap.push(c);
        ahead.next();
    }
    None
}

/// `statement` with its comments as spaces.
fn code_text(statement: &str, lexing: &Lexing) -> String {
    let mut text = String::new();
    scan(statement, lexing, |c, _| text.push(c));
    text
}

/// A statement of a script and the `GO` batch it belongs to.
struct SplitStatement {
    text: String,
    batch: usize,
}

/// Split on `;` outside strings, quoted identifiers, comments and dollar
/// quoted bodies. On SQL Server the `GO` batches come first, cut as its
/// driver cuts them, since it sends each on its own.
fn split_statements(sql: &str, lexing: &Lexing, rules: Rules) -> Vec<SplitStatement> {
    let batches = if rules.go_batches {
        crate::sql_server_batches::split_batches(sql)
            .into_iter()
            .map(|batch| batch.sql)
            .collect()
    } else {
        vec![sql.to_string()]
    };
    let mut statements = Vec::new();
    for (batch, text) in batches.iter().enumerate() {
        let mut current = String::new();
        scan(text, lexing, |c, inside| {
            if c == ';' && !inside {
                statements.push(SplitStatement {
                    text: std::mem::take(&mut current),
                    batch,
                });
            } else {
                current.push(c);
            }
        });
        statements.push(SplitStatement {
            text: current,
            batch,
        });
    }
    statements
        .into_iter()
        .filter(|statement| !statement.text.trim().is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql_drivers() -> impl Iterator<Item = DatabaseType> {
        DatabaseType::ALL
            .into_iter()
            .filter(|driver| driver.dialect().supports_sql())
    }

    /// SQL Server calls a procedure named by a batch's first word, so a
    /// read there must start with one of its own read statements.
    fn sql_server_reads(sql: &str) -> bool {
        let first = sql
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .find(|word| !word.is_empty())
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        first.is_empty() || first == "WITH" || SQL_SERVER_READ_KEYWORDS.contains(&first.as_str())
    }

    fn assert_everywhere(sql: &str, access: StatementAccess) {
        for driver in sql_drivers() {
            let expected = if driver == DatabaseType::MsSql && !sql_server_reads(sql) {
                StatementAccess::Write
            } else {
                access
            };
            assert_eq!(classify(driver, sql), expected, "{driver:?}: {sql}");
        }
    }

    #[test]
    fn plain_reads_are_reads() {
        for sql in [
            "SELECT * FROM users",
            "  select 1;",
            "EXPLAIN SELECT 1",
            "SHOW TABLES",
            "WITH recent AS (SELECT * FROM orders) SELECT * FROM recent",
            "PRAGMA table_info(users)",
            "BEGIN; SELECT 1; COMMIT;",
            "SELECT 'DROP TABLE users' AS note -- DELETE nothing",
            "SELECT /* UPDATE */ 1",
            "SET search_path TO app",
            "",
        ] {
            assert_everywhere(sql, StatementAccess::Read);
        }
    }

    #[test]
    fn writes_are_writes() {
        for sql in [
            "INSERT INTO users VALUES (1)",
            "update users set name = 'x'",
            "SELECT 1; DELETE FROM users",
            "WITH gone AS (DELETE FROM users RETURNING *) SELECT * FROM gone",
            "CREATE TABLE t (id INT)",
            "DROP TABLE users",
            "TRUNCATE users",
            "CALL cleanup()",
            "PRAGMA journal_mode = WAL",
            "COPY users FROM '/tmp/u.csv'",
            "DO $$ BEGIN DELETE FROM users; END $$",
        ] {
            assert_everywhere(sql, StatementAccess::Write);
        }
    }

    #[test]
    fn functions_named_like_writes_are_reads_in_a_with_query() {
        for sql in [
            "WITH codes(country, code) AS (VALUES ('SE', '46'), ('NO', '47')),
             cleaned AS (
               -- drop \"(0)\" from the number
               SELECT c.id, regexp_replace(replace(c.phone, '(0)', ''), '[^0-9+]', '', 'g') AS phone
               FROM contacts c
               ORDER BY c.updated_at DESC
             )
             SELECT * FROM cleaned",
            "WITH a AS (SELECT 1) SELECT REPLACE ('a', 'b', 'c')",
            "WITH a AS (SELECT 1) SELECT replace /* note */ -- more\n ('a', 'b', 'c')",
            "WITH a AS (SELECT 1) SELECT truncate(1.5, 1)",
            "WITH a AS (SELECT 1) SELECT insert('abc', 1, 1, 'x')",
            "EXPLAIN ANALYZE WITH a AS (SELECT replace('a', 'b', 'c')) SELECT * FROM a",
        ] {
            assert_everywhere(sql, StatementAccess::Read);
        }
        for (sql, kind) in [
            (
                "WITH a AS (SELECT 1) REPLACE INTO t (x) SELECT * FROM a",
                "REPLACE",
            ),
            (
                "WITH a AS (SELECT 1) INSERT INTO t(x) SELECT * FROM a",
                "INSERT",
            ),
            (
                "WITH a AS (SELECT 1 AS x) INSERT [t] (x) SELECT x FROM a",
                "INSERT",
            ),
            (
                "WITH a AS (SELECT 1 AS x) INSERT[t](x) SELECT x FROM a",
                "INSERT",
            ),
            (
                "WITH a AS (SELECT 1 AS x) INSERT \"t\" (x) SELECT x FROM a",
                "INSERT",
            ),
            (
                "WITH a AS (SELECT 1 AS x) REPLACE `t` (x) SELECT x FROM a",
                "REPLACE",
            ),
            (
                "WITH a AS (SELECT 1 AS x) MERGE INTO t USING a ON t.x = a.x
                 WHEN NOT MATCHED THEN INSERT (x) VALUES (a.x)",
                "MERGE",
            ),
            (
                "WITH a AS (SELECT replace('a', 'b', 'c')), b AS (DELETE FROM t RETURNING *)
                 SELECT * FROM b",
                "DELETE",
            ),
        ] {
            assert_eq!(write_kinds(DatabaseType::PostgreSQL, sql), [kind], "{sql}");
        }
    }

    #[test]
    fn executable_comments_are_writes_unless_known_to_read() {
        for sql in [
            "/*! DELETE FROM t */",
            "/*!50000 DELETE FROM t */",
            "/*M! DELETE FROM t */",
            "/*M!100100 DELETE FROM t */",
            "/*!999999 SELECT */ DELETE FROM t",
            "/*!999999 EXPLAIN */ DELETE FROM t",
            "/*!DELETE /* note */ FROM t */",
            "/*! DELETE FROM t",
            "SELECT 1 /*! INTO OUTFILE '/tmp/x' */",
            "SELECT 1 /*!; DELETE FROM t */",
            "EXPLAIN /*! ANALYZE */ DELETE FROM t",
            "SELECT /*!50000 SQL_NO_CACHE */ 1 /*! INTO OUTFILE '/tmp/x' */",
            "WITH a AS (SELECT 1) INSERT /*! INTO t */ (x) SELECT 1",
            "WITH a AS (SELECT 1) REPLACE /*!50000 t */ (x) SELECT 1",
        ] {
            assert_eq!(
                classify(DatabaseType::MySQL, sql),
                StatementAccess::Write,
                "{sql}"
            );
            assert!(
                write_kinds(DatabaseType::MySQL, sql).contains(&EXECUTABLE_COMMENT_KIND.into()),
                "{sql}"
            );
        }
        for sql in [
            "SELECT /*!40001 SQL_NO_CACHE */ * FROM t",
            "SELECT /*! STRAIGHT_JOIN */ /*!40001 sql_no_cache */ * FROM t",
            "SELECT /*+ MAX_EXECUTION_TIME(1000) */ 1",
            "SELECT /* ! DELETE */ 1",
            "SELECT /*m! DELETE */ 1",
            "SELECT '/*! DELETE FROM t */'",
            "SELECT 1 -- /*! DELETE FROM t */",
            "/* see /*! DELETE */ SELECT 1",
        ] {
            assert_eq!(
                classify(DatabaseType::MySQL, sql),
                StatementAccess::Read,
                "{sql}"
            );
            assert!(write_kinds(DatabaseType::MySQL, sql).is_empty(), "{sql}");
        }
        assert_eq!(
            classify(DatabaseType::PostgreSQL, "SELECT 1 /*! DELETE FROM t */"),
            StatementAccess::Read,
            "a plain comment elsewhere"
        );
    }

    #[test]
    fn write_kinds_name_each_distinct_write() {
        assert_eq!(
            write_kinds(DatabaseType::PostgreSQL, "SELECT 1"),
            Vec::<String>::new()
        );
        assert_eq!(
            write_kinds(
                DatabaseType::PostgreSQL,
                "insert into a values (1); SELECT 1; INSERT INTO b VALUES (2); update a set x = 1"
            ),
            ["INSERT", "UPDATE"]
        );
        assert_eq!(
            write_kinds(
                DatabaseType::PostgreSQL,
                "WITH gone AS (DELETE FROM users RETURNING *) SELECT * FROM gone"
            ),
            ["DELETE"]
        );
        assert_eq!(
            write_kinds(DatabaseType::SQLite, "PRAGMA journal_mode = WAL"),
            ["PRAGMA"]
        );
        assert_eq!(
            write_kinds(
                DatabaseType::Redis,
                "GET a\nset a 1\nCONFIG SET maxmemory 1mb"
            ),
            ["SET", "CONFIG SET"]
        );
    }

    #[test]
    fn explain_is_a_write_only_when_it_runs_a_write() {
        for sql in [
            "EXPLAIN DELETE FROM users",
            "EXPLAIN (FORMAT JSON) UPDATE users SET name = 'x'",
            "EXPLAIN ANALYZE SELECT * FROM users",
            "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) SELECT 1",
            "ANALYZE SELECT * FROM users",
            "ANALYZE users",
            "ANALYZE VERBOSE update_log",
            "DESCRIBE users",
            "DESC SELECT * FROM users",
        ] {
            assert_everywhere(sql, StatementAccess::Read);
        }
        for sql in [
            "EXPLAIN ANALYZE DELETE FROM users",
            "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) UPDATE users SET name = 'x'",
            "EXPLAIN ANALYZE WITH gone AS (DELETE FROM users RETURNING *) SELECT * FROM gone",
            "ANALYZE INSERT INTO users VALUES (1)",
            "ANALYZE FORMAT=JSON DELETE FROM users",
            "SET STATISTICS PROFILE ON; DELETE FROM users; SET STATISTICS PROFILE OFF",
            "DESC ANALYZE DELETE FROM users",
            "DESCRIBE ANALYZE UPDATE users SET name = 'x'",
        ] {
            assert_everywhere(sql, StatementAccess::Write);
        }
        assert_eq!(
            write_kinds(
                DatabaseType::PostgreSQL,
                "EXPLAIN ANALYZE DELETE FROM users"
            ),
            ["DELETE"]
        );
    }

    #[test]
    fn go_separates_sql_server_batches() {
        assert_eq!(
            classify(
                DatabaseType::MsSql,
                "SET SHOWPLAN_ALL ON\nGO\nDELETE FROM users\nGO\nSET SHOWPLAN_ALL OFF"
            ),
            StatementAccess::Read,
            "statements under SHOWPLAN are only compiled"
        );
        for sql in [
            "SELECT 1\nGO\nDELETE FROM users",
            "SELECT 1 -- note\ngo 2\nDELETE FROM users",
            "SELECT 1\n  GO  \nINSERT INTO t VALUES (1)\nGO",
        ] {
            assert_eq!(
                classify(DatabaseType::MsSql, sql),
                StatementAccess::Write,
                "{sql}"
            );
        }
        assert_eq!(
            write_kinds(DatabaseType::MsSql, "SELECT 1\nGO\nDELETE FROM users"),
            ["DELETE"]
        );
        for sql in ["SELECT 'a\nGO\nDELETE'", "SELECT 1 GO"] {
            assert_eq!(
                classify(DatabaseType::MsSql, sql),
                StatementAccess::Read,
                "{sql}"
            );
        }
        assert_eq!(
            classify(
                DatabaseType::MsSql,
                "SET SHOWPLAN_XML ON\nGO\nSELECT 1\nGO\nSET SHOWPLAN_XML OFF\nGO\nDELETE FROM users"
            ),
            StatementAccess::Write,
            "statements after SHOWPLAN is switched off run"
        );
    }

    #[test]
    fn pragma_assignment_is_a_write() {
        assert_eq!(
            classify(DatabaseType::SQLite, "PRAGMA foreign_keys"),
            StatementAccess::Read
        );
        assert_eq!(
            classify(DatabaseType::SQLite, "PRAGMA foreign_keys = ON"),
            StatementAccess::Write
        );
    }

    #[test]
    fn redis_commands() {
        assert_eq!(
            classify(DatabaseType::Redis, "GET foo"),
            StatementAccess::Read
        );
        assert_eq!(
            classify(DatabaseType::Redis, "hgetall user:1"),
            StatementAccess::Read
        );
        assert_eq!(
            classify(DatabaseType::Redis, "CONFIG GET maxmemory"),
            StatementAccess::Read
        );
        assert_eq!(
            classify(DatabaseType::Redis, "SET foo bar"),
            StatementAccess::Write
        );
        assert_eq!(
            classify(DatabaseType::Redis, "CONFIG SET maxmemory 1"),
            StatementAccess::Write
        );
        assert_eq!(
            classify(DatabaseType::Redis, "GET a\nDEL a"),
            StatementAccess::Write
        );
        assert_eq!(
            classify(DatabaseType::Redis, "FLUSHALL"),
            StatementAccess::Write
        );
        assert_eq!(
            classify(DatabaseType::Redis, "SOMETHINGNEW x"),
            StatementAccess::Write
        );
    }

    #[test]
    fn backslash_escapes_cannot_hide_a_write_in_a_string() {
        for sql in [
            r"SELECT 'a\'' ; DELETE FROM users; SELECT 1 -- '",
            r#"SELECT "a\"" ; DELETE FROM users; SELECT 1 -- ""#,
            r"SELECT E'a\'' ; DELETE FROM users; SELECT 1 -- '",
        ] {
            assert_eq!(write_kinds(DatabaseType::MySQL, sql), ["DELETE"], "{sql}");
            assert_eq!(
                write_kinds(DatabaseType::ClickHouse, sql),
                ["DELETE"],
                "{sql}"
            );
        }
        for driver in [
            DatabaseType::PostgreSQL,
            DatabaseType::CockroachDb,
            DatabaseType::DuckDb,
        ] {
            for sql in [
                r"SELECT E'a\'' ; DELETE FROM users; SELECT 1 -- '",
                r"SELECT e'a\'' ; DELETE FROM users; SELECT 1 -- '",
            ] {
                assert_eq!(write_kinds(driver, sql), ["DELETE"], "{driver:?}: {sql}");
            }
        }
        for sql in [
            r"SELECT 'C:\path\' AS folder",
            r"SELECT 'it\'s' AS text, 'it''s' AS other",
        ] {
            assert_everywhere(sql, StatementAccess::Read);
        }
        for driver in [
            DatabaseType::SQLite,
            DatabaseType::MsSql,
            DatabaseType::DuckDb,
            DatabaseType::CockroachDb,
        ] {
            for sql in [
                r"SELECT 'C:\', 'update x'",
                r"SELECT 'C:\', '; DELETE FROM users; --'",
                r"SELECT name'\', '; DELETE FROM users; --'",
            ] {
                assert_eq!(
                    classify(driver, sql),
                    StatementAccess::Read,
                    "{driver:?}: {sql}"
                );
            }
        }
        assert_eq!(
            classify(DatabaseType::PostgreSQL, r"SELECT 'C:\', 'update x'"),
            StatementAccess::Read
        );
    }

    #[test]
    fn writes_hidden_by_the_server_reading_text_otherwise_are_writes() {
        for (driver, sql) in [
            // Switching how strings read.
            (
                DatabaseType::PostgreSQL,
                "SET standard_conforming_strings = off",
            ),
            (
                DatabaseType::PostgreSQL,
                "SET SESSION standard_conforming_strings TO 'off'",
            ),
            (DatabaseType::MySQL, "SET sql_mode = 'NO_BACKSLASH_ESCAPES'"),
            (
                DatabaseType::MySQL,
                "SET SESSION sql_mode = CONCAT(@@sql_mode, ',ANSI_QUOTES')",
            ),
            (DatabaseType::MySQL, "SET sql_mode = @saved"),
            // MySQL's own comments, and `--` that is not one.
            (
                DatabaseType::MySQL,
                "SELECT 1 # '\n; DELETE FROM users; SELECT 1 -- '",
            ),
            (DatabaseType::MySQL, "SELECT 1 --1 ; DELETE FROM users"),
            // `[` quotes only on SQL Server and SQLite.
            (
                DatabaseType::PostgreSQL,
                "SELECT ARRAY[']'] ; DELETE FROM users; SELECT 1 -- ']",
            ),
            (
                DatabaseType::DuckDb,
                "SELECT [']'] ; DELETE FROM users; SELECT 1 -- ']",
            ),
            // `$` inside a name, and on backends without dollar quotes.
            (
                DatabaseType::MySQL,
                "SELECT 1 AS a$b$ ; DELETE FROM users; SELECT 1 AS c$b$",
            ),
            (
                DatabaseType::MsSql,
                "SELECT 1 AS a$b$ ; DELETE FROM users; SELECT 1 AS c$b$",
            ),
            (
                DatabaseType::PostgreSQL,
                "SELECT 1 AS a$b$ ; DELETE FROM users; SELECT 1 AS c$b$",
            ),
            // Block comments nest.
            (
                DatabaseType::PostgreSQL,
                "/* /* */ ' */ DELETE FROM users; -- '",
            ),
            (DatabaseType::MsSql, "/* /* */ ' */ DELETE FROM users; -- '"),
            // A doubled `]` stays in the name.
            (
                DatabaseType::MsSql,
                "SELECT [a]]'] ; DELETE FROM users; --'",
            ),
            // Statements the grammar puts after other words.
            (
                DatabaseType::MySQL,
                "SET STATEMENT max_statement_time=60 FOR DELETE FROM users",
            ),
            (
                DatabaseType::MySQL,
                "SET STATEMENT max_statement_time=60 FOR UPDATE users SET name = 'x'",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM t WHERE n<2) \
                 SEARCH DEPTH FIRST BY n SET seq DELETE FROM users",
            ),
            (
                DatabaseType::PostgreSQL,
                "EXPLAIN ANALYZE WITH RECURSIVE t(n) AS (SELECT 1) \
                 CYCLE n SET is_cycle USING path DELETE FROM users",
            ),
            (
                DatabaseType::PostgreSQL,
                "EXPLAIN ANALYSE DELETE FROM users",
            ),
            (
                DatabaseType::MsSql,
                "SELECT 1 DISABLE TRIGGER audit ON dbo.users",
            ),
            (
                DatabaseType::MsSql,
                "SELECT 1 RESTORE DATABASE x FROM DISK = 'x.bak' WITH REPLACE",
            ),
            (
                DatabaseType::MsSql,
                "SELECT 1 BACKUP DATABASE x TO DISK = 'x.bak'",
            ),
            (
                DatabaseType::MsSql,
                "SELECT 1 FOR UPDATE users SET name = 'x'",
            ),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Write,
                "{driver:?}: {sql}"
            );
        }
        for (driver, sql) in [
            (DatabaseType::MySQL, "SELECT 1 -- '\n"),
            (DatabaseType::MySQL, "SELECT '#' AS hash, `a$b$` FROM t"),
            (DatabaseType::ClickHouse, "SELECT 1 # comment with DELETE\n"),
            (
                DatabaseType::PostgreSQL,
                "SELECT $1, $tag$ DELETE $tag$, $$;$$",
            ),
            (
                DatabaseType::PostgreSQL,
                "/* outer /* DELETE */ still */ SELECT 1",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH copy AS (SELECT 1) SELECT * FROM copy",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH RECURSIVE t(n) AS (SELECT 1) SEARCH BREADTH FIRST BY n SET ord SELECT * FROM t",
            ),
            (
                DatabaseType::MySQL,
                "SET STATEMENT max_statement_time=60 FOR SELECT * FROM users",
            ),
            (DatabaseType::MsSql, "SELECT [a]]b] FROM t"),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Read,
                "{driver:?}: {sql}"
            );
        }
        for (driver, sql) in [
            // SHOWPLAN is refused unless alone in its batch.
            (
                DatabaseType::MsSql,
                "SELECT 1;\nSET SHOWPLAN_ALL ON\nGO\nDELETE FROM t",
            ),
            // A procedure called without EXEC.
            (DatabaseType::MsSql, "[dbo].[DeleteAllOrders] 'x'"),
            (DatabaseType::MsSql, "Reset 'x'"),
            (DatabaseType::MsSql, "Describe 'x'"),
            // PostgreSQL takes non-ASCII characters for letters.
            (
                DatabaseType::PostgreSQL,
                "SELECT 1 AS €$x$; DELETE FROM t; SELECT 1 AS €$x$",
            ),
            (
                DatabaseType::PostgreSQL,
                "SELECT $€$ $x$ $€$; DELETE FROM t; SELECT $€$ $x$ $€$",
            ),
            // SQLite's Tcl variables hold quotes.
            (
                DatabaseType::SQLite,
                "SELECT $a(') ; DELETE FROM t ; SELECT $b(')",
            ),
            (
                DatabaseType::SQLite,
                "SELECT @a(') ; DELETE FROM t ; SELECT :b(')",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM t WHERE n<3) \
                 CYCLE n SET values USING p DELETE FROM accounts",
            ),
            // Under a multibyte client encoding a backslash after a
            // non-ASCII character may end that character.
            (DatabaseType::MySQL, "SET NAMES gbk"),
            (DatabaseType::MySQL, "SET character_set_client = 'big5'"),
            (DatabaseType::PostgreSQL, "SET client_encoding TO 'SJIS'"),
            (DatabaseType::PostgreSQL, "SET client_encoding = sjis"),
            (DatabaseType::SQLite, "PRAGMA user_version(7)"),
            (DatabaseType::SQLite, "PRAGMA main.journal_mode(WAL)"),
            (DatabaseType::SQLite, "PRAGMA optimize"),
            (
                DatabaseType::DuckDb,
                "PRAGMA create_fts_index('docs', 'id', 'body')",
            ),
            (DatabaseType::PostgreSQL, "COMMIT PREPARED 'gid'"),
            (DatabaseType::PostgreSQL, "ROLLBACK PREPARED 'gid'"),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Write,
                "{driver:?}: {sql}"
            );
        }
        for (driver, sql) in [
            (
                DatabaseType::MsSql,
                "SET SHOWPLAN_XML ON\nGO\nDELETE FROM t\nGO\nSET SHOWPLAN_XML OFF",
            ),
            (
                DatabaseType::SQLite,
                "SELECT $value, :name, @id FROM t WHERE a = '$x(y'",
            ),
            (DatabaseType::SQLite, "PRAGMA table_info(users)"),
            (DatabaseType::SQLite, "PRAGMA main.index_list(users)"),
            (DatabaseType::SQLite, "PRAGMA foreign_keys"),
            (DatabaseType::DuckDb, "SELECT 'é\\' AS standard"),
            (DatabaseType::CockroachDb, "SELECT 'é\\' AS standard"),
            (DatabaseType::SQLite, r"SELECT 'é\' AS literal"),
            (DatabaseType::MsSql, "SELECT name FROM t\nEND"),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Read,
                "{driver:?}: {sql}"
            );
        }
        for (driver, sql) in [
            (
                DatabaseType::CockroachDb,
                "SELECT * FROM [DELETE FROM t RETURNING 1]",
            ),
            (
                DatabaseType::PostgreSQL,
                "EXPLAIN (\"analyze\") DELETE FROM t",
            ),
            (DatabaseType::SQLite, "PRAGMA \"user_version\" = '5'"),
            (DatabaseType::SQLite, "PRAGMA [user_version]('5')"),
            (DatabaseType::SQLite, "PRAGMA [journal_mode](DELETE)"),
            (DatabaseType::SQLite, "SELECT $a::(');DELETE FROM t;--'"),
            (DatabaseType::MsSql, "[dbo].[purge_all] 'x' SELECT 1"),
            (DatabaseType::MsSql, "[purge_all]\nSELECT 1"),
            (
                DatabaseType::MySQL,
                "BEGIN NOT ATOMIC SET STATEMENT max_statement_time=1 FOR UPDATE t SET a=1; END",
            ),
            (DatabaseType::ClickHouse, "SELECT 1 # x;DROP TABLE t"),
            (DatabaseType::SQLite, "PRAGMA a$b(')');DELETE FROM t;--'"),
            (DatabaseType::MsSql, "GO 0\nSELECT 1"),
            (
                DatabaseType::SQLite,
                "WITH x AS (SELECT@a(')) DELETE FROM t --'",
            ),
            (DatabaseType::SQLite, "PRAGMA main.\"user_version\"(5)"),
            (DatabaseType::SQLite, "PRAGMA main.[user_version](5)"),
            (DatabaseType::SQLite, "PRAGMA main.\"user_version\" = '7'"),
            (
                DatabaseType::MySQL,
                "BEGIN NOT ATOMIC RENAME TABLE a TO b; END",
            ),
            (
                DatabaseType::MsSql,
                "SET SHOWPLAN_ALL ON +\nGO\nDELETE FROM t\nGO",
            ),
            (
                DatabaseType::MsSql,
                "SET SHOWPLAN_ALL ON 'x'\nGO\nDELETE FROM t",
            ),
            (
                DatabaseType::MsSql,
                "SET SHOWPLAN_XML = ON\nGO\nDELETE FROM t",
            ),
            (DatabaseType::DuckDb, "/* /* */; DELETE FROM t; -- */"),
            (DatabaseType::MsSql, "SELECT 1DELETE FROM t"),
            (DatabaseType::MsSql, "SELECT 1.5UPDATE t SET x = 0"),
            (
                DatabaseType::DuckDb,
                "SELECT E'a'\n'\\' , ' ; DELETE FROM t; -- '",
            ),
            (
                DatabaseType::DuckDb,
                "SELECT E'a'\n-- c\n'\\' , ' ; DELETE FROM t; -- '",
            ),
            (
                DatabaseType::CockroachDb,
                "SELECT E'a'\n'\\' , ' ; DELETE FROM t; -- '",
            ),
            (
                DatabaseType::MySQL,
                "BEGIN RENAME TABLE accounts TO accounts_old; END;",
            ),
            (DatabaseType::MySQL, "BEGIN OPTIMIZE TABLE t; END;"),
            (DatabaseType::MySQL, "SET NAMES sjis"),
            (DatabaseType::MySQL, "SET NAMES 'sjis'"),
            (DatabaseType::MySQL, "SET CHARACTER SET gbk"),
            (DatabaseType::MySQL, "SET @@character_set_client = big5"),
            (
                DatabaseType::ClickHouse,
                "// SELECT\nINSERT INTO t VALUES (1)",
            ),
            (
                DatabaseType::ClickHouse,
                "SELECT 1 // '\nINSERT INTO t VALUES ('x')",
            ),
            (DatabaseType::MsSql, "SELECT 0xUPDATE t SET a = 1"),
            (DatabaseType::MsSql, "SELECT 1e5DELETE FROM t"),
            (DatabaseType::DuckDb, "EXPLAIN ANALYZE COMMIT"),
            (DatabaseType::DuckDb, "EXPLAIN ANALYZE ROLLBACK"),
            (DatabaseType::DuckDb, "EXPLAIN ANALYZE CALL f((SELECT 1))"),
            (DatabaseType::DuckDb, "EXPLAIN ANALYZE PRAGMA x(1)"),
            (
                DatabaseType::MySQL,
                "EXPLAIN ANALYZE FORMAT=TREE DELETE FROM t",
            ),
            (
                DatabaseType::PostgreSQL,
                "EXPLAIN (ANALYZE, FORMAT JSON) DELETE FROM t",
            ),
            (
                DatabaseType::PostgreSQL,
                "SELECT 1 -- note\r; DELETE FROM users",
            ),
            (
                DatabaseType::DuckDb,
                "SELECT 1 -- note\r; DELETE FROM users",
            ),
            (
                DatabaseType::CockroachDb,
                "SELECT 1 -- note\r; DELETE FROM users",
            ),
            (
                DatabaseType::MySQL,
                "SELECT '\\''; SET sql_mode='NO_BACKSLASH_ESCAPES'; SELECT '\\'; DELETE FROM t; -- '",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH RECURSIVE a(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM a WHERE n<3) \
                 CYCLE n SET is_cycle USING \"path\" DELETE FROM t",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH RECURSIVE a(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM a WHERE n<3) \
                 SEARCH DEPTH FIRST BY n SET \"seq\" DELETE FROM t",
            ),
            (
                DatabaseType::MySQL,
                "BEGIN NOT ATOMIC RENAME TABLE a TO b; END",
            ),
            (
                DatabaseType::CockroachDb,
                "SHOW JOBS SELECT id FROM [DELETE FROM t RETURNING id]",
            ),
            (
                DatabaseType::MySQL,
                "SELECT 1 --\u{a0}x FROM (SELECT 1 AS `\u{a0}x`) d; DELETE FROM t",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<2) \
                 SEARCH DEPTH FIRST BY n SET by DELETE FROM t",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<2) \
                 CYCLE n SET c USING by UPDATE t SET v = 1",
            ),
            (
                DatabaseType::CockroachDb,
                "SELECT b'\\''; DELETE FROM t; --'",
            ),
            (
                DatabaseType::PostgreSQL,
                "WITH x AS (WITH RECURSIVE w(a) AS (SELECT 1 UNION ALL SELECT a+1 FROM w WHERE a < 3) \
                 CYCLE a SET c USING p DELETE FROM t RETURNING 1) SELECT 1",
            ),
            (DatabaseType::MsSql, "GO /**/\nSELECT 1"),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Write,
                "{driver:?}: {sql}"
            );
        }
        assert_eq!(
            classify(DatabaseType::PostgreSQL, "EXPLAIN (FORMAT JSON) SELECT 'x'"),
            StatementAccess::Read
        );
        for (driver, sql) in [
            (DatabaseType::MySQL, "SELECT `名前` FROM users"),
            (
                DatabaseType::MsSql,
                "SELECT id INTO #scratch FROM t; SELECT * FROM #scratch",
            ),
            (
                DatabaseType::PostgreSQL,
                "SELECT id INTO TEMP scratch FROM t",
            ),
            (DatabaseType::MySQL, "SET @names = 'Ada'"),
            (DatabaseType::MySQL, "SET NAMES utf8mb4"),
            (DatabaseType::MySQL, "SET NAMES 'utf8mb4'"),
            (DatabaseType::MySQL, "SET character_set_client = 'utf8mb4'"),
            (DatabaseType::PostgreSQL, "SET client_encoding TO 'UTF8'"),
            (
                DatabaseType::MySQL,
                "SELECT * FROM imports WHERE file = 'C:\\Data\\Malmö\\jan.csv'",
            ),
            (
                DatabaseType::DuckDb,
                "UNPIVOT monthly_sales ON jan, feb, mar INTO NAME month VALUE sales",
            ),
            (
                DatabaseType::DuckDb,
                "SELECT * FROM (UNPIVOT t ON a, b INTO NAME k VALUE v)",
            ),
            (DatabaseType::MySQL, "DESC `shop`.orders"),
            (DatabaseType::MySQL, "EXPLAIN `shop`.orders"),
            (DatabaseType::DuckDb, "DESCRIBE \"Sales\".orders"),
            (DatabaseType::ClickHouse, "DESC `db`.events"),
            (
                DatabaseType::MsSql,
                "(SELECT id FROM a) UNION (SELECT id FROM b)",
            ),
            (
                DatabaseType::MsSql,
                "SELECT BulkColumn FROM OPENROWSET(BULK 'C:\\data\\orders.json', SINGLE_CLOB) AS j",
            ),
            (DatabaseType::MySQL, "SET @c = @@character_set_client"),
            (DatabaseType::MySQL, "SET @saved = @@sql_mode; SELECT 1"),
            (DatabaseType::MySQL, "SET @old_sql_mode = @@sql_mode"),
            (
                DatabaseType::MySQL,
                "SET @saved_sql_mode := @@SESSION.sql_mode",
            ),
            (DatabaseType::MySQL, "SET @sql_mode = @@sql_mode"),
            (DatabaseType::CockroachDb, "SET autocommit_before_ddl = off"),
            (DatabaseType::MySQL, "SET @x = @@autocommit"),
            (
                DatabaseType::PostgreSQL,
                "SELECT id FROM jobs WHERE run_at < '2024-01-01'::timestamp with time zone FOR UPDATE SKIP LOCKED",
            ),
            (
                DatabaseType::MsSql,
                "SELECT o.Id FROM Orders o WITH (NOLOCK) JOIN dbo.Import i ON i.Id = o.Id",
            ),
            (
                DatabaseType::MsSql,
                "DECLARE @x int = 1; IF @x = 1 SELECT 'a';",
            ),
            (
                DatabaseType::MsSql,
                "BEGIN TRY SELECT 1/0; END TRY BEGIN CATCH THROW; END CATCH",
            ),
            (DatabaseType::MySQL, "SET @charset = 'utf8mb4'"),
            (
                DatabaseType::MsSql,
                "DECLARE @Names nvarchar(100); SET @Names = N'x'",
            ),
            (
                DatabaseType::MsSql,
                "SET NOCOUNT ON SELECT Names FROM dbo.People",
            ),
            (
                DatabaseType::MsSql,
                "DECLARE @total int = (SELECT COUNT(*) FROM t); PRINT @total",
            ),
            (DatabaseType::MySQL, "SELECT * FROM `kö` WHERE `ä` = 1"),
            (DatabaseType::MsSql, "SELECT * FROM dbo.Conversation"),
            (DatabaseType::MsSql, "SELECT * FROM dbo.Call"),
            (DatabaseType::MsSql, "SELECT * FROM dbo.Import"),
            (
                DatabaseType::MsSql,
                "SELECT Id, Enable, Move, Send FROM Settings",
            ),
            (DatabaseType::MsSql, "SELECT REPLACE(name, 'a', 'b') FROM t"),
            (
                DatabaseType::MsSql,
                "BEGIN TRY SELECT 1/0; END TRY BEGIN CATCH SELECT ERROR_MESSAGE(); END CATCH",
            ),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Read,
                "{driver:?}: {sql}"
            );
            assert!(
                transaction_control_kinds(driver, sql).is_empty(),
                "{driver:?}: {sql}"
            );
        }
        for sql in [
            "BEGIN AS OF SYSTEM TIME follower_read_timestamp()",
            "BEGIN PRIORITY HIGH",
        ] {
            assert_eq!(
                classify(DatabaseType::CockroachDb, sql),
                StatementAccess::Read,
                "{sql}"
            );
            assert_eq!(
                transaction_control_kinds(DatabaseType::CockroachDb, sql),
                ["BEGIN"],
                "{sql}"
            );
        }
        for sql in [
            "SELECT 1 SEND ON CONVERSATION @h (0x01)",
            "SELECT 1 ENABLE TRIGGER t ON users",
            "SELECT 1 BEGIN DIALOG @h FROM SERVICE a TO SERVICE 'b'",
        ] {
            assert_eq!(
                classify(DatabaseType::MsSql, sql),
                StatementAccess::Write,
                "{sql}"
            );
        }
        assert_eq!(
            classify(DatabaseType::MySQL, "SET sql_mode = 'ANSI_QUOTES'"),
            StatementAccess::Write
        );
        for (driver, sql) in [
            (
                DatabaseType::MySQL,
                r"SELECT * FROM t WHERE name = 'O\'Brien' OR note = 'a;b'",
            ),
            (
                DatabaseType::MySQL,
                r"SELECT * FROM products WHERE name = 'Men\'s shirt' AND descr LIKE '%tucked into%'",
            ),
            (
                DatabaseType::PostgreSQL,
                r"SELECT replace(path, '\', '/') FROM files WHERE note = 'x;y'",
            ),
            (
                DatabaseType::PostgreSQL,
                r"SELECT * FROM files WHERE dir = 'C:\exports\' AND msg LIKE '%into%'",
            ),
            (
                DatabaseType::DuckDb,
                "EXPLAIN (SELECT 'a' AS x) UNION ALL (SELECT 'b')",
            ),
            (
                DatabaseType::PostgreSQL,
                "EXPLAIN (FORMAT JSON) (SELECT 'a') UNION (SELECT 'b')",
            ),
            (
                DatabaseType::MySQL,
                "EXPLAIN ANALYZE (SELECT 1) UNION (SELECT 2)",
            ),
            (DatabaseType::PostgreSQL, "SET client_encoding TO 'WIN1252'"),
            (DatabaseType::MySQL, "SET NAMES latin2"),
            (
                DatabaseType::PostgreSQL,
                "SET standard_conforming_strings = on",
            ),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Read,
                "{driver:?}: {sql}"
            );
        }
        // A carriage return does not end MySQL's comment, so the quote after
        // it is not code.
        assert_eq!(
            classify(DatabaseType::MySQL, "SELECT 1 -- x\r'\nSELECT 2"),
            StatementAccess::Read
        );
        // The driver does not cut a `GO` inside a bracketed name either, so
        // the server reads one name.
        assert_eq!(
            classify(
                DatabaseType::MsSql,
                "SELECT 1 AS [a]]\nGO\nDELETE FROM t --]"
            ),
            StatementAccess::Read
        );
        for sql in [
            "SET autocommit = 1",
            "SET `autocommit` = 1",
            "SET SESSION \"autocommit\" = 1",
        ] {
            assert_eq!(
                transaction_control_kinds(DatabaseType::MySQL, sql),
                ["SET AUTOCOMMIT"],
                "{sql}"
            );
        }
        assert_eq!(
            transaction_control_kinds(DatabaseType::MySQL, "ANALYZE TABLE users"),
            ["ANALYZE TABLE"]
        );
        for sql in ["SELECT 1COMMIT", "SELECT 1eCOMMIT"] {
            assert_eq!(
                transaction_control_kinds(DatabaseType::MsSql, sql),
                ["COMMIT"],
                "{sql}"
            );
        }
        assert_eq!(
            transaction_control_kinds(DatabaseType::MsSql, "SELECT 0x1FROLLBACK"),
            ["ROLLBACK"]
        );
        assert_eq!(
            classify(DatabaseType::PostgreSQL, "SELECT id INTO copy FROM t"),
            StatementAccess::Write
        );
        assert_eq!(
            classify(DatabaseType::PostgreSQL, "DISCARD TEMP"),
            StatementAccess::Read
        );
        assert_eq!(
            transaction_control_kinds(DatabaseType::PostgreSQL, "DISCARD TEMP"),
            ["DISCARD"]
        );
        assert_eq!(
            transaction_control_kinds(DatabaseType::CockroachDb, "SHOW COMMIT TIMESTAMP"),
            ["SHOW COMMIT TIMESTAMP"]
        );
        assert_eq!(
            transaction_control_kinds(DatabaseType::MySQL, "ANALYZE TABLES users"),
            ["ANALYZE TABLE"]
        );
        assert_eq!(
            transaction_control_kinds(
                DatabaseType::MySQL,
                "SET STATEMENT max_statement_time=0 FOR COMMIT"
            ),
            ["COMMIT"]
        );
        assert_eq!(
            transaction_control_kinds(DatabaseType::MsSql, "SELECT 1 COMMIT"),
            ["COMMIT"]
        );
        assert_eq!(
            transaction_control_kinds(DatabaseType::MsSql, "SELECT 1 BEGIN TRAN"),
            ["BEGIN"]
        );
        assert!(
            transaction_control_kinds(DatabaseType::MsSql, "IF 1 = 1 BEGIN SELECT 1 END")
                .is_empty()
        );
    }

    #[test]
    fn reads_that_write_are_writes() {
        for (sql, kind) in [
            ("SELECT * INTO backup FROM users", "INTO"),
            ("SELECT * FROM users INTO OUTFILE '/tmp/u'", "INTO"),
            ("WITH a AS (SELECT 1 AS x) SELECT * INTO t FROM a", "INTO"),
            ("BEGIN DELETE FROM users END", "DELETE"),
            ("BEGIN NOT ATOMIC DELETE FROM users", "DELETE"),
            ("SET GLOBAL read_only = 0", "SET GLOBAL"),
            ("SET @@GLOBAL.read_only = 0", "SET GLOBAL"),
            (
                "SET sql_mode = 'TRADITIONAL', GLOBAL read_only = 0",
                "SET GLOBAL",
            ),
            (
                "SELECT * FROM (DELETE FROM users RETURNING *) AS gone",
                "DELETE",
            ),
            ("SET PERSIST max_connections = 10", "SET PERSIST"),
            ("SET PASSWORD FOR 'app'@'%' = 'x'", "SET PASSWORD"),
            ("SET DEFAULT ROLE admin TO 'app'@'%'", "SET DEFAULT"),
            ("RESET MASTER", "RESET MASTER"),
            ("RESET BINARY LOGS AND GTIDS", "RESET BINARY"),
        ] {
            assert_eq!(write_kinds(DatabaseType::MySQL, sql), [kind], "{sql}");
        }
        for (sql, kind) in [
            ("SELECT 1 DELETE FROM users", "DELETE"),
            ("SELECT 1 EXEC sp_cleanup", "EXEC"),
            ("SET NOCOUNT ON UPDATE users SET name = 'x'", "UPDATE"),
            ("SELECT copy FROM t MERGE INTO t USING s ON 1 = 1", "MERGE"),
        ] {
            assert_eq!(write_kinds(DatabaseType::MsSql, sql), [kind], "{sql}");
        }
        for (driver, sql) in [
            (DatabaseType::ClickHouse, "SELECT * FROM merge('db', '^t')"),
            (
                DatabaseType::ClickHouse,
                "SELECT * FROM merge (currentDatabase(), 'x')",
            ),
            (
                DatabaseType::MsSql,
                "SELECT * FROM a INNER MERGE JOIN b ON a.id = b.id",
            ),
            (
                DatabaseType::MsSql,
                "SELECT * FROM a JOIN b ON a.id = b.id OPTION (MERGE JOIN)",
            ),
            (
                DatabaseType::MsSql,
                "SELECT 1 UNION SELECT 2 OPTION (MERGE UNION)",
            ),
            (
                DatabaseType::MySQL,
                "SELECT COUNT(*) INTO @total FROM users",
            ),
            (
                DatabaseType::MySQL,
                "SELECT exec, copy, merge, call FROM jobs",
            ),
            (
                DatabaseType::PostgreSQL,
                "SELECT exec, copy, call, upsert FROM jobs",
            ),
            (DatabaseType::PostgreSQL, "SET search_path TO global"),
            (DatabaseType::PostgreSQL, "SELECT a.copy, b.grant FROM a, b"),
        ] {
            assert_eq!(
                classify(driver, sql),
                StatementAccess::Read,
                "{driver:?}: {sql}"
            );
        }
        for driver in sql_drivers().filter(|driver| *driver != DatabaseType::MsSql) {
            for sql in [
                "SELECT * FROM users FOR UPDATE",
                "SELECT * FROM users FOR NO KEY UPDATE SKIP LOCKED",
            ] {
                assert_eq!(
                    classify(driver, sql),
                    StatementAccess::Read,
                    "{driver:?}: {sql}"
                );
            }
        }
        for sql in [
            "SHOW CREATE TABLE users",
            "SHOW GRANTS FOR CURRENT_USER",
            "SET SESSION sql_mode = 'TRADITIONAL'",
            "SET @x = 'GLOBAL'",
            "RESET ALL",
            "RESET search_path",
            "BEGIN TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "ROLLBACK TO SAVEPOINT before_import",
        ] {
            assert_everywhere(sql, StatementAccess::Read);
        }
    }

    #[test]
    fn transaction_control_is_named() {
        assert_eq!(
            transaction_control_kinds(DatabaseType::PostgreSQL, "COMMIT"),
            ["COMMIT"]
        );
        assert_eq!(
            transaction_control_kinds(DatabaseType::MySQL, "begin; select 1; rollback"),
            ["BEGIN", "ROLLBACK"]
        );
        assert!(transaction_control_kinds(DatabaseType::PostgreSQL, "SELECT 'COMMIT'").is_empty());
        assert!(transaction_control_kinds(DatabaseType::Redis, "MULTI").is_empty());
    }

    #[test]
    fn redis_reads_arguments_as_the_driver_does() {
        for line in [
            r#"CONFIG "SET" requirepass x"#,
            "CLIENT 'KILL' ID 5",
            r#"CONFIG "\x53ET" requirepass x"#,
            r#""DEL" key"#,
            r#"GET "unclosed"#,
        ] {
            assert_eq!(
                classify(DatabaseType::Redis, line),
                StatementAccess::Write,
                "{line}"
            );
        }
        assert_eq!(
            classify(DatabaseType::Redis, r#"GET "my key""#),
            StatementAccess::Read
        );
    }

    #[test]
    fn driver_dispatch() {
        assert_eq!(
            classify(DatabaseType::Redis, "SET a b"),
            StatementAccess::Write
        );
        assert_eq!(
            classify(DatabaseType::PostgreSQL, "SET search_path TO app"),
            StatementAccess::Read
        );
    }
}
