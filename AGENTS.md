# Blanco SQL Editor - Development Notes

## Project Overview

Blanco is a cross-platform SQL editor built with GPUI and gpui-component. It provides a modern, native UI for executing SQL queries against various databases.

## Getting Started

The SQL grammars come from `tree-sitter-sql-polyglot`, a git dependency on the `blanco-dialect-coverage` branch of our fork `zanmato/Tree-sitter-sql-polyglot` (upstream `relativelyunknown/Tree-sitter-sql-polyglot`). It holds an ANSI base grammar and one grammar per dialect built on it. Blanco enables the `postgres`, `mariadb`, `sqlite`, `tsql`, `clickhouse`, `duckdb` and `cockroachdb` features. `Dialect::sql_grammar()` picks a backend's `SqlGrammar`: MySQL connections use MariaDB's grammar, a superset of MySQL's, and SQL that belongs to no backend (snippets, the import preview) uses the ANSI base. The fork commits its parsers compressed (`parser.c.br`) and its build script inflates them, so building Blanco never runs `tree-sitter generate`.

Grammar fixes go to the fork with a corpus test in each dialect they touch, then Blanco's lockfile is bumped (`cargo update -p tree-sitter-sql-polyglot`). In the fork, generate one grammar at a time and compress the parsers before pushing. Never run `npm run generate:all`, which generates every dialect at once: ClickHouse alone peaks at about 31 GB of memory.

`sql_parser::statement_parser` keeps one tree-sitter parser per grammar and thread, created the first time that grammar is parsed, and every function that parses takes the `SqlGrammar`. `sql_parser::language` and `sql_parser::highlights_query` give a grammar's language and highlight query (the base captures plus the dialect's own). For highlighting, `sql::register_languages` registers only the ANSI grammar at startup. A backend's grammar is registered by `sql::highlight_language(db_type)` when the first editor or log view for it opens, so code that names a highlighter language for a connection must go through it. Registered names all start with `sql` (`sql`, `sql_postgres`, `sql_duckdb`, ...), which `SqlView` relies on to terminate logged statements with `;`.

The in-tree `crates/tree-sitter-redis` grammar highlights the editor when the active connection is a Redis (non-SQL) backend. We author it and commit its parser the same way the fork does: `crates/tree-sitter-redis/scripts/generate-parser.sh` runs `tree-sitter generate` and writes `src/parser.c.br` and `src/node-types.json.br`, which its build script inflates. Regenerate it after changing `grammar.js`, with the CLI release the fork uses (0.26.3) so both share a parser ABI. The command/subcommand catalog is codegenned from a live server (`COMMAND LIST` / `COMMAND DOCS`) into two committed artifacts: `grammar/keywords.js` (consumed by the grammar) and `bindings/rust/commands.rs` (exposed as `tree_sitter_redis::commands` + `tree_sitter_redis::subcommands_for`, consumed by the editor's Redis completion provider so highlighting and completion share one command set). Regenerate both after a Redis upgrade with `python3 crates/tree-sitter-redis/scripts/extract-redis-commands.py` (defaults to the docker-compose dev server on `127.0.0.1:6400`). The editor language is chosen per connection by `DatabaseType::editor_language()` (a SQL grammar's name, or `"redis"`). The Redis grammar is registered at startup in `main.rs` (`redis_syntax::register_language`). Redis tabs get `redis_completion::RedisCompletionProvider` (command/subcommand completion) instead of the SQL completion/selection-range/linting machinery, which is gated behind `supports_sql()`.

PostgreSQL and CockroachDB highlighting register `plpgsql` as an injection
for the `dollar_quoted_body` node in `DO` blocks and routines whose language
is PL/pgSQL, named as an identifier or as the string literal pgAdmin writes
(`LANGUAGE 'plpgsql'`). The injection query lives in
`sql/postgres_injections.scm` and serves both, since CockroachDB's grammar
extends PostgreSQL's. It leaves delimiters, ordinary dollar-quoted literals
and bodies in other languages as strings. The in-tree `crates/tree-sitter-plpgsql` grammar highlights the shared
tokens of SQL and PL/pgSQL, not their statement structure. Regenerate its
compressed parser with its `scripts/generate-parser.sh` after grammar changes.
SQLx reports PostgreSQL notices as tracing events. `QueryNotices` scopes capture
to the editor run across the Tokio task boundary, and the tab writes the
messages as SQL Log comments before displaying the result or error.
Tests install the layer with `logging::capture_postgres_notices_in_tests`, a
global subscriber set once: a scoped one loses events to tracing's per site
interest cache, which the first thread to reach a site fills.

## Redis

`crates/redis` drives Redis through fred, built with rustls on ring (the
provider the workspace already builds) and `sentinel-auth`. Its URL is
fred's own (`redis`, `rediss`, `redis-cluster`, `redis-sentinel` and their
TLS forms, `node=`, `sentinelServiceName=`) plus Blanco's parameters, which
`redis::config` takes off first: `client_name`, and `tls_ca`, `tls_cert`,
`tls_key`, `tls_verify=false` and `tls_server_name`, the server's host when
an SSH tunnel's local end is in the URL. `ConnectionConfig` builds it through
`url::Url`, so credentials are encoded, from the connection's SSL fields and
its `RedisTopology` (standalone, Cluster with seed nodes, Sentinel with a
service name), stored as JSON in `connections.redis_topology`. Cluster and
Sentinel refuse SSH, since their servers are reached at the addresses they
announce, and a cluster lists database 0 only. There is no sentinel password
yet: fred authenticates to sentinels only with sentinel credentials, so
sentinels must run without `requirepass`.

Each `RedisConnection` holds two fred clients. The session runs what a query
tab sends, so `SELECT`, `MULTI` and blocking pops stay there (a `SELECT` is
made again after a reconnect). The catalog serves the sidebar's `SCAN`
(`scan_cluster_buffered` on a cluster), the key inspector and its edits, so
neither waits behind a blocking command nor sees the session's state.
Commands that turn a connection into a push stream (`SUBSCRIBE`, `MONITOR`,
`CLIENT REPLY`) are refused. `max_command_attempts` is 1, because fred would
otherwise send a command again after its connection dropped, and an `INCR`
typed once must not run twice. Lines starting with `#` are the editor's
comments and are skipped. `command::tokenize` reads arguments as
`redis-cli` does, escapes included, and yields bytes. Replies are shaped by
command (`INFO`, `CLIENT LIST`, `SLOWLOG GET`, `SCAN` pages, field/value and
member/score replies, `XINFO`, `XRANGE`) and otherwise laid out like
`redis-cli`, nested arrays numbered and indented. Bytes that are not UTF-8
show as `0x` hex.

The key inspector (`results_panel/key_inspector.rs`) reads a key a page at a
time (`Connection::read_key_page`, an opaque token from `KeyValueResult::next_page`):
`LRANGE` and `ZRANGE` by index, `HSCAN` and `SSCAN` by cursor, `XRANGE` from
the id after the last one, and strings over 4 MB by `GETRANGE`. Values are
`RedisBytes` with what `redis::decode` finds in them (gzip, zstd, lz4,
snappy and zlib frames, JSON, MessagePack, JWT). Edits are
`blanco_core::KeyEdit`, applied with `Connection::apply_key_edit`: replacing a
hash field, set member or sorted set member is one `MULTI`, and removing a
list element is a script that first checks the element still holds the value
shown. A binary value is edited as hex, a JSON one is stored back compact,
and other decoded values are read only. `KeyEdit::command_text` feeds the
read only guard and the confirmation shown on connections whose environment
confirms writes. The process list reads `CLIENT LIST`, stops a blocked
command with `CLIENT UNBLOCK id ERROR` and ends a client with `CLIENT KILL ID`.
`cargo test -p redis` exercises paging, every edit and the session's
separation against the compose server, and
`results_panel/key_inspector_test.rs` the inspector itself.

## SQL function catalogs and signature help

Built-in function completion and the signature-help popover read per-dialect
catalogs in `crates/blanco/src/sql/functions/`. `postgres.rs` (pg_catalog.pg_proc),
`mysql.rs` (MariaDB `mysql.help_topic`) and `clickhouse.rs` (`system.functions`)
are generated from the docker-compose dev servers by
`python3 scripts/extract-sql-functions.py all` (stdlib only: uses the host `psql`,
`docker exec` into the MariaDB container, and ClickHouse's HTTP port).
`sqlite.rs` and `mssql.rs` are curated by hand because those engines expose no
signature catalog; the `sqlite` subcommand only lints the curated file against
`pragma_function_list`. Every catalog is sorted by lowercased name so
`sql::functions::lookup` can binary-search and overloads stay adjacent; a test
asserts the order. User-defined functions come from
`Connection::list_function_signatures` (Postgres, MySQL, MSSQL) and are cached in
`MetadataCache::functions_by_schema`.

The popover itself lives in the gpui-component fork (`SignatureHelpProvider`,
`SignatureHelpPopover`; branch `blanco`). `sql::signature_help` implements the
provider using `CompletionContext::enclosing_call`, which the parser fills from
the tree-sitter `invocation` node with a textual fallback for unclosed calls.
Function completion items insert `name($0)` as an LSP snippet; the fork's
`insert_completion` places the caret at `$0`, so help opens right after accepting.

## Completion metadata

`SqlCompletionProvider` owns its metadata fetches (`in_flight`, keyed by `MetadataKey`)
instead of letting a completion request own them. The editor drops a request on the next
keystroke, so a fetch tied to the request restarts on every key and never finishes on a
slow connection. Requests join the running fetch, expired cache entries are served while
a refresh runs behind them, a fetch is bounded by the query timeout setting, and a failed
fetch caches nothing (`fetch.rs` returns errors, never an empty listing).

## Keyword completion

Keywords are ranked by `sql/completion/keywords.rs`, which reads the tokens
before the cursor in the innermost parenthesized group rather than the
tree-sitter tree (mostly ERROR nodes while typing): the last clause keyword,
the statement verb, and whether an item was just finished. The keywords that
position expects come first (`ItemGroup::ExpectedKeyword`, ahead of names),
the rest follow, and clause keywords the statement already holds sink to the
end. Keywords only some backends understand are listed in
`Dialect::BACKEND_KEYWORDS` and offered where `Dialect::backend_keywords` has
them. `is_sql_keyword` reads the separate `RESERVED_WORDS`, which leaves those
backend keywords out so `settings.` still completes a table named `settings`.

## Binary and deferred values

Result rows carry text, so the bytes of a binary column travel as `0x` plus
lowercase hex (`blanco_core::binary`), which every driver produces for
`ColumnType::Binary`. Anything that writes a value back goes through
`Dialect::value_literal`, which spells hex notation of a binary column as the
backend's byte literal: change operations (`ColumnValue::Binary`, binary primary
keys included), the SQL and VALUES transformers, filters
(`FilterCondition::binary`). Text without the `0x` in a binary cell is sent as a
string. `results_panel/binary_viewer.rs` is what a binary cell expands into. It
decodes its image itself and renders it as a `RenderImage`, so nothing lands in
GPUI's asset cache, and drops the texture from every window when it is replaced
or the viewer goes away.

PostgreSQL `hstore` columns are `ColumnType::KeyValue`. hstore is an
extension type without a fixed OID, and on the simple query protocol (scripts,
and queries without parameters) sqlx gives such a column's type only as an
OID, named `?`. The driver collects those OIDs while reading and names them
from `pg_type` once the statement's rows are read, since the pool's single
connection is busy until then; values are text either way. Cells show the
pairs as `key: value` (`blanco_core::hstore` parses and formats the text
form), copy and export keep the server's text, and expanding a cell opens
`results_panel/key_value_editor.rs`, which writes its pairs back as an hstore
literal through the cell's pending edit. It sits in the same overlay as the
binary viewer (`CellOverlayEditor`), and `finish_overlay_editor` commits
either.

With `results.defer_values_over_kb` set, a plain `SELECT *` on one table with a
primary key is rewritten by `Dialect::deferred_read` (`blanco_core::deferred`)
so large text and binary columns come back as a preview plus a size helper
column, which `DeferredPlan::apply` strips again. The three places that run a
grid query do this: the editor's run, the filter bar and the refresh after a
commit. The grid knows deferred cells by primary key and column name
(`results_panel/deferred_values.rs`), so sorting, filtering and moving columns
do not disturb them. Any handler that needs a value starts with
`defer_action` or `load_deferred_values_then`, which fetch by key and run the
handler again. A new handler that reads `delegate.rows` to write or copy must
do the same, or it will use previews.

## Geometry values

PostGIS `geometry` and `geography` columns are `ColumnType::Geometry`. The
Postgres driver decodes their EWKB (hex in the text protocol, bytes in the
binary one) with `blanco_core::geometry` and the cell carries EWKT
(`SRID=4326;POINT(18.07 59.33)`), which PostGIS reads back, so writes need
no special literal. On the simple query protocol the column arrives unnamed
like hstore, and the hex is decoded once `pg_type` names it
(`name_column` in `connection/execute.rs`). Curves and surfaces are not
decoded and stay hex, which PostGIS also reads. The grid shows
`geometry::display_text` (WKT without the SRID, a point as coordinates);
copy, export and edit use the EWKT. The expanded editor shows the GeoJSON of
its text under it (`CellEditState::geometry_preview`), commits are checked
with `invalid_geometry_edit`, and `geometry::carry_srid` gives WKT typed
without an SRID the SRID of the value it replaces. The compose PostgreSQL
runs `timescale/timescaledb-ha:pg18`, with PostGIS and TimescaleDB in the same
SSL-enabled server. `docker/postgres/init.sql` seeds a `gis` schema to try
geometry values on and a `timeseries.readings` hypertable for the sidebar.
`get_hypertables` checks for the extension per database before reading its
public information view. The sidebar keeps hypertables under Tables with
`TableZap`. `cargo test -p postgres test_hypertables` tests both an empty
database and one with TimescaleDB, creating and dropping private databases;
set `BLANCO_RUN_DB_TESTS=1` to require the compose server.

## DuckDB

`crates/duckdb` (package `blanco-duckdb`) wraps duckdb-rs, built with
`bundled` and pinned with a tilde (`~1.10506.0` is DuckDB 1.5.6, the crate's
second component encodes the DuckDB release). It is bundled because neither
Windows nor Debian has a system libduckdb and the self updater replaces only
the executable. The first clean build compiles DuckDB's C++ for several
minutes. Each compiler process takes gigabytes and cc starts one per Cargo
job, so on Linux `.cargo/config.toml` points `CXX` at `scripts/cxx-limited`,
which runs at most `BLANCO_CXX_JOBS` (default 4) at once. A package built
on its own (`cargo test -p database`) would turn on fewer features of the
crates libduckdb-sys's build script is compiled from, and Cargo would build
DuckDB again for it. The `[build-dependencies]` of `crates/duckdb/Cargo.toml`
pin those features to the workspace's. Cargo would also give the build
script's dependencies debug info only when the same crates are normal
dependencies of the command's packages, so `[profile.dev.build-override]`
sets `debug = false` outright. `scripts/duckdb-build-inputs`
(nightly, for `--unit-graph`) reports any command that drifts after a
dependency change. duckdb-rs is synchronous, so every call runs in `spawn_blocking`.

A process may open a DuckDB file once, so connections to one file share an
instance from `OPEN_DATABASES` and take their own DuckDB connection from it.
Each `DuckdbConnection` keeps one session for the user's statements (`SET`,
`USE`, temp tables and transactions carry over) and takes a fresh connection
per catalog lookup. Dropping a run's future interrupts the session through
DuckDB's interrupt handle. Results go through Arrow and its display
formatter, so every type (lists, structs, maps, decimals, timestamps with zone)
gets text without per-type code; blobs become `0x` hex. DuckDB answers
`INSERT`/`UPDATE`/`DELETE` with a one-column `Count` result, which becomes
`rows_affected`. Scripts are split with `statement_stream::split_script`,
because duckdb-rs's own multi-statement prepare runs all but the last
statement silently.

The sidebar treats DuckDB like PostgreSQL: databases (the file's own and any
`ATTACH`ed ones, from `duckdb_databases()`) above schemas. The connection
string (`blanco_duckdb::connection_string`) carries `database=` so a
connection works in one of them, `read_only=1` to open the file read only, and
`memory_id=` to keep in-memory databases of different connections apart.
DuckDB's text functions take no `BLOB`, so deferred values and the binary
filters compare blobs through `HEX()`. `ADD COLUMN` takes no constraint and
`ALTER TABLE` one action, so the DDL builders split those into steps. The
built-in function catalog `sql/functions/duckdb.rs` is generated with
`python3 scripts/extract-sql-functions.py duckdb`, which reads
`duckdb_functions()` through `cargo run -p blanco-duckdb --example
function_catalog`. A table function's named options (`read_csv`'s `delim`,
`header` and the rest) fold into one trailing `[option = value, ...]`
parameter and are listed under Options in its documentation, since shown as
positional parameters they made a 46 argument signature.

Database files open from File, Open, a drop on the window, launch arguments
and the platform's open requests. `database_file::database_file_type` tells
SQLite from DuckDB by header (`SQLite format 3`, or `DUCK` at offset 8), so
the extension does not matter. File, New creates either kind and opens it the
same way; `Dialect::new_file_statement` makes SQLite write its header at once.
The `.deb` ships `blanco-duckdb.xml`, since shared-mime-info has no DuckDB
type for the desktop entry to claim.

## SQL Server

`crates/mssql` drives SQL Server through tiberius from our fork
`zanmato/tiberius` (branch `blanco`, on 0.13). The fork adds the
`rustls-ring` feature: 0.13's `rustls` builds aws-lc-rs and falls back to it,
and with ring compiled in as well, rustls would panic in other crates that
build a config without an installed provider. Changes to the fork are made
there and the lockfile bumped (`cargo update -p tiberius`). tiberius' own
handshake and command timeouts are switched off in `build_tiberius_config`,
since Blanco's connect and query timeouts bound those. A `sql_variant` value
arrives as its base type and a CLR type (`geography`, `hierarchyid`) as its
bytes, both read by `column_data_text`.

## CockroachDB

CockroachDB speaks PostgreSQL's protocol, so it is its own `DatabaseType` on
the PostgreSQL driver: `PostgresConnectionFactory::cockroachdb()` makes a
`PostgresConnection` `with_database_type(CockroachDb)`, which names the
backend in messages and switches the few catalog reads that differ (views
leave out materialized views, which CockroachDB's `information_schema.views`
lists too, and databases report no size, since `pg_database_size` answers 0
and the real figures sit behind the closed `crdb_internal`). Everything else
is a `Dialect` arm, mostly shared with PostgreSQL. The differences:
`EXPLAIN` has no JSON format, so `explain_plan::parse_cockroachdb` reads the
text tree and adds each operator's own time up to inclusive times. The
process list reads `SHOW CLUSTER SESSIONS` and cancels with `CANCEL QUERIES`
and `CANCEL SESSION`, taking only 32 hex digit session ids.
`autocommit_before_ddl` commits the open transaction before each DDL
statement, so `rolls_back_ddl` is false. A table declared without a primary
key gets a hidden `rowid` key (`Dialect::hidden_row_key`), which the
catalog reports as the primary key but `SELECT *` leaves out, so the grid's
read rewrite (`Dialect::deferred_read`) names every column whenever the key
is that hidden one, with value deferral off too. `pg_dump` fails on its
catalog, so there is no backup. The function catalog is generated with
`python3 scripts/extract-sql-functions.py cockroachdb`, which folds the
per-type overloads CockroachDB lists into polymorphic signatures. The compose
`cockroachtestdb` is a secure single node (user and password `blanco`, port 26258) whose `docker/cockroach/init.sql` grants the user `admin`, as the
process list test needs. `test_cockroachdb_catalog_differences` covers the
driver's differences.

## Dashboards

A dashboard (`editor/dashboard.rs`, a `TabType::Dashboard`) lays out panels on
a grid of `app_database::DASHBOARD_COLUMNS` columns, each panel a query on a
connection of its own with the way its result is shown. The app database
keeps them in `dashboards` and `dashboard_panels`, a panel's view as JSON
(`dashboard/panel.rs`, `PanelView`: a table with its `ColumnLayout`, a stat,
or a chart's `ChartSpec`). A panel outlives its deleted connection without
one. Columns are named, not numbered, so a view still fits after the query
changes, and `ChartView` keeps its choices by name across a new result too.

A refresh holds no connection open between runs: it groups the panels by
connection and database, opens one connection per group with
`DatabaseService::open_short_lived_read_connection`, runs the group's panels
on it one after another under the query timeout, and closes it with
`close_short_lived_connection`, which ends the sessions (`Connection::close`)
and lets an SSH tunnel go once nothing else holds it. That connection is read
only whatever its config says, so a panel cannot write. The refresh runs as a
detached tokio task, so it closes its connections even when the tab closes
meanwhile. Each query ends at the query timeout or, with none set, when the
tab is dropped (`bounded_run` and the tab's `TabClosed`), so a hung query
does not keep its connection. Tunnels are built under a lock per config
(`tunnel_creation`), so groups connecting at once through one SSH host
share a tunnel instead of replacing each other's. A refresh reports to the status bar (`ActivityReporter`): the
whole refresh, connecting and running per server, and how many panels
failed. Automatic refresh (30 seconds at least) only marks the tab due,
and a tab refreshes when it is drawn, so a hidden dashboard queries nothing.

Add Panel asks where the panel runs with `dashboard/connection_picker.rs`, a
tree like the sidebar's: connections, and under one whose server holds
several databases, its databases, listed through a connection opened for
that and closed again. Panels are made from a query tab: the results strip's dashboard menu adds the
active result as a panel, or saves it back into the panel the tab came from.
Edit Query on a panel (or a double click on its title) opens its query in a
query tab carrying a `DashboardLink` on its `ResultsPanel`, which applies the
panel's view to the next result, and shows a bar over the tab with Save to
Panel and Back to Dashboard. The dashboard tab holds a weak handle to its
`EditorPanel` and opens these tabs through it rather than through window
actions, which reach the app only from a focused element inside it. A panel grid is a `ResultsTableDelegate` in `presentation` mode,
whose menus offer only copying, and the dashboard answers those copy actions
for it, since the app routes them to a query tab's results.
`scripts/screenshots/capture dashboard` shows one on the demo database.

A dashboard has a time range and variables (`dashboard/parameters.rs`), kept
in `dashboards.time_range` and `dashboards.variables`. A refresh writes them
into each query as Grafana's SQL data sources do: `$__timeFilter(column)`,
`$__timeFrom()` and `$__timeTo()` as `Dialect::timestamp_literal`, an instant
the backend reads in UTC whatever the session's zone (MySQL's zoneless
`DATETIME` reads it in the session's zone), `$name` and `${name}` as the
backend's string literal, `${name:raw}` as it is. Anything else after a `$`
is left alone, so PostgreSQL's `$1` still works. The query is lexed with
`statement_stream::sql_regions`: within a string literal a variable is
written as escaped text of that literal (`'%$name%'`), and comments, quoted
identifiers and dollar-quoted bodies are not touched. Short-lived connections
refuse writes in the connection wrapper rather than through the config's
read only flag, which would open a DuckDB file read only for every
connection to it. A variable's choices
are a list or the first column of a query (`dashboard/variables.rs`), which
runs read only when the dashboard loads, grouped by connection and database
like the panels. A query
tab opened from a panel carries the dashboard's values in its
`DashboardLink`, writes them out when it runs, keeps the query as written,
and does not ask for those names as bind parameters.

Panels move by dragging their header and size by dragging their corner
(`dashboard/layout.rs`), snapped to the grid. Stat and table panels can color
numbers by thresholds (`panel::Thresholds`). The sidebar's Dashboards section
(`dashboards_panel.rs`) lists them and renames them in place, as the
snippets list does. A dashboard tab whose dashboard leaves the list asks the
database whether it is gone before closing, since a list read just before a
dashboard was made lacks it too. Saving a query tab to a panel saves what
the editor holds: when that is not the query of the result shown, the save
runs it first and finishes on its `QueryRunEnded` (`PendingPanelSave`). The dashboards a window has open are kept
in `window_dashboards` and reopen after a restart, refreshing only once shown.
A query tab remembers its chart in `query_tabs.result_view`, written on its
own when the view changes (`ResultsPanelEvent::ViewChanged`) and applied to
the first result after a restart.

## Rich clipboard

GPUI's `ClipboardItem` holds only text and images, so Copy as HTML writes
through `crates/clipboard` (`blanco-clipboard`), which offers one copy under
several MIME types (`text/html` plus a `text/plain` alternative). Its platform
modules are adapted from GPUI's own clipboards (Apache-2.0) and cut down to
writing: NSPasteboard on macOS, Win32 with "HTML Format" on Windows, a
selection server thread on X11 (from GPUI's arboard-derived code), and on
Wayland a seat bound on GPUI's own `wl_display`, from the window's raw
display handle, because only input serials from that connection may take the
selection. Its data device exists only for the `set_selection` request:
Mutter sends selection and drag events to the newest data device of a
client, so a lasting one would starve GPUI's and break pasting and drops. GPUI
copies the plain text first, so its own clipboard state, which misses the
rich copy, still pastes the same text. Mutter ignores a selection whose serial
is not newer than the current one, so the rich copy then waits on a thread
for a later input event (the release of the same click or key) and takes the
selection with that serial; with none within a second the plain text stays.
`blanco_clipboard::init` runs when a window opens so
the Wayland seat has seen the click before the copy. A window without a
display (tests) makes `write` fail on every platform, and the caller falls back
to GPUI's plain text copy. Reading stays with GPUI. Remove the crate once GPUI
can write other MIME types. `cargo run -p blanco-clipboard --example x11_write`
exercises the X11 path against a real server.

## Script linting

Script tabs are linted without running them by `scripting::lint`, which
parses with oxc (`oxc_parser`, `oxc_semantic`, the same release broquest
pins, so both apps move together) as a classic script, as QuickJS evaluates
it. Syntax and scoping errors are errors, with oxc's own messages. A name
that is neither declared nor a global, and a member `db` or `console` lacks,
are warnings that Blanco words itself (`scripting::lint::Problem`). The
globals and host object members come from `scripting::script_globals`,
which sets up a context with `install_globals` as a run does, on a database
service that is never reached, so a new `db` method needs nothing more.
A failed run's error is shown beside the lint results
(`show_script_diagnostics`), and `host_object_members_match_the_engine`
keeps the completion tables in `script_completion.rs` in step with the engine.

Completion asks `scripting::completion::member_target` what a `.` is made
on: `db`, `console`, or what `db.query` and `db.transaction` return, also
through a variable declared with one and never assigned again. It parses
with the identifier at the cursor replaced by a placeholder. oxc stops at the
first syntax error, which while typing is usually a bracket the cursor sits
in, so when the script does not parse it tries the text up to the cursor
with the open brackets closed (`open_brackets`, which also finds a cursor in
a comment or string). Only a script that still does not parse falls back to
the textual `classify`.

## Snippet triggers

A snippet with a trigger word is offered in completion when the word's
prefix is typed (`snippet_completion::SnippetTriggers`, a global the
sidebar's snippet load fills). A trigger may join words with `-` (`ten-ago`), so
`snippet_completions` reads its own prefix back across dashes rather than
the completion context's word, which a `-` ends. `snippets.trigger_database_types` limits it
to database types, stored as `DatabaseType::as_str` names, empty for every
type. Editors ask `SnippetTriggers::for_editor` with their tab's type, and
the snippet editor's own script completion passes none, which offers every
trigger. The editor's Add trigger popover stores a trigger on a stored
snippet at once with `update_snippet_trigger`, and dispatches
`RefreshSnippets` from its code editor's focus handle: `App::dispatch_action`
follows window focus, which nothing may hold once the popover closes.

## Importing connections

Import Connections reads Blanco's own export (`connection_transfer`, no
secrets) or a TablePlus export (`connection_transfer::tableplus`). TablePlus
seals its JSON in an RNCryptor container: PBKDF2-SHA1 keys, AES-256-CBC and
an HMAC-SHA256 checked first, so a wrong password is `WrongPassword` and the
sidebar asks again (`read_import_file`), after trying the empty password a
password-less export is sealed with. Exports carry
passwords but not private keys, so `DatabaseKeyPassword` becomes the SSH key
passphrase, tried on the default keys. Groups are flattened, and socket,
Cluster or Sentinel Redis and unknown drivers are listed as unsupported in
the confirmation. Imported secrets go to the keyring, and a connection whose
secrets cannot be stored is removed again.

## Table search

The command palette searches tables and views by name across every saved
connection, VS Code style: a query starting with `>` (`COMMAND_PREFIX`)
searches commands, anything else the tables (`PaletteMode`, `GoToTable` on
secondary-p, `ToggleCommandPalette` on secondary-shift-p, which opens with
`>` typed). Typing never asks a server. `object_index::ObjectIndex`, a
global, holds the index in memory and in the app database
(`indexed_objects`, `indexed_connections`, `app_database::object_index`),
deleted with the connection by cascade. It fills two ways: the sidebar's
listings are recorded as they load (`record_schema` from
`connections/data_loading.rs`), and once the sidebar connects,
`index_if_due` walks the whole connection when its index is a day old or
missing and `database.index_for_search` is on. The walk runs in a detached
tokio task on short lived read only connections, one per database on
backends with schemas, skipping `Dialect::is_system_schema`, and keeps a
database's old entries when it fails. Schemaless backends index the
sidebar's top level as databases with no schema, the context a table gets
there. Temporary connections (negative ids) are not indexed, and an edit
that points a connection elsewhere (`forget_if_retargeted`) clears its
index. `ObjectIndex::search` ranks with the palette's `fuzzy_score`, and
leading `db.schema.` parts must name consecutive levels of an object's path.
Columns are left out on purpose, as too noisy.

## Process list

`editor/process_list.rs` lists a server's sessions and cancels a query or
ends a session (connection menu, Process List; palette, a database's
Process list). The listing query and the cancel and kill statements are
`Dialect::process_list_query`, `cancel_query_statement` and
`kill_session_statement` (`dialect/process_list.rs`): PostgreSQL, MySQL and
MariaDB, SQL Server (kill only) and ClickHouse (cancel only, as it has no
sessions). The statements accept only ids of the backend's form. The tab
works through `DatabaseService::open_dedicated_connection`, a connection of
its own outside the shared cache that holds its SSH tunnel until it is
dropped (`DedicatedConnection`), so closing other connections leaves the
tunnel up: PostgreSQL's pool holds one connection and
SQL Server's client serves one request at a time, so on the shared
connection the listing would wait behind the query it is meant to cancel.
Actions are confirmed and refused on read-only connections, which the
connection wrapper would not catch for PostgreSQL's `SELECT
pg_terminate_backend`. `test_process_list_finds_cancels_and_kills_sessions`
exercises every backend against the compose servers.

## Terminals

Each window has a panel of terminals under its editor (`terminal_panel.rs`),
in tabs of their own and independent of the editor's. Hiding it keeps the
shells. Beside the terminal toggle in the status bar, the MCP server's button
(`mcp/controls.rs`) opens a popover that turns the server on and off, lists the
agents connected now and leads to the access keys. A dot on it shows a running
(green) or failed (red) server. The server starts after `windows::init`, since
a failed start reports to the status bar. A shell carries `BLANCO_TERMINAL_ID`,
which the workspace's MCP configs send as the `x-blanco-terminal` header. It
only tells whose window the agent looks at, where another window may be in
front, and a terminal's key already says which terminal it is.

Every request carries an access key (`mcp/access.rs`), checked by
`require_bearer`, which puts the `Caller` in the request's extensions for the
tools to read their `Grant` from. Keys live in the app database's
`mcp_access_keys` (with `mcp_access_key_connections`, deleted with the
connection) as a SHA-256 of the key, so a key is shown only when it is made.
A key reaches all connections or a chosen list, handles writes as read only,
ask first or allowed (production connections, DROP or TRUNCATE and
Redis FLUSHALL or FLUSHDB always ask, and COMMIT or ROLLBACK count as writes,
since agents share the session of the user's query tabs), and sees all tabs, the tabs on its connections or none. With
`ask_for_more`, a connection outside its reach makes Blanco ask the user
(`McpRequest::ConfirmConnection`): once, for the MCP session, or always, which
adds it to the key. The built in terminal key (`built_in`) cannot be revoked
or deleted. Each terminal gets a key of its own from
`AccessRegistry::register_terminal`, kept only in memory and passed in
`BLANCO_MCP_TOKEN`, that follows the terminal key as it is at each request and
ends when the terminal is dropped. A connection's menu opens a terminal whose
key reaches that connection alone. The workspace configs read the key from
the environment (`${BLANCO_MCP_TOKEN}`, `{env:BLANCO_MCP_TOKEN}`, Codex's
`bearer_token_env_var`), so no file holds one. `AccessRegistry` is read on the
tokio threads and changed on the foreground: after a change the keys are
reloaded into it from the app database, and its change channel redraws the
windows. It also lists the MCP sessions, taken off when rmcp drops a session's
handler, and ends one through rmcp's session manager. The first start makes
the terminal key from the old `mcp.allow_writes` switch and turns the old
`mcp.token` setting into a key, then deletes both settings.

Agents see the tab the user is in and name the tab they act on. `read_tab`
without arguments follows the user: the active tab of that window, with its
id, connection, cursor line and selection, whatever kind of tab it is. Every
tool that writes, runs or queries needs a `tab` or `connection_id`
(`BlancoMcpServer::named_tab`, `resolve_connection`). A tool that acts must
never default to the active tab, or a write would land wherever the user
clicked meanwhile. `list_tabs` covers every window and marks the user's tab as
`current`, while an index counts in the terminal's own window. A tab's id is
its editor's entity id, so moving it to another window changes it.

`create_query_tab` and `run_tab` leave the user's tab in front, and only
`set_active_tab` switches. Runs are kept per tab (`EditorPanel::runs`, keyed
by the tab's editor), so tabs run beside each other and Stop and the toolbar
concern the active tab's run. Everything on the run path, dialogs included,
names its tab by that id: an agent can add or show tabs while a confirmation
is open, so reading the active tab when it is answered would run the statement
on another connection. A run that ends behind another tab leaves
`unseen_run`, shown as a dot in the tab strip and the open tabs list until the
tab is shown. Where `Dialect::runs_one_statement_at_a_time`, runs on one
connection and database take turns (`ConnectionTurns`), from the statement
through the column lookup after it. Otherwise the second would wait for the
pool's only connection and fail at the connect timeout as a lost connection.

## Invisible characters

One rule decides which characters look like nothing or a plain space:
`invisible_character` in the gpui-component fork. The editor boxes them
when `editor.highlight_invisible_characters` is on (the default, via
`InputState::highlight_invisible_characters`), and result cells mark them
with `results.show_invisible_characters` (`display_text` in
`results_panel/cell_edit_state.rs`). Both only look at what is on screen: a
cell formats its first `DISPLAY_CHARACTERS`, and the editor scans the visible
rows and, within a long unwrapped row, only the visible columns. Measure
changes to either with `scripts/measure-frames large-values` or
`large-query`, which time frames under Xvfb with GPUI's `ZED_MEASUREMENTS`.

## Bracket colors

Query tabs color the brackets of the statement under the cursor by nesting
depth, and brackets without a partner in the error color
(`editor.colorize_brackets`, on by default). `blanco_core::brackets::script_brackets`
pairs them over `statement_stream::sql_regions` and divides the script at
the `;`s outside quotes and comments, rather than using the syntax tree,
which while a statement is typed can leave out a stray `)` or find no
statement behind an open string. `editor/bracket_colors.rs` scans each
document version on a background thread (debounced for large documents),
picks the statement from the cursor, and gives the editor text decorations
only for the rows around the visible ones, because the editor moves every
decoration it holds on each edit. gpui-base's own `combine_highlights` lays
decorations over the syntax colors in layer order: `gpui::combine_highlights`
folds overlapping styles in hash set order, so it cannot give one precedence.
Measure changes with `scripts/measure-frames large-insert`, which types into
and scrolls a 100,000 row INSERT with colors off and on and times each
keystroke's main thread work beside the frames.

## Query timing

`QueryResult::timing` is measured by each driver around its own row loop with
`blanco_core::StatementTimer`: execution runs until the first row (or the end of
a statement without rows), fetch from the first row to the last. sqlx drivers
acquire their connection before starting the timer, so connecting is not
counted, and a script restarts the timer at every statement boundary. The
Postgres and MySQL pools set `test_before_acquire(false)`: sqlx's ping on
checkout cost a round trip per query that showed up as a gap between the total
and the split. A connection the server dropped fails one query instead, which
`note_possible_disconnect` evicts (`test_dropped_pool_connection_reconnects_on_next_run`). SQL Server
walks tiberius' item stream (`timed_results`) instead of `into_results`, and
ClickHouse counts the first HTTP body chunk as the first row. The run's SQL log
comment shows the split after the total, and query history stores it in
`execution_us`/`fetch_us` next to the whole run's `duration_ms`. A new driver
path that builds a `QueryResult` from a server query should fill `timing`.

Stop and the query timeout drop the run's future, so every driver turns a
dropped run into a stop on the server. Without that the statement runs on:
sqlx hands a dropped connection back to the pool by waiting for its statement
to end. PostgreSQL, CockroachDB and MySQL keep one pooled connection per
database, a session that carries `SET`, temporary tables and transactions
across runs, whose id is recorded when it connects
(`Dialect::own_session_id_query`). `blanco_core::sqlx_cancel::RunningStatement`
dropped before the server answered sends `Dialect::cancel_query_statement`
from a connection of its own and closes the busy one (sqlx keeps the
protocol's own cancel key private). SQL Server drops the client, which stops
the batch, since tiberius sends no attention signal. ClickHouse names each
query with a `query_id` and kills it by that, because an aggregate writes
nothing until it ends and never learns the client left. SQLite calls
`sqlite3_interrupt`, DuckDB interrupts its session, and Redis unblocks the
session from a dropped blocking command (fred's `unblock_self`). Each driver
has a test that drops a long statement and checks the server.

## Types and sequences

The sidebar lists PostgreSQL's (and CockroachDB's) enums, composite types,
domains and sequences from `Connection::list_types` and `list_sequences`, in
category folders after Triggers, and opens their DDL like a routine's:
`ObjectKind` (once `RoutineKind`) names every object `object_ddl` returns, and
PostgreSQL builds the type and sequence DDL from the catalog. A new
`Connection` method needs forwarding in `database::TokioConnection`, which
every driver is wrapped in, or the app sees the trait default.
`ColumnInfo::enum_labels` carries an enum column's labels, so the grid's
table columns and completion's column cache have them without another query:
the cell editor's bubble offers them under Pick Value, and
`sql/completion/enum_values.rs` finds a value typed for a column from the text
before the cursor (a half typed string leaves the syntax tree in error), which
completion resolves like a column completed where its name ends.

## SQL log selection

`blanco_ui::SqlView` entries are `SelectableLogEntry` elements that register with
gpui-base's window text selection (`TextSelectionHandle`, the `TextSelectionLayer` that
`Root` mounts). Drag selects within and across entries and `Root`'s copy binding copies
it. gpui-base's own `SelectableText` cannot carry syntax highlights, hence the element.

## Dialect, ConnectionContext and tabs

Every per-backend SQL fact lives on `blanco_core::Dialect` (`crates/blanco-core/src/dialect.rs`),
obtained with `db_type.dialect()`: identifier quoting (`quote_identifier`, `quote_qualified`,
`quote_path`), string literal escaping, bind placeholders, row limiting (`apply_row_limit`
emits `TOP n` for SQL Server), EXPLAIN wrapping and plan parsing, upsert spelling, default
schema/port and capability flags (`supports_sql`, `rows_editable`, `supports_create_table_ddl`,
`supports_column_ddl`). Do not match on `DatabaseType` in UI, transformer or import code; add a
method here instead so a new backend is one arm per method.

The table a result grid edits is a path (`QueryResult::table_name`, `sales.orders`), schema
included whenever the query names one, built by `TableExtractor` with unquoted parts folded as
the backend folds them (`Dialect::unquoted_identifier`) and quoted only where needed
(`Dialect::path_segment`). Writes quote it with `quote_path`; lookups split it with
`split_table_path` and pass the schema on. An unqualified name means what the session's search
path finds, so PostgreSQL's `get_columns_for_table` resolves it there rather than assuming
`public`. `results_panel/multi_schema_test.rs` edits, defers and follows foreign keys across
schemas against the compose PostgreSQL and CockroachDB, with a namesake in `public` each time. `DatabaseType::ALL` / `index()`
give the connection dialog order.

The identity a tab or action works against is one `blanco_core::ConnectionContext`
(connection id, name, type, database, schema, environment). Actions such as
`CreateNewQueryTab`, the `*Params` structs and every tab carry `context` rather than the six
fields. `EnvironmentType` lives in blanco-core (re-exported by app-database).

Query and script tabs embed a shared `ConnectionBackedTab` (`editor/tabs.rs`) and deref to
it, so `tab.title`, `tab.editor`, `tab.context`, `tab.db_id` work on both. Prefer the
`TabType` accessors (`title(cx)`, `context(cx)`, `connection_tab()`, `query()`, `db_id()`)
over matching on the enum; the tab strip groups every connection-bound tab under its
connection using `context(cx)`.

Column, index and foreign key DDL is built by `blanco_core::ddl::{column_operation_sql,
index_operation_sql, foreign_key_operation_sql, table_change_sql}` and driven from the
structure tab (`editor/table_structure.rs`). The tab shows one section at a time (columns,
indexes, foreign keys, table, create statement) picked from a list on its left, and a
selected row opens in a side panel (`table_structure/forms.rs`: `ColumnForm`, `IndexForm`,
`ForeignKeyForm`), whose grids live in `table_structure/lists.rs`. Nothing the panel saves
runs: it stages a `StructureChange`, whose statements are built at once so an unsupported
change is refused when it is added. `table_structure/staging.rs` replays the pending list
onto the loaded structure, and the lists show that replay with each row marked (added,
modified, dropped), so a staged column can be indexed and every row action addresses a
staged row. Editing a column that is still to be added replaces its addition. Undoing a
change replays the rest and drops the ones that no longer fit, as a reload does. The bar at
the bottom shows the pending statements and runs them as one
`execute_operations_transactional` batch (`Dialect::rolls_back_ddl` says whether a failure
rolls back). On a connection whose environment confirms writes, Apply opens a confirmation
with the statements first. A structure tab with pending changes counts as unsaved for
closing tabs and windows (`TabType::unsaved_name`).

`ColumnOperation::Alter` carries the column before and after (`ColumnSpec`, comment
included), and each backend emits only what changed, so a rename alone stays a rename
where nothing else could be changed in place. MySQL changes a column only by restating it
with `CHANGE COLUMN`, and its catalog's `DATA_TYPE` drops `unsigned`, enum labels and
`AUTO_INCREMENT`, so its `table_info` reports each column's `COLUMN_TYPE` and attributes
(`TableInfo::column_definitions`), the panel starts from those (`staging::column_spec`), and
the builder repeats them. Generated MySQL columns are refused rather than restated without
their expression. Comments are set apart from the definition elsewhere: `COMMENT ON` on
PostgreSQL, CockroachDB and DuckDB, `COMMENT COLUMN` and `MODIFY COMMENT` on ClickHouse,
the `MS_Description` extended property on SQL Server (one `IF EXISTS` statement picks
add, update or drop). SQLite has no comments (`Dialect::supports_comments`).

Columns are placed and moved where `Dialect::supports_column_positions` (MySQL, ClickHouse),
or in any table being created, whose `CREATE TABLE` lists them in the staged order.
`ColumnOperation::Add` takes a `ColumnPosition` and `ColumnOperation::Move` moves a column,
which MySQL does by restating it (`MODIFY COLUMN ... AFTER`) and ClickHouse with its type
alone. A move carries the column it restates, so the replay keeps every column's spec
(`StagedStructure::column_specs`) and hands back moves whose column an edit or undo changed
since (`Replay::refreshed`), which get their statements built again. The columns grid drags a
row by its ordinal cell (`DraggedColumn`) while it is neither sorted nor filtered. Renaming a
column still to be added carries the later changes that name it along
(`StructureChange::rename_added_column`).

`IndexSpec` adds a method (`Dialect::index_methods`, ClickHouse's skipping index types), a
partial index condition (`supports_partial_indexes`) and NULLS NOT DISTINCT, which needs
PostgreSQL 15: the tab reads `Connection::server_version_num` and asks
`Dialect::supports_nulls_not_distinct`. The Postgres index listing reads
`indnullsnotdistinct` through `to_jsonb(pg_index)` so older servers answer NULL instead of
failing. The type field suggests `Dialect::data_types()` (`dialect/data_types.rs`, plus the
database's own types from `list_types`) through an `EditorState` completion provider,
inserting a type that takes arguments as a `name($0)` snippet.

The Table section reads `Connection::table_info` (comment, row estimate, sizes, creation
and last modified time, backend options). A failure leaves it empty rather than failing the
tab. The last modified time says what it is worth (`LastModified::note`): MySQL's InnoDB
`UPDATE_TIME` and SQL Server's index usage statistics reset when the server restarts, and
ClickHouse's is its newest data part. SQLite cannot change a column's type, nullability or
default in place, nor add or drop a foreign key, and reports `DdlError::Unsupported` instead
of a lossy table rebuild. The foreign keys list reads `Connection::get_foreign_keys_for_table`.
Drivers return one catalog row per key column and fold them with
`ForeignKeyConstraint::from_column_rows`. `test_column_and_index_ddl_round_trip` exercises
the builders, comments, table information and NULLS NOT DISTINCT against every compose
backend.

The create statement section shows `Connection::table_ddl`, which also serves the MCP
`get_table_ddl` tool. PostgreSQL builds it from the catalog: views as views, `INHERITS`
with only the table's own columns (`attislocal`, `conislocal`), `PARTITION BY` and
`PARTITION OF`, `WITH (...)`, then indexes, comments, triggers (`pg_get_triggerdef`) and
grants (`aclexplode`, the owner and CockroachDB's `admin` and `root` left out). Routines get
their `proacl` grants. MySQL and ClickHouse add grants from `TABLE_PRIVILEGES` and
`system.grants`. A failing grants read is logged and leaves the grants out, so a user who
may not read the privilege catalog still gets the statement.
`test_table_ddl_includes_comments_partitions_triggers_and_grants` recreates the PostgreSQL
objects from their DDL and compares.

A new table is the same tab in its creating mode (`TableStructureTab::new_table`, opened by
the `NewTable` action from the sidebar's connection, database, schema and Tables folder
menus, which know a folder by `TreeItemMetadata::category`). Its pending changes are only
additions, and editing an added column replaces its addition, so they read as one
`ddl::NewTable` that `create_table_sql` turns into a single `CREATE TABLE` with the primary
key (`ColumnSpec::primary_key`) and foreign keys inline, followed by indexes and column
comments. Staging checks that statement instead of building alterations, which is how SQLite
and DuckDB get the foreign keys they cannot add later. It starts from
`Dialect::new_table_key`. Once created, the tab takes the table's name and shows it from the
server.

## Virtual foreign keys

Foreign keys the user declares for views and tables without constraints live in the app
database's `virtual_foreign_keys` table (`app_database::VirtualForeignKey`), keyed by
connection, database, schema (empty when there is none) and table, and deleted with their
connection by its foreign key. A temporary connection has no row there, so the structure
tab offers no virtual keys on one. They are never sent to the server. The structure tab's
foreign keys section lists them after the declared keys and edits them in
`ForeignKeyForm`'s virtual mode, which saves at once. `virtual_keys::merge_into_columns`
gives a table's columns the keys as `ColumnInfo::foreign_key` wherever the server declares
none, which the query run does for `QueryResult::table_columns`, so the grid's foreign key
popover and open referenced row follow them unchanged. The schema graph draws them as
dashed edges (`GraphEdge::dashed`).

## Connection secrets

Passwords, SSH passwords and key passphrases live in the OS keyring through GPUI's
credential API, one entry per connection and `database::SecretKind`. They are never
loaded in bulk: the sidebar's `ConnectionData` and `DatabaseService`'s stored
`ConnectionConfig`s carry no secrets (callers pass `config.without_secrets()`), and
`DatabaseService::get_or_create_connection` fills the missing ones through its
`ConnectionSecretStore` only when a new physical connection is opened. The store is
`connection_credentials::KeyringSecretStore`, a channel bridge onto one foreground
task that awaits each `read_credentials` before taking the next request. On Linux
every GPUI credential read opens a fresh Secret Service session, and a burst of
concurrent sessions crashes gnome-keyring-daemon, so keep reads serialized and lazy.
The edit dialog hydrates the single connection it shows with
`connection_credentials::hydrate_connection`.

Secrets in `ConnectionConfig::ask_secrets` are never stored. `get_or_create_connection`
asks for them through its `SecretPrompt` instead, and asks for a missing secret the
server or SSH host refuses (`secret_prompt::rejected_secret`), retrying a few times.
Answers are kept in `DatabaseService`'s session map, reused for reconnects, and
dropped by `forget_session_secrets` on Disconnect or when the config is replaced.
The prompt is `secret_prompt::DialogSecretPrompt`, the same kind of foreground bridge
as the keyring store, showing one dialog at a time. A connection without a password,
or with a typed one, is pinged on open so a refusal surfaces while it can be asked
for; PostgreSQL's pools otherwise only fail at the first query.

SSH tunnels run on russh, built on ring with its default features restated
in `crates/database/Cargo.toml` (its defaults would add aws-lc-rs), which
includes the ML-KEM and sntrup key exchanges. `ssh_tunnel::authenticate`
first sends `none` to learn the methods the host accepts and offers only
those. A host that wants two methods (`AuthenticationMethods
publickey,keyboard-interactive`) answers the first with a partial success,
and the methods it names next are tried in another round. Keyboard-interactive
answers a question about the password with the connection's SSH password and
asks the user anything else, such as a one-time code, through
`SecretPrompt::answer_ssh_challenge`, which the app's dialog shows as the host
worded it. Each network step is bounded by the connect timeout on its own
(`within`), rather than the whole connect, so the user's answer is not timed.

A PostgreSQL connection without a password gets one from the password file
(`database::pgpass`, libpq's rules: `PGPASSFILE`, else `~/.pgpass`) in
`DatabaseService::apply_password_file`. That is the only lookup: the Postgres
driver's own is switched off in `PostgresConnection::connect_options`, because it
matches an SSH tunnel's local end and reads `~/.pgpass` even when `PGPASSFILE`
is set. Tests that connect without a password call
`DatabaseService::set_password_file` with a temporary path, so they do not
depend on the home directory of whoever runs them.

## Interface language

UI text is looked up with rust-i18n's `t!("area.key")` (macro imported crate
wide in `main.rs`, `%{name}` placeholders as `t!("key", name = value)`). The
strings live in `crates/blanco/locales/*.yml`, one file per area, in rust-i18n's
version 2 format: every key holds its `en` and `sv` text side by side. A group
must never hold a bare string, which v2 reads as a locale, and YAML 1.1 words
such as `On` (Swedish Wednesday) need quotes. `build.rs` reruns the build when a
locale file changes, since the macro reads them unseen by Cargo.
`i18n::tests::every_locale_translates_every_string` fails on a key missing in a
language or with other placeholders. Whole sentences go in one string, never
glued from translated pieces, so a language can reorder them. `t!` gives a
`Cow<str>`, which converts into `SharedString`, while `Text` (setting
descriptions) needs `.into_owned()`. Text held in statics must be looked up when
drawn, since the locale is chosen after settings load.

Every other crate with text a user sees (blanco-core, database, app-database,
transformers, the drivers, blanco-ui, vsx-themes, terminal) has its own
`i18n!`, `locales/` and `build.rs` the same way, keys prefixed with the crate
name, and its own completeness test. The locale is one process global, so the
app's `set_locale` reaches them all. Server, driver and OS error text passes
through untranslated, Blanco's words around it are translated. Text for agents
(MCP tools, `QueryRunEnded` outcomes) and logs stay English. Code must never
decide anything by matching Blanco's own message text, which differs per
language: SSH authentication failures are `SshAuthenticationError`, and keys
built at run time (`t!(format!(..))`) get a test that each exists. Counts that
can be one use `_one` and `_other` keys.

`locales/gpui_component.yml` translates gpui-component's own `ui.yml` strings
under `gpui_component`, laid over the library's by `rust_i18n::extend!` in
`i18n::init` (callable once, a second call panics). Its `en` entries replace the
library's wording where Blanco's differs. `general.language` names a locale or
is empty to follow the system (`sys-locale`, `sv-SE` matching `sv`), and applies
at once: `i18n::change` sets the locale and the `i18n::Locale` global, rebuilds
the menus and redraws. Text translated while rendering follows by itself. A view
that keeps translated text in its state (an input's placeholder, select items,
column headers, a stored tab title) observes `Locale` and makes it again, with
`i18n::placeholder_follows_locale` for a placeholder from one key. Prefer
keeping what a label names over its text, as `ResultTabTitle` does. Dialogs keep
their text until reopened. A new language is a `xx:` line under every key, then
`language.name`.

## Windows

`windows.rs` owns Blanco's windows. Each window is a `BlancoApp` with its own tabs,
sidebar and command palette over the shared `DatabaseService`, and a row in the app
database's `windows` table (geometry, display UUID, active tab, last activation);
`query_tabs.window_id` says which window shows a tab. `windows::restore` reopens every
row at startup, the most recently active last, on the display whose UUID was saved.
Closing one of several windows deletes its row and, by cascade, its tabs (unsaved file
changes are asked about first); the last window closing quits and keeps its row.
Anything that is not one window's runs once in `windows::init`: database service
messages, the idle disconnect sweep, files the platform asks to open (frontmost
window), MCP requests (the window holding the tab named by id, else the frontmost) and
the status bar (`StatusBarState::shared`). Moving a tab rebuilds it in the new window
from `MovedTab`, keeping its row, because tab entities belong to the window that made
them. Code that must reach every window (sidebar reloads after a connection changes,
tabs of a saved temporary connection) goes through `windows::reload_connections` and
`windows::move_tabs_to_connection`, which defer so they can be called from inside any
panel's update. Call `update_window`, not `WindowHandle::update`, to run app code in a
window: the latter holds the `Root` view that dialogs and notifications read.

## Updates

`update_manager::UpdateManager` (a global installed in `main.rs`) asks GitHub for the
latest release hourly while `general.check_for_updates` is on and tracks an
`UpdateState` entity: `Available` renders an Update button next to the sidebar toggle,
clicking it downloads the platform asset (`Downloading`), and `Ready` turns the button
into Restart, which swaps the running executable with `self_replace` and calls
`cx.restart()`. An install whose executable directory is not writable (the `.deb` in
`/usr/bin`) gets `Manual` instead, where Update opens the release page. Releases are staged under `<data_local_dir>/blanco/updates/<version>/`.
A download is checked against the release's `SHA256SUMS` and, with `UPDATE_PUBLIC_KEY`
embedded, against the minisign signature `SHA256SUMS.minisig` that the release
workflow makes with the `MINISIGN_SECRET_KEY` secret (`scripts/generate-update-key.sh`).
`release_asset()` must name the assets exactly as `build-and-package.yml` uploads them,
so change both together. Tests build `BlancoApp` without the global, hence `try_global`.

## Nix

`flake.nix` builds Blanco from source with crane (`nix/package.nix`) for
x86*64 and aarch64 Linux, and offers it as an overlay and a dev shell. The
package's source is a fileset of `Cargo.toml`, `Cargo.lock`, `.cargo`,
`crates` and `scripts/cxx-limited`, so a build input outside those must be
added there. `.cargo/config.toml`'s relative `CXX` does not survive crane's
dependency build, so the package sets `CXX*<target>`to a wrapper that runs`scripts/cxx-limited` from the store. GPUI loads Vulkan, Wayland, xkbcommon
and the X11 libraries with dlopen, so they reach the binary as an rpath
(`runtimeLibraries`) rather than a wrapper's `LD_LIBRARY_PATH`, which the
shell in Blanco's terminal would inherit. A new library loaded that way belongs in that list.
`dontPatchELF`keeps the fixup's`--shrink-rpath`from dropping them again.`scripts/nix-docker`runs any Nix command against the checkout in the`nixos/nix` container, with the store in a volume, for testing on a machine
without Nix (`scripts/nix-docker nix build -L .#blanco`), and
`scripts/nix-docker bash scripts/nix-smoke` starts the package under Xvfb with
Mesa's software Vulkan driver and saves a screenshot. The flake sees only
files git tracks. A prebuilt package fed from the release assets is planned.

## Architecture

### File Structure

- `main.rs` - GPUI application initialization
- `windows.rs` - Opening, restoring and closing windows, and the services they share
- `app.rs` - Main application layout with title bar, sidebar, editor, results
- `editor_panel.rs` - Tabbed SQL editor with run/format buttons
- `results_panel.rs` - Table view for query results
- `sidebar.rs` - Database connection tree sidebar
- `connection.rs` - Mock database connection data structures

### Key Components

- **Root Component**: All gpui-component windows MUST wrap the main app in `gpui_component::Root::new()`
- **Entity Pattern**: Used for state management (`Entity<T>`)
- **Focusable**: Components implement this trait for focus handling
- **TableDelegate**: Custom pattern for rendering table data

## Important Learnings

### GPUI Trait Requirements

Always import these traits for full API access:

```rust
use gpui::{
    prelude::FluentBuilder,  // .when(), .when_some()
    AppContext,              // .new() method for entities
    InteractiveElement,      // .on_click(), .on_mouse_down(), make sure to use .id()
    ParentElement,           // .child(), .children()
    Render,                  // Render trait
    Styled,                  // Styling methods
};
```

### gpui-component Specifics

- Button variants require: `ButtonVariants` trait
- Sizing methods require: `Sizable` trait
- Must use `gpui_component::Root` as top-level view

### Window Configuration

WindowOptions requires these fields:

- `window_decorations: Some(gpui::WindowDecorations::Client)` - For custom decorations
- `is_minimizable`, `is_resizable`, `tabbing_identifier` - All required in GPUI 0.2.0
- Bounds must be wrapped: `WindowBounds::Windowed(bounds)`

### Icons

Check the IconName enum before using an icon. New icons are copied from [Lucide](https://github.com/lucide-icons/lucide) (`icons/*.svg`).

## Known Issues (Fixed)

1. ✅ **Runtime panic**: "line should exists in text_wrapper" - Fixed by removing `.default_value()`
2. ✅ **Runtime panic**: Root component unwrap - Fixed by wrapping in `gpui_component::Root`
3. ✅ **Compilation**: Missing trait imports - Fixed by adding FluentBuilder, AppContext, etc.

## Theme System

gpui-component provides a comprehensive theme system:

- **Light/Dark Mode**: Automatic system appearance sync or manual toggle
- **Customizable**: `radius` (px(6.)), `radius_lg` (px(8.)), fonts, colors
- **Access Theme**: `cx.theme()` provides access to all theme colors and settings
- **Change Theme**: `Theme::change(ThemeMode::Dark, window, cx)` to switch modes
- **Global Access**: `Theme::global(cx)` or `Theme::global_mut(cx)` for mutations

Themes live in `crates/blanco/assets/themes/` and are embedded in the binary. The
loader ignores keys it does not recognise, so a token spelled the way Zed spells
it parses cleanly and then silently falls back to gpui-component's default theme.
The authority on key names is `ThemeConfigColors` in gpui-component's
`theme/schema.rs`; `embedded_themes_are_registered_and_parse` in `main.rs`
deserializes each file into `ThemeSet` to catch drift. `catppuccin.json` is
generated, not hand-edited: change the role mapping in
`scripts/generate-catppuccin-theme.py` and re-run it.

`tokyo-night.json` is converted from the VS Code theme by
`cargo run -p vsx-themes --example convert -- --open-vsx enkia.tokyo-night --sql`
(or a clone of its repository in place of `--open-vsx`). Each third-party theme
keeps its license beside it as `<theme>.LICENSE.txt`, which is not embedded.
`embedded_themes_are_registered_and_parse` also fails on keys `custom_themes::unknown_keys`
reports: gpui-component flattens the status colors (`error`, `error.background`, ...)
directly into `highlight`, and a nested `status` object, `chart_bullish` or
`tiles.background` were all silently ignored in the past.

Users add theme files to `<config dir>/blanco/themes` (`custom_themes::themes_dir`).
`custom_themes::load_custom_themes` reads them once at startup, before the
embedded themes, since `load_themes_from_str` keeps the first theme of a name
and a custom file should win. Edits apply after a restart. Blanco does not use
`ThemeRegistry::watch_dir`: its watcher rebuilds the registry from the folder
alone without calling `on_load` again, which drops the embedded themes. Keys a
file has that the `ThemeSet` schema lacks are reported in a notification, as
the loader ignores them. `test-data/themes/aurora.json` is a theme from
gpui-component kept for the tests.

### VS Code themes

`crates/vsx-themes` converts VS Code color themes and holds the settings
panel that installs them from Open VSX (Appearance, VS Code Themes). It
is written to be copied into the other gpui-component apps (broquest,
shouting-robin): nothing in it names Blanco, and only its `gpui` and
`gpui-component` dependencies change with the app (`gpui-component = { package
= "gpui-kit", ... }` there). An app creates a `ThemeBrowser` with the folder
its custom themes load from at startup, `ConvertOptions` (`SQL` here), and what
Use means (`settings::use_theme`), and adds `browser::setting_group` to a
settings page. Its HTTP is blocking reqwest on GPUI's background executor, so
it needs no tokio bridge. `gallery.rs` speaks VS Code's gallery API to Open
VSX's VS Code adapter (`/vscode/gallery`, see its swagger "VSCode Adapter"),
not the VS Code Marketplace, whose terms limit it to Microsoft's products. The
adapter rate limits with 429 and `Retry-After`, which the client waits out once. The
Themes category also holds icon themes. Tags tell them apart (`vsce` adds
`color-theme`, `icon-theme`, `product-icon-theme` from what a package
contributes), so only untagged packages, made by older tools, get their
manifest fetched. Open VSX's tag filter (filter type 1) does not narrow the
results, so the tags are read on the client.

`package.rs` reads a `.vsix` or an extension folder: JSONC, `%key%` labels from
`package.nls.json`, `include` chains and `.tmTheme` token colors.
`convert.rs` maps workbench colors by role with fallbacks and contrast floors,
and finds syntax colors by asking which `tokenColors` rule VS Code would apply
to a representative scope per capture (`CAPTURE_SCOPES`, with `SQL`'s
preferred scopes first). Converting the Catppuccin VS Code extension and
diffing it against `catppuccin.json` is a good check after changing the
mapping: surfaces should match, and the remaining differences are the VS Code
port's own choices (surface2 borders, mauve `storage.type`). The registry has
no way to replace or drop a theme, so reinstalling or removing one takes
effect after a restart. For the same reason Try never registers: it applies the
converted `ThemeConfig` with `Theme::update` and keeps a clone of the whole
`Theme` from before, which Revert, or releasing the panel, writes back only
while the tried config is still the one on screen (`browser::is_showing`), so
a theme chosen meanwhile stays. Converted themes name no fonts, so an app's
own font settings survive a Try. Installed files are `vscode.<publisher>.<name>.json`.

### Using Themes

```rust
// Access theme in render
.bg(cx.theme().background)
.text_color(cx.theme().foreground)
.border_color(cx.theme().border)

// Custom radius
.rounded(cx.theme().radius)
```

## Database Integration (SQLX)

Added SQLX for SQLite database queries:

- **Module**: `database.rs` - DatabaseManager with async query execution
- **Features**: Connection management, query execution, result parsing
- **Dependencies**: sqlx 0.8 with sqlite, runtime-async-std runtime

### Future Integration

- Wire DatabaseManager into EditorPanel for query execution
- Update ResultsPanel to display QueryResult
- Add connection management UI

## Settings System

User-configurable settings stored in JSON:

- **Location**: `~/.config/blanco/settings.json` (or platform equivalent)
- **Modules**: `settings/mod.rs` - Settings struct and persistence
- **UI**: Settings tab in EditorPanel with live validation
- **Scope**: Theme, Editor (fonts, tabs), Database (connections, timeout)

## Visual GPUI Tests

Tests that exercise UI components (editor, results panel, etc.) use `#[gpui::test]` which provides a `TestAppContext`. These tests open real windows and render components, catching runtime panics that unit tests miss.

### Test harness

`src/test_harness.rs` contains a shared `TestHarness` and helpers for setting up the full Blanco stack (in-memory AppDatabase, DatabaseService with temp SQLite file, AppSettings, EditorPanel with a query tab).

```rust
#[gpui::test]
async fn test_something(cx: &mut TestAppContext) {
    let harness = TestHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);

    set_editor_text(&harness, "SELECT 1", &mut cx);
    run_query(&harness, &mut cx);
    wait_for_query(&harness, &mut cx).await;

    let rows = result_row_count(&harness, &cx).expect("should have rows");
    assert_eq!(rows, 1);
}
```

### Key patterns

- `cx.executor().allow_parking()` must be called before any database IO, since tokio runs on separate threads from smol
- `wait_for_query()` polls `run_until_parked()` in a loop because tokio tasks are parked from smol's perspective while in flight
- Use `InputState::set_value()` to replace editor text, not `replace()` (which only replaces the selected range)
- Inside `open_window`, `cx` is `&mut App`. Import `gpui::AppContext` to get `.new()` for creating entities
- `VisualTestContext::from_window(handle, cx)` converts a `TestAppContext` into one that provides `window` to `update_in` calls
- Add `#[cfg(test)]` accessors on structs rather than making fields `pub(crate)` (e.g. `EditorPanel::active_query_tab()`, `ResultsPanel::table_state()`)

### Running tests

```bash
cargo test -p blanco -- test_execute         # visual tests only
cargo test -p blanco                          # all tests
cargo llvm-cov -p blanco --summary-only       # coverage report
```

## Rust coding guidelines

- Never revert to a simpler approach, such as hardcoding or stubbing things.
- Prioritize code correctness and clarity. Speed and efficiency are secondary priorities unless otherwise specified.
- Do not write organizational or comments that summarize the code. Comments should only be written in order to explain "why" the code is written in some way in the case there is a reason that is tricky / non-obvious.
- Prefer implementing functionality in existing files unless it is a new logical component. Avoid creating many small files.
- Avoid using functions that panic like `unwrap()`, instead use mechanisms like `?` to propagate errors.
- Be careful with operations like indexing which may panic if the indexes are out of bounds.
- Never silently discard errors with `let _ =` on fallible operations. Always handle errors appropriately:
  - Propagate errors with `?` when the calling function should handle them
  - Use `.log_err()` or similar when you need to ignore errors but want visibility
  - Use explicit error handling with `match` or `if let Err(...)` when you need custom logic
  - Example: avoid `let _ = client.request(...).await?;` - use `client.request(...).await?;` instead
- When implementing async operations that may fail, ensure errors propagate to the UI layer so users get meaningful feedback.
- Never create files with `mod.rs` paths - prefer `src/some_module.rs` instead of `src/some_module/mod.rs`.
- When creating new crates, prefer specifying the library root path in `Cargo.toml` using `[lib] path = "...rs"` instead of the default `lib.rs`, to maintain consistent and descriptive naming (e.g., `gpui.rs` or `main.rs`).
- Avoid creative additions unless explicitly requested
- Use full words for variable names (no abbreviations like "q" for "queue")
- Use variable shadowing to scope clones in async contexts for clarity, minimizing the lifetime of borrowed references.
  Example:
  ```rust
  executor.spawn({
      let task_ran = task_ran.clone();
      async move {
          *task_ran.borrow_mut() = true;
      }
  });
  ```
- Run clippy and fmt after completing a feature to make sure no issues were introduced

## GPUI

GPUI is a UI framework which also provides primitives for state and concurrency management. This app is using gpui-component, which provides a set of prebuilt components.

### Context

Context types allow interaction with global state, windows, entities, and system services. They are typically passed to functions as the argument named `cx`. When a function takes callbacks they come after the `cx` parameter.

- `App` is the root context type, providing access to global state and read and update of entities.
- `Context<T>` is provided when updating an `Entity<T>`. This context dereferences into `App`, so functions which take `&App` can also take `&Context<T>`.
- `AsyncApp` and `AsyncWindowContext` are provided by `cx.spawn` and `cx.spawn_in`. These can be held across await points.

### `Window`

`Window` provides access to the state of an application window. It is passed to functions as an argument named `window` and comes before `cx` when present. It is used for managing focus, dispatching actions, directly drawing, getting user input state, etc.

#### Entities

An `Entity<T>` is a handle to state of type `T`. With `thing: Entity<T>`:

- `thing.entity_id()` returns `EntityId`
- `thing.downgrade()` returns `WeakEntity<T>`
- `thing.read(cx: &App)` returns `&T`.
- `thing.read_with(cx, |thing: &T, cx: &App| ...)` returns the closure's return value.
- `thing.update(cx, |thing: &mut T, cx: &mut Context<T>| ...)` allows the closure to mutate the state, and provides a `Context<T>` for interacting with the entity. It returns the closure's return value.
- `thing.update_in(cx, |thing: &mut T, window: &mut Window, cx: &mut Context<T>| ...)` takes a `AsyncWindowContext` or `VisualTestContext`. It's the same as `update` while also providing the `Window`.

Within the closures, the inner `cx` provided to the closure must be used instead of the outer `cx` to avoid issues with multiple borrows.

Trying to update an entity while it's already being updated must be avoided as this will cause a panic.

When `read_with`, `update`, or `update_in` are used with an async context, the closure's return value is wrapped in an `anyhow::Result`.

`WeakEntity<T>` is a weak handle. It has `read_with`, `update`, and `update_in` methods that work the same, but always return an `anyhow::Result` so that they can fail if the entity no longer exists. This can be useful to avoid memory leaks - if entities have mutually recursive handles to each other they will never be dropped.

### Concurrency

All use of entities and UI rendering occurs on a single foreground thread.

`cx.spawn(async move |cx| ...)` runs an async closure on the foreground thread. Within the closure, `cx` is an async context like `AsyncApp` or `AsyncWindowContext`.

When the outer cx is a `Context<T>`, the use of `spawn` instead looks like `cx.spawn(async move |handle, cx| ...)`, where `handle: WeakEntity<T>`.

To do work on other threads, `cx.background_spawn(async move { ... })` is used. Often this background task is awaited on by a foreground task which uses the results to update state.

Both `cx.spawn` and `cx.background_spawn` return a `Task<R>`, which is a future that can be awaited upon. If this task is dropped, then its work is cancelled. To prevent this one of the following must be done:

- Awaiting the task in some other async context.
- Detaching the task via `task.detach()` or `task.detach_and_log_err(cx)`, allowing it to run indefinitely.
- Storing the task in a field, if the work should be halted when the struct is dropped.

A task which doesn't do anything but provide a value can be created with `Task::ready(value)`.

### Elements

The `Render` trait is used to render some state into an element tree that is laid out using flexbox layout. An `Entity<T>` where `T` implements `Render` is sometimes called a "view".

Example:

```
struct TextWithBorder(SharedString);

impl Render for TextWithBorder {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().border_1().child(self.0.clone())
    }
}
```

Since `impl IntoElement for SharedString` exists, it can be used as an argument to `child`. `SharedString` is used to avoid copying strings, and is either an `&'static str` or `Arc<str>`.

UI components that are constructed just to be turned into elements can instead implement the `RenderOnce` trait, which is similar to `Render`, but its `render` method takes ownership of `self`. Types that implement this trait can use `#[derive(IntoElement)]` to use them directly as children.

The style methods on elements are similar to those used by Tailwind CSS.

If some attributes or children of an element tree are conditional, `.when(condition, |this| ...)` can be used to run the closure only when `condition` is true. Similarly, `.when_some(option, |this, value| ...)` runs the closure when the `Option` has a value.

### Input events

Input event handlers can be registered on an element via methods like `.on_click(|event, window, cx: &mut App| ...)`.

Often event handlers will want to update the entity that's in the current `Context<T>`. The `cx.listener` method provides this - its use looks like `.on_click(cx.listener(|this: &mut T, event, window, cx: &mut Context<T>| ...)`.

### Actions

Actions are dispatched via user keyboard interaction or in code via `window.dispatch_action(SomeAction.boxed_clone(), cx)` or `focus_handle.dispatch_action(&SomeAction, window, cx)`.

Actions with no data defined with the `actions!(some_namespace, [SomeAction, AnotherAction])` macro call. Otherwise the `Action` derive macro is used. Doc comments on actions are displayed to the user.

Action handlers can be registered on an element via the event handler `.on_action(|action, window, cx| ...)`. Like other event handlers, this is often used with `cx.listener`.

### Notify

When a view's state has changed in a way that may affect its rendering, it should call `cx.notify()`. This will cause the view to be rerendered. It will also cause any observe callbacks registered for the entity with `cx.observe` to be called.

### Entity events

While updating an entity (`cx: Context<T>`), it can emit an event using `cx.emit(event)`. Entities register which events they can emit by declaring `impl EventEmittor<EventType> for EntityType {}`.

Other entities can then register a callback to handle these events by doing `cx.subscribe(other_entity, |this, other_entity, event, cx| ...)`. This will return a `Subscription` which deregisters the callback when dropped. Typically `cx.subscribe` happens when creating a new entity and the subscriptions are stored in a `_subscriptions: Vec<Subscription>` field.
