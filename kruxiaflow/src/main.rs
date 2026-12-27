use anyhow::Result;
use clap::{Parser, Subcommand};

// Use jemalloc for memory profiling support
#[cfg(all(feature = "profiling", not(target_env = "msvc")))]
use tikv_jemallocator::Jemalloc;

mod commands;
mod config;
mod credentials;
mod db_limits;
mod llm_catalog;
mod logging;
mod signals;
#[cfg(test)]
mod test_env;

// MCP server module (optional - only compiled with mcp-server feature)
#[cfg(feature = "mcp-server")]
mod mcp;

#[cfg(all(feature = "profiling", not(target_env = "msvc")))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

#[cfg(all(feature = "profiling", not(target_env = "msvc")))]
#[unsafe(export_name = "_rjem_malloc_conf")]
#[allow(non_upper_case_globals)]
pub static _rjem_malloc_conf: &[u8] = b"prof:true\0";

/// Kruxia Flow - High-performance workflow orchestration
#[derive(Parser)]
#[command(
    name = "kruxiaflow",
    version,
    about = "Kruxia Flow workflow orchestration platform",
    long_about = "Kruxia Flow is a lightweight, high-performance workflow orchestration \
platform designed for edge-to-cloud deployment. Built as a single binary \
with PostgreSQL as the only required dependency.\n\n\
EXAMPLES:\n  \
  kruxiaflow api --port 8080\n  \
  kruxiaflow version --format json\n  \
  kruxiaflow --help\n\n\
ENVIRONMENT VARIABLES:\n  \
  DATABASE_URL               PostgreSQL connection string (required for most commands)\n  \
  KRUXIAFLOW_LOG_LEVEL       Logging verbosity (default: info)\n  \
  KRUXIAFLOW_LOG_FORMAT      Log output format (default: text)\n  \
  KRUXIAFLOW_API_PORT        API server port (default: 8080)\n  \
  KRUXIAFLOW_API_BIND        API server bind address (default: 0.0.0.0)"
)]
struct Cli {
    /// Database connection URL
    #[arg(
        long,
        env = "DATABASE_URL",
        global = true,
        help = "PostgreSQL connection URL (postgres://user:pass@host:port/db)",
        long_help = "PostgreSQL connection URL\n\n\
Example: postgres://user:pass@localhost:5432/kruxiaflow\n\
Required for all commands except 'version'"
    )]
    database_url: Option<String>,

    /// Log level
    #[arg(
        long,
        env = "KRUXIAFLOW_LOG_LEVEL",
        default_value = "info",
        global = true,
        help = "Log level (trace, debug, info, warn, error)",
        long_help = "Log level for structured logging\n\n\
Options: trace, debug, info, warn, error\n\
Default: info\n\
Example: --log-level debug"
    )]
    log_level: String,

    /// Log format
    #[arg(
        long,
        env = "KRUXIAFLOW_LOG_FORMAT",
        default_value = "text",
        global = true,
        help = "Log format (text, json)",
        long_help = "Log output format\n\n\
Options: text (human-readable), json (machine-readable)\n\
Default: text\n\
Example: --log-format json for production logging"
    )]
    log_format: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch API server
    #[command(
        about = "Launch the API server on the specified port",
        long_about = "Launch the HTTP API server\n\n\
The API server provides RESTful endpoints for workflow management, \
authentication, and monitoring.\n\n\
EXAMPLES:\n  \
  kruxiaflow api\n  \
  kruxiaflow api --port 9090 --bind 127.0.0.1\n  \
  DATABASE_URL=postgres://localhost/db kruxiaflow api\n\n\
ENDPOINTS:\n  \
  GET  /health              - Liveness probe\n  \
  GET  /health/ready        - Readiness probe\n  \
  GET  /api/v1/info         - Service information\n  \
  POST /api/v1/auth/token   - Authentication\n  \
  See /api/v1/openapi.json for full API documentation"
    )]
    Api(commands::api::ApiCommand),

    /// Launch all services together
    #[command(
        about = "Launch orchestrator, API server, and workers together",
        long_about = "Launch all Kruxia Flow services in a single process\n\n\
This is the recommended mode for development, testing, and single-node production.\n\n\
EXAMPLES:\n  \
  kruxiaflow serve\n  \
  kruxiaflow serve --port 8080 --workers 4\n  \
  kruxiaflow serve --bind 127.0.0.1 --workers 2\n\n\
SERVICES STARTED:\n  \
  - Orchestrator: Evaluates workflows and schedules activities\n  \
  - API Server: HTTP/REST endpoints\n  \
  - Workers: Built-in activity execution (configurable count)"
    )]
    Serve(commands::serve::ServeCommand),

    /// Show version information
    #[command(
        about = "Display version and build information",
        long_about = "Display version and build information\n\n\
Shows Kruxia Flow version, build timestamp, git commit, and platform details.\n\n\
EXAMPLES:\n  \
  kruxiaflow version\n  \
  kruxiaflow version --format json"
    )]
    Version(commands::version::VersionCommand),

    /// Seed LLM model catalog from YAML
    #[command(
        about = "Load LLM model catalog and pricing from YAML file",
        long_about = "Load LLM model catalog and pricing from YAML file\n\n\
Loads provider and model information into the database from a YAML configuration file.\n\
Supports upsert - updates existing providers/models with new pricing.\n\n\
EXAMPLES:\n  \
  kruxiaflow seed-llm config/llm_models.yaml\n  \
  kruxiaflow seed-llm /path/to/custom_models.yaml"
    )]
    SeedLlm(commands::seed_llm::SeedLlmCommand),

    /// Database migration management
    #[command(
        about = "Run database migrations",
        long_about = "Manage database migrations with embedded SQL files\n\n\
Migrations are embedded at compile time and can be run, previewed, or status-checked.\n\n\
EXAMPLES:\n  \
  kruxiaflow migrate              # Run pending migrations\n  \
  kruxiaflow migrate --status     # Show migration status\n  \
  kruxiaflow migrate --dry-run    # Preview without applying"
    )]
    Migrate(commands::migrate::MigrateCommand),

    /// Repair event cursors after moving the database to a new cluster
    #[command(
        name = "rebase-events",
        about = "Repair event cursors after a dump/restore or logical migration",
        long_about = "Repair workflow event cursors after the database moved to a new PostgreSQL cluster\n\n\
Workflow events are ordered by the id of the transaction that inserted them, and\n\
that counter belongs to the PostgreSQL cluster. pg_upgrade, replica promotion and\n\
physical point-in-time recovery keep it. A pg_dump/restore or a logical-replication\n\
migration does not: the restored ids are ahead of the new cluster's counter, and\n\
events would silently stop being delivered. serve, api and orchestrator detect\n\
this at startup and refuse to run.\n\n\
This command renumbers the stored events and consumer cursors so they are\n\
consistent with the current cluster, keeping the stream order and each consumer's\n\
place in it. Events published after the restore are delivered; a few events from\n\
before it may be delivered again (handlers are idempotent).\n\n\
Stop every Kruxia Flow process first. Does nothing if no repair is needed.\n\n\
EXAMPLES:\n  \
  kruxiaflow rebase-events            # Repair if needed\n  \
  kruxiaflow rebase-events --check    # Report only (exit code 1 if needed)"
    )]
    RebaseEvents(commands::rebase_events::RebaseEventsCommand),

    /// Seed OAuth client credentials
    #[command(
        name = "seed-client",
        about = "Seed OAuth client credentials in database",
        long_about = "Seed OAuth client credentials for authentication\n\n\
Afterwards the client signs in with the secret given (idempotent): a client\n\
that does not exist is created, and one that exists with another secret has\n\
its secret replaced, so the previous secret stops working.\n\
Use --force to delete and re-create an existing client, with a new id.\n\n\
EXAMPLES:\n  \
  kruxiaflow seed-client                              # Seed with env vars\n  \
  kruxiaflow seed-client --client-id my-app           # Override client ID\n  \
  kruxiaflow seed-client --force                      # Re-seed even if exists"
    )]
    SeedClient(commands::seed_client::SeedClientCommand),

    /// Create a user for password login, or reset a user's password
    #[command(
        name = "seed-user",
        about = "Create a user for password login, or reset a user's password",
        long_about = "Create a user for password login (dashboard, `kruxiaflow login`),\n\
or reset an existing user's password. Writes to the database directly, so\n\
it needs DATABASE_URL rather than an API token. Resetting a password also\n\
revokes the user's refresh tokens (signs them out everywhere).\n\n\
The password is prompted for (with confirmation), or read from stdin.\n\n\
EXAMPLES:\n  \
  kruxiaflow seed-user --username sean --email sean@example.com\n  \
  kruxiaflow seed-user --username sean                       # Reset password\n  \
  printf '%s\\n' \"$PW\" | kruxiaflow seed-user --username sean --email sean@example.com --password-stdin"
    )]
    SeedUser(commands::seed_user::SeedUserCommand),

    /// Create, list and revoke API keys
    #[command(
        name = "api-key",
        about = "Create, list and revoke API keys",
        long_about = "Create, list and revoke API keys\n\n\
An API key is a credential for a client that sends one fixed Authorization\n\
header and cannot renew a token: an MCP client's configuration, a script.\n\
It is sent as the Bearer value, is accepted wherever an access token is\n\
(REST API, WebSocket, MCP), and works until it is revoked or expires.\n\n\
Writes to the database directly, so it needs DATABASE_URL rather than an\n\
API token. A key cannot create users: that stays with OAuth clients.\n\n\
EXAMPLES:\n  \
  kruxiaflow api-key create --name claude-code           # prints the key, once\n  \
  kruxiaflow api-key create --name ci --expires-in-days 90\n  \
  kruxiaflow api-key list\n  \
  kruxiaflow api-key revoke --name claude-code"
    )]
    ApiKey(commands::api_key::ApiKeyCommand),

    /// Check service health
    #[command(
        about = "Check health of Kruxia Flow services",
        long_about = "Check health of Kruxia Flow services\n\n\
Performs health checks on database, API server, and orchestrator.\n\
Exit code: 0 (healthy), 1 (unhealthy).\n\n\
EXAMPLES:\n  \
  kruxiaflow health                    # Check all services\n  \
  kruxiaflow health --service api      # Check API only\n  \
  kruxiaflow health --format json      # JSON output\n  \
  kruxiaflow health --timeout 10       # 10 second timeout\n\n\
USE IN SCRIPTS:\n  \
  if kruxiaflow health; then\n  \
    echo 'Kruxia Flow is healthy'\n  \
  fi"
    )]
    Health(commands::health::HealthCommand),

    /// Show detailed service status
    #[command(
        about = "Show detailed status of Kruxia Flow services",
        long_about = "Show detailed status of Kruxia Flow services\n\n\
Displays version, uptime, and configuration for all services.\n\n\
EXAMPLES:\n  \
  kruxiaflow status                # Show status\n  \
  kruxiaflow status --format json  # JSON output"
    )]
    Status(commands::status::StatusCommand),

    /// Cost reporting and analytics
    #[command(
        about = "Cost reporting and analytics (wraps the REST cost API)",
        long_about = "Cost reporting and analytics via the REST API\n\n\
Answers: what did we spend, on which providers/models/definitions, which\n\
workflows were most expensive, and did anything hit its budget?\n\n\
Authenticates with OAuth2 client credentials when set, otherwise with the\n\
login saved by `kruxiaflow login`; no credentials are needed against a\n\
server running with --insecure-dev.\n\n\
EXAMPLES:\n  \
  kruxiaflow cost workflow <workflow_id>\n  \
  kruxiaflow cost workflow <workflow_id> --detailed\n  \
  kruxiaflow cost analytics --since 7d --group-by provider\n  \
  kruxiaflow cost top --limit 10 --since 30d\n  \
  kruxiaflow cost export --since 30d --output costs.csv\n\n\
REQUIRES:\n  \
  - KRUXIAFLOW_API_URL: API server URL (default http://127.0.0.1:8080)\n  \
  - KRUXIAFLOW_CLIENT_ID / KRUXIAFLOW_CLIENT_SECRET: OAuth2 credentials\n    \
(omit both to use `kruxiaflow login`, or against --insecure-dev servers)"
    )]
    Cost(commands::cost::CostCommand),

    /// Log in with a username and password for client commands
    #[command(
        about = "Log in with a username and password (for client commands such as `cost`)",
        long_about = "Log in to an API server with a username and password (OAuth2\n\
password grant). The tokens are saved in ~/.config/kruxiaflow/credentials.json\n\
(mode 0600; $XDG_CONFIG_HOME is respected), one login per API server URL.\n\
Client commands then use the saved login when no client credentials are set,\n\
renewing the access token automatically for up to 30 days.\n\n\
EXAMPLES:\n  \
  kruxiaflow login --api-url https://flow.example.com\n  \
  kruxiaflow login --username sean --password-stdin < password.txt"
    )]
    Login(commands::login::LoginCommand),

    /// Remove the saved login for an API server
    #[command(about = "Remove the saved login for an API server")]
    Logout(commands::login::LogoutCommand),

    /// Launch orchestrator only (for distributed deployment)
    #[command(
        about = "Launch orchestrator service for distributed deployment",
        long_about = "Launch the orchestrator service independently\n\n\
The orchestrator polls for workflow events and schedules activities.\n\
Use this for distributed deployments where services run on separate hosts.\n\n\
EXAMPLES:\n  \
  kruxiaflow orchestrator\n  \
  kruxiaflow orchestrator --consumer-id orch_prod_1\n\n\
REQUIRES:\n  \
  - DATABASE_URL: PostgreSQL connection string"
    )]
    Orchestrator(commands::orchestrator::OrchestratorCommand),

    /// Launch worker only (for distributed deployment)
    #[command(
        about = "Launch worker service for distributed deployment",
        long_about = "Launch the built-in worker service independently\n\n\
Workers poll the API server for activities and execute them.\n\
Use this for distributed deployments or to scale workers.\n\n\
EXAMPLES:\n  \
  kruxiaflow worker --api-url http://api.example.com:8080\n  \
  kruxiaflow worker --workers 20 --worker-id worker_payments_1\n\n\
REQUIRES:\n  \
  - KRUXIAFLOW_API_URL: API server URL\n  \
  - KRUXIAFLOW_CLIENT_SECRET: OAuth client secret\n  \
  - DATABASE_URL: For artifact storage access"
    )]
    Worker(commands::worker::WorkerCommand),

    /// PostgreSQL performance profiling
    #[command(
        about = "Profile PostgreSQL query performance",
        long_about = "Profile PostgreSQL query performance\n\n\
Queries pg_stat_statements and system views to analyze database performance.\n\
Shows slow queries, index usage, table statistics, and lock contention.\n\n\
EXAMPLES:\n  \
  kruxiaflow profile                    # Full profiling report\n  \
  kruxiaflow profile --explain          # Include EXPLAIN ANALYZE\n  \
  kruxiaflow profile --reset            # Reset query statistics\n  \
  kruxiaflow profile --format json      # JSON output\n  \
  kruxiaflow profile -v                 # Verbose with table stats\n\n\
REQUIRES:\n  \
  - DATABASE_URL: PostgreSQL connection string\n  \
  - pg_stat_statements extension (for query stats)"
    )]
    Profile(commands::profile::ProfileCommand),
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Initialize logging (skip for commands whose stdout is the
    // deliverable — version info, cost tables/JSON/CSV, a new API key)
    if !matches!(
        cli.command,
        Commands::Version(_)
            | Commands::Cost(_)
            | Commands::Login(_)
            | Commands::Logout(_)
            | Commands::ApiKey(_)
    ) {
        logging::init(&cli.log_level, &cli.log_format)?;
    }

    // Validate database_url for commands that need it
    // Health and Status only use the API server (no direct database access)
    let database_url = match &cli.command {
        Commands::Version(_)
        | Commands::Health(_)
        | Commands::Status(_)
        | Commands::Cost(_)
        | Commands::Login(_)
        | Commands::Logout(_) => None,
        _ => {
            let url = cli.database_url.ok_or_else(|| {
                anyhow::anyhow!(
                    "Database URL is required\n\n\
                    Set via:\n  \
                      --database-url postgres://user:pass@host:port/db\n  \
                      export DATABASE_URL=postgres://user:pass@host:port/db"
                )
            })?;
            Some(url)
        }
    };

    // Route to command handler
    match cli.command {
        Commands::Api(cmd) => commands::api::execute(cmd, database_url.clone()).await,
        Commands::Serve(cmd) => commands::serve::execute(cmd, database_url.unwrap()).await,
        Commands::Version(cmd) => commands::version::execute(cmd),
        Commands::SeedLlm(cmd) => commands::seed_llm::execute(cmd, database_url.unwrap()).await,
        Commands::Migrate(cmd) => commands::migrate::execute(cmd, database_url.unwrap()).await,
        Commands::RebaseEvents(cmd) => {
            commands::rebase_events::execute(cmd, database_url.unwrap()).await
        }
        Commands::SeedClient(cmd) => {
            commands::seed_client::execute(cmd, database_url.unwrap()).await
        }
        Commands::Health(cmd) => commands::health::execute(cmd).await,
        Commands::Status(cmd) => commands::status::execute(cmd).await,
        Commands::SeedUser(cmd) => commands::seed_user::execute(cmd, database_url.unwrap()).await,
        Commands::ApiKey(cmd) => commands::api_key::execute(cmd, database_url.unwrap()).await,
        Commands::Cost(cmd) => commands::cost::execute(cmd).await,
        Commands::Login(cmd) => commands::login::execute_login(cmd).await,
        Commands::Logout(cmd) => commands::login::execute_logout(cmd),
        Commands::Orchestrator(cmd) => {
            commands::orchestrator::execute(cmd, database_url.unwrap()).await
        }
        Commands::Worker(cmd) => commands::worker::execute(cmd, database_url.unwrap()).await,
        Commands::Profile(cmd) => commands::profile::execute(cmd, database_url.unwrap()).await,
    }
}
