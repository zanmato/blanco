# Terminal and agents

## Terminal

<kbd>Ctrl+`</kbd> opens a terminal below the editor (this is <kbd>Ctrl</kbd>
on macOS too), and so does the terminal button in the status bar. Each window
has its own terminals, in tabs that are separate from the editor's. Hiding the
panel keeps them running.

<figure class="screenshot">
<img class="screenshot-light" src="images/terminal-latte.webp" alt="A query tab with a terminal below it running a coding agent">
<img class="screenshot-dark" src="images/terminal-mocha.webp" alt="">
</figure>

## Coding agents

Blanco has an MCP server that lets a coding agent such as Claude Code or
opencode look at your databases and work in your tabs. Turn it on with the MCP
server's button in the status bar, or under **MCP Server** in Settings. The
button's popover also lists the agents connected now, and a dot on the button
shows whether the server runs (green) or failed to start (red).

The terminal opens in a workspace folder that is already set up for it: it
holds `.mcp.json` and `opencode.json` pointing at the server, and an
`AGENTS.md` that tells the agent how to use it. Start `claude` or `opencode`
there and it is connected. It can see which tab you are in, and names the tab
it works on, so you can switch tabs while it runs something. For Codex, the
folder's `README.md` has the configuration to paste.

The agent can:

- list connections, schemas and tables, and read a table's columns and DDL
- read the SQL in your tab, write SQL into it and run it, with the results in
  the grid
- open new query tabs
- run SQL itself and explain queries

Reads run straight away, with a row limit. Writes ask you first, in a dialog
that shows the SQL, the connection and the database. You can allow them for the
rest of the session, or decline with a reason the agent gets to read. Starting,
committing or rolling back a transaction counts as a write. Read only
connections refuse writes. Connections tagged PROD always ask, and so do `DROP`,
`TRUNCATE` and Redis's `FLUSHALL` and `FLUSHDB`.

## Access keys

Every agent signs in with an access key, which decides what it reaches:

- **Connections**: all of them, or the ones you pick. With **Ask me when an
  agent wants another connection** checked, Blanco asks you when the agent
  needs one outside the key. Allow it once, for the session, or always.
- **Writes**: **Read only**, **Ask first** or **Allowed**. The statements that
  always ask still do when writes are allowed.
- **Tabs**: all tabs, the tabs on its connections, or none.

Blanco's own terminals need no setup. They use the built in terminal key, which
reaches every connection until you narrow it. Each terminal gets its own copy,
which is never written to disk and stops working when the terminal closes. To
keep an agent to a single connection, right click the connection and choose
**Open Terminal for** it.

An agent outside Blanco needs a key of its own. Choose **New key** in the
status bar popover or on the MCP Server page in Settings. When the key is made,
Blanco offers to copy it, the `claude mcp add` command, or the configuration for
Codex or OpenCode. Copy it then, since the key is shown only once.

**Manage keys** changes a key or revokes it. Agents using a revoked key stop
working at once. A token from a version before access keys keeps working, as a
key named **Earlier token**.
