//! Crate-wide error type.
//!
//! [`Error`] implements `axum::response::IntoResponse`, emitting
//! Mastodon-style `{"error": "..."}` JSON bodies. Client-facing
//! variants carry their real message; infrastructure variants return a
//! generic 500 so internals never leak (the cause is logged instead).

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use thiserror::Error;
use utoipa::ToSchema;

#[derive(Debug, Error)]
pub enum Error {
    // figment::Error is ~200 bytes; boxing keeps `Result` small
    // (clippy::result_large_err).
    #[error("configuration error: {0}")]
    Config(#[from] Box<figment::Error>),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),

    #[error("redis error: {0}")]
    Redis(#[from] redis::RedisError),

    #[error("redis pool error: {0}")]
    RedisPool(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0} not found")]
    NotFound(String),

    #[error("unauthorized")]
    Unauthorized,

    /// Reason is client-facing: users are entitled to know *why* a
    /// request was refused (scope, approval, unverified email, ...).
    #[error("{0}")]
    Forbidden(&'static str),

    #[error("bad request: {0}")]
    BadRequest(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("rate limited: {0}")]
    RateLimited(String),

    #[error("upstream error: {0}")]
    Upstream(String),

    #[error("internal error: {0}")]
    Internal(String),

    #[error("federation error: {0}")]
    Federation(#[from] pubby_sdk::ActivityPubError),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<figment::Error> for Error {
    fn from(error: figment::Error) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<bb8::RunError<redis::RedisError>> for Error {
    fn from(error: bb8::RunError<redis::RedisError>) -> Self {
        match error {
            bb8::RunError::User(e) => Self::Redis(e),
            bb8::RunError::TimedOut => {
                Self::RedisPool("timed out acquiring connection".to_string())
            }
        }
    }
}

impl Error {
    /// HTTP status code this error maps to once it crosses the API boundary.
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            // Mastodon reports validation failures as 422.
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            // Pool saturation is transient — 503 invites a retry.
            Self::RedisPool(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
            Self::Config(_)
            | Self::Database(_)
            | Self::Migration(_)
            | Self::Redis(_)
            | Self::Io(_)
            | Self::Internal(_)
            | Self::Federation(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Message safe to send to clients: real message for client-facing
    /// variants, generic text for infrastructure failures. The CLI
    /// reuses it for its `--json` error envelope.
    pub fn public_message(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::NotFound(_)
            | Self::Unauthorized
            | Self::Forbidden(_)
            | Self::BadRequest(_)
            | Self::Validation(_)
            | Self::Conflict(_)
            | Self::RateLimited(_)
            | Self::Upstream(_) => self.to_string().into(),
            _ => "Internal server error".into(),
        }
    }

    /// Machine-readable error kind for the eventual JSON error body.
    pub fn error_kind(&self) -> &'static str {
        match self {
            Self::Config(_) => "config",
            Self::Database(_) => "database",
            Self::Migration(_) => "migration",
            Self::Redis(_) => "redis",
            Self::RedisPool(_) => "redis_pool",
            Self::Io(_) => "io",
            Self::NotFound(_) => "not_found",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden(_) => "forbidden",
            Self::BadRequest(_) => "bad_request",
            Self::Validation(_) => "validation",
            Self::Conflict(_) => "conflict",
            Self::RateLimited(_) => "rate_limited",
            Self::Upstream(_) => "upstream",
            Self::Internal(_) => "internal",
            Self::Federation(_) => "federation",
        }
    }
}

/// Mastodon-compatible JSON error body: `{"error": "<message>"}`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody {
    /// Human-readable error description.
    pub error: String,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = self.status_code();
        if status.is_server_error() {
            tracing::error!(error = %self, kind = self.error_kind(), "request failed");
        }
        (
            status,
            Json(ErrorBody {
                error: self.public_message().into_owned(),
            }),
        )
            .into_response()
    }
}

/// Render a `figment` configuration error for an operator without
/// echoing configuration values.
///
/// figment's own `Display` is not safe to print: `InvalidType` and
/// `InvalidValue` kinds quote the offending value, and TOML parse
/// errors quote the offending source line — both can hold secrets.
/// This renderer keeps the parts that make startup failures
/// diagnosable: the line and column of a TOML parse error, the
/// dotted key path of a deserialization error, the error description
/// and the source file.
pub fn sanitize_config_error(error: &figment::Error) -> String {
    error
        .clone()
        .into_iter()
        .map(|err| sanitize_one(&err))
        .collect::<Vec<_>>()
        .join("; ")
}

fn sanitize_one(err: &figment::Error) -> String {
    use figment::error::Kind;
    let mut out = match &err.kind {
        Kind::Message(message) => sanitize_message(message),
        Kind::InvalidType(_, expected) => format!("invalid type, expected {expected}"),
        Kind::InvalidValue(_, expected) => format!("invalid value, expected {expected}"),
        Kind::InvalidLength(n, expected) => format!("invalid length {n}, expected {expected}"),
        // The offending variant is a configuration value — name only
        // the key it was set on, never the value.
        Kind::UnknownVariant(_, _) => "unknown value".to_string(),
        Kind::UnknownField(field, _) => format!("unknown key `{field}`"),
        Kind::MissingField(field) => format!("missing key `{field}`"),
        Kind::DuplicateField(field) => format!("duplicate key `{field}`"),
        Kind::ISizeOutOfRange(n) => format!("signed integer {n} out of range"),
        Kind::USizeOutOfRange(n) => format!("unsigned integer {n} out of range"),
        Kind::Unsupported(_) => "unsupported type".to_string(),
        Kind::UnsupportedKey(_, expected) => format!("unsupported key type, need {expected}"),
    };
    if !err.path.is_empty() {
        out.push_str(&format!(" for key `{}`", err.path.join(".")));
    }
    if let Some(path) = err
        .metadata
        .as_ref()
        .and_then(|m| m.source.as_ref())
        .and_then(|s| s.file_path())
    {
        out.push_str(&format!(" in {}", path.display()));
    }
    out
}

/// TOML parse errors look like:
///
/// ```text
/// TOML parse error at line 2, column 1
///   |
/// 2 | port = 2
///   | ^
/// duplicate key `port` in document root
/// ```
///
/// Keep the header's line and column plus the trailing description
/// lines, and drop the middle source snippet — it echoes the file
/// content verbatim, secrets included. Other message kinds come from
/// providers and may quote arbitrary input, so they reduce to a
/// generic phrase.
fn sanitize_message(message: &str) -> String {
    let Some(header) = message.lines().next() else {
        return "invalid configuration".to_string();
    };
    if !header.starts_with("TOML parse error") {
        return "invalid configuration".to_string();
    }
    let position = parse_position(header)
        .map(|(line, column)| format!(" at line {line}, column {column}"))
        .unwrap_or_default();
    // Snippet lines are `  |`, `  | ^` or `42 | <source>`; everything
    // else after the header is the error description.
    let description: Vec<&str> = message
        .lines()
        .skip(1)
        .filter(|line| !is_snippet_line(line))
        .collect();
    if description.is_empty() {
        return format!("TOML parse error{position}");
    }
    format!("TOML parse error{position}: {}", description.join("; "))
}

fn is_snippet_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with('|') {
        return true;
    }
    match trimmed.split_once('|') {
        Some((number, _)) => {
            !number.is_empty() && number.trim().chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

/// Extract `(line, column)` from a `TOML parse error at line L, column C`
/// header. Returns `None` when either number is absent or malformed.
fn parse_position(header: &str) -> Option<(usize, usize)> {
    let parse_after = |marker: &str| -> Option<usize> {
        let start = header.find(marker)? + marker.len();
        let digits: String = header[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().ok()
    };
    Some((parse_after("line ")?, parse_after("column ")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment::providers::{Format, Toml};
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Mini {
        port: u16,
    }

    fn extract_error(toml: &str) -> figment::Error {
        figment::Figment::new()
            .merge(Toml::string(toml))
            .extract::<Mini>()
            .map(|mini| mini.port)
            .unwrap_err()
    }

    #[test]
    fn duplicate_key_keeps_position_and_key_without_source_lines() {
        let err = extract_error("port = 1\nport = 2\n");
        let rendered = sanitize_config_error(&err);
        assert!(
            rendered.contains("at line 2, column 1"),
            "position missing: {rendered}"
        );
        assert!(
            rendered.contains("duplicate key `port`"),
            "description missing: {rendered}"
        );
        assert!(
            !rendered.contains("port = 2"),
            "source snippet leaked: {rendered}"
        );
    }

    #[test]
    fn wrong_type_keeps_key_but_not_value() {
        let err = extract_error("port = \"hunter2\"\n");
        let rendered = sanitize_config_error(&err);
        assert!(rendered.contains("invalid type"), "{rendered}");
        assert!(rendered.contains("expected u16"), "{rendered}");
        assert!(rendered.contains("key `port`"), "{rendered}");
        assert!(
            !rendered.contains("hunter2"),
            "value leaked: {rendered}"
        );
    }

    #[test]
    fn out_of_range_value_is_not_echoed() {
        let err = extract_error("port = 99999\n");
        let rendered = sanitize_config_error(&err);
        assert!(rendered.contains("invalid value"), "{rendered}");
        assert!(rendered.contains("key `port`"), "{rendered}");
        assert!(
            !rendered.contains("99999"),
            "value leaked: {rendered}"
        );
    }

    #[test]
    fn syntax_error_description_survives_without_snippet() {
        let err = extract_error("port = [unclosed\n");
        let rendered = sanitize_config_error(&err);
        assert!(rendered.contains("at line 1, column 9"), "{rendered}");
        assert!(rendered.contains("invalid array"), "{rendered}");
        assert!(
            !rendered.contains("[unclosed"),
            "source snippet leaked: {rendered}"
        );
    }
}
