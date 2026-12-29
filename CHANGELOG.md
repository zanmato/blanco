# Changelog

All notable changes to this project will be documented in this file.

## [0.1.10] - 2026-12-29

### Features

- The MCP server has a button in the status bar, beside the terminal toggle.
  It opens a popover that turns the server on and off, lists the agents
  connected now and makes or manages access keys. A dot on the button shows
  whether the server runs (green) or failed to start (red)
- Agents sign in to the MCP server with access keys, made in the MCP
  settings. A key reaches every connection or the ones you pick, handles
  writes as read only, ask first or allowed, and sees all tabs, the tabs on
  its connections or none. A key can let an agent ask for another
  connection, which you allow once, for its session, or always. Keys are
  shown once, kept only as a fingerprint, and can be revoked
- Blanco's terminals use the built in terminal key, which reaches every
  connection until you narrow it. Each terminal gets its own copy, never
  written to disk, which stops working when the terminal closes, and
  narrowing the key narrows open terminals too. A connection's menu opens a
  terminal whose agents reach that connection alone
- The command palette finds tables and views across every connection and
  database by name (issue #58). Ctrl+P (Cmd+P on macOS) or the field in the
  title bar opens the search, and `shop.public.` in front of a name narrows
  it to a database or schema. Enter opens a query on the table, and Right
  offers its structure and copying its name. The search reads an index kept
  in Blanco's own database, so typing never queries a server: connecting
  indexes a connection in the background at most once a day, on read only
  connections of its own, and a connection's menu has Refresh Search Index.
  Index for Search in the Database settings turns the background indexing
  off
- Import Connections reads TablePlus exports (`.tableplusconnection`),
  asking for the password they were exported with. Database and SSH
  passwords come along into the system keyring. Connections Blanco cannot
  use, such as socket connections or other drivers, are listed and skipped
- A snippet's trigger can be limited to database types, so a PostgreSQL
  maintenance query is offered only in PostgreSQL and CockroachDB tabs
- SSH tunnels reach hosts that ask for a password or a one time code by
  keyboard interactive sign in, also after a key. Blanco answers a password
  question with the connection's SSH password and asks you anything else, as
  the host words it. Hosts that offer only post quantum key exchange connect
  too
- SSH tunnels on Windows use the keys in OpenSSH's agent, as they do on Linux
  and macOS
- Blanco asks at start whether to update when a newer release is out, with
  its release notes. Update and Restart downloads, checks and installs it in
  one step, and Skip This Version stops offering that release. An install
  from the `.deb` updates this way too, asking for your password
- PostgreSQL `RAISE` messages are written to the SQL Log, and PL/pgSQL inside
  dollar quoted bodies is highlighted (issue #185)
- The process list sorts by any column, and keeps that order over a refresh

### Changes

- The status bar's buttons and icons are larger
- Commands moved to Ctrl+Shift+P (Cmd+Shift+P on macOS), which opens the
  palette with `>` typed. Without `>` the palette searches tables. Ctrl+K no
  longer opens it, unless you set that shortcut yourself
- The snippet editor sets a trigger through Add trigger, which explains what
  a trigger does, checks the word as it is typed and saves it at once. The
  snippets sidebar marks snippets with a trigger by its word, and the
  connection icons of the database types it is limited to
- An agent set up with the MCP server's earlier token keeps working: the
  token becomes an access key named Earlier token, with the reach the server
  had
- Stop and the query timeout stop the statement on the server too, in every
  database, rather than leaving it running there
- MySQL and MariaDB keep one session per database, as PostgreSQL does, so
  `SET`, temporary tables and transactions carry over from one run to the
  next. Runs on the same database take turns
- An agent's `run_sql` and `explain_query` stop at the query timeout, and
  when the agent cancels the call
- An agent that begins, commits or rolls back a transaction is treated as
  one that writes, since it shares the session of your query tabs. Redis's
  `FLUSHALL` and `FLUSHDB` always ask, as `DROP` and `TRUNCATE` do
- Opening a PostgreSQL schema in the sidebar lists its objects with one
  query, which is faster on a remote server, and an item that takes a while
  to load shows a spinner
- Rows cannot be sorted while a result grid holds edits that are not
  committed, since a sort moved the edits onto other rows

### Fixes

- Blanco no longer crashes at startup when the MCP server is enabled and its
  port is taken. The status bar reports the failure instead
- The Update button in the title bar lines up with the command palette field
- MySQL and SQL Server connections log in with passwords holding `@`, `/`,
  `#`, `?` or `%`, and MySQL connections use their SSL settings
- DECIMAL values wider than 28 digits show every digit. SQL Server failed
  the query and MySQL showed NULL
- Closing a tab, a window or Blanco asks first when a result grid holds edits
  that are not committed, which used to be lost without a word
- SQL Server `sql_variant` columns show their values, and `geography` and
  `hierarchyid` columns their bytes, where the query used to fail
- Table completion on PostgreSQL leaves out partitions, offering a
  partitioned table once
- JSON export keeps every digit of large and decimal numbers
- A query with deeply nested function calls no longer freezes the window
- Run in the dialog for an agent's write closes the dialog. With "Don't ask
  again" beside it the statement ran but the dialog stayed open
- A logged statement that ends in `;` and a line break no longer gets a
  second `;`
- The Update button works on macOS, where the download failed to unpack.
  Versions up to 0.1.7 cannot install this release that way, so get it once
  from the release page or with Homebrew
- Closing another tab, from the tab strip or the Open Tabs list, no longer
  switches away from the tab you are in
- Values Blanco could not decode are shown as the server wrote them rather
  than as NULL: zero dates and `TIME` beyond 24 hours on MySQL, arrays and
  infinite dates on PostgreSQL, and values of another type than their column
  on SQLite. MySQL `BIT` columns show their number rather than true or false
- Read only connections and write confirmations read strings, quoted names
  and comments as each database does, so a write placed where Blanco took it
  for text is recognized
- SQL Server keeps characters outside the database's code page in edits,
  filters and imports, where they turned into `?`
- Values with backslashes keep them when imported into MySQL and ClickHouse
- An agent's query limited with `FETCH FIRST` or `TOP(5)` no longer gets a
  second row limit, which made it fail
- MySQL tables, views and routines with a backtick in their name show their
  create statement
- Completion no longer crashes after a character such as `€` or a non
  breaking space, and lint marks land on the right text after one

## [0.1.7] - 2026-12-01

### Features

- Terminals are a panel of their own under the editor, in tabs, rather than
  one per query tab. They stay while you move between tabs and connections,
  and keep running while hidden. Toggle the panel with Ctrl+` or the button
  at the bottom right
- Agents see the tab you are in, with its connection, cursor line and
  selection, and can work in every tab and on every connection
- Tabs run queries and scripts beside each other, and Stop ends the active
  tab's. A running tab shows a spinner, and one whose run ended while another
  tab was in front a dot, red when it failed, until it is shown
- Blanco speaks Swedish. The Language setting in General picks English or
  Swedish, or follows the system, and a change applies at once, without a
  restart. Dialogs open at the time switch when they are next opened
- Redis connections reach a Redis Cluster or a primary named by Sentinel,
  and use TLS with a CA certificate, a client certificate and key, or
  without verifying the server
- Redis keys open in a key inspector that reads hashes, lists, sets, sorted
  sets and streams a page at a time and edits them: fields, members,
  elements and stream entries are added, changed and removed, and keys
  renamed and deleted. Values compressed with gzip, zstd, lz4, snappy or
  zlib, and JSON, MessagePack and JWT values, are shown decoded, and binary
  values are edited as hex. On connections whose environment confirms
  writes, each change is shown before it runs
- The process list works on Redis: it lists the clients, stops a blocked
  command and ends a client
- TimescaleDB hypertables are listed under Tables with an icon of their own
- Toggle Line Comment (⌘/ on macOS, Ctrl+/ elsewhere) comments or
  uncomments the selected lines of an SQL tab in one undo step. It is in
  the command palette and can be rebound in the keybindings settings
- A statement an agent asks to run can be declined with a reason, which
  the agent is told
- A row detail sidebar along the right of the window shows the selected
  row of the active tab's results as a form, one field per column with its
  type, long text wrapped across lines and JSON in a code editor. What is
  typed there becomes a pending edit at once, as the grid's edits show there,
  and values deferred as previews are loaded in full before they can be
  edited. As in the grid's cell editor, a field can be sent as SQL with the
  SQL toggle or Cmd/Ctrl+R, and a date or time picked from a calendar.
  Toggle it with Cmd/Ctrl+Shift+D, the button in the title bar or the
  results tab strip, or View, Row Detail. Alt+Up and Alt+Down move between
  rows without leaving the field

### Changes

- Agents name the tab or connection they write to, run or query, rather
  than falling back to the active tab, so switching tabs while one works
  does not redirect it. This goes for agents outside Blanco's terminals too
- `run_tab` and `create_query_tab` leave the tab you are in in front
- The terminal's environment holds `BLANCO_TERMINAL_ID` in place of
  `BLANCO_TAB_ID`, `BLANCO_CONNECTION_ID`, `BLANCO_CONNECTION_NAME` and
  `BLANCO_DATABASE`. Codex users replace the `env_http_headers` line in
  `config.toml` with the one in the agent workspace's README
- Redis query tabs read arguments as `redis-cli` does, escapes included,
  lay out replies by command (`INFO`, `CLIENT LIST`, `SLOWLOG GET`, `SCAN`,
  streams and more) and skip lines starting with `#`. Commands that never
  end, such as `SUBSCRIBE` and `MONITOR`, are refused with a pointer to the
  terminal, and a command is never sent twice after a dropped connection
- The sidebar and key inspector no longer wait behind a blocking command
  in a Redis query tab, and a `SELECT` made in the tab survives a reconnect
- Redis key namespaces in the sidebar keep a Cluster hash tag
  (`user:{tenant:42}:profile`) whole
- The parameter form lists numbered placeholders by number, so `$3`
  written before `$1` is still the third value
- Column suggestions show the table, alias or CTE each column comes from
  after its data type. A column that several tables of the query have is
  offered once for each of them, and accepting one inserts it qualified,
  such as `u.id`
- Compare shows the two values side by side with the counts of changed
  lines and folds the unchanged ones away
- Rows in a result grid are picked as in Finder: Shift selects the rows from
  the last clicked one, ⌘ on macOS and Ctrl elsewhere adds or removes a row,
  and both together add a range. Ctrl click on macOS no longer picks rows
- A right click on a cell outside the selection selects that cell, so Copy
  As and the other actions in its menu act on it. Inside a selection the
  selection stays
- The arrow keys move one row from the last clicked row, and Left and Right
  step from a selected row into its cells
- With a cell selected, Duplicate Row and Delete Row act on the cell's row
- The process list keeps every selected session selected when it refreshes

### Fixes

- On MySQL and MariaDB, a statement inside an executable comment (`/*! ... */`
  or `/*M! ... */`) passed for a read, and so ran unconfirmed and on read only
  connections. Such comments now count as writes unless they hold only
  modifiers of a SELECT, such as `SQL_NO_CACHE`
- A `WITH` query calling `replace(...)`, `truncate(...)` or MySQL's
  `insert(...)` was taken for a write, and so confirmed or refused
- A write, Explain Analyze, commit or parameter form confirmed after an agent
  switched tabs ran on the tab then in front. It stays with the tab that asked
- Running a query no longer drops one still running in another tab. On
  PostgreSQL, CockroachDB, SQL Server, DuckDB and Redis, runs on one
  connection and database take turns
- A cell edited and then typed back to its loaded value no longer counts as
  a change or lands in the UPDATE, and Rollback after several edits of a
  cell restores its loaded value rather than an edit in between
- Shift clicking rows after Select All and a click on a cell selected every
  row again
- Copy As and Export As used rows selected earlier instead of the selected
  cell's row
- Partitioned Postgres tables showed a size of 0 B, now each level shows the
  total of the partitions below it
- Refreshing a connection left an open database closed and empty, now it
  is listed again with the schemas that were open
- A statement from an agent whose request was cancelled could still be run
  from its confirmation dialog, with nobody to read the result
- The SQL Server sidebar listed the schemas of the fixed database roles
  (`db_datareader`, `db_datawriter` and the rest), and hid a schema owned
  by `db_owner`

## [0.1.6] - 2026-10-29

### Features

- Dashboards lay out panels of query results on a grid, each a table, a
  single number or a chart, and each running on a connection of its own. A
  dashboard connects only while it refreshes, by hand or on an interval, and
  only while it is shown. Its time range and variables are written into the
  panels' queries as Grafana writes them (`$__timeFilter(column)`, `$name`),
  and a variable's choices can come from a query. Panels are added from a
  query tab's result, edited in a query tab, and moved and resized by
  dragging. Stat and table panels can color numbers by thresholds.
  Dashboards are listed in the sidebar and reopen after a restart
- Query tabs color the brackets of the statement under the cursor by how
  deeply they nest, and a bracket without a partner in the error color.
  Colorize Brackets in the Editor settings turns it off
- The sidebar trees pin the folders scrolled past to their top, so the
  folder holding the rows on screen stays in reach. Clicking a pinned folder
  closes it
- The structure tab shows one part of a table at a time: columns, indexes,
  foreign keys, the table's details (row estimate, sizes, creation and last
  change, engine settings) and its create statement with comments, triggers
  and grants. A selected row opens in a side panel, whose type field
  suggests the database's type names. On PostgreSQL 15 and later a unique
  index can treat NULLs as equal
- New Table on a connection, database, schema or Tables folder opens the
  structure tab for a table that does not exist yet, and Create Table runs
  its `CREATE TABLE` with the primary key and foreign keys declared inline,
  so SQLite and DuckDB tables get foreign keys too
- Virtual foreign keys declare where a column of a view or a table without
  constraints points. They live in Blanco only, are followed by the grid like
  declared keys and are drawn dashed in the schema graph
- On MySQL, MariaDB and ClickHouse a new column can be placed among the
  others, and a column is moved by dragging its number in the structure tab
- Upper Case Keywords and Lower Case Keywords (Shift+Alt+U and Shift+Alt+L)
  change the case of keywords only, in the selection or the statement under
  the cursor, leaving strings, comments and identifiers as they are
- A tab's menu closes the tabs to its left, its right, all but it or all of
  them. Pinned tabs stay open, and a tab with unsaved changes to its file
  asks to save them first
- The Snippets panel names a new snippet or group in place, renames with F2
  and duplicates a snippet with Ctrl+D (Cmd+D on macOS)
- Connecting opens the connection's default database and schema in the
  sidebar. A switch in the connection dialog turns it off
- Redis: Filter Keys on a connection lists only keys matching a pattern,
  matched on the server, and Load More Keys lists the next 1000 when there
  are more. The key inspector can set or remove a key's TTL. Connections
  name themselves with CLIENT SETNAME (Blanco, or a Client Name set in the
  connection dialog). String values stored compressed with gzip, zstd or lz4
  are shown decompressed, with the compression named above them
- PostgreSQL and CockroachDB schemas list their enums, composite types,
  domains and sequences in folders of their own in the sidebar, and each
  opens its DDL in a read only tab. The labels of an enum column are offered
  when typing a value for it in the editor (`status = '`, `status IN (`,
  `SET status =`) and under Pick Value when editing one of its cells
- PostGIS geometry and geography values read as WKT instead of hex, and a
  point as its coordinates. The expanded cell shows the value's WKT with its
  GeoJSON under it, and an edit takes WKT or EWKT, checked before it is
  sent. WKT typed over a value keeps that value's SRID. Text filters on a
  geometry column match its WKT
- Tokyo Night, Tokyo Night Storm and Tokyo Night Light themes
- Settings, Appearance has a VS Code Themes group that searches Open VSX for
  VS Code color themes, previews them, lets you try one across the app
  before installing, and installs them converted to Blanco's theme format
- Blanco installs with Nix on x86_64 and aarch64 Linux
  (`nix run github:zanmato/blanco`), and the flake has an overlay for NixOS

### Changes

- Query history and the SQL log show passwords in statements that create
  or change an account as `'********'`: PostgreSQL and CockroachDB
  `CREATE`/`ALTER` `USER`/`ROLE`, MySQL and MariaDB `CREATE`/`ALTER USER`,
  `GRANT` and `SET PASSWORD`, and SQL Server `CREATE`/`ALTER LOGIN`. The
  statement is sent to the server as typed
- The history panel loads only the start of each query and highlights it,
  so scrolling past very long queries no longer stutters. Copying or
  inserting an entry reads its full text
- Cells of a result that cannot be edited can still be expanded, to read
  and copy a long value
- A large script no longer stalls typing while the statement under the
  cursor is found, which now happens off the main thread

### Fixes

- The diagnostic tooltip in the editor was see through, so the code behind
  it showed through its text
- SQL views, such as an object's DDL, kept the previous theme's colors after
  switching themes
- The SQL log shows its selection while it is being dragged
- The Catppuccin themes' error, warning, info and hint colors were ignored,
  so diagnostics used the default colors
- Revealing a PostgreSQL object in the sidebar could stop before selecting
  it when the database sizes arrived while its schema was loading

## [0.1.5] - 2026-10-20

### Features

- Custom themes: theme JSON files in the `themes` folder of Blanco's config
  directory are listed with the built in themes after a restart. A file with
  keys the theme format does not know gets a warning naming them, as those
  keys are ignored. Open Themes Folder in the command palette opens the folder
- Open Tabs in the sidebar rail lists the window's tabs grouped by
  connection. Tabs there switch on click, close with the middle button,
  reorder by dragging and have the same menu as in the tab strip

### Changes

- The completion menu stays open while typing continues the same word,
  instead of closing and reopening on every keystroke

### Fixes

- Sidebar icons kept the previous theme's colors after switching themes
  until the sidebar was clicked
- Results from a PostgreSQL or CockroachDB table outside the `public` schema
  could not be edited, and opening one of their large values or following
  a foreign key into another schema read a table of the same name on the
  search path instead. Mixed case names written without quotes, which
  PostgreSQL reads in lower case, are matched the same way. MySQL reads a
  table written as `database.table` from that database. A SQL export of
  such a result names the table with its schema
- The SQL Server process list failed with a DATEDIFF overflow while another
  session was logging in, or when a session had been idle for more than
  24 days. A session that has not run a request yet shows no duration

## [0.1.4] - 2026-10-19

### Features

- DuckDB connections. DuckDB is bundled, so nothing needs installing. The
  sidebar lists the file's own database and any attached ones above their
  schemas. Database files open from File, Open, by dropping them on the
  window, from the command line and from the file manager, and SQLite and
  DuckDB files are told apart by their contents, whatever the extension.
  File, New creates either kind
- CockroachDB connections, with their own icon and connection form. Query plans, the process list,
  function completion and signature help work as on PostgreSQL. A table
  without a primary key can be edited through its hidden `rowid`. Structure
  changes are not applied atomically, as CockroachDB commits each DDL
  statement, and the preview says so. There is no backup
- Each backend's SQL is highlighted and parsed with a grammar of its own, so
  syntax a database adds to standard SQL is understood where it applies
- Process List in a connection's menu, or a database's Process list in the
  command palette, shows the server's sessions with their user, database,
  state, duration and query, refreshed by hand or on an interval. Cancel
  Query and Kill Session ask first, warn on PROD and are refused on read
  only connections. PostgreSQL, MySQL, MariaDB and CockroachDB do both, SQL
  Server can only kill and ClickHouse can only cancel
- Structure changes are staged. Adding, changing or dropping a column, index
  or foreign key adds a pending change, and the lists show the table with
  those changes applied and marked, so a new column can be indexed before
  anything runs. Each change can be undone from its row. Apply shows every
  statement first and runs them as one batch, in one transaction where the
  database can roll DDL back. Discard drops them all, and a tab with
  pending changes asks before it closes
- Explain now shows the estimated plan without running the statement on
  every database. Explain Analyze, in the toolbar's Explain menu and the
  command palette, runs it and shows actual rows and timings on PostgreSQL,
  MySQL, MariaDB, DuckDB and SQL Server. SQL Server scripts are split on `GO`
  lines, and `GO 5` repeats a batch
- Copy as HTML and Export as HTML write rows as an HTML table, which pastes
  as a table into documents and email. The export dialog offers HTML too.
  The cell menu groups its copy and export entries into Copy as, Copy Column
  and Export as submenus
- Ctrl+C (Cmd+C on macOS) on the results grid copies the selection: a cell's
  value, selected rows as TSV with a header row, or a selected column's
  values one per line. It can be rebound as Copy Selection under Data
- The run's log line and query history show execution time and fetch time
  separately from the total
- The sidebar shows each database's size. PostgreSQL and SQL Server show it
  on each database, the others on the connection
- Keyword completion suggests what fits where the caret is: INTO after
  INSERT, SET after UPDATE and a table, the clauses that may follow FROM,
  WHERE, GROUP BY or ORDER BY, and so on. Keywords only some databases know,
  such as RETURNING, TOP, ILIKE and LIMIT, are offered only on those
- PostgreSQL `hstore` columns show as `key: value` pairs, and expanding a
  cell opens an editor where pairs are added, changed and removed
- Highlight Invisible Characters in the Editor settings, on by default, boxes
  characters that look like nothing or a plain space, such as a pasted
  no break space. Show Invisible Characters in the Results settings, off by
  default, marks them in cells, naming zero width characters (ZWSP, BOM) and
  control characters by code point
- An empty field in the query parameters dialog binds NULL. Clear empties every field and forgets the tab's
  remembered values
- Charts show their value axis, and the first column of a result can be
  charted
- User documentation, linked from the website

### Changes

- The STAGING environment tag is now STAGE. Imported connections that say
  STAGING get STAGE
- Text field placeholders no longer end in an ellipsis, and the table menu's
  Rename, Truncate and Drop use the ellipsis character like other menus

### Fixes

- PostgreSQL connections with SSL mode Preferred or Required failed before
  trying to connect
- PostgreSQL user names, passwords, database names and certificate paths
  holding characters such as `@`, `/`, `:`, `#` or spaces are sent as typed
- A connection the server closed, or a PostgreSQL session an administrator
  ended, fails one query and reconnects on the next run. Each query also
  saves a round trip on PostgreSQL and MySQL
- Clicking into a tab no longer opens its connection, or reconnects one that
  was closed while idle, to fetch functions for signature help
- A closed database or folder in the sidebar could open again when another
  database connected
- The CSV options in the export dialog were cut off below the Delimiter
  labels
- Export as TSV from the cell menu wrote nothing
- Scrolling a result with large text values stalled. Cells format only the
  part of a value the grid can show
- A column in two foreign keys was listed twice, and as part of a primary
  key it was matched twice when saving grid edits. SQL Server paired the
  columns of a composite foreign key wrongly
- Running an unfinished `WITH` query sends the whole statement, not just the
  CTE body
- DuckDB's `read_csv` and other table functions with many options showed a
  signature of dozens of parameters. Their options are now one trailing
  parameter, and the signature help popover stays inside the window
- Relationship lines in the schema graph were invisible with every bundled
  theme
- Agents in a tab's terminal pane work on their own tab, and `run_tab` goes
  through the same write policy as `run_sql`
- The completion menu flickered while deleting
- Text in a cell moved a pixel when editing started
- Dialog backdrops are fitted to the window
- The command palette button sat a pixel high in the title bar

## [0.1.3] - 2026-10-13

### Features

- Binary values: a binary cell expands into a viewer with a hex dump and an
  ASCII column, a preview when the bytes are an image (PNG, JPEG, GIF, WebP,
  BMP, TIFF, ICO or SVG), Save to File and Load File. Binary columns read as
  `0x` and hex on every database, and a value typed that way is written as
  bytes. A filter on a binary column compares hex as bytes, and the export
  dialog writes binary to CSV and JSON as hex or base64
- Defer Values Larger Than in the Database settings leaves large text and
  binary values on the server when a table is read with `SELECT *`. Such a
  cell shows the start of its value and its size, and the full value loads
  when the cell is opened, copied, compared or its row duplicated. Table
  exports always write full values. Off by default
- Multiple windows: New Window (`secondary-shift-n`, File menu or command
  palette) opens another window with its own tabs over the same connections,
  and Move to New Window in a tab's menu (or Move Tab to New Window in the
  command palette) gives a tab a window of its own. Every window open at quit
  comes back on the next start with its tabs, size and place, on the display
  it was on. Closing one of several windows closes its tabs, asking first about
  unsaved file changes; Close Window is `secondary-shift-w`, and `alt-f4` now
  closes the window rather than quitting on Linux and Windows
- Sort a result by several columns: Shift-click another column's sort icon
  to add it as the next sort key. With more than one key, each sorted header
  shows its place, and a plain click goes back to sorting by one column
- Follow System Appearance in the Appearance settings switches between a
  light and a dark theme of your choice as the system appearance changes,
  live and at startup
- Expand _ into columns: with the caret on a `_`in a select list, Show
Code Actions (Ctrl+. or Cmd+.) replaces it with the columns of the tables
it covers.`alias.\*` keeps its alias, and with several tables each column
  is prefixed with its table. Names are quoted only where the database needs
  it
- A filter bar above a table's rows narrows them on the server. Build
  conditions from column, operator and value joined by Match All or Match
  Any, type a WHERE condition with column completion, or search every text
  column. The condition is added to the result's own query, which keeps its
  columns, ordering and limit, and the rows stay editable. WHERE in the result
  strip, `secondary-shift-f` or Toggle Filter Bar in the command palette shows
  it; Filter by Value in a cell's menu filters on that value, and the copy
  button copies the SQL the view runs. The bar's open state and the last
  operator picked are remembered
- CSV options in the export dialog: delimiter (comma, semicolon, tab, pipe or
  a custom character), header row, text for NULL, quote character, when to
  quote, and replacing line breaks inside values. Copy as CSV uses the same
  options, with defaults under Copy as CSV in the Database settings, which the
  export dialog starts from. Exports can be written as UTF-8, UTF-8 with a
  byte order mark, or UTF-16, and SQL exports can write one INSERT per row
  instead of one for all rows
- The sidebar follows the active tab: switching tabs, or opening a table
  from the command palette, selects that tab's table, view or routine,
  loading and opening the groups above it and scrolling it into view. Follow
  Active Tab in the General settings turns it off
- Table, column, function and procedure comments stored in the database are
  shown: in the sidebar tooltip, in the result header tooltip, beside table
  and column suggestions in the editor, and in a Comment column on the
  structure tab. PostgreSQL, MySQL, SQL Server and ClickHouse; SQLite has no
  comments
- Tab strip handling: drag a tab to reorder it, and the order is kept
  across restarts. Right-click a tab to
  Duplicate it (same text and connection), Pin it so it stays at the start
  and survives Close Others and Close to the Right, or close it and its
  neighbours. Middle-click closes a tab, and the tooltip shows the
  connection, database, schema and, for structure tabs, the table
- The structure tab sorts columns by any header, with a third click
  restoring the table order, and a search field filters them by name. Types
  show their length, precision and scale, and indexes list the primary key
  first, then the rest by name
- `.sql` files: Open SQL File in a database's context menu in the sidebar,
  or under the database in the command palette, opens them in query tabs on
  that database. Files dropped on the window open on the active tab's
  connection. Save (`secondary-s`) and Save As (`secondary-shift-s`) write
  them back, and the tab is named after its file with a ● while it has
  unsaved changes. Closing such a tab asks whether to save. A file that is
  already open is brought forward rather than read into a second tab. Gzip
  compressed files are read and written directly
- Run SQL File, next to Open SQL File on a database, runs a script straight
  from disk, statement by statement, without loading it into the editor. It
  opens a tab on that database for the run, shows the statement count and how
  far through the file it is, stops on the first error with the failing
  statement in the log, and can be stopped. It understands PostgreSQL dollar
  quotes, MySQL `DELIMITER` lines and SQL Server `GO` batches
- SSH tunnels authenticate with the connection's key, then its password,
  then the host's IdentityFiles or the default keys in `~/.ssh`, then the
  keys of the SSH agent. Host aliases, User, Port, IdentityFile and ProxyJump
  come from `~/.ssh/config`, following Include lines, and one or more jump
  hosts can be set in the connection dialog. known_hosts is checked for every
  hop. On Windows the SSH agent is not used
- A PostgreSQL connection without a password takes one from `~/.pgpass`, or
  the file `PGPASSFILE` names, using libpq's matching rules. The file is read
  each time a connection opens, and an SSH tunnelled connection is matched on
  its real host and port
- The sidebar filter takes `^` to anchor the start of a name, `$` to anchor
  the end and `|` between alternatives, so `^users$|^orders$` shows exactly
  those two. Matching ignores case. The column search of the structure tab
  takes the same syntax
- A search field in the title bar opens the command palette and shows its
  shortcut
- Blanco checks for new releases hourly and shows an Update button in the
  title bar when one is out. It downloads the release, then turns into Restart
  to apply it. On a .deb install it opens the release page instead. Check for
  Updates in the General settings turns the check off
- Duplicate in the connection context menu opens the new connection dialog
  filled in from that connection, with its passwords left out
- A system notification when an agent asks to run a write over MCP while
  Blanco is in the background. Clicking it brings Blanco forward, where the
  confirmation dialog is waiting
- Disconnect When Idle in the Database settings closes a connection, with its
  SSH tunnel, after a number of minutes without a query, metadata fetch or
  pending grid edit. The next action reconnects. A connection can set its own
  value under Show Advanced Options in the connection dialog, where 0 keeps it
  open. A connection with a query running is never closed
- The expanded cell editor opens JSON formatted, keeping key order and
  numbers exactly as stored, and has Format and Minify buttons. Text values
  that hold a JSON object or array get the same treatment. Invalid JSON is
  pointed out under the editor while typing, and applying edits stops at a
  JSON column whose new value does not parse, naming the row and column
- Export and import connections as a JSON file, from the new menu next to
  the sidebar filter, the File menu and the command palette. Export… in a
  connection's context menu writes just that one. Passwords are never
  written. Import shows what it will add first, skips connections that are
  already saved with the same settings and renames ones whose name is taken
- Accept Suggestion With in the Editor settings chooses whether Enter, Tab
  or either accepts a completion suggestion. When Enter does not accept, it
  starts a new line and closes the list
- Click a column header in the results to select the column. Copy a
  column's values from the column header's context menu or a cell's:
  one per line, or as an IN list such as `('a', 'b')` with strings escaped
  for the dialect, numbers left bare and NULL left out, each also as distinct
  values. From a cell, a selection of several rows copies just those rows
- More actions can be rebound in the Keybindings settings, now listed by
  group with search: cancel the running query, new query tab, close tab,
  next and previous tab (Ctrl+Tab and Ctrl+Shift+Tab), toggle the sidebar,
  toggle the results pane, import into or export the selected table, and
  refresh the connection. A shortcut is recorded by clicking its field and
  pressing the keys, so only a real key combination can be stored: Escape
  cancels, Backspace unbinds, and each shortcut has its own reset. A shortcut
  that is also used by another action is flagged. Wrap Tab Navigation in the
  Editor settings decides whether next and previous tab go around or stop at
  the ends
- Toggle Results Pane hides the results under the editor and keeps the
  toolbar with Run
- Open a SQLite database directly: choose it under Open in the File menu or
  from the command palette, pass its path when starting Blanco, drop the
  file on the window, or open it from the file manager. Files are
  recognised by their header, so any extension works. A file without a saved
  connection opens as an unsaved connection in the sidebar, which Save
  Connection in its context menu turns into a saved one, tabs included. The
  .deb and the macOS app register Blanco as a handler for SQLite files
- Result columns can be hidden, reordered and pinned. The Columns button in
  the results tab strip lists every column with a checkbox and a pin, with a
  search; the menu of a cell or a column header hides or pins that column;
  dragging a header moves it.
  A whole table remembers its layout and column widths per table across
  sessions, any other query keeps them for reruns. Copy and export leave
  hidden columns out and follow the order. Settings > Database > Show Row
  Numbers turns the row number column off
- A cell being edited shows a small bubble at its corner with the actions on
  its value. SQL sends the text as a SQL expression instead of a value, and
  date, time and timestamp cells get a button that opens a picker with an
  editable time and a Now shortcut
- Dates and timestamps in results are shown in ISO 8601 by default, with SQL,
  day first and month first formats in the new Results settings, and
  timestamps with a time zone can be shown in local time or UTC. Copy, export
  and editing still use the value as the database returns it
- Back Up and Restore for PostgreSQL and MySQL/MariaDB databases, in the
  sidebar and the command palette. They run `pg_dump`, `pg_restore`, `psql`,
  `mysqldump` and `mysql` from PATH or the paths in the Database settings,
  and explain when a tool is older than the server. Backups take a format,
  tables, structure only tables, compression, extra arguments and a file name
  pattern (`{database}_{date}` by default). Restores read plain and custom
  dumps, gzip included, and confirm again on PROD. Progress, live output,
  Stop and a notification when done. SSH tunnels work, and the password goes
  to the tool through its environment, never its command line
- PostgreSQL partitions and inheritance children are grouped under their
  parent table in the sidebar, collapsed, with the number of partitions next
  to the parent. The sidebar filter still finds a partition by name
- Tab text is saved shortly after typing stops, not only when a query runs,
  so a crash or restart no longer loses it. A restart opens every tab with
  its text and connection, on the tab that was active
- Reopen Closed Tab (Ctrl+Shift+T, Cmd+Shift+T on macOS, rebindable, also in
  the command palette) brings back the most recently closed tabs with their
  text and connection
- The structure tab lists a table's foreign keys with their columns,
  referenced table and ON UPDATE and ON DELETE actions. Add Foreign Key picks
  the referenced table and pairs each column with a referenced one, prefilled
  from its primary key; Drop Foreign Key is in the row's context menu.
  SQLite lists its foreign keys but reports changes as unsupported
- Open Referenced Row, in the foreign key popover of a cell and in the cell
  context menu (Alt+Enter, rebindable), opens the referenced table in a new
  tab with a query limited to the matching key and runs it
- Ask on connect next to a connection's password, SSH password and key
  passphrase leaves that secret unsaved and asks for it in a dialog when the
  connection opens. The answer is kept in memory for reconnects until you
  disconnect. A connection saved without a password also asks when the
  server wants one, and asks again when it refuses what was typed. An
  exported connection keeps the setting
- A snippet can have a trigger word. Completion offers the SQL snippets in
  query tabs and the script snippets in script tabs whose trigger starts with
  the word being typed. Snippet text may hold tab stops such as `$1`,
  `${1:default}` and `$0`; the caret lands on the first one, with its default
  selected. Write `\$` for a literal dollar sign before a digit
- Environment tags beyond DEV, TEST and PROD: built-in LOCAL and STAGING, and
  custom tags with a name and a colour, managed in the new Environments
  settings page. The colour is one of the theme's, which follows light and
  dark themes, or any other from the colour picker. Each custom tag says
  whether writes on its connections are confirmed first, as on PROD. The
  filter button next to the sidebar search shows only the connections with
  one tag

### Fixes

- PostgreSQL `bytea` values are shown as their bytes. They used to read as
  text when the bytes happened to be UTF-8 and as a marker otherwise
- Editing a binary cell writes bytes. The hex digits used to be stored as a
  string, and a row with a binary primary key could not be updated
- SQLite shows the bytes of a blob returned by an expression, such as
  `randomblob(16)`, instead of trying to read it as text
- Formatting JSON in the cell editor and the cell comparison no longer sorts
  object keys or rounds large numbers
- Exporting an empty table as SQL wrote an INSERT without any rows; the file
  is now empty. Copy as SQL escapes strings for the result's database rather
  than always for PostgreSQL
- The sidebar selection no longer jumps to another row or disappears when
  the tree refreshes or a group above it is collapsed and opened again
- Completion offers the columns of a CTE or a subquery in FROM after its name
  or alias, also while the select list is still being written, including
  columns it selects with `*` and names from a CTE column list. A query inside
  a CTE gets the columns of its own tables, and FROM lists the statement's CTEs
- Completion lists columns and tables before functions and keywords where a
  name is expected, and the current schema's tables before other schemas.
  Keywords are offered there too once a word is typed
- Long names in the completion list are shortened in the middle, and the list
  is wider
- Completion offers the columns of tables without an alias, such as in
  `UPDATE users SET` or `DELETE FROM users WHERE`
- Completion no longer opens while a number is typed, and offers only columns
  after `alias.`
- PostgreSQL tables whose names need quoting (mixed case, spaces) listed no
  columns, and a table name shared by two schemas could pick up the other
  schema's keys
- SQLite tables with a composite primary key report every key column, not
  only the first, so editing or deleting a row in the results matches that
  row alone
- Choosing a function in completion inserts `name()` with the caret between
  the parentheses again, instead of a literal `name($0)`
- Clicking a cell in the results table no longer starts a text selection in
  the SQL view that follows the pointer with no button held
- Format SQL replaced the wrong range when text before the statement held
  non-ASCII characters, mangling the query. Lint markers and script syntax
  errors were misplaced the same way
- Show Create Statement on PostgreSQL wrote a stored generated column as a
  default, which PostgreSQL rejects, and dropped the
  `GENERATED ... AS IDENTITY` clause of identity columns
- Exporting a table shows how many rows are written, stops when the dialog is
  closed, removing the partial file, and reports success or failure in a
  notification instead of only in the log. A row that fails to arrive now
  fails the export, where it was skipped and the file looked complete. Tables
  whose names need quoting, such as mixed case, can be exported
- Copy and export as TSV took time quadratic in the number of selected rows,
  so a large selection could take many seconds
- Copy and export as JSON, Markdown, SQL and VALUES write the selected rows
  in grid order, where they could come out shuffled

## [0.1.2] - 2026-10-08

### Features

- Editor font size setting for the query, script and snippet editors, with
  shortcuts to increase, decrease and reset it (rebindable, also in the View
  menu)
- Connection option to show only the configured database in the sidebar and
  the command palette (PostgreSQL and SQL Server)
- Text in the SQL view and the script log can be selected with the mouse and
  copied

### Fixes

- Completion on slow or flaky connections: a metadata fetch is no longer
  restarted on every keystroke, a failed fetch is no longer cached as an empty
  result, and suggestions stay available while the cache refreshes
- Metadata fetches for completion now respect the query timeout setting
- Word Wrap and Render Whitespace toggled from the menu or the command palette
  are now remembered across restarts

## [0.1.1] - 2026-10-02

### Fixes

- Fixed a text rendering issue

## [0.1.0] - 2026-09-29

Initial release. Supported backends: PostgreSQL, MySQL/MariaDB, SQLite, SQL
Server, ClickHouse and Redis.

### Features

- Schema aware completion, formatting and linting for SQL, plus command
  completion and highlighting for Redis
- Statement at cursor and selection execution, bind parameter prompts, query
  history and snippets
- Editable results grid with atomic commits, row filter, copy as
  CSV/TSV/JSON/SQL/Markdown, export to CSV/TSV/JSON/SQL/Markdown, charts and
  foreign key peeking
- EXPLAIN results rendered as a plan tree (PostgreSQL, MySQL, SQLite) with time
  bars for hot nodes
- Sidebar schema tree with filter, rename/truncate/drop from the tree, table
  structure view, object DDL and an ER diagram
- CSV and JSON (array or NDJSON) import with column mapping and conflict
  strategies, applied as one transaction
- Read only connections, and a confirmation before writes on connections tagged
  PROD
- JavaScript scripting (`db.query`, `db.execute`, `db.transaction`,
  `db.display`) running in a sandboxed QuickJS runtime
- SSH tunnels with `known_hosts` verification, TLS, credentials in the OS
  keychain
