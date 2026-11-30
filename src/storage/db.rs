//! `DATABASE_URL` parsing and pool construction.
//!
//! The accepted syntax matches the TypeScript bot exactly: unsupported or duplicate query
//! options are rejected instead of being silently ignored.

use std::fmt;
use std::time::Duration;

use percent_encoding::percent_decode_str;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlSslMode};
use url::Url;

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SslAccept {
    /// Verify the certificate chain and hostname.
    Strict,
    /// Encrypt without verifying the certificate.
    AcceptInvalidCerts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseUrl {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub database: String,
    pub ssl: Option<SslAccept>,
    pub connection_limit: Option<u32>,
    pub connect_timeout: Option<Duration>,
    pub pool_timeout: Option<Duration>,
    /// Accepted for compatibility. sqlx has no per-socket timeout, so it is validated and ignored.
    pub socket_timeout: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DatabaseUrlError;

impl fmt::Display for DatabaseUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "Missing or invalid DATABASE_URL; unsupported or duplicate URL options must be removed or mapped explicitly",
        )
    }
}

impl std::error::Error for DatabaseUrlError {}

fn number(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|value| *value <= MAX_SAFE_INTEGER)
}

/// Strict percent-decoding: malformed escapes are rejected like `decodeURIComponent` does.
fn decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let escape = bytes.get(index + 1..index + 3)?;
            if !escape.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            index += 3;
            continue;
        }
        index += 1;
    }
    percent_decode_str(value)
        .decode_utf8()
        .ok()
        .map(|value| value.into_owned())
}

pub fn parse_database_url(value: &str) -> Result<DatabaseUrl, DatabaseUrlError> {
    parse(value).ok_or(DatabaseUrlError)
}

fn parse(value: &str) -> Option<DatabaseUrl> {
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return None;
    }
    let url = Url::parse(value).ok()?;
    // an empty fragment (`db#`) is accepted; a real fragment is not.
    if url.scheme() != "mysql" || url.fragment().is_some_and(|fragment| !fragment.is_empty()) {
        return None;
    }
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if host.is_empty() {
        return None;
    }
    let username = decode(url.username())?;
    if username.is_empty() {
        return None;
    }
    let database = decode(url.path().strip_prefix('/')?)?;
    if database.is_empty() {
        return None;
    }
    let port = match url.port() {
        None => 3306,
        Some(0) => return None,
        Some(port) => port,
    };

    let mut spec = DatabaseUrl {
        host,
        port,
        username,
        password: decode(url.password().unwrap_or(""))?,
        database,
        ssl: None,
        connection_limit: None,
        connect_timeout: None,
        pool_timeout: None,
        socket_timeout: None,
    };

    let mut seen = std::collections::HashSet::new();
    for (name, value) in url.query_pairs() {
        if !seen.insert(name.to_string()) {
            return None;
        }
        match name.as_ref() {
            "sslaccept" => {
                spec.ssl = Some(match value.as_ref() {
                    "strict" => SslAccept::Strict,
                    "accept_invalid_certs" => SslAccept::AcceptInvalidCerts,
                    _ => return None,
                });
            }
            "connection_limit" => {
                let limit = number(&value)?;
                if limit == 0 {
                    return None;
                }
                spec.connection_limit = Some(u32::try_from(limit).ok()?);
            }
            "connect_timeout" => {
                let seconds = number(&value)?;
                if seconds == 0 {
                    return None;
                }
                spec.connect_timeout = Some(Duration::from_secs(seconds));
            }
            "pool_timeout" => {
                let seconds = number(&value)?;
                if seconds == 0 {
                    return None;
                }
                spec.pool_timeout = Some(Duration::from_secs(seconds));
            }
            "socket_timeout" => {
                spec.socket_timeout = Some(Duration::from_secs(number(&value)?));
            }
            _ => return None,
        }
    }

    Some(spec)
}

pub async fn connect(spec: &DatabaseUrl) -> Result<MySqlPool, sqlx::Error> {
    let ssl_mode = match spec.ssl {
        None => MySqlSslMode::Disabled,
        Some(SslAccept::Strict) => MySqlSslMode::VerifyIdentity,
        Some(SslAccept::AcceptInvalidCerts) => MySqlSslMode::Required,
    };
    let options = MySqlConnectOptions::new()
        .host(&spec.host)
        .port(spec.port)
        .username(&spec.username)
        .password(&spec.password)
        .database(&spec.database)
        .ssl_mode(ssl_mode);

    // shortcut: sqlx exposes neither a TCP-connect timeout nor a per-socket read timeout.
    // connect_timeout and socket_timeout are validated for compatibility but only bound the
    // driver's own behaviour; acquire_timeout keeps the pool default the mariadb driver uses.
    let acquire = spec.pool_timeout.unwrap_or(Duration::from_secs(10));

    MySqlPoolOptions::new()
        .max_connections(spec.connection_limit.unwrap_or(10))
        .acquire_timeout(acquire)
        .connect_with(options)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(value: &str) -> DatabaseUrl {
        parse_database_url(value).expect("expected a valid database url")
    }

    #[test]
    fn accepts_an_empty_fragment_and_percent_escapes() {
        assert!(parse_database_url("mysql://u:p@h/db#").is_ok());
        let spec = valid("mysql://u:p%25@h/db");
        assert_eq!(spec.password, "p%");
    }

    #[test]
    fn parses_the_documented_shape() {
        let spec = valid("mysql://user:p%40ss@db.example:3307/bot");
        assert_eq!(spec.host, "db.example");
        assert_eq!(spec.port, 3307);
        assert_eq!(spec.username, "user");
        assert_eq!(spec.password, "p@ss");
        assert_eq!(spec.database, "bot");
        assert_eq!(spec.ssl, None);
        assert_eq!(valid("mysql://u:p@h/db").port, 3306);
    }

    #[test]
    fn maps_supported_options() {
        let spec = valid(
            "mysql://u:p@h/db?sslaccept=accept_invalid_certs&connection_limit=4&connect_timeout=10&pool_timeout=20&socket_timeout=0",
        );
        assert_eq!(spec.ssl, Some(SslAccept::AcceptInvalidCerts));
        assert_eq!(spec.connection_limit, Some(4));
        assert_eq!(spec.connect_timeout, Some(Duration::from_secs(10)));
        assert_eq!(spec.pool_timeout, Some(Duration::from_secs(20)));
        assert_eq!(spec.socket_timeout, Some(Duration::ZERO));
    }

    #[test]
    fn rejects_what_the_typescript_layer_rejects() {
        for value in [
            "",
            "mysql://u:p@h/db ",
            "postgres://u:p@h/db",
            "mysql://h/db",
            "mysql://u:p@h/",
            "mysql://u:p@h/db#fragment",
            "mysql://u:p@h:0/db",
            "mysql://u:p@h/db?sslaccept=nope",
            "mysql://u:p@h/db?connection_limit=0",
            "mysql://u:p@h/db?connect_timeout=abc",
            "mysql://u:p@h/db?unknown=1",
            "mysql://u:p@h/db?connection_limit=1&connection_limit=2",
            "mysql://u:p%zz@h/db",
            "mysql://u:p%@h/db",
            "mysql://u:p@h/db#fragment",
        ] {
            assert!(parse_database_url(value).is_err(), "accepted {value:?}");
        }
    }
}
