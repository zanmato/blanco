//! Connections exported from TablePlus (`.tableplusconnection`).
//!
//! The file is an RNCryptor container sealed with the password chosen when
//! exporting, or with the empty password when none was: a version byte, an
//! options byte (1, password based), an 8 byte encryption salt, an 8 byte
//! HMAC salt, a 16 byte IV, AES-256-CBC ciphertext, and an HMAC-SHA256 of
//! everything before it. Both keys are PBKDF2-HMAC-SHA1 of the password over
//! 10,000 rounds. Inside is a JSON array of connections, in which groups nest
//! their own `connections` and `groups`.
//!
//! TablePlus does not document the format. The keys are the ones its exports
//! hold, and the TLS mode indices follow the order of its TLS menu for each
//! driver. Passwords come along when the export included them. Private keys do
//! not, only their file name, so a key path is kept only when it is a path.

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};

use crate::{ConnectionData, EnvironmentType};
use database::DatabaseType;

const HEADER_LENGTH: usize = 34;
const HMAC_LENGTH: usize = 32;
const KEY_LENGTH: usize = 32;
const PBKDF2_ROUNDS: u32 = 10_000;
const PASSWORD_OPTION: u8 = 1;

/// The password does not open the file, or the file was changed: the
/// container cannot tell the two apart.
#[derive(Debug)]
pub struct WrongPassword;

impl std::fmt::Display for WrongPassword {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&t!("app_database.tableplus_wrong_password"))
    }
}

impl std::error::Error for WrongPassword {}

/// Whether `bytes` look like a TablePlus export: a password based RNCryptor
/// container of version 2 or 3.
pub fn is_export(bytes: &[u8]) -> bool {
    bytes.len() >= HEADER_LENGTH + 16 + HMAC_LENGTH
        && matches!(bytes[0], 2 | 3)
        && bytes[1] == PASSWORD_OPTION
}

fn derive_key(password: &str, salt: &[u8]) -> [u8; KEY_LENGTH] {
    let mut key = [0u8; KEY_LENGTH];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), salt, PBKDF2_ROUNDS, &mut key);
    key
}

/// The JSON sealed in an export. Fails with [`WrongPassword`] when the
/// password does not open it.
pub fn decrypt(bytes: &[u8], password: &str) -> anyhow::Result<Vec<u8>> {
    if !is_export(bytes) {
        anyhow::bail!(t!("app_database.tableplus_not_export"));
    }
    let (sealed, tag) = bytes.split_at(bytes.len() - HMAC_LENGTH);
    let encryption_salt = &bytes[2..10];
    let hmac_salt = &bytes[10..18];
    let iv = &bytes[18..HEADER_LENGTH];
    let ciphertext = &sealed[HEADER_LENGTH..];

    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&derive_key(password, hmac_salt))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    mac.update(sealed);
    mac.verify_slice(tag).map_err(|_| WrongPassword)?;

    let key = derive_key(password, encryption_salt);
    cbc::Decryptor::<aes::Aes256>::new_from_slices(&key, iv)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map_err(|_| anyhow::anyhow!(t!("app_database.tableplus_damaged")))
}

/// What an export holds that Blanco can use.
#[derive(Debug, Default)]
pub struct TablePlusConnections {
    pub connections: Vec<ConnectionData>,
    /// Connections left out, by name, with the reason.
    pub unsupported: Vec<(String, String)>,
}

/// The connections in the decrypted JSON of an export.
pub fn parse(json: &[u8]) -> anyhow::Result<TablePlusConnections> {
    let document: Value = serde_json::from_slice(json)
        .map_err(|error| anyhow::anyhow!(t!("app_database.tableplus_not_json", error = error)))?;
    let mut entries = Vec::new();
    match &document {
        Value::Array(items) => collect(items, &mut entries),
        // The shape TablePlus keeps its own list in: connections and groups
        // side by side, joined by `GroupID`.
        Value::Object(object) => match object.get("Connections") {
            Some(Value::Array(items)) => collect(items, &mut entries),
            _ => anyhow::bail!(t!("app_database.tableplus_no_connections")),
        },
        _ => anyhow::bail!(t!("app_database.tableplus_no_connections")),
    }
    let mut result = TablePlusConnections::default();
    for entry in entries {
        let name = connection_name(entry);
        match map_connection(entry, name.clone()) {
            Ok(connection) => result.connections.push(connection),
            Err(reason) => result.unsupported.push((name, reason)),
        }
    }
    Ok(result)
}

/// Every connection in `items`, groups flattened in the order they appear.
fn collect<'a>(items: &'a [Value], entries: &mut Vec<&'a Map<String, Value>>) {
    for item in items {
        let Value::Object(object) = item else {
            continue;
        };
        if object.contains_key("Driver") {
            // TablePlus exports can hold entries with a driver and every
            // other field blank or null, which name nothing to connect to.
            let names_something = ["ConnectionName", "DatabaseHost", "DatabasePath"]
                .iter()
                .any(|key| text(object, key).is_some());
            if names_something {
                entries.push(object);
            }
            continue;
        }
        for key in ["connections", "groups", "Connections", "Groups"] {
            if let Some(Value::Array(children)) = object.get(key) {
                collect(children, entries);
            }
        }
    }
}

/// A string field, also when it was written as a number. Blank is absent.
fn text(entry: &Map<String, Value>, key: &str) -> Option<String> {
    match entry.get(key)? {
        Value::String(value) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A secret, kept exactly as written.
fn secret(entry: &Map<String, Value>, key: &str) -> Option<String> {
    match entry.get(key)? {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        _ => None,
    }
}

fn number(entry: &Map<String, Value>, key: &str) -> Option<i64> {
    match entry.get(key)? {
        Value::Number(number) => number.as_i64(),
        Value::String(value) => value.trim().parse().ok(),
        Value::Bool(value) => Some(i64::from(*value)),
        _ => None,
    }
}

fn flag(entry: &Map<String, Value>, key: &str) -> bool {
    number(entry, key).is_some_and(|value| value != 0)
}

fn port(entry: &Map<String, Value>, key: &str) -> Option<i32> {
    number(entry, key)
        .and_then(|value| u16::try_from(value).ok().filter(|port| *port > 0))
        .map(i32::from)
}

fn connection_name(entry: &Map<String, Value>) -> String {
    text(entry, "ConnectionName")
        .or_else(|| text(entry, "DatabaseHost"))
        .or_else(|| text(entry, "DatabasePath"))
        .unwrap_or_else(|| t!("app_database.tableplus_unnamed").into_owned())
}

fn database_type(driver: &str) -> Option<DatabaseType> {
    let normalized: String = driver
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    Some(match normalized.as_str() {
        "postgresql" | "postgres" => DatabaseType::PostgreSQL,
        "cockroachdb" | "cockroach" => DatabaseType::CockroachDb,
        // MariaDB speaks MySQL's protocol, and Blanco reads it with MariaDB's
        // grammar already.
        "mysql" | "mariadb" => DatabaseType::MySQL,
        "sqlite" => DatabaseType::SQLite,
        "duckdb" => DatabaseType::DuckDb,
        "microsoftsqlserver" | "sqlserver" | "mssql" => DatabaseType::MsSql,
        "clickhouse" => DatabaseType::ClickHouse,
        "redis" => DatabaseType::Redis,
        _ => return None,
    })
}

/// Blanco's SSL mode for TablePlus's TLS menu index, whose entries differ
/// per driver. `None` keeps the driver's default.
fn ssl_mode(driver: &str, index: i64) -> Option<&'static str> {
    const POSTGRES: [&str; 6] = [
        "preferred",
        "disabled",
        "required",
        "allow",
        "verify-ca",
        "verify-full",
    ];
    // TablePlus's "allow" has no MySQL counterpart; preferred comes closest.
    const MYSQL: [&str; 6] = [
        "preferred",
        "disabled",
        "required",
        "preferred",
        "verify-ca",
        "verify-full",
    ];
    const MARIADB: [&str; 3] = ["preferred", "required", "verify-full"];
    let modes: &[&str] = match driver.to_ascii_lowercase().as_str() {
        "postgresql" | "cockroachdb" => &POSTGRES,
        "mysql" => &MYSQL,
        "mariadb" => &MARIADB,
        _ => return None,
    };
    usize::try_from(index)
        .ok()
        .and_then(|index| modes.get(index))
        .copied()
}

fn environment(entry: &Map<String, Value>) -> EnvironmentType {
    let Some(name) = text(entry, "Enviroment").or_else(|| text(entry, "Environment")) else {
        return EnvironmentType::default();
    };
    match name.to_ascii_lowercase().as_str() {
        "production" | "prod" => EnvironmentType::PROD,
        "staging" => EnvironmentType::STAGING,
        "testing" | "test" => EnvironmentType::TEST,
        "local" => EnvironmentType::LOCAL,
        "development" | "dev" => EnvironmentType::DEV,
        _ => EnvironmentType::named(&name).unwrap_or_default(),
    }
}

/// Whether TablePlus's private key name is a path Blanco can open, rather
/// than the bare file name TablePlus keeps for a key it stores itself.
fn is_key_path(name: &str) -> bool {
    let bytes = name.as_bytes();
    name.starts_with('/')
        || name.starts_with("~/")
        || name.starts_with("\\\\")
        || (bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

fn map_connection(entry: &Map<String, Value>, name: String) -> Result<ConnectionData, String> {
    let driver = text(entry, "Driver").unwrap_or_default();
    let db_type = database_type(&driver).ok_or_else(|| {
        t!("app_database.tableplus_unsupported_driver", driver = driver).into_owned()
    })?;
    if flag(entry, "isUseSocket") || flag(entry, "UseSock") {
        return Err(t!("app_database.tableplus_socket").into_owned());
    }
    // A Redis connection in TablePlus's Cluster or Sentinel mode names
    // servers in fields of its own, which exports have not been seen with.
    if db_type == DatabaseType::Redis && number(entry, "DriverVersion").unwrap_or(0) != 0 {
        return Err(t!("app_database.tableplus_redis_mode").into_owned());
    }

    let mut connection = if matches!(db_type, DatabaseType::SQLite | DatabaseType::DuckDb) {
        // TablePlus for Windows keeps the file in the host field.
        let path = text(entry, "DatabasePath")
            .or_else(|| text(entry, "DatabaseHost"))
            .ok_or_else(|| t!("app_database.tableplus_no_path").into_owned())?;
        ConnectionData::new_file(db_type, name, path)
    } else {
        let mut connection = ConnectionData::new_file(db_type, name, String::new());
        connection.database_path = None;
        connection.host = Some(
            text(entry, "DatabaseHost")
                .ok_or_else(|| t!("app_database.tableplus_no_host").into_owned())?,
        );
        connection.port = port(entry, "DatabasePort");
        connection.username = text(entry, "DatabaseUser");
        connection.database_name = text(entry, "DatabaseName");
        connection.password = secret(entry, "DatabasePassword");
        connection.ssl_mode = number(entry, "tLSMode")
            .or_else(|| number(entry, "TlsMode"))
            .and_then(|index| ssl_mode(&driver, index))
            .map(str::to_string);
        connection
    };
    connection.environment_type = environment(entry);

    if flag(entry, "isOverSSH") {
        connection.ssh_host = Some(
            text(entry, "ServerAddress")
                .ok_or_else(|| t!("app_database.tableplus_no_ssh_host").into_owned())?,
        );
        connection.ssh_port = port(entry, "ServerPort");
        connection.ssh_user = text(entry, "ServerUser");
        connection.ssh_password = secret(entry, "ServerPassword");
        connection.ssh_private_key_path =
            text(entry, "ServerPrivateKeyName").filter(|name| is_key_path(name));
        // The passphrase of the SSH key. Without a key path Blanco tries it
        // on the default keys in ~/.ssh.
        connection.ssh_private_key_password = secret(entry, "DatabaseKeyPassword");
    }
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seal `plaintext` the way TablePlus does, for tests.
    fn seal(plaintext: &[u8], password: &str) -> Vec<u8> {
        use aes::cipher::BlockEncryptMut;
        let encryption_salt = [1u8; 8];
        let hmac_salt = [2u8; 8];
        let iv = [3u8; 16];
        let mut sealed = vec![3, PASSWORD_OPTION];
        sealed.extend_from_slice(&encryption_salt);
        sealed.extend_from_slice(&hmac_salt);
        sealed.extend_from_slice(&iv);
        let key = derive_key(password, &encryption_salt);
        let ciphertext = cbc::Encryptor::<aes::Aes256>::new_from_slices(&key, &iv)
            .expect("key and iv")
            .encrypt_padded_vec_mut::<Pkcs7>(plaintext);
        sealed.extend_from_slice(&ciphertext);
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&derive_key(password, &hmac_salt))
            .expect("hmac key");
        mac.update(&sealed);
        sealed.extend_from_slice(&mac.finalize().into_bytes());
        sealed
    }

    const EXPORT: &str = r#"[
        {"ConnectionName":"himmave","Driver":"PostgreSQL","DatabaseHost":"db.example.invalid",
         "DatabasePort":"5450","DatabaseUser":"himmave","DatabaseName":"himmave","DatabasePath":"",
         "DriverVersion":0,"QuerySyntax":0,"isOverSSH":0,"ServerAddress":"","ServerPort":"",
         "ServerUser":"","Favorites":{},"DatabasePassword":"pg-secret","ServerPassword":"",
         "DatabaseKeyPassword":""},
        {"Name":"Servers","IsExpanded":true,"groups":[],"connections":[
            {"ConnectionName":"spares prod","Driver":"PostgreSQL","DatabaseHost":"127.0.0.1",
             "DatabasePort":"5432","DatabaseUser":"spares","DatabaseName":"spares",
             "Enviroment":"production","tLSMode":5,"isOverSSH":1,"ServerAddress":"203.0.113.7",
             "ServerPort":"22","ServerUser":"it","ServerPrivateKeyName":"id_ed25519",
             "DatabasePassword":"","ServerPassword":"","DatabaseKeyPassword":"key-secret"},
            {"ConnectionName":"Oracle","Driver":"Oracle","DatabaseHost":"ora.example.invalid"}
        ]},
        {"ConnectionName":"","Driver":"MySQL","DatabaseHost":null,"DatabasePort":null,
         "DatabaseUser":null,"DatabaseName":null,"DatabasePath":null,"DriverVersion":0,
         "isOverSSH":0,"ServerPort":null,"ServerUser":null},
        {"ConnectionName":"no host","Driver":"PostgreSQL","DatabaseHost":""},
        {"ConnectionName":"notes","Driver":"SQLite","DatabaseHost":"","DatabasePath":"/data/notes.db"},
        {"ConnectionName":"shop","Driver":"MariaDB","DatabaseHost":"maria.example.invalid",
         "DatabasePort":3307,"tLSMode":1,"isUseSocket":0},
        {"ConnectionName":"local","Driver":"MySQL","DatabaseHost":"localhost","isUseSocket":1,
         "DatabaseSocket":"/tmp/mysql.sock"}
    ]"#;

    #[test]
    fn an_export_opens_only_with_its_password() {
        let sealed = seal(EXPORT.as_bytes(), "1234");
        assert!(is_export(&sealed));
        assert_eq!(decrypt(&sealed, "1234").expect("opens"), EXPORT.as_bytes());
        let error = decrypt(&sealed, "").expect_err("the empty password is refused");
        assert!(error.is::<WrongPassword>());

        let mut changed = sealed;
        changed[40] ^= 1;
        assert!(
            decrypt(&changed, "1234")
                .expect_err("refused")
                .is::<WrongPassword>()
        );

        assert!(!is_export(b"{\"format\":\"blanco-connections\"}"));
    }

    #[test]
    fn connections_are_mapped_and_groups_flattened() {
        let parsed = parse(EXPORT.as_bytes()).expect("parses");
        let names: Vec<&str> = parsed
            .connections
            .iter()
            .map(|connection| connection.name.as_str())
            .collect();
        assert_eq!(names, ["himmave", "spares prod", "notes", "shop"]);

        let himmave = &parsed.connections[0];
        assert_eq!(himmave.db_type, DatabaseType::PostgreSQL);
        assert_eq!(himmave.host.as_deref(), Some("db.example.invalid"));
        assert_eq!(himmave.port, Some(5450));
        assert_eq!(himmave.username.as_deref(), Some("himmave"));
        assert_eq!(himmave.database_name.as_deref(), Some("himmave"));
        assert_eq!(himmave.password.as_deref(), Some("pg-secret"));
        assert_eq!(himmave.database_path, None);
        assert_eq!(himmave.ssh_host, None);
        assert_eq!(himmave.ssl_mode, None);

        let spares = &parsed.connections[1];
        assert_eq!(spares.environment_type, EnvironmentType::PROD);
        assert_eq!(spares.ssl_mode.as_deref(), Some("verify-full"));
        assert_eq!(spares.password, None);
        assert_eq!(spares.ssh_host.as_deref(), Some("203.0.113.7"));
        assert_eq!(spares.ssh_port, Some(22));
        assert_eq!(spares.ssh_user.as_deref(), Some("it"));
        assert_eq!(spares.ssh_password, None);
        assert_eq!(
            spares.ssh_private_key_path, None,
            "a bare key name is not a file Blanco can open"
        );
        assert_eq!(
            spares.ssh_private_key_password.as_deref(),
            Some("key-secret")
        );

        let notes = &parsed.connections[2];
        assert_eq!(notes.db_type, DatabaseType::SQLite);
        assert_eq!(notes.database_path.as_deref(), Some("/data/notes.db"));

        let shop = &parsed.connections[3];
        assert_eq!(shop.db_type, DatabaseType::MySQL);
        assert_eq!(shop.port, Some(3307));
        assert_eq!(shop.ssl_mode.as_deref(), Some("required"), "MariaDB's menu");

        let unsupported: Vec<&str> = parsed
            .unsupported
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(
            unsupported,
            ["Oracle", "no host", "local"],
            "an entry naming nothing is left out without a word"
        );
    }

    #[test]
    fn key_paths_are_told_from_key_names() {
        assert!(is_key_path("/home/me/.ssh/id_ed25519"));
        assert!(is_key_path("~/.ssh/id_rsa"));
        assert!(is_key_path("C:\\Users\\me\\key.pem"));
        assert!(!is_key_path("id_ed25519"));
    }

    #[test]
    fn other_documents_are_refused() {
        assert!(parse(b"{\"format\":\"blanco-connections\"}").is_err());
        assert!(parse(b"not json").is_err());
        assert!(
            parse(b"[]")
                .expect("an empty export parses")
                .connections
                .is_empty()
        );
    }
}
