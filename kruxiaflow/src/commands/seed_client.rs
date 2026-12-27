use anyhow::Result;
use clap::Args;
use sqlx::PgPool;

/// Seed client command - Seed OAuth client credentials
#[derive(Args)]
pub struct SeedClientCommand {
    /// OAuth client ID
    #[arg(
        long,
        env = "KRUXIAFLOW_CLIENT_ID",
        default_value = "kruxiaflow_internal_worker",
        help = "OAuth client ID to seed",
        long_help = "OAuth client ID to seed in the database.\n\n\
Default: kruxiaflow_internal_worker\n\
Example: --client-id my-app-client"
    )]
    pub client_id: String,

    /// OAuth client secret
    #[arg(
        long,
        env = "KRUXIAFLOW_CLIENT_SECRET",
        help = "OAuth client secret (required)",
        long_help = "OAuth client secret to hash and store.\n\n\
Required: Must be provided via flag or KRUXIAFLOW_CLIENT_SECRET env var\n\
Example: --client-secret my-secret-key"
    )]
    pub client_secret: Option<String>,

    /// Force re-seed even if client exists
    #[arg(
        long,
        help = "Delete and re-create client even if it exists",
        long_help = "By default, seed-client leaves a client that exists with the secret\n\
given as it is, and replaces the secret of one that has another.\n\
Use --force to delete the existing client and create a new one, with a new id.\n\n\
Example: kruxiaflow seed-client --force"
    )]
    pub force: bool,
}

/// Execute seed-client command
pub async fn execute(cmd: SeedClientCommand, database_url: String) -> Result<()> {
    // Load secret from file if _FILE variant is set (Docker secrets pattern)
    let client_secret = cmd
        .client_secret
        .or_else(|| load_secret("KRUXIAFLOW_CLIENT_SECRET"))
        .ok_or_else(|| {
            anyhow::anyhow!("Client secret required (--client-secret or KRUXIAFLOW_CLIENT_SECRET)")
        })?;

    // Connect to database
    let pool = PgPool::connect(&database_url)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to database: {}", e))?;

    // Seed the client (idempotent: afterwards it signs in with this secret)
    seed_oauth_client(&pool, &cmd.client_id, &client_secret, cmd.force)
        .await
        .map(|_| ())
}

/// Load a secret from environment, supporting Docker secrets pattern.
/// Checks for `{name}_FILE` first (reads file contents), then falls back to `{name}` direct value.
fn load_secret(name: &str) -> Option<String> {
    // First check for _FILE variant (Docker secrets pattern)
    let file_var = format!("{}_FILE", name);
    if let Ok(file_path) = std::env::var(&file_var) {
        match std::fs::read_to_string(&file_path) {
            Ok(contents) => {
                return Some(contents.trim().to_string());
            }
            Err(e) => {
                tracing::warn!("Failed to read {} from {}: {}", file_var, file_path, e);
            }
        }
    }

    // Fall back to direct environment variable
    std::env::var(name).ok()
}

/// What seeding a client found and did
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seeded {
    /// There was no such client; it was created
    Created,
    /// The client exists with the secret given; nothing was changed
    Unchanged,
    /// The client existed with another secret, which was replaced
    SecretReplaced,
    /// The client was deleted and created again (`--force`)
    Recreated,
}

/// The stored secret hash of a client, if the client exists
async fn stored_secret_hash(pool: &PgPool, client_id: &str) -> Result<Option<String>> {
    sqlx::query_scalar::<_, String>(
        "SELECT client_secret_hash FROM oauth_clients WHERE client_id = $1",
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| anyhow::anyhow!("Failed to check for existing client: {}", e))
}

/// Hash a client secret with bcrypt, off the async runtime's threads
async fn hash_secret(client_secret: &str) -> Result<String> {
    let secret = client_secret.to_owned();
    tokio::task::spawn_blocking(move || bcrypt::hash(secret, 12))
        .await
        .map_err(|e| anyhow::anyhow!("Failed to hash client secret: {}", e))?
        .map_err(|e| anyhow::anyhow!("Failed to hash client secret: {}", e))
}

/// Whether `client_secret` is the secret `hash` was made from
///
/// A stored hash that bcrypt cannot read is not the secret's hash.
async fn secret_matches(client_secret: &str, hash: &str) -> Result<bool> {
    let (secret, hash) = (client_secret.to_owned(), hash.to_owned());
    tokio::task::spawn_blocking(move || bcrypt::verify(secret, &hash).unwrap_or(false))
        .await
        .map_err(|e| anyhow::anyhow!("Failed to check the client secret: {}", e))
}

/// Seed an OAuth client: afterwards, `client_id` signs in with `client_secret`
///
/// - No such client: it is created.
/// - The client exists with this secret: nothing changes.
/// - The client exists with another secret: the secret is replaced. The
///   client keeps its id, and the previous secret stops working. A server
///   whose own client could not sign in would run no built-in worker, and
///   would say so only in its log; and a secret that was to be retired
///   (the published default of an older `docker-compose.yml`) would go on
///   working.
/// - `force`: the client is deleted and created again, with a new id.
///
/// Access tokens issued before a secret is replaced stay valid until they
/// expire: a token is checked by its signature, not against the client.
pub async fn seed_oauth_client(
    pool: &PgPool,
    client_id: &str,
    client_secret: &str,
    force: bool,
) -> Result<Seeded> {
    let existing = stored_secret_hash(pool, client_id).await?;

    if let (Some(stored_hash), false) = (&existing, force) {
        if secret_matches(client_secret, stored_hash).await? {
            tracing::info!(
                client_id = client_id,
                "OAuth client already exists with this secret, skipping"
            );
            return Ok(Seeded::Unchanged);
        }

        let client_secret_hash = hash_secret(client_secret).await?;
        sqlx::query("UPDATE oauth_clients SET client_secret_hash = $2 WHERE client_id = $1")
            .bind(client_id)
            .bind(&client_secret_hash)
            .execute(pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to replace the client secret: {}", e))?;

        tracing::warn!(
            client_id = client_id,
            "OAuth client existed with another secret, which has been replaced by the \
             configured one. The previous secret no longer works; tokens issued with it \
             stay valid until they expire."
        );
        return Ok(Seeded::SecretReplaced);
    }

    tracing::info!(client_id = client_id, "Seeding OAuth client");

    let client_secret_hash = hash_secret(client_secret).await?;

    if existing.is_some() {
        // Delete existing client
        tracing::info!(client_id = client_id, "Removing existing client (--force)");
        sqlx::query("DELETE FROM oauth_clients WHERE client_id = $1")
            .bind(client_id)
            .execute(pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to delete existing client: {}", e))?;
    }

    // Insert new client
    sqlx::query(
        r#"
        INSERT INTO oauth_clients (
            client_id,
            client_secret_hash,
            name,
            description,
            scopes,
            is_active
        ) VALUES ($1, $2, $3, $4, $5, $6)
        "#,
    )
    .bind(client_id)
    .bind(&client_secret_hash)
    .bind("Kruxia Flow Client")
    .bind("OAuth client for Kruxia Flow services")
    .bind(vec!["workflow:read", "workflow:write", "workflow:execute"])
    .bind(true)
    .execute(pool)
    .await
    .map_err(|e| anyhow::anyhow!("Failed to insert OAuth client: {}", e))?;

    tracing::info!(client_id = client_id, "OAuth client seeded successfully");

    Ok(if existing.is_some() {
        Seeded::Recreated
    } else {
        Seeded::Created
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kruxiaflow_oauth::{AuthConfig, AuthError, AuthenticationService, PostgresAuthService};
    use serial_test::serial;
    use uuid::Uuid;

    // Serial: other tests in this binary change DATABASE_URL, which
    // #[sqlx::test] reads as each test starts. #[serial] goes below
    // #[sqlx::test], so it also covers that read.

    const CLIENT: &str = "seed-test-client";

    fn auth_service(pool: PgPool) -> PostgresAuthService {
        let config = AuthConfig {
            rsa_private_key_pem: include_str!("../../../oauth/tests/private.pem").to_string(),
            rsa_public_key_pem: Some(include_str!("../../../oauth/tests/public.pem").to_string()),
            ..AuthConfig::default()
        };
        PostgresAuthService::new(pool, config).unwrap()
    }

    async fn client_row(pool: &PgPool) -> (Uuid, String) {
        sqlx::query_as::<_, (Uuid, String)>(
            "SELECT id, client_secret_hash FROM oauth_clients WHERE client_id = $1",
        )
        .bind(CLIENT)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    #[serial]
    async fn test_seeding_creates_a_client_that_signs_in(pool: PgPool) {
        let seeded = seed_oauth_client(&pool, CLIENT, "first-secret", false)
            .await
            .unwrap();

        assert_eq!(seeded, Seeded::Created);
        let auth = auth_service(pool);
        assert!(
            auth.authenticate_client(CLIENT, "first-secret")
                .await
                .is_ok()
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    #[serial]
    async fn test_seeding_again_with_the_same_secret_changes_nothing(pool: PgPool) {
        seed_oauth_client(&pool, CLIENT, "same-secret", false)
            .await
            .unwrap();
        let before = client_row(&pool).await;

        let seeded = seed_oauth_client(&pool, CLIENT, "same-secret", false)
            .await
            .unwrap();

        assert_eq!(seeded, Seeded::Unchanged);
        assert_eq!(client_row(&pool).await, before);
    }

    /// The upgrade case: a database seeded with a secret that is to be
    /// retired, and a server now configured with another.
    #[sqlx::test(migrations = "../migrations")]
    #[serial]
    async fn test_seeding_with_another_secret_replaces_the_old_one(pool: PgPool) {
        seed_oauth_client(&pool, CLIENT, "kruxiaflow-local-dev-secret", false)
            .await
            .unwrap();
        let (id_before, hash_before) = client_row(&pool).await;

        let seeded = seed_oauth_client(&pool, CLIENT, "generated-for-this-install", false)
            .await
            .unwrap();

        assert_eq!(seeded, Seeded::SecretReplaced);
        let (id_after, hash_after) = client_row(&pool).await;
        assert_eq!(id_after, id_before, "the client keeps its id");
        assert_ne!(hash_after, hash_before);

        let auth = auth_service(pool);
        assert!(
            auth.authenticate_client(CLIENT, "generated-for-this-install")
                .await
                .is_ok(),
            "the configured secret signs in"
        );
        assert!(
            matches!(
                auth.authenticate_client(CLIENT, "kruxiaflow-local-dev-secret")
                    .await,
                Err(AuthError::InvalidCredentials)
            ),
            "the previous secret no longer does"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    #[serial]
    async fn test_seeding_replaces_a_stored_hash_that_cannot_be_read(pool: PgPool) {
        seed_oauth_client(&pool, CLIENT, "secret", false)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE oauth_clients SET client_secret_hash = 'not-a-hash' WHERE client_id = $1",
        )
        .bind(CLIENT)
        .execute(&pool)
        .await
        .unwrap();

        let seeded = seed_oauth_client(&pool, CLIENT, "secret", false)
            .await
            .unwrap();

        assert_eq!(seeded, Seeded::SecretReplaced);
        assert!(
            auth_service(pool)
                .authenticate_client(CLIENT, "secret")
                .await
                .is_ok()
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    #[serial]
    async fn test_force_creates_the_client_again_with_a_new_id(pool: PgPool) {
        seed_oauth_client(&pool, CLIENT, "secret", false)
            .await
            .unwrap();
        let (id_before, _) = client_row(&pool).await;

        let seeded = seed_oauth_client(&pool, CLIENT, "secret", true)
            .await
            .unwrap();

        assert_eq!(seeded, Seeded::Recreated);
        assert_ne!(client_row(&pool).await.0, id_before);
    }

    #[sqlx::test(migrations = "../migrations")]
    #[serial]
    async fn test_seeding_one_client_leaves_the_others(pool: PgPool) {
        seed_oauth_client(&pool, "other-client", "other-secret", false)
            .await
            .unwrap();
        seed_oauth_client(&pool, CLIENT, "secret", false)
            .await
            .unwrap();

        seed_oauth_client(&pool, CLIENT, "another-secret", false)
            .await
            .unwrap();

        assert!(
            auth_service(pool)
                .authenticate_client("other-client", "other-secret")
                .await
                .is_ok()
        );
    }

    #[test]
    fn test_seed_client_command_defaults() {
        let cmd = SeedClientCommand {
            client_id: "test-client".to_string(),
            client_secret: Some("secret".to_string()),
            force: false,
        };
        assert_eq!(cmd.client_id, "test-client");
        assert!(!cmd.force);
    }

    #[test]
    fn test_seed_client_command_force_flag() {
        let cmd = SeedClientCommand {
            client_id: "test-client".to_string(),
            client_secret: Some("secret".to_string()),
            force: true,
        };
        assert!(cmd.force);
    }

    #[test]
    fn test_seed_client_command_optional_secret() {
        let cmd = SeedClientCommand {
            client_id: "test-client".to_string(),
            client_secret: None,
            force: false,
        };
        assert!(cmd.client_secret.is_none());
    }
}
