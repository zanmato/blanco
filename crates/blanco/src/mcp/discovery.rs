//! The agent workspace folder: a directory Blanco keeps up to date with
//! project-scoped MCP configuration pointing at the running instance, so any
//! agent launched with it as working directory (Claude Code, OpenCode, ...)
//! finds the server without manual setup. Tools without project-scoped config
//! (Codex) get a README with the snippet to paste.

use std::path::{Path, PathBuf};

use anyhow::Context as _;

use super::server::AGENT_TERMINAL_HEADER;

pub(crate) const WORKSPACE_DIR_NAME: &str = "agent-workspace";

/// Files this module owns inside the workspace. Anything else in the folder is
/// the user's and is left alone.
const GENERATED_FILES: [&str; 6] = [
    "mcp.json",
    ".mcp.json",
    "opencode.json",
    "README.md",
    "AGENTS.md",
    "CLAUDE.md",
];

/// `~/.local/share/blanco/agent-workspace` (platform equivalent). Falls back to
/// the config dir, then the current directory, so a headless environment still
/// gets a deterministic location.
pub(crate) fn workspace_dir() -> PathBuf {
    dirs::data_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("blanco")
        .join(WORKSPACE_DIR_NAME)
}

pub(crate) fn server_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

/// The one-liner that registers this instance with Claude Code by hand, for
/// users who prefer that over the workspace folder.
pub(crate) fn claude_mcp_add_command(port: u16, token: &str) -> String {
    format!(
        "claude mcp add --transport http blanco {} --header \"Authorization: Bearer {token}\"",
        server_url(port)
    )
}

/// Write every generated file for a server listening on `port` with `token`.
/// The directory is created `0700` and each file `0600`, since the token grants
/// full access to the user's databases.
pub(crate) fn write_workspace_config(dir: &Path, port: u16, token: &str) -> anyhow::Result<()> {
    create_private_dir(dir)?;
    let url = server_url(port);
    let bearer = format!("Bearer {token}");

    let discovery = serde_json::json!({
        "url": url,
        "token": token,
        "pid": std::process::id(),
    });
    write_private_file(&dir.join("mcp.json"), &pretty(&discovery)?)?;

    let claude_config = serde_json::json!({
        "mcpServers": {
            "blanco": {
                "type": "http",
                "url": url,
                "headers": {
                    "Authorization": bearer,
                    AGENT_TERMINAL_HEADER: "${BLANCO_TERMINAL_ID:-}",
                },
            }
        }
    });
    write_private_file(&dir.join(".mcp.json"), &pretty(&claude_config)?)?;

    let opencode_config = serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "mcp": {
            "blanco": {
                "type": "remote",
                "url": url,
                "headers": {
                    "Authorization": bearer,
                    AGENT_TERMINAL_HEADER: "{env:BLANCO_TERMINAL_ID}",
                },
            }
        }
    });
    write_private_file(&dir.join("opencode.json"), &pretty(&opencode_config)?)?;

    write_private_file(&dir.join("README.md"), &readme(port, token))?;
    write_private_file(&dir.join("AGENTS.md"), AGENT_INSTRUCTIONS)?;
    // Claude Code reads CLAUDE.md and supports `@file` imports, so the
    // instructions live in AGENTS.md once and every harness sees the same text.
    write_private_file(&dir.join("CLAUDE.md"), "@AGENTS.md\n")?;
    Ok(())
}

/// What an agent started in the workspace needs to know about where it is.
/// Read by Codex and OpenCode as `AGENTS.md` and by Claude Code through
/// `CLAUDE.md`. One folder serves every terminal, so which one it is comes from
/// the `BLANCO_TERMINAL_ID` the shell exports, which the MCP configs send
/// along as a header.
const AGENT_INSTRUCTIONS: &str = "# Working inside Blanco\n\n\
You are running in a terminal of Blanco, a desktop SQL editor. This folder is Blanco's\n\
agent workspace, not a code project: there is nothing to build or edit here. Your job is to help\n\
the user with their databases through the `blanco` MCP server, which is already configured for\n\
this directory.\n\n\
## The tab the user is in\n\n\
`read_tab` without arguments shows what the user is looking at: the tab, its connection, database\n\
and environment, its text, the line the cursor is on and what is selected. Call it at the start\n\
of every message that may be about it (\"this query\", \"here\", \"why is it slow\"), since the user\n\
moves between tabs. Do not ask which tab is meant before looking.\n\n\
## Acting on tabs and connections\n\n\
Everything else names what it works on, so that the user switching tabs meanwhile changes\n\
nothing. Pass `tab` with the id `read_tab` or `list_tabs` gave, which brings its connection and\n\
database along, or a `connection_id` from `list_connections`. Keep using the tab you read for the\n\
whole task, whichever tab the user goes to. You can work in any tab and on any connection, but\n\
do not move on to another environment than the one the user asked about.\n\n\
## How to work\n\n\
- Start by reading the user's tab (`read_tab`) and, when the task needs schema knowledge, `list_tables`\n\
  or `describe_table` on that connection.\n\
- Write SQL the user should see into a tab with `write_tab` and run it with `run_tab`, so the\n\
  result lands in the app's results grid. Use `run_sql` for lookups the user does not need to see.\n\
- `create_query_tab` and `run_tab` work behind the tab the user is in, and mark theirs. Call\n\
  `set_active_tab` only when the user should look at a tab now, since they may be typing in\n\
  another. Open a new tab rather than overwriting text the user wrote in a tab they did not ask\n\
  you to change.\n\
- A tab runs one query at a time, and `run_tab` is refused while one is running there.\n\
- Whether a statement that modifies data asks the user first depends on the connection and the\n\
  user's settings, and is the same for `run_sql` and `run_tab`. `list_connections` reports it as\n\
  `writes`: `refused`, `confirm` or `run` (nothing asks, except DROP/TRUNCATE). Only tell the user Blanco will ask them to confirm when that field says so, and\n\
  never retry a declined statement.\n\
- Results are capped at 100 rows by default (`max_rows` up to 1000); narrow queries rather than\n\
  paging through large tables.\n";

/// Remove the generated files, keeping the folder (and anything the user put
/// in it). Missing files are not an error: a fresh install has none.
pub(crate) fn remove_workspace_config(dir: &Path) -> anyhow::Result<()> {
    for name in GENERATED_FILES {
        let path = dir.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", path.display()));
            }
        }
    }
    Ok(())
}

fn pretty(value: &serde_json::Value) -> anyhow::Result<String> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    Ok(text)
}

fn readme(port: u16, token: &str) -> String {
    let url = server_url(port);
    let claude_command = claude_mcp_add_command(port, token);
    format!(
        "# Blanco agent workspace\n\n\
This folder is managed by Blanco. Start a coding agent with this directory as its\n\
working directory and it will find the Blanco MCP server (tabs, connections, SQL,\n\
schema) at `{url}`.\n\n\
Files rewritten every time the MCP server starts. The token stays the same until it is\n\
regenerated in Blanco's MCP settings:\n\n\
- `.mcp.json`: project-scoped config for Claude Code (`claude`).\n\
- `opencode.json`: project config for OpenCode (`opencode`).\n\
- `mcp.json`: plain `{{url, token, pid}}` for scripts.\n\
- `AGENTS.md` and `CLAUDE.md`: instructions telling the agent it is inside Blanco.\n\n\
The shell Blanco opens here also exports `BLANCO_MCP_URL`, `BLANCO_MCP_TOKEN` and, per terminal,\n\
`BLANCO_TERMINAL_ID`.\n\n\
## Tools without project-scoped MCP config\n\n\
Claude Code, registered globally instead of via `.mcp.json`:\n\n\
```\n{claude_command}\n```\n\n\
Codex reads `~/.codex/config.toml`:\n\n\
```toml\n\
[mcp_servers.blanco]\n\
url = \"{url}\"\n\
http_headers = {{ Authorization = \"Bearer {token}\" }}\n\
env_http_headers = {{ \"{AGENT_TERMINAL_HEADER}\" = \"BLANCO_TERMINAL_ID\" }}\n\
```\n"
    )
}

fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restricting permissions on {}", dir.display()))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, contents: &str) -> anyhow::Result<()> {
    use std::io::Write as _;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    // `mode` only applies when the file is created, so an existing file keeps
    // whatever permissions it had; tighten it explicitly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting permissions on {}", path.display()))?;
    }
    file.write_all(contents.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_removes_generated_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("workspace");
        write_workspace_config(&dir, 7821, "secret-token").expect("write config");

        let claude: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".mcp.json")).expect("read .mcp.json"),
        )
        .expect("parse .mcp.json");
        assert_eq!(claude["mcpServers"]["blanco"]["type"], "http");
        assert_eq!(
            claude["mcpServers"]["blanco"]["url"],
            "http://127.0.0.1:7821/mcp"
        );
        assert_eq!(
            claude["mcpServers"]["blanco"]["headers"]["Authorization"],
            "Bearer secret-token"
        );
        assert_eq!(
            claude["mcpServers"]["blanco"]["headers"][AGENT_TERMINAL_HEADER],
            "${BLANCO_TERMINAL_ID:-}"
        );

        let opencode: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("opencode.json")).expect("read opencode.json"),
        )
        .expect("parse opencode.json");
        assert_eq!(opencode["mcp"]["blanco"]["type"], "remote");
        assert_eq!(
            opencode["mcp"]["blanco"]["headers"][AGENT_TERMINAL_HEADER],
            "{env:BLANCO_TERMINAL_ID}"
        );

        let discovery: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("mcp.json")).expect("read mcp.json"),
        )
        .expect("parse mcp.json");
        assert_eq!(discovery["token"], "secret-token");
        assert_eq!(
            std::fs::read_to_string(dir.join("CLAUDE.md")).expect("read CLAUDE.md"),
            "@AGENTS.md\n"
        );
        let agents = std::fs::read_to_string(dir.join("AGENTS.md")).expect("read AGENTS.md");
        assert!(agents.contains("The tab the user is in"));
        assert!(!agents.contains("secret-token"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in GENERATED_FILES {
                let mode = std::fs::metadata(dir.join(name))
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "{name} should be private");
            }
            let dir_mode = std::fs::metadata(&dir)
                .expect("dir metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        // A user file in the folder survives a rewrite and a removal.
        std::fs::write(dir.join("notes.md"), "mine").expect("write user file");
        write_workspace_config(&dir, 7822, "rotated").expect("rewrite config");
        let rotated: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("mcp.json")).expect("read mcp.json"),
        )
        .expect("parse mcp.json");
        assert_eq!(rotated["token"], "rotated");

        remove_workspace_config(&dir).expect("remove config");
        for name in GENERATED_FILES {
            assert!(!dir.join(name).exists(), "{name} should be removed");
        }
        assert!(dir.join("notes.md").exists());
        remove_workspace_config(&dir).expect("removing twice is fine");
    }

    #[test]
    fn claude_command_carries_url_and_token() {
        let command = claude_mcp_add_command(7821, "abc");
        assert!(command.contains("http://127.0.0.1:7821/mcp"));
        assert!(command.contains("Bearer abc"));
    }
}
