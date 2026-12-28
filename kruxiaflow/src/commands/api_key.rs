// Operator CLI: API keys, the credential for a client that sends one fixed
// Authorization header (an MCP client's configuration, a script).
//
// Like `seed-client` and `seed-user`, these commands write to the database
// directly, so they need DATABASE_URL and no API token. Their stdout is the
// deliverable: `create` prints the key and nothing else, so that
// `KEY=$(kruxiaflow api-key create --name mcp)` works.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use clap::{Args, Subcommand};
use kruxiaflow_oauth::{ApiKey, create_api_key, list_api_keys, revoke_api_key};
use sqlx::PgPool;

/// API key command - create, list and revoke API keys
#[derive(Args)]
pub struct ApiKeyCommand {
    #[command(subcommand)]
    pub action: ApiKeyAction,
}

#[derive(Subcommand)]
pub enum ApiKeyAction {
    /// Create an API key and print it (the only time it is shown)
    #[command(long_about = "Create an API key and print it\n\n\
The key is printed once, alone on stdout. Only its hash is stored, so it\n\
cannot be shown again: keep it where the client that sends it reads it.\n\n\
EXAMPLES:\n  \
  kruxiaflow api-key create --name claude-code\n  \
  kruxiaflow api-key create --name ci --expires-in-days 90\n  \
  KEY=$(kruxiaflow api-key create --name mcp)")]
    Create {
        /// What the key is for: letters, digits, '-', '_' and '.', at most 64
        #[arg(long)]
        name: String,

        /// Days until the key stops being accepted (default: no expiry)
        #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(u32).range(1..=36500))]
        expires_in_days: Option<u32>,
    },

    /// List API keys: name, status, created and expiry (never the key)
    List,

    /// Revoke the API key in use under a name
    #[command(long_about = "Revoke the API key in use under a name\n\n\
The key is refused from the next request on, on every server that shares\n\
the database. Its name can then be given to a new key.\n\n\
EXAMPLE:\n  \
  kruxiaflow api-key revoke --name claude-code")]
    Revoke {
        /// The name the key was created with
        #[arg(long)]
        name: String,
    },
}

/// Execute an api-key command
pub async fn execute(cmd: ApiKeyCommand, database_url: String) -> Result<()> {
    let pool = PgPool::connect(&database_url)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to database: {}", e))?;

    match cmd.action {
        ApiKeyAction::Create {
            name,
            expires_in_days,
        } => {
            let expires_at = expires_in_days.map(|days| Utc::now() + Duration::days(days.into()));
            let (record, key) = create_api_key(&pool, &name, expires_at)
                .await
                .with_context(|| format!("Failed to create the API key '{name}'{MIGRATE_HINT}"))?;

            // The key alone on stdout; what to do with it on stderr
            println!("{key}");
            eprintln!(
                "API key '{}' created ({}). It is shown this once: only its hash is stored.",
                record.name,
                expiry_text(record.expires_at)
            );
        }
        ApiKeyAction::List => {
            let keys = list_api_keys(&pool)
                .await
                .with_context(|| format!("Failed to list API keys{MIGRATE_HINT}"))?;
            print!("{}", render_list(&keys, Utc::now()));
        }
        ApiKeyAction::Revoke { name } => {
            let revoked = revoke_api_key(&pool, &name)
                .await
                .with_context(|| format!("Failed to revoke the API key '{name}'{MIGRATE_HINT}"))?;
            if !revoked {
                anyhow::bail!(
                    "No API key named '{name}' is in use (see `kruxiaflow api-key list`)"
                );
            }
            println!("API key '{name}' revoked");
        }
    }

    Ok(())
}

/// Appended to a failure: the commonest cause is a database that was
/// migrated by an older version and has no table for keys yet
const MIGRATE_HINT: &str = " (is the database migrated? `kruxiaflow migrate`)";

fn expiry_text(expires_at: Option<DateTime<Utc>>) -> String {
    match expires_at {
        Some(at) => format!("expires {}", at.format("%Y-%m-%d")),
        None => "no expiry".to_string(),
    }
}

/// The table `api-key list` prints: one row per key, newest first
fn render_list(keys: &[ApiKey], now: DateTime<Utc>) -> String {
    if keys.is_empty() {
        return "No API keys. Create one with `kruxiaflow api-key create --name <name>`.\n"
            .to_string();
    }

    let name_width = keys
        .iter()
        .map(|key| key.name.len())
        .max()
        .unwrap_or(0)
        .max("NAME".len());

    let mut out = format!(
        "{:<name_width$}  {:<7}  {:<10}  {}\n",
        "NAME", "STATUS", "CREATED", "EXPIRES"
    );
    for key in keys {
        out.push_str(&format!(
            "{:<name_width$}  {:<7}  {:<10}  {}\n",
            key.name,
            key.status_at(now).as_str(),
            key.created_at.format("%Y-%m-%d"),
            key.expires_at
                .map(|at| at.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "never".to_string()),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use uuid::Uuid;

    fn key(name: &str, expires_in_days: Option<i64>, revoked: bool) -> ApiKey {
        let created_at = Utc.with_ymd_and_hms(2026, 12, 1, 9, 0, 0).unwrap();
        ApiKey {
            id: Uuid::now_v7(),
            name: name.to_string(),
            created_at,
            expires_at: expires_in_days.map(|days| created_at + Duration::days(days)),
            revoked_at: revoked.then_some(created_at + Duration::hours(1)),
        }
    }

    #[test]
    fn test_list_with_no_keys_says_how_to_create_one() {
        let out = render_list(&[], Utc::now());

        assert!(out.contains("No API keys"));
        assert!(out.contains("api-key create --name"));
    }

    #[test]
    fn test_list_shows_each_key_with_its_status_and_dates() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        let keys = [
            key("claude-code", None, false),
            key("ci", Some(90), false),
            key("old", Some(7), false),
            key("gone", None, true),
        ];

        let out = render_list(&keys, now);
        let lines: Vec<&str> = out.lines().collect();

        assert_eq!(lines[0], "NAME         STATUS   CREATED     EXPIRES");
        assert_eq!(lines[1], "claude-code  active   2026-12-01  never");
        assert_eq!(lines[2], "ci           active   2026-12-01  2027-03-01");
        assert_eq!(lines[3], "old          expired  2026-12-01  2026-12-08");
        assert_eq!(lines[4], "gone         revoked  2026-12-01  never");
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn test_expiry_text() {
        let at = Utc.with_ymd_and_hms(2027, 3, 1, 9, 0, 0).unwrap();

        assert_eq!(expiry_text(Some(at)), "expires 2027-03-01");
        assert_eq!(expiry_text(None), "no expiry");
    }
}
