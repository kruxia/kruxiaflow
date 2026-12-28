// oauth/tests/api_key_tests.rs
//! API keys: creating, validating, expiring and revoking them
//!
//! These tests require a running PostgreSQL database configured via DATABASE_URL.
//! Run with: scripts/test.sh

use chrono::{Duration, Utc};
use kruxiaflow_oauth::{
    API_KEY_PREFIX, ApiKeyStatus, AuthConfig, AuthError, AuthenticationService,
    PostgresAuthService, create_api_key, hash_api_key, is_api_key, list_api_keys, revoke_api_key,
    validate_api_key_name,
};
use sqlx::PgPool;

const TOKEN_TTL: u64 = 3600;

fn auth_service(pool: PgPool) -> PostgresAuthService {
    let config = AuthConfig {
        rsa_private_key_pem: include_str!("private.pem").to_string(),
        rsa_public_key_pem: Some(include_str!("public.pem").to_string()),
        jwt_issuer: "test".to_string(),
        jwt_audience: "test-api".to_string(),
        token_ttl: TOKEN_TTL,
    };
    PostgresAuthService::new(pool, config).expect("Failed to create auth service")
}

// ============================================================================
// A key is accepted where a token is
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_a_created_key_is_accepted(pool: PgPool) {
    let service = auth_service(pool.clone());

    let (record, key) = create_api_key(&pool, "claude-code", None).await.unwrap();
    let claims = service.validate_token(&key).await.unwrap();

    assert_eq!(claims.sub, "api-key:claude-code");
    assert_eq!(claims.jti, record.id.to_string());
    assert_eq!(claims.iss, "test");
    assert_eq!(claims.aud, "test-api");
    assert_eq!(claims.iat, record.created_at.timestamp());
}

#[sqlx::test(migrations = "../migrations")]
async fn test_a_key_is_accepted_request_after_request(pool: PgPool) {
    let service = auth_service(pool.clone());
    let (_, key) = create_api_key(&pool, "script", None).await.unwrap();

    for _ in 0..3 {
        assert!(service.validate_token(&key).await.is_ok());
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn test_an_access_token_is_still_accepted_beside_keys(pool: PgPool) {
    let service = auth_service(pool.clone());
    create_api_key(&pool, "beside", None).await.unwrap();
    sqlx::query!(
        "INSERT INTO oauth_clients (client_id, client_secret_hash, name) VALUES ($1, $2, $3)",
        "beside-client",
        bcrypt::hash("secret", 4).unwrap(), // min cost: hashing strength is not under test
        "Client"
    )
    .execute(&pool)
    .await
    .unwrap();

    let token = service
        .authenticate_client("beside-client", "secret")
        .await
        .unwrap()
        .access_token;

    assert!(!is_api_key(&token));
    assert!(service.validate_token(&token).await.is_ok());
}

// ============================================================================
// What a key is, and what is stored of it
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_a_key_has_the_prefix_and_256_random_bits(pool: PgPool) {
    let (_, first) = create_api_key(&pool, "first", None).await.unwrap();
    let (_, second) = create_api_key(&pool, "second", None).await.unwrap();

    for key in [&first, &second] {
        assert!(is_api_key(key));
        let random = key.strip_prefix(API_KEY_PREFIX).unwrap();
        assert_eq!(random.len(), 64, "32 bytes in hex");
        assert!(random.chars().all(|c| c.is_ascii_hexdigit()));
    }
    assert_ne!(first, second);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_only_the_hash_of_a_key_is_stored(pool: PgPool) {
    let (record, key) = create_api_key(&pool, "hashed", None).await.unwrap();

    let stored = sqlx::query!(
        "SELECT name, key_hash FROM oauth_api_keys WHERE id = $1",
        record.id
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    assert_eq!(stored.key_hash, hash_api_key(&key));
    assert_ne!(stored.key_hash, key);
    assert!(
        !stored
            .key_hash
            .contains(key.strip_prefix(API_KEY_PREFIX).unwrap())
    );
    assert_eq!(stored.name, "hashed");
}

// ============================================================================
// Keys that are refused
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_an_unknown_key_is_refused(pool: PgPool) {
    let service = auth_service(pool.clone());
    create_api_key(&pool, "known", None).await.unwrap();

    let unknown = format!("{API_KEY_PREFIX}{}", "0".repeat(64));
    let result = service.validate_token(&unknown).await;

    assert!(
        matches!(&result, Err(AuthError::InvalidToken(why)) if why == "Unknown API key"),
        "got {result:?}"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_a_revoked_key_is_refused_from_the_next_request(pool: PgPool) {
    let service = auth_service(pool.clone());
    let (_, key) = create_api_key(&pool, "leaked", None).await.unwrap();
    assert!(service.validate_token(&key).await.is_ok());

    assert!(revoke_api_key(&pool, "leaked").await.unwrap());

    let result = service.validate_token(&key).await;
    assert!(
        matches!(result, Err(AuthError::RevokedToken)),
        "got {result:?}"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_revoking_says_whether_there_was_a_key_to_revoke(pool: PgPool) {
    create_api_key(&pool, "once", None).await.unwrap();

    assert!(revoke_api_key(&pool, "once").await.unwrap());
    assert!(
        !revoke_api_key(&pool, "once").await.unwrap(),
        "revoked already"
    );
    assert!(!revoke_api_key(&pool, "never-was").await.unwrap());
}

#[sqlx::test(migrations = "../migrations")]
async fn test_revoking_one_key_leaves_the_others(pool: PgPool) {
    let service = auth_service(pool.clone());
    let (_, kept) = create_api_key(&pool, "kept", None).await.unwrap();
    create_api_key(&pool, "dropped", None).await.unwrap();

    revoke_api_key(&pool, "dropped").await.unwrap();

    assert!(service.validate_token(&kept).await.is_ok());
}

#[sqlx::test(migrations = "../migrations")]
async fn test_an_expired_key_is_refused(pool: PgPool) {
    let service = auth_service(pool.clone());
    let (_, key) = create_api_key(&pool, "lapsed", Some(Utc::now() - Duration::seconds(1)))
        .await
        .unwrap();

    let result = service.validate_token(&key).await;

    assert!(
        matches!(result, Err(AuthError::ExpiredToken)),
        "got {result:?}"
    );
}

// ============================================================================
// Expiry
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_a_key_with_an_expiry_is_accepted_until_then(pool: PgPool) {
    let service = auth_service(pool.clone());
    let expires_at = Utc::now() + Duration::days(90);
    let (record, key) = create_api_key(&pool, "ninety-days", Some(expires_at))
        .await
        .unwrap();

    let claims = service.validate_token(&key).await.unwrap();

    assert_eq!(claims.exp, record.expires_at.unwrap().timestamp());
    assert_eq!(record.status_at(Utc::now()), ApiKeyStatus::Active);
    assert_eq!(
        record.status_at(expires_at + Duration::seconds(1)),
        ApiKeyStatus::Expired
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_a_key_without_an_expiry_has_claims_that_hold_for_a_token_lifetime(pool: PgPool) {
    let service = auth_service(pool.clone());
    let (record, key) = create_api_key(&pool, "no-expiry", None).await.unwrap();
    assert!(record.expires_at.is_none());

    let before = Utc::now().timestamp();
    let claims = service.validate_token(&key).await.unwrap();
    let after = Utc::now().timestamp();

    assert!(claims.exp >= before + TOKEN_TTL as i64);
    assert!(claims.exp <= after + TOKEN_TTL as i64);
}

// ============================================================================
// Names
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_a_name_in_use_is_refused(pool: PgPool) {
    create_api_key(&pool, "taken", None).await.unwrap();

    let result = create_api_key(&pool, "taken", None).await;

    assert!(
        matches!(&result, Err(AuthError::ApiKeyNameInUse(name)) if name == "taken"),
        "got {result:?}"
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_a_revoked_keys_name_can_be_given_to_a_new_key(pool: PgPool) {
    let service = auth_service(pool.clone());
    let (_, old) = create_api_key(&pool, "rotated", None).await.unwrap();
    revoke_api_key(&pool, "rotated").await.unwrap();

    let (_, new) = create_api_key(&pool, "rotated", None).await.unwrap();

    assert_ne!(old, new);
    assert!(service.validate_token(&new).await.is_ok());
    assert!(matches!(
        service.validate_token(&old).await,
        Err(AuthError::RevokedToken)
    ));
}

#[sqlx::test(migrations = "../migrations")]
async fn test_a_name_that_is_not_allowed_creates_nothing(pool: PgPool) {
    let result = create_api_key(&pool, "has space", None).await;

    assert!(
        matches!(result, Err(AuthError::InvalidApiKeyName(_))),
        "got {result:?}"
    );
    assert!(list_api_keys(&pool).await.unwrap().is_empty());
}

#[test]
fn test_names_that_are_allowed() {
    for name in ["mcp", "claude-code", "ci_runner.2", "A", &"n".repeat(64)] {
        assert!(validate_api_key_name(name).is_ok(), "{name}");
    }
}

#[test]
fn test_names_that_are_not_allowed_say_why() {
    let why = |name: &str| validate_api_key_name(name).unwrap_err().to_string();

    assert_eq!(why(""), "Invalid API key name: it must not be empty");
    assert_eq!(
        why(&"n".repeat(65)),
        "Invalid API key name: it is 65 characters, and the most is 64"
    );
    assert_eq!(
        why("has space"),
        "Invalid API key name: ' ' is not allowed (letters, digits, '-', '_' and '.' are)"
    );
    assert!(why("clé").contains("'é' is not allowed"));
    assert!(why("a:b").contains("':' is not allowed"));
}

// ============================================================================
// What a key may not do
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_a_key_is_not_an_oauth_client(pool: PgPool) {
    let service = auth_service(pool.clone());
    let (_, key) = create_api_key(&pool, "not-a-client", None).await.unwrap();

    let claims = service.validate_token(&key).await.unwrap();

    assert!(!service.is_active_client(&claims.sub).await.unwrap());
}

// ============================================================================
// Listing
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_list_has_every_key_newest_first_with_its_status(pool: PgPool) {
    create_api_key(&pool, "a-active", None).await.unwrap();
    create_api_key(&pool, "b-expired", Some(Utc::now() - Duration::days(1)))
        .await
        .unwrap();
    create_api_key(&pool, "c-revoked", None).await.unwrap();
    revoke_api_key(&pool, "c-revoked").await.unwrap();

    let keys = list_api_keys(&pool).await.unwrap();
    let now = Utc::now();
    let listed: Vec<(&str, ApiKeyStatus)> = keys
        .iter()
        .map(|key| (key.name.as_str(), key.status_at(now)))
        .collect();

    assert_eq!(
        listed,
        [
            ("c-revoked", ApiKeyStatus::Revoked),
            ("b-expired", ApiKeyStatus::Expired),
            ("a-active", ApiKeyStatus::Active),
        ]
    );
}
