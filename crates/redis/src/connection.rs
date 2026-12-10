use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use blanco_core::{
    Connection, KeyEdit, KeyListing, KeyValuePage, KeyValueResult, QueryResult, RedisType,
    StatementTimer,
};
use fred::prelude::*;
use fred::types::{ClientUnblockFlag, ClusterHash, CustomCommand};
use futures::StreamExt as _;

use crate::command::{key_to_string, reply_to_query_result, tokenize, value_to_string};
use crate::config::{self, Topology};

/// Number of logical databases to assume when `CONFIG GET databases` is
/// unavailable (the Redis default).
const DEFAULT_DATABASE_COUNT: u8 = 16;

/// Upper bound on keys returned by a single `get_tables` SCAN sweep so a large
/// keyspace can't stall the sidebar.
const SCAN_KEY_CAP: usize = 1000;

/// Times a dropped connection is opened again before its commands fail.
const RECONNECT_ATTEMPTS: u32 = 10;

/// Keys asked for per `SCAN` round trip.
const SCAN_COUNT: u32 = 500;

/// Commands that turn the connection into a stream of pushed messages until
/// it is reset, which a query tab cannot show and which would leave the
/// session unusable for the next command.
const STREAMING_COMMANDS: &[&str] = &[
    "SUBSCRIBE",
    "PSUBSCRIBE",
    "SSUBSCRIBE",
    "MONITOR",
    "SYNC",
    "PSYNC",
];

/// Commands that wait on the server for data, which fred has to know to
/// keep its pipelining from queueing other commands behind them.
const BLOCKING_COMMANDS: &[&str] = &[
    "BLPOP",
    "BRPOP",
    "BLMOVE",
    "BRPOPLPUSH",
    "BLMPOP",
    "BZPOPMIN",
    "BZPOPMAX",
    "BZMPOP",
    "WAIT",
    "WAITAOF",
];

pub struct RedisConnection {
    /// Runs what the user types. `SELECT`, `MULTI`, `CLIENT SETNAME` and
    /// blocking commands typed in a query tab stay on this connection.
    pub(crate) session: Client,
    /// The sidebar's listings and the key inspector's reads and edits, on a
    /// connection of their own so they neither wait behind a blocking
    /// command in the session nor see its `SELECT` or open `MULTI`.
    pub(crate) catalog: Client,
    display_name: String,
    client_name: Option<String>,
    topology: Topology,
    /// The database a `SELECT` in the session moved to, chosen again when
    /// the session reconnects.
    session_database: Arc<Mutex<Option<i64>>>,
}

/// A blocking command waiting in the session. Stop and the query timeout
/// drop the run, and the session would stay blocked until the command's own
/// timeout, with every command typed after it queued behind. Dropped while
/// it still waits, it unblocks the session's connection.
struct BlockingCommand(Option<Client>);

impl Drop for BlockingCommand {
    fn drop(&mut self) {
        let Some(session) = self.0.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(error) = session.unblock_self(Some(ClientUnblockFlag::Error)).await {
                        tracing::warn!("Could not unblock a dropped command: {error}");
                    }
                });
            }
            Err(error) => tracing::warn!("Could not unblock a dropped command: {error}"),
        }
    }
}

impl RedisConnection {
    /// Build (but do not yet connect) a Redis client from a connection URL
    /// (see [`config`]). Call [`Connection::connect`] to establish the link.
    pub fn from_connection_string(connection_string: &str) -> Result<Self> {
        let options = config::parse(connection_string)?;
        let build = |config: Config| {
            let mut builder = Builder::from_config(config);
            builder
                .set_policy(ReconnectPolicy::new_exponential(
                    RECONNECT_ATTEMPTS,
                    100,
                    5_000,
                    2,
                ))
                .with_connection_config(|connection| {
                    // A command whose connection dropped may have run, so it
                    // is not sent again: an INCR or LPUSH typed once must not
                    // happen twice.
                    connection.max_command_attempts = 1;
                });
            builder
                .build()
                .map_err(|e| anyhow!(t!("redis.client_failed", error = e)))
        };
        Ok(Self {
            session: build(options.config.clone())?,
            catalog: build(options.config)?,
            display_name: options.display_name,
            client_name: options.client_name,
            topology: options.topology,
            session_database: Arc::new(Mutex::new(None)),
        })
    }

    /// Run a raw command (already tokenized into name + args) in the session
    /// and return the decoded reply.
    async fn run_command(&self, parts: &[Vec<u8>]) -> Result<Value> {
        let (name, args) = parts
            .split_first()
            .ok_or_else(|| anyhow!(t!("redis.empty_command")))?;
        let name = String::from_utf8_lossy(name).to_uppercase();
        let subcommand = args
            .first()
            .map(|argument| String::from_utf8_lossy(argument).to_uppercase());
        if STREAMING_COMMANDS.contains(&name.as_str())
            || (name == "CLIENT" && subcommand.as_deref() == Some("REPLY"))
        {
            bail!(t!("redis.streaming_command", command = name));
        }
        let blocking = BLOCKING_COMMANDS.contains(&name.as_str())
            || (matches!(name.as_str(), "XREAD" | "XREADGROUP")
                && args
                    .iter()
                    .any(|argument| argument.eq_ignore_ascii_case(b"BLOCK")));
        let custom = CustomCommand::new(name.clone(), ClusterHash::FirstKey, blocking);
        let values: Vec<Value> = args
            .iter()
            .map(|argument| Value::Bytes(argument.clone().into()))
            .collect();
        let mut waiting = blocking.then(|| BlockingCommand(Some(self.session.clone())));
        let reply = self.session.custom::<Value, _>(custom, values).await;
        if let Some(waiting) = waiting.as_mut() {
            waiting.0 = None;
        }
        let reply = reply.map_err(|e| anyhow!("{e}"))?;
        if name == "SELECT"
            && let Some(database) = subcommand.and_then(|database| database.parse::<i64>().ok())
            && let Ok(mut selected) = self.session_database.lock()
        {
            *selected = Some(database);
        }
        Ok(reply)
    }

    /// Run a single command line: tokenize then execute.
    async fn run_line(&self, line: &str) -> Result<Value> {
        let parts = tokenize(line)?;
        if parts.is_empty() {
            return Err(anyhow!(t!("redis.empty_command")));
        }
        self.run_command(&parts).await
    }

    /// Iterate the keyspace with SCAN, on every primary of a cluster,
    /// returning up to `limit` keys matching `pattern` and whether more
    /// matched.
    async fn scan_keys(&self, pattern: &str, limit: usize) -> Result<KeyListing> {
        let mut keys = Vec::new();
        // One key past the limit says whether the listing is cut short. The
        // stream stops scanning once it is dropped.
        let wanted = limit.saturating_add(1);
        if self.topology == Topology::Cluster {
            let mut stream = self
                .catalog
                .scan_cluster_buffered(pattern, Some(SCAN_COUNT), None);
            while keys.len() < wanted {
                match stream.next().await {
                    Some(key) => keys.push(key_to_string(&key.map_err(|e| anyhow!("{e}"))?)),
                    None => break,
                }
            }
        } else {
            let mut stream = self.catalog.scan_buffered(pattern, Some(SCAN_COUNT), None);
            while keys.len() < wanted {
                match stream.next().await {
                    Some(key) => keys.push(key_to_string(&key.map_err(|e| anyhow!("{e}"))?)),
                    None => break,
                }
            }
        }
        let truncated = keys.len() > limit;
        keys.truncate(limit);
        Ok(KeyListing { keys, truncated })
    }

    /// Name a client connection for `CLIENT LIST`.
    async fn set_client_name(client: &Client, name: &str) {
        let custom = CustomCommand::new("CLIENT", ClusterHash::Random, false);
        let named: Result<Value, _> = client
            .custom(custom, vec![Value::from("SETNAME"), Value::from(name)])
            .await;
        if let Err(error) = named {
            tracing::warn!("Failed to set the Redis client name: {error}");
        }
    }

    /// Name the client on connecting and again on every reconnect, which
    /// opens a server connection that has no name yet, and run `after` on
    /// each reconnect too.
    async fn start_client(
        client: &Client,
        name: Option<String>,
        session_database: Option<Arc<Mutex<Option<i64>>>>,
    ) -> Result<()> {
        client.init().await.map_err(|e| anyhow!("{e}"))?;
        if let Some(name) = &name {
            Self::set_client_name(client, name).await;
        }
        let reconnected = client.clone();
        let _reconnect_handler = client.on_reconnect(move |_| {
            let client = reconnected.clone();
            let name = name.clone();
            let session_database = session_database.clone();
            async move {
                if let Some(name) = &name {
                    Self::set_client_name(&client, name).await;
                }
                let database = session_database
                    .as_ref()
                    .and_then(|selected| selected.lock().ok().and_then(|selected| *selected));
                if let Some(database) = database
                    && let Err(error) = client.select(database).await
                {
                    tracing::warn!("Failed to select Redis database {database} again: {error}");
                }
                Ok(())
            }
        });
        Ok(())
    }
}

/// The name the catalog connection takes beside the session's. Client names
/// cannot hold spaces.
fn catalog_client_name(name: &str) -> String {
    format!("{name}-sidebar")
}

#[async_trait]
impl Connection for RedisConnection {
    fn database_type(&self) -> blanco_core::DatabaseType {
        blanco_core::DatabaseType::Redis
    }

    fn get_display_name(&self) -> String {
        self.display_name.clone()
    }

    async fn connect(&mut self, _connection_string: &str) -> Result<()> {
        Self::start_client(
            &self.session,
            self.client_name.clone(),
            Some(Arc::clone(&self.session_database)),
        )
        .await?;
        Self::start_client(
            &self.catalog,
            self.client_name.as_deref().map(catalog_client_name),
            None,
        )
        .await?;
        Ok(())
    }

    async fn ping(&self) -> Result<()> {
        self.catalog_command("PING", Vec::new()).await.map(|_| ())
    }

    async fn close(&self) -> Result<()> {
        for client in [&self.session, &self.catalog] {
            if let Err(error) = client.quit().await {
                tracing::debug!("Closing a Redis connection failed: {error}");
            }
        }
        Ok(())
    }

    async fn execute_query(
        &self,
        query: &str,
        _database_name: Option<&str>,
        _parameters: Option<&[String]>,
    ) -> Result<QueryResult> {
        let timer = StatementTimer::start();
        let reply = self.run_line(query).await?;
        // A reply arrives whole, so there is no separate fetch to report.
        let timing = timer.finish();
        Ok(QueryResult {
            timing: Some(timing),
            ..reply_to_query_result(query.trim(), reply)
        })
    }

    async fn execute_script(
        &self,
        query: &str,
        _database_name: Option<&str>,
    ) -> Result<Vec<QueryResult>> {
        let mut results = Vec::new();
        for line in query.lines() {
            let line = line.trim();
            // `#` starts a comment line in Blanco's Redis editor, where the
            // results of earlier runs are noted.
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let timer = StatementTimer::start();
            let reply = self.run_line(line).await?;
            let timing = timer.finish();
            results.push(QueryResult {
                timing: Some(timing),
                ..reply_to_query_result(line, reply)
            });
        }
        if results.is_empty() {
            return Err(anyhow!(t!("redis.no_command")));
        }
        Ok(results)
    }

    async fn execute_write(
        &self,
        query: &str,
        _database_name: Option<&str>,
        _parameters: &[Option<String>],
    ) -> Result<u64> {
        let reply = self.run_line(query).await?;
        // Many write commands (DEL, LPUSH, HSET, SADD…) reply with an affected
        // count; treat a non-integer reply (e.g. OK) as a single change.
        match reply {
            Value::Integer(n) => Ok(n.max(0) as u64),
            _ => Ok(1),
        }
    }

    async fn get_databases(&self) -> Result<Vec<String>> {
        // A cluster serves database 0 only.
        if self.topology == Topology::Cluster {
            return Ok(vec!["0".to_string()]);
        }
        let reply = self
            .catalog_command("CONFIG", vec!["GET".into(), "databases".into()])
            .await;
        let configured = match reply {
            Ok(Value::Array(items)) => items.get(1).and_then(value_to_string),
            Ok(Value::Map(map)) => map
                .iter()
                .find(|(k, _)| key_to_string(k) == "databases")
                .and_then(|(_, v)| value_to_string(v)),
            Ok(_) => None,
            // Managed servers often refuse CONFIG. INFO keyspace still names
            // the databases holding keys.
            Err(error) => {
                tracing::debug!("CONFIG GET databases failed: {error:#}");
                None
            }
        };
        let count = match configured.and_then(|count| count.parse::<u8>().ok()) {
            Some(count) => count,
            None => self
                .catalog_command("INFO", vec!["keyspace".into()])
                .await
                .ok()
                .as_ref()
                .and_then(value_to_string)
                .and_then(|info| {
                    info.lines()
                        .filter_map(|line| {
                            line.strip_prefix("db")?
                                .split(':')
                                .next()?
                                .parse::<u8>()
                                .ok()
                        })
                        .max()
                })
                .map(|highest| highest.saturating_add(1).max(DEFAULT_DATABASE_COUNT))
                .unwrap_or(DEFAULT_DATABASE_COUNT),
        };
        Ok((0..count).map(|i| i.to_string()).collect())
    }

    async fn get_schemas(&self) -> Result<Vec<String>> {
        // Redis has no schema layer, but the schema-less sidebar loader iterates
        // get_schemas() and calls get_tables() once per entry. Return a single
        // placeholder so the current database's keys are listed; the name is not
        // rendered (schema-less trees flatten keys into category folders).
        Ok(vec!["default".to_string()])
    }

    async fn get_tables(&self, _schema: Option<&str>) -> Result<Vec<String>> {
        Ok(self.scan_keys("*", SCAN_KEY_CAP).await?.keys)
    }

    async fn list_keys(&self, pattern: &str, limit: usize) -> Result<KeyListing> {
        let pattern = if pattern.trim().is_empty() {
            "*"
        } else {
            pattern
        };
        self.scan_keys(pattern, limit).await
    }

    async fn set_key_ttl(&self, key: &str, ttl: Option<i64>) -> Result<()> {
        match ttl {
            Some(seconds) => {
                self.catalog_command("EXPIRE", vec![key.into(), seconds.into()])
                    .await?
            }
            None => self.catalog_command("PERSIST", vec![key.into()]).await?,
        };
        Ok(())
    }

    fn supports_schemas(&self) -> bool {
        false
    }

    async fn inspect_key(&self, _database_name: Option<&str>, key: &str) -> Result<KeyValueResult> {
        self.inspect(key).await
    }

    async fn read_key_page(
        &self,
        key: &str,
        key_type: RedisType,
        page: &str,
    ) -> Result<KeyValuePage> {
        self.page(key, key_type, page).await
    }

    async fn apply_key_edit(&self, key: &str, edit: &KeyEdit) -> Result<()> {
        self.edit(key, edit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blanco_core::{RedisBytes, RedisElement, RedisValue};

    /// A Redis to test against: `REDIS_TEST_URL`, by default the compose
    /// server, using database 15. Missing servers skip the test unless
    /// `BLANCO_RUN_DB_TESTS=1`.
    async fn test_connection(client_name: Option<&str>) -> Option<RedisConnection> {
        let url = std::env::var("REDIS_TEST_URL")
            .unwrap_or_else(|_| "redis://:blanco@127.0.0.1:6400/15".to_string());
        let url = match client_name {
            Some(name) if url.contains('?') => format!("{url}&client_name={name}"),
            Some(name) => format!("{url}?client_name={name}"),
            None => url,
        };
        let mut connection = RedisConnection::from_connection_string(&url)
            .unwrap_or_else(|error| panic!("{url}: {error:#}"));
        let connected = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            Connection::connect(&mut connection, &url),
        )
        .await;
        match connected {
            Ok(Ok(())) => Some(connection),
            _ if std::env::var("BLANCO_RUN_DB_TESTS").as_deref() == Ok("1") => {
                panic!("Redis unreachable at {url}")
            }
            _ => None,
        }
    }

    /// A blocking command whose run is dropped, as Stop and the query
    /// timeout drop it, must not leave the session blocked behind it.
    #[tokio::test(flavor = "multi_thread")]
    async fn dropped_blocking_command_leaves_the_session_free() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        let key = format!("blanco:cancel:{}", std::process::id());
        let blpop = format!("BLPOP {key} 30");
        let run = redis.run_line(&blpop);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), run)
                .await
                .is_err(),
            "BLPOP should still block when it is dropped"
        );
        let next = tokio::time::timeout(std::time::Duration::from_secs(5), redis.run_line("PING"))
            .await
            .expect("the session waited for the dropped BLPOP");
        assert!(next.is_ok(), "{next:?}");
    }

    #[tokio::test]
    async fn keys_listed_by_pattern_and_page() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        // Tests share the database, so these keys have their own prefix.
        let keys = ["list:a:1", "list:a:2", "list:a:3", "list:a:4", "list:b:1"];
        for key in keys {
            redis.run_line(&format!("SET {key} x")).await.unwrap();
        }

        let page = redis.list_keys("list:a:*", 3).await.unwrap();
        assert_eq!(page.keys.len(), 3);
        assert!(page.keys.iter().all(|key| key.starts_with("list:a:")));
        assert!(page.truncated);

        let all = redis.list_keys("list:b:*", 10).await.unwrap();
        assert_eq!(
            (all.keys, all.truncated),
            (vec!["list:b:1".to_string()], false)
        );
        redis
            .run_line(&format!("DEL {}", keys.join(" ")))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ttl_is_set_and_removed() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        redis.run_line("SET ttl:key x").await.unwrap();
        redis.set_key_ttl("ttl:key", Some(100)).await.unwrap();
        let ttl = redis.inspect_key(None, "ttl:key").await.unwrap().ttl;
        assert!(ttl.is_some_and(|ttl| (90..=100).contains(&ttl)), "{ttl:?}");
        redis.set_key_ttl("ttl:key", None).await.unwrap();
        assert_eq!(redis.inspect_key(None, "ttl:key").await.unwrap().ttl, None);
        redis.run_line("DEL ttl:key").await.unwrap();
    }

    #[tokio::test]
    async fn client_name_is_set_on_connect() {
        let Some(redis) = test_connection(Some("blanco-test")).await else {
            return;
        };
        let name = redis.run_line("CLIENT GETNAME").await.unwrap();
        assert_eq!(value_to_string(&name).as_deref(), Some("blanco-test"));
        let sidebar: Value = redis
            .catalog_command("CLIENT", vec!["GETNAME".into()])
            .await
            .unwrap();
        assert_eq!(
            value_to_string(&sidebar).as_deref(),
            Some("blanco-test-sidebar")
        );
    }

    #[tokio::test]
    async fn the_session_keeps_its_state_away_from_the_sidebar() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        redis.run_line("SELECT 14").await.unwrap();
        redis.run_line("SET session:select:key x").await.unwrap();
        // The sidebar still lists database 15, where the key is not.
        let listing = redis.list_keys("session:select:*", 10).await.unwrap();
        assert!(listing.keys.is_empty(), "{listing:?}");
        redis.run_line("DEL session:select:key").await.unwrap();
        redis.run_line("SELECT 15").await.unwrap();

        // An open MULTI queues the session's commands, not the sidebar's.
        redis.run_line("MULTI").await.unwrap();
        redis.run_line("SET session:multi:key x").await.unwrap();
        assert!(redis.inspect("session:multi:key").await.is_ok());
        redis.run_line("EXEC").await.unwrap();
        redis.run_line("DEL session:multi:key").await.unwrap();
    }

    #[tokio::test]
    async fn streaming_commands_are_refused() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        let error = redis.run_line("subscribe news").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            t!("redis.streaming_command", command = "SUBSCRIBE")
        );
        redis.run_line("PING").await.unwrap();
    }

    #[tokio::test]
    async fn escaped_bytes_are_stored_as_bytes() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        redis
            .run_line(r#"SET escape:key "\xff\x00\n""#)
            .await
            .unwrap();
        let inspected = redis.inspect("escape:key").await.unwrap();
        assert_eq!(
            inspected.value,
            RedisValue::Str(RedisElement::plain(RedisBytes(vec![0xff, 0x00, b'\n'])))
        );
        redis.run_line("DEL escape:key").await.unwrap();
    }

    #[tokio::test]
    async fn compressed_strings_are_shown_decompressed() {
        use std::io::Write as _;

        let Some(redis) = test_connection(None).await else {
            return;
        };
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(br#"{"user": 1}"#).unwrap();
        let _: () = redis
            .catalog
            .set("gz:key", gzip.finish().unwrap(), None, None, false)
            .await
            .unwrap();

        let inspected = redis.inspect_key(None, "gz:key").await.unwrap();
        let RedisValue::Str(element) = inspected.value else {
            panic!("not a string: {:?}", inspected.value);
        };
        let decoded = element.decoded.unwrap();
        assert_eq!(decoded.formats, vec!["gzip", "JSON"]);
        assert_eq!(decoded.text, "{\n  \"user\": 1\n}");
        redis.run_line("DEL gz:key").await.unwrap();
    }

    #[tokio::test]
    async fn large_collections_are_read_in_pages() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        redis
            .run_line("DEL paged:list paged:hash paged:zset paged:set paged:stream")
            .await
            .unwrap();
        for index in 0..1200 {
            redis
                .run_line(&format!("RPUSH paged:list item{index}"))
                .await
                .unwrap();
            redis
                .run_line(&format!("HSET paged:hash field{index} {index}"))
                .await
                .unwrap();
            redis
                .run_line(&format!("ZADD paged:zset {index} member{index}"))
                .await
                .unwrap();
            redis
                .run_line(&format!("SADD paged:set member{index}"))
                .await
                .unwrap();
            redis
                .run_line(&format!("XADD paged:stream * n {index}"))
                .await
                .unwrap();
        }
        for key in [
            "paged:list",
            "paged:hash",
            "paged:zset",
            "paged:set",
            "paged:stream",
        ] {
            let inspected = redis.inspect(key).await.unwrap();
            assert_eq!(inspected.length, Some(1200), "{key}");
            let mut value = inspected.value;
            let mut next = inspected.next_page;
            let mut pages = 1;
            while let Some(page) = next {
                let read = redis.page(key, inspected.key_type, &page).await.unwrap();
                value.append(read.value);
                next = read.next_page;
                pages += 1;
            }
            assert_eq!(value.len(), 1200, "{key}");
            assert!(pages > 1, "{key} came in one page");
            if key == "paged:list" {
                let RedisValue::List(items) = &value else {
                    unreachable!()
                };
                assert_eq!(items[700].shown(), "item700");
            }
            if key == "paged:zset" {
                let RedisValue::ZSet(members) = &value else {
                    unreachable!()
                };
                assert_eq!(members[999].1, 999.0);
            }
        }
        redis
            .run_line("DEL paged:list paged:hash paged:zset paged:set paged:stream")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn edits_change_each_type() {
        let Some(redis) = test_connection(None).await else {
            return;
        };
        let bytes = |text: &str| RedisBytes::from(text);
        redis
            .run_line("DEL edit:hash edit:list edit:set edit:zset edit:string edit:renamed")
            .await
            .unwrap();

        redis
            .edit(
                "edit:string",
                &KeyEdit::SetString {
                    value: bytes("one"),
                    only_new: true,
                },
            )
            .await
            .unwrap();
        assert!(
            redis
                .edit(
                    "edit:string",
                    &KeyEdit::SetString {
                        value: bytes("two"),
                        only_new: true
                    }
                )
                .await
                .is_err()
        );
        redis.set_key_ttl("edit:string", Some(500)).await.unwrap();
        redis
            .edit(
                "edit:string",
                &KeyEdit::SetString {
                    value: bytes("two"),
                    only_new: false,
                },
            )
            .await
            .unwrap();
        let inspected = redis.inspect("edit:string").await.unwrap();
        assert!(inspected.ttl.is_some(), "the TTL is kept");
        assert_eq!(
            inspected.value,
            RedisValue::Str(RedisElement::plain(bytes("two")))
        );

        redis
            .edit(
                "edit:hash",
                &KeyEdit::HashSet {
                    field: bytes("a"),
                    value: bytes("1"),
                },
            )
            .await
            .unwrap();
        redis
            .edit(
                "edit:hash",
                &KeyEdit::HashReplace {
                    old_field: bytes("a"),
                    field: bytes("b"),
                    value: bytes("2"),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            redis.inspect("edit:hash").await.unwrap().value,
            RedisValue::Hash(vec![(
                RedisElement::plain(bytes("b")),
                RedisElement::plain(bytes("2"))
            )])
        );

        for item in ["x", "y", "x"] {
            redis
                .edit(
                    "edit:list",
                    &KeyEdit::ListPush {
                        value: bytes(item),
                        head: false,
                    },
                )
                .await
                .unwrap();
        }
        // The second x goes, the first stays.
        redis
            .edit(
                "edit:list",
                &KeyEdit::ListRemove {
                    index: 2,
                    value: bytes("x"),
                },
            )
            .await
            .unwrap();
        assert!(
            redis
                .edit(
                    "edit:list",
                    &KeyEdit::ListRemove {
                        index: 0,
                        value: bytes("y")
                    }
                )
                .await
                .is_err()
        );
        assert_eq!(
            redis.inspect("edit:list").await.unwrap().value,
            RedisValue::List(vec![
                RedisElement::plain(bytes("x")),
                RedisElement::plain(bytes("y"))
            ])
        );

        redis
            .edit("edit:set", &KeyEdit::SetAdd { member: bytes("m") })
            .await
            .unwrap();
        redis
            .edit(
                "edit:set",
                &KeyEdit::SetReplace {
                    old: bytes("m"),
                    member: bytes("n"),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            redis.inspect("edit:set").await.unwrap().value,
            RedisValue::Set(vec![RedisElement::plain(bytes("n"))])
        );

        redis
            .edit(
                "edit:zset",
                &KeyEdit::ZSetAdd {
                    member: bytes("m"),
                    score: 1.5,
                },
            )
            .await
            .unwrap();
        redis
            .edit(
                "edit:zset",
                &KeyEdit::ZSetReplace {
                    old: bytes("m"),
                    member: bytes("n"),
                    score: 2.5,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            redis.inspect("edit:zset").await.unwrap().value,
            RedisValue::ZSet(vec![(RedisElement::plain(bytes("n")), 2.5)])
        );

        redis
            .edit(
                "edit:zset",
                &KeyEdit::Rename {
                    new_key: "edit:renamed".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            redis
                .edit(
                    "edit:set",
                    &KeyEdit::Rename {
                        new_key: "edit:renamed".into()
                    }
                )
                .await
                .is_err()
        );
        redis.edit("edit:renamed", &KeyEdit::Delete).await.unwrap();
        assert_eq!(
            redis.inspect("edit:renamed").await.unwrap().key_type,
            RedisType::None
        );

        redis
            .run_line("DEL edit:hash edit:list edit:set edit:zset edit:string edit:renamed")
            .await
            .unwrap();
    }
}
