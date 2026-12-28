// oauth/src/api_keys.rs
//! API keys: long-lived credentials for clients that send one fixed header
//!
//! An access token lasts as long as `AuthConfig::token_ttl` and is renewed by
//! its holder. A client that is configured once with an `Authorization`
//! header (an MCP client, a script) cannot renew anything. An API key is the
//! credential for that client: it is sent as the Bearer value, accepted
//! wherever an access token is, and works until it is revoked or expires.
//!
//! Only the SHA-256 of a key is stored. A key has 256 bits of randomness, so
//! a fast hash is safe and gives an indexed lookup, as for refresh tokens.
//! The key is checked against the database on every request, so a
//! revocation takes effect at the next request on every server.

use crate::{AuthError, AuthResult};
use chrono::{DateTime, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

/// What every API key starts with, and no access token does (a JWT starts
/// with `eyJ`). It is how a Bearer value is told to be a key.
pub const API_KEY_PREFIX: &str = "kfk_";

/// Longest name a key can have
pub const API_KEY_NAME_MAX_LEN: usize = 64;

/// The name constraint, as the migration declares it
const NAME_IN_USE_INDEX: &str = "idx_oauth_api_keys_name_in_use";

/// An API key as it is stored: everything but the key
#[derive(Debug, Clone)]
pub struct ApiKey {
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// Whether a key is accepted, and if not, why
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKeyStatus {
    Active,
    Expired,
    Revoked,
}

impl ApiKeyStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApiKeyStatus::Active => "active",
            ApiKeyStatus::Expired => "expired",
            ApiKeyStatus::Revoked => "revoked",
        }
    }
}

impl ApiKey {
    /// The key's status at `now`. A revoked key is revoked, whatever its expiry.
    pub fn status_at(&self, now: DateTime<Utc>) -> ApiKeyStatus {
        if self.revoked_at.is_some() {
            ApiKeyStatus::Revoked
        } else if self.expires_at.is_some_and(|at| at <= now) {
            ApiKeyStatus::Expired
        } else {
            ApiKeyStatus::Active
        }
    }

    /// The subject a request made with this key has (`Claims::sub`): what
    /// logs and audit fields such as a schedule's `created_by` record.
    pub fn subject(&self) -> String {
        format!("api-key:{}", self.name)
    }
}

/// Whether a Bearer value is an API key (as opposed to an access token)
pub fn is_api_key(bearer: &str) -> bool {
    bearer.starts_with(API_KEY_PREFIX)
}

/// The stored form of a key: its SHA-256, in hex
pub fn hash_api_key(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// A new key: the prefix and 256 random bits in hex
fn generate_api_key() -> AuthResult<String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| AuthError::InternalError("No random bytes for an API key".to_string()))?;

    let mut key = String::with_capacity(API_KEY_PREFIX.len() + bytes.len() * 2);
    key.push_str(API_KEY_PREFIX);
    for byte in bytes {
        key.push_str(&format!("{byte:02x}"));
    }
    Ok(key)
}

/// Check a key's name: 1 to 64 of ASCII letters, digits, `-`, `_` and `.`
///
/// The name is part of the subject that logs and audit fields record, so it
/// is kept to characters that read the same everywhere.
pub fn validate_api_key_name(name: &str) -> AuthResult<()> {
    if name.is_empty() {
        return Err(AuthError::InvalidApiKeyName(
            "it must not be empty".to_string(),
        ));
    }
    if name.len() > API_KEY_NAME_MAX_LEN {
        return Err(AuthError::InvalidApiKeyName(format!(
            "it is {} characters, and the most is {}",
            name.len(),
            API_KEY_NAME_MAX_LEN
        )));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        return Err(AuthError::InvalidApiKeyName(format!(
            "'{bad}' is not allowed (letters, digits, '-', '_' and '.' are)"
        )));
    }
    Ok(())
}

/// Create a key named `name` and return it with its record
///
/// This is the only time the key exists outside its holder: what is stored
/// is its hash. `expires_at` is when the key stops being accepted; `None`
/// is a key that works until it is revoked.
///
/// Fails with `ApiKeyNameInUse` when a key of that name has not been revoked.
pub async fn create_api_key(
    pool: &PgPool,
    name: &str,
    expires_at: Option<DateTime<Utc>>,
) -> AuthResult<(ApiKey, String)> {
    validate_api_key_name(name)?;

    let key = generate_api_key()?;
    let record = sqlx::query_as!(
        ApiKey,
        r#"
        INSERT INTO oauth_api_keys (name, key_hash, expires_at)
        VALUES ($1, $2, $3)
        RETURNING id, name, created_at, expires_at, revoked_at
        "#,
        name,
        hash_api_key(&key),
        expires_at
    )
    .fetch_one(pool)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.constraint() == Some(NAME_IN_USE_INDEX) => {
            AuthError::ApiKeyNameInUse(name.to_string())
        }
        _ => AuthError::DatabaseError(e),
    })?;

    Ok((record, key))
}

/// Every key, newest first: those in use, expired and revoked
pub async fn list_api_keys(pool: &PgPool) -> AuthResult<Vec<ApiKey>> {
    let keys = sqlx::query_as!(
        ApiKey,
        r#"
        SELECT id, name, created_at, expires_at, revoked_at
        FROM oauth_api_keys
        ORDER BY created_at DESC, id DESC
        "#
    )
    .fetch_all(pool)
    .await?;

    Ok(keys)
}

/// Revoke the key in use under `name`
///
/// Returns false when there is none: no such key, or it is revoked already.
/// The key is refused from the next request on.
pub async fn revoke_api_key(pool: &PgPool, name: &str) -> AuthResult<bool> {
    let revoked = sqlx::query!(
        r#"
        UPDATE oauth_api_keys
        SET revoked_at = NOW()
        WHERE name = $1 AND revoked_at IS NULL
        "#,
        name
    )
    .execute(pool)
    .await?
    .rows_affected();

    Ok(revoked > 0)
}

/// Look a presented key up and return its record if it is accepted
///
/// An unknown key is `InvalidToken`, a revoked one `RevokedToken`, an
/// expired one `ExpiredToken`.
pub async fn authenticate_api_key(pool: &PgPool, key: &str) -> AuthResult<ApiKey> {
    let record = sqlx::query_as!(
        ApiKey,
        r#"
        SELECT id, name, created_at, expires_at, revoked_at
        FROM oauth_api_keys
        WHERE key_hash = $1
        "#,
        hash_api_key(key)
    )
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AuthError::InvalidToken("Unknown API key".to_string()))?;

    match record.status_at(Utc::now()) {
        ApiKeyStatus::Active => Ok(record),
        ApiKeyStatus::Revoked => Err(AuthError::RevokedToken),
        ApiKeyStatus::Expired => Err(AuthError::ExpiredToken),
    }
}
