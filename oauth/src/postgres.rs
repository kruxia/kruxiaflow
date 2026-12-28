// oauth/src/postgres.rs
//! PostgreSQL-backed authentication service with RSA256 JWT signing

use crate::api_keys::{ApiKey, authenticate_api_key, is_api_key};
use crate::{
    AuthConfig, AuthError, AuthResponse, AuthResult, AuthenticationService, Claims, JwtKey,
    RegisterUserRequest, RegisterUserResponse,
};
use async_trait::async_trait;
use bcrypt::{DEFAULT_COST, hash, verify};
use chrono::{Duration, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

/// Hash a refresh token for storage using SHA-256
///
/// Refresh tokens are already high-entropy (UUIDv7 = 128 bits), so we use
/// a fast deterministic hash (SHA-256) instead of bcrypt for efficient indexed lookups.
///
/// This is safe because:
/// - Refresh tokens have cryptographic randomness (UUIDv7)
/// - We check expiration and revocation server-side
/// - Tokens transmitted over HTTPS only
/// - SHA-256 enables O(1) indexed lookup vs O(n) bcrypt verification
///
/// Public for testing purposes.
pub fn hash_refresh_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Verify a secret against a bcrypt hash on the blocking thread pool
///
/// bcrypt is deliberately slow (~0.25s at cost 12 on a laptop, ~3.5s on a
/// Raspberry Pi Zero). Running it inline would stall an async runtime worker
/// thread - on a single-core host, the whole server.
async fn bcrypt_verify(secret: &str, hash: &str) -> AuthResult<bool> {
    let (secret, hash) = (secret.to_owned(), hash.to_owned());
    tokio::task::spawn_blocking(move || verify(secret, &hash))
        .await
        .map_err(|e| AuthError::InternalError(e.to_string()))?
        .map_err(|e| AuthError::InternalError(e.to_string()))
}

/// Hash a secret with bcrypt on the blocking thread pool (see `bcrypt_verify`)
async fn bcrypt_hash(secret: &str) -> AuthResult<String> {
    let secret = secret.to_owned();
    tokio::task::spawn_blocking(move || hash(secret, DEFAULT_COST))
        .await
        .map_err(|e| AuthError::InternalError(e.to_string()))?
        .map_err(|e| AuthError::InternalError(format!("Failed to hash password: {}", e)))
}

/// PostgreSQL-backed authentication service
///
/// Uses RSA256 for JWT signing with keys cached in memory for fast validation.
pub struct PostgresAuthService {
    pool: PgPool,
    encoding_key: Arc<EncodingKey>,
    decoding_key: Arc<DecodingKey>,
    config: AuthConfig,
}

impl PostgresAuthService {
    /// Create new PostgresAuthService
    ///
    /// RSA keys are loaded from config and cached in memory for fast token
    /// validation (<1ms per request).
    ///
    /// Tokens are verified with `rsa_public_key_pem` or, when the config has
    /// none, with the public half of the private key. The pair is tried once
    /// before the service is returned: with a public key that is not the
    /// private key's, every token would be issued and then refused (#63).
    pub fn new(pool: PgPool, config: AuthConfig) -> Result<Self, AuthError> {
        // Parse RSA private key for signing
        let encoding_key = EncodingKey::from_rsa_pem(config.rsa_private_key_pem.as_bytes())
            .map_err(|e| {
                AuthError::InternalError(format!("Failed to parse RSA private key: {}", e))
            })?;

        // The key tokens are verified with
        let decoding_key = match config.rsa_public_key_pem.as_deref() {
            Some(public_key_pem) => {
                DecodingKey::from_rsa_pem(public_key_pem.as_bytes()).map_err(|e| {
                    AuthError::InternalError(format!("Failed to parse RSA public key: {}", e))
                })?
            }
            None => public_half(&config.rsa_private_key_pem)?,
        };

        let service = Self {
            pool,
            encoding_key: Arc::new(encoding_key),
            decoding_key: Arc::new(decoding_key),
            config,
        };
        service.check_key_pair()?;
        Ok(service)
    }

    /// Sign a token and verify it, so that keys which cannot do both are
    /// refused when the service starts and not at the first request.
    fn check_key_pair(&self) -> Result<(), AuthError> {
        let now = Utc::now().timestamp();
        let token = self
            .sign_jwt(Claims {
                sub: "key-pair-check".to_string(),
                jti: Uuid::now_v7().to_string(),
                iss: self.config.jwt_issuer.clone(),
                aud: self.config.jwt_audience.clone(),
                exp: now + 60,
                iat: now,
            })
            .map_err(|e| {
                AuthError::InternalError(format!("The RSA private key cannot sign a token: {}", e))
            })?;

        self.verify_jwt(&token).map(|_| ()).map_err(|_| {
            AuthError::InternalError(
                "The RSA public key does not verify what the RSA private key signs: they are \
                 not a pair, and every token issued would be refused. Give the private key's \
                 own public key (KRUXIAFLOW_OAUTH_RSA_PUBLIC_KEY_PEM; \
                 `openssl rsa -in private.pem -pubout`), or give none: it is then taken from \
                 the private key."
                    .to_string(),
            )
        })
    }

    /// Sign JWT with RSA256
    ///
    /// Public for testing purposes. In production, use authenticate_* methods instead.
    pub fn sign_jwt(&self, claims: Claims) -> AuthResult<String> {
        let header = Header::new(Algorithm::RS256);

        encode(&header, &claims, &self.encoding_key).map_err(|e| AuthError::JwtError(e.to_string()))
    }

    /// Verify JWT signature and return claims
    ///
    /// Public for testing purposes. In production, use validate_token instead.
    pub fn verify_jwt(&self, token: &str) -> AuthResult<Claims> {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.config.jwt_issuer]);
        validation.set_audience(&[&self.config.jwt_audience]);

        decode::<Claims>(token, &self.decoding_key, &validation)
            .map(|data| data.claims)
            .map_err(|e| match e.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => AuthError::ExpiredToken,
                _ => AuthError::InvalidToken(e.to_string()),
            })
    }

    /// The claims of a request made with an API key
    ///
    /// The subject is `api-key:<name>`, which is not an OAuth client's or a
    /// user's id: a key cannot do what is reserved to clients, such as
    /// creating users. `exp` is the key's expiry or, for a key without one,
    /// a token's lifetime from now. Nothing holds these claims past the
    /// request: the key is looked up again on the next one.
    fn api_key_claims(&self, key: &ApiKey) -> Claims {
        let now = Utc::now();
        let exp = key
            .expires_at
            .unwrap_or_else(|| now + Duration::seconds(self.config.token_ttl as i64));
        Claims {
            sub: key.subject(),
            jti: key.id.to_string(),
            iss: self.config.jwt_issuer.clone(),
            aud: self.config.jwt_audience.clone(),
            exp: exp.timestamp(),
            iat: key.created_at.timestamp(),
        }
    }
}

/// The key that verifies what `private_key_pem` signs: its public half.
///
/// `DecodingKey::from_rsa_pem` takes a private key's PEM without an error
/// and then verifies nothing with it, so the public key is worked out here.
/// Both forms a private key is written in are read: PKCS#8
/// (`BEGIN PRIVATE KEY`, what `openssl genpkey` and OpenSSL 3's `genrsa`
/// write) and PKCS#1 (`BEGIN RSA PRIVATE KEY`).
fn public_half(private_key_pem: &str) -> Result<DecodingKey, AuthError> {
    let refused = |why: String| {
        AuthError::InternalError(format!(
            "Failed to take the public key from the RSA private key: {}. Give the public \
             key as well (KRUXIAFLOW_OAUTH_RSA_PUBLIC_KEY_PEM).",
            why
        ))
    };

    let pem = pem::parse(private_key_pem).map_err(|e| refused(e.to_string()))?;
    let key_pair = match pem.tag() {
        "PRIVATE KEY" => ring::rsa::KeyPair::from_pkcs8(pem.contents()),
        "RSA PRIVATE KEY" => ring::rsa::KeyPair::from_der(pem.contents()),
        other => return Err(refused(format!("it is a `{}`, not a private key", other))),
    }
    .map_err(|e| refused(e.to_string()))?;

    // The public key as a DER `RSAPublicKey`, which is what `from_rsa_der` reads
    Ok(DecodingKey::from_rsa_der(key_pair.public().as_ref()))
}

#[async_trait]
impl AuthenticationService for PostgresAuthService {
    async fn authenticate_client(
        &self,
        client_id: &str,
        client_secret: &str,
    ) -> AuthResult<AuthResponse> {
        // Lookup client in database
        let client = sqlx::query!(
            r#"
            SELECT id, client_id, client_secret_hash, name, scopes, is_active
            FROM oauth_clients
            WHERE client_id = $1 AND is_active = true
            "#,
            client_id
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(AuthError::InvalidCredentials)?;

        // Verify client secret (bcrypt)
        if !bcrypt_verify(client_secret, &client.client_secret_hash).await? {
            return Err(AuthError::InvalidCredentials);
        }

        // Generate JWT with standard claims only
        // The `sub` (subject) uniquely identifies the client
        // The `jti` (JWT ID) ensures each token is unique
        let now = Utc::now();
        let claims = Claims {
            sub: client.id.to_string(),      // Uniquely identifies this client
            jti: Uuid::now_v7().to_string(), // Unique token ID
            iss: self.config.jwt_issuer.clone(),
            aud: self.config.jwt_audience.clone(),
            exp: (now + Duration::seconds(self.config.token_ttl as i64)).timestamp(),
            iat: now.timestamp(),
        };

        let access_token = self.sign_jwt(claims)?;

        Ok(AuthResponse {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: self.config.token_ttl,
            refresh_token: None, // Client credentials don't get refresh tokens
        })
    }

    async fn authenticate_password(
        &self,
        username: &str,
        password: &str,
    ) -> AuthResult<AuthResponse> {
        // Lookup user in database
        let user = sqlx::query!(
            r#"
            SELECT id, username, email, password_hash, is_active
            FROM oauth_users
            WHERE username = $1 AND is_active = true
            "#,
            username
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(AuthError::InvalidCredentials)?;

        // Verify password (bcrypt)
        if !bcrypt_verify(password, &user.password_hash).await? {
            return Err(AuthError::InvalidCredentials);
        }

        // Generate JWT with standard claims only
        // The `sub` (subject) uniquely identifies the user
        // The `jti` (JWT ID) ensures each token is unique
        let now = Utc::now();
        let claims = Claims {
            sub: user.id.to_string(),        // Uniquely identifies this user
            jti: Uuid::now_v7().to_string(), // Unique token ID
            iss: self.config.jwt_issuer.clone(),
            aud: self.config.jwt_audience.clone(),
            exp: (now + Duration::seconds(self.config.token_ttl as i64)).timestamp(),
            iat: now.timestamp(),
        };

        let access_token = self.sign_jwt(claims)?;

        // Generate refresh token (high-entropy UUIDv7)
        let refresh_token = Uuid::now_v7().to_string();
        let refresh_token_hash = hash_refresh_token(&refresh_token);

        sqlx::query!(
            r#"
            INSERT INTO oauth_refresh_tokens (token_hash, user_id, expires_at)
            VALUES ($1, $2, $3)
            "#,
            refresh_token_hash,
            user.id,
            Utc::now() + Duration::days(30)
        )
        .execute(&self.pool)
        .await?;

        Ok(AuthResponse {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: self.config.token_ttl,
            refresh_token: Some(refresh_token),
        })
    }

    async fn refresh_token(&self, refresh_token: &str) -> AuthResult<AuthResponse> {
        // Hash the provided token for lookup (SHA-256 is deterministic and fast)
        let token_hash = hash_refresh_token(refresh_token);

        // Direct indexed lookup by token hash (O(1) instead of O(n))
        let token_record = sqlx::query!(
            r#"
            SELECT id, token_hash, user_id, expires_at, revoked_at
            FROM oauth_refresh_tokens
            WHERE token_hash = $1
            "#,
            token_hash
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(AuthError::InvalidToken("Invalid refresh token".to_string()))?;

        // Check if expired or revoked
        if token_record.revoked_at.is_some() {
            return Err(AuthError::RevokedToken);
        }
        if token_record.expires_at < Utc::now() {
            return Err(AuthError::ExpiredToken);
        }

        // Get user
        let user = sqlx::query!(
            r#"
            SELECT id, username, email, is_active
            FROM oauth_users
            WHERE id = $1 AND is_active = true
            "#,
            token_record.user_id
        )
        .fetch_one(&self.pool)
        .await?;

        // Generate new access token with standard claims only
        // The `jti` (JWT ID) ensures each token is unique
        let now = Utc::now();
        let claims = Claims {
            sub: user.id.to_string(),        // Uniquely identifies this user
            jti: Uuid::now_v7().to_string(), // Unique token ID
            iss: self.config.jwt_issuer.clone(),
            aud: self.config.jwt_audience.clone(),
            exp: (now + Duration::seconds(self.config.token_ttl as i64)).timestamp(),
            iat: now.timestamp(),
        };

        let access_token = self.sign_jwt(claims)?;

        // MVP: Strict refresh token rotation (immediate revocation)
        // Generate new refresh token (high-entropy UUIDv7)
        let new_refresh_token = Uuid::now_v7().to_string();
        let new_refresh_token_hash = hash_refresh_token(&new_refresh_token);

        // Transaction: revoke old token + insert new token atomically
        // This prevents race conditions and ensures security
        let mut tx = self.pool.begin().await?;

        // Revoke old refresh token immediately
        sqlx::query!(
            r#"
            UPDATE oauth_refresh_tokens
            SET revoked_at = NOW()
            WHERE id = $1
            "#,
            token_record.id
        )
        .execute(&mut *tx)
        .await?;

        // Insert new refresh token
        sqlx::query!(
            r#"
            INSERT INTO oauth_refresh_tokens (token_hash, user_id, expires_at)
            VALUES ($1, $2, $3)
            "#,
            new_refresh_token_hash,
            user.id,
            Utc::now() + Duration::days(30)
        )
        .execute(&mut *tx)
        .await?;

        // Commit transaction
        tx.commit().await?;

        // Return new access token and NEW refresh token
        // Client MUST store the new refresh token and discard the old one
        Ok(AuthResponse {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: self.config.token_ttl,
            refresh_token: Some(new_refresh_token), // New token - RFC 6749 Section 6
        })
    }

    async fn validate_token(&self, token: &str) -> AuthResult<Claims> {
        if is_api_key(token) {
            let key = authenticate_api_key(&self.pool, token).await?;
            return Ok(self.api_key_claims(&key));
        }
        self.verify_jwt(token)
    }

    async fn is_active_client(&self, subject: &str) -> AuthResult<bool> {
        // Client tokens carry oauth_clients.id as their subject
        let Ok(id) = Uuid::parse_str(subject) else {
            return Ok(false);
        };
        let is_client = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM oauth_clients WHERE id = $1 AND is_active)",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        Ok(is_client)
    }

    async fn register_user(
        &self,
        request: RegisterUserRequest,
    ) -> AuthResult<RegisterUserResponse> {
        let password_hash = bcrypt_hash(&request.password).await?;

        let row = sqlx::query!(
            r#"
            INSERT INTO oauth_users (username, email, password_hash)
            VALUES ($1, $2, $3)
            ON CONFLICT (username) DO UPDATE SET updated_at = NOW()
            RETURNING id, username, email, is_active, created_at
            "#,
            request.username,
            request.email,
            password_hash,
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(RegisterUserResponse {
            id: row.id,
            username: row.username,
            email: row.email,
            is_active: row.is_active,
            created_at: row.created_at,
        })
    }

    async fn get_signing_keys(&self) -> AuthResult<Vec<JwtKey>> {
        // For RSA256, we expose public key for external verification
        // This would be used for JWKS endpoint in production
        // For MVP, we return empty vec
        Ok(vec![])
    }
}

// Unit tests are in oauth/tests/unit_tests.rs
// Integration tests are in oauth/tests/integration_tests.rs
