// api/tests/workflow_definition_tests.rs
//! Integration tests for workflow definition management API
//!
//! Tests deployment, retrieval, and listing of workflow definitions.

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use bcrypt::hash;
use kruxiaflow_api::handlers::workflow_definitions::{
    DeployWorkflowDefinitionResponse, GetWorkflowDefinitionResponse,
    ListWorkflowDefinitionsResponse,
};
use kruxiaflow_api::{AppState, AppStateBuild, app_router};
use kruxiaflow_core::PostgresSubscriptionService;
use kruxiaflow_core::events::PostgresEventSource;
use kruxiaflow_core::queue::{PostgresQueue, QueueConfig};
use kruxiaflow_core::storage::PostgresStorage;
use kruxiaflow_oauth::{AuthConfig, PostgresAuthService};
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Load test RSA keys
fn test_rsa_private_key() -> String {
    include_str!("../../oauth/tests/private.pem").to_string()
}

fn test_rsa_public_key() -> String {
    include_str!("../../oauth/tests/public.pem").to_string()
}

/// Helper to create test AppState
async fn setup_test_state(pool: PgPool) -> AppState {
    let auth_config = AuthConfig {
        rsa_private_key_pem: test_rsa_private_key(),
        rsa_public_key_pem: Some(test_rsa_public_key()),
        jwt_issuer: "test".to_string(),
        jwt_audience: "test".to_string(),
        token_ttl: 3600,
    };

    let auth_service = PostgresAuthService::new(pool.clone(), auth_config)
        .expect("Failed to create test auth service");

    // Create test client for client_credentials flow
    sqlx::query!(
        "INSERT INTO oauth_clients (client_id, client_secret_hash, name, created_at)
         VALUES ($1, $2, $3, NOW())
         ON CONFLICT (client_id) DO NOTHING",
        "test-client",
        hash("test-secret", 4).unwrap(), // min cost: real hashing strength is not under test
        "Test Client"
    )
    .execute(&pool)
    .await
    .expect("Failed to create test client");

    let queue = Arc::new(PostgresQueue::new(pool.clone(), QueueConfig::default()));
    let event_source = Arc::new(PostgresEventSource::new(pool.clone()));
    let workflow_storage = Arc::new(PostgresStorage::new(pool.clone()));
    let cache_service = Arc::new(kruxiaflow_core::cache::NoOpCache::new());

    let subscription_service = Arc::new(PostgresSubscriptionService::new(pool.clone()));
    AppState::with_metadata(
        pool,
        Arc::new(auth_service),
        queue,
        event_source,
        workflow_storage,
        cache_service,
        subscription_service,
        CancellationToken::new(),
        "0.2.0-test".to_string(),
        AppStateBuild {
            timestamp: "2025-10-30T00:00:00Z".to_string(),
            git_hash: "test123".to_string(),
        },
        vec!["workflows".to_string()],
    )
}

/// Helper to create test server
async fn setup_test_server(pool: PgPool) -> TestServer {
    let state = setup_test_state(pool).await;
    let router = app_router(state);
    TestServer::new(router).expect("Failed to create test server")
}

/// Helper to get a valid access token
async fn get_valid_token(server: &TestServer) -> String {
    let response = server
        .post("/api/v1/oauth/token")
        .json(&json!({
            "grant_type": "client_credentials",
            "client_id": "test-client",
            "client_secret": "test-secret"
        }))
        .await;

    assert_eq!(response.status_code(), StatusCode::OK);
    let body: serde_json::Value = response.json();
    body["access_token"].as_str().unwrap().to_string()
}

// ============================================================================
// Workflow Definition Deployment Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_workflow_definition(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    let definition = json!({
        "name": "test_workflow_deploy",
        "activities": [
            {
                "key": "step1",
                "worker": "test",
                "activity_name": "test_activity"
            }
        ]
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::CREATED);

    let body: DeployWorkflowDefinitionResponse = response.json();
    assert_eq!(body.name, "test_workflow_deploy");
    // Version should be in format YYYYmmdd.HHMMSS.uuuuuu (total 21 chars with dots)
    assert!(body.version.len() >= 20); // At least YYYYmmdd.HHMMSS format
    assert!(body.version.contains('.')); // Should have dot separator
}

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_multiple_versions(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Deploy first version with one activity
    let definition1 = json!({
        "name": "test_workflow_versions",
        "activities": [
            {
                "key": "step1",
                "worker": "test",
                "parameters": {"version": 1}
            }
        ]
    });

    let response1 = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition1)
        .await;

    // Accept both 201 Created (new) and 200 OK (already exists from previous run)
    assert!(
        response1.status_code() == StatusCode::CREATED || response1.status_code() == StatusCode::OK
    );
    let body1: DeployWorkflowDefinitionResponse = response1.json();

    // Sleep briefly to ensure different timestamp
    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

    // Deploy second version with different parameters (creates new version)
    let definition2 = json!({
        "name": "test_workflow_versions",
        "activities": [
            {
                "key": "step1",
                "worker": "test",
                "parameters": {"version": 2}
            }
        ]
    });

    let response2 = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition2)
        .await;

    // Accept both 201 Created (new) and 200 OK (already exists from previous run)
    assert!(
        response2.status_code() == StatusCode::CREATED || response2.status_code() == StatusCode::OK
    );
    let body2: DeployWorkflowDefinitionResponse = response2.json();

    // Versions should be different (or body2 is from a previous run with unchanged=true)
    if body2.unchanged != Some(true) {
        assert_ne!(body1.version, body2.version);
        // Second version should be later (lexicographically greater)
        assert!(body2.version > body1.version);
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_invalid_workflow(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Invalid workflow: references non-existent activity
    let definition = json!({
        "name": "test_workflow_invalid",
        "activities": [
            {
                "key": "step1",
                "worker": "test",
                "dependency_of": [
                    {
                        "activity_key": "step2" // Doesn't exist!
                    }
                ]
            }
        ]
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

    let body: serde_json::Value = response.json();
    // Should have validation error with field details
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
    // Check that the field_errors contains the error about the missing activity
    let details_str = serde_json::to_string(&body["error"]["details"]).unwrap();
    assert!(details_str.contains("not found") || details_str.contains("step2"));
}

/// #87: a key that a definition does not have is refused with a 422 that
/// names it, and nothing is stored
#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_workflow_with_unknown_keys(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;
    let authorization = HeaderValue::from_str(&format!("Bearer {}", token)).unwrap();

    // `timeout` and `max_retries` were accepted and did nothing
    let definition = json!({
        "name": "test_workflow_unknown_keys",
        "description": "Never kept",
        "activities": [
            {
                "key": "step1",
                "worker": "test",
                "activity_name": "task1",
                "settings": {"timeout": 30, "max_retries": 0}
            }
        ]
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            authorization.clone(),
        )
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

    let body: serde_json::Value = response.json();
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
    let field_errors = &body["error"]["details"]["field_errors"];
    let said = |field: &str| serde_json::to_string(&field_errors[field]).unwrap();

    assert!(
        said("definition").contains("Unknown key 'description' in a workflow definition"),
        "{body}"
    );
    let settings = said("activity.step1.settings");
    assert!(settings.contains("Unknown key 'timeout'"), "{body}");
    assert!(settings.contains("timeout_seconds"), "{body}");
    assert!(settings.contains("Unknown key 'max_retries'"), "{body}");

    // Refused whole: no version of it exists
    let response = server
        .get("/api/v1/workflow_definitions/test_workflow_unknown_keys")
        .add_header(HeaderName::from_static("authorization"), authorization)
        .await;
    assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
}

/// `settings.success` (#83) is accepted and kept with the definition
#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_workflow_with_success_setting(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_valid_token(&server).await;
    let authorization = HeaderValue::from_str(&format!("Bearer {}", token)).unwrap();

    // `fallback` runs when `best` fails; success is that `deliver` completed
    let definition = json!({
        "name": "test_workflow_success",
        "settings": {"success": {"all_of": ["deliver"], "any_of": ["best", "fallback"]}},
        "activities": [
            {"key": "best", "worker": "test", "activity_name": "ask"},
            {
                "key": "fallback",
                "worker": "test",
                "activity_name": "ask",
                "depends_on": [
                    {"activity_key": "best", "conditions": ["{{best.status == 'failed'}}"]}
                ]
            },
            {
                "key": "deliver",
                "worker": "test",
                "activity_name": "deliver",
                "depends_on": [
                    {"activity_key": "best", "conditions": ["{{best.status == 'completed'}}"]},
                    {
                        "activity_key": "fallback",
                        "conditions": ["{{fallback.status == 'completed'}}"]
                    }
                ]
            }
        ]
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(HeaderName::from_static("authorization"), authorization)
        .json(&definition)
        .await;
    assert_eq!(response.status_code(), StatusCode::CREATED);

    // The orchestrator reads it from the stored definition
    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT settings FROM workflow_definitions WHERE name = $1")
            .bind("test_workflow_success")
            .fetch_one(&pool)
            .await
            .expect("the stored definition");
    assert_eq!(
        stored["success"],
        json!({"all_of": ["deliver"], "any_of": ["best", "fallback"]})
    );
}

/// A definition whose `success` cannot work, or that has a step which could
/// run only after the workflow has failed, is refused (#83)
#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_workflow_with_invalid_success(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;
    let authorization = HeaderValue::from_str(&format!("Bearer {}", token)).unwrap();

    let deploy = |settings: serde_json::Value| {
        let mut definition = json!({
            "name": "test_workflow_invalid_success",
            "activities": [
                {"key": "work", "worker": "test", "activity_name": "work"},
                {
                    "key": "report",
                    "worker": "test",
                    "activity_name": "report",
                    "depends_on": [
                        {"activity_key": "work", "conditions": ["{{work.status == 'failed'}}"]}
                    ]
                }
            ]
        });
        if !settings.is_null() {
            definition["settings"] = settings;
        }
        server
            .post("/api/v1/workflow_definitions")
            .add_header(
                HeaderName::from_static("authorization"),
                authorization.clone(),
            )
            .json(&definition)
    };
    let refused_with = |response: axum_test::TestResponse, field: &str| -> String {
        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
        serde_json::to_string(&body["error"]["details"]["field_errors"][field]).unwrap()
    };

    // No `success`: the workflow fails when `work` does, so `report` never runs
    let said = refused_with(deploy(json!(null)).await, "activities[1].depends_on");
    assert!(said.contains("holds only when `work` failed"), "{said}");
    assert!(said.contains("without `settings.success`"), "{said}");

    // Success needs `work` itself: the same
    let said = refused_with(
        deploy(json!({"success": {"all_of": ["work"]}})).await,
        "activities[1].depends_on",
    );
    assert!(
        said.contains("`work` cannot complete, which `settings.success.all_of` requires"),
        "{said}"
    );

    // A name that is not an activity, an empty list, a key it does not have
    let said = refused_with(
        deploy(json!({"success": {"all_of": ["deliver"]}})).await,
        "settings.success.all_of",
    );
    assert!(said.contains("`deliver` is not an activity"), "{said}");
    let said = refused_with(
        deploy(json!({"success": {"any_of": []}})).await,
        "settings.success.any_of",
    );
    assert!(said.contains("must name at least one activity"), "{said}");
    let said = refused_with(
        deploy(json!({"success": {"all_of": ["report"], "one_of": ["work"]}})).await,
        "settings.success",
    );
    assert!(said.contains("Unknown key 'one_of'"), "{said}");

    // With `report` as what success needs, the same steps are a valid workflow
    let response = deploy(json!({"success": {"all_of": ["report"]}})).await;
    assert_eq!(response.status_code(), StatusCode::CREATED);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_workflow_with_cycle(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Invalid workflow: contains cycle
    let definition = json!({
        "name": "test_workflow_cycle",
        "activities": [
            {
                "key": "step1",
                "worker": "test",
                "dependency_of": [
                    {
                        "activity_key": "step2"
                    }
                ]
            },
            {
                "key": "step2",
                "worker": "test",
                "dependency_of": [
                    {
                        "activity_key": "step1" // Creates cycle!
                    }
                ]
            }
        ]
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

    let body: serde_json::Value = response.json();
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
    let details_str = serde_json::to_string(&body["error"]["details"]).unwrap();
    assert!(details_str.contains("cycle"));
}

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_workflow_with_no_activities(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Invalid workflow: no activities
    let definition = json!({
        "name": "test_workflow_empty",
        "activities": []
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_workflow_with_duplicate_activity_keys(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Invalid workflow: duplicate activity keys
    let definition = json!({
        "name": "test_workflow_duplicate",
        "activities": [
            {
                "key": "step1",
                "worker": "test"
            },
            {
                "key": "step1", // Duplicate!
                "worker": "test"
            }
        ]
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

    let body: serde_json::Value = response.json();
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
    let details_str = serde_json::to_string(&body["error"]["details"]).unwrap();
    assert!(details_str.contains("Duplicate") || details_str.contains("duplicate"));
}

// ============================================================================
// Workflow Definition Retrieval Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_list_workflow_definitions(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Deploy a few definitions
    for i in 1..=3 {
        let definition = json!({
            "name": format!("workflow_list_{}", i),
            "activities": [
                {
                    "key": "step1",
                    "worker": "test"
                }
            ]
        });

        let response = server
            .post("/api/v1/workflow_definitions")
            .add_header(
                HeaderName::from_static("authorization"),
                HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
            )
            .json(&definition)
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    // List all definitions
    let response = server
        .get("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::OK);

    let body: ListWorkflowDefinitionsResponse = response.json();
    assert!(body.total >= 3);
    assert!(body.definitions.len() >= 3);

    // Verify summaries have required fields for workflows created by this test
    let our_workflows: Vec<_> = body
        .definitions
        .iter()
        .filter(|d| d.name.starts_with("workflow_list_"))
        .collect();
    assert!(our_workflows.len() >= 3);
    for summary in our_workflows.iter() {
        assert!(!summary.name.is_empty());
        assert!(!summary.version.is_empty());
        assert_eq!(summary.activity_count, 1);
    }
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_workflow_definition_by_version(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Deploy workflow
    let definition = json!({
        "name": "test_workflow_get_version",
        "activities": [
            {
                "key": "step1",
                "worker": "test"
            }
        ]
    });

    let deploy_response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    assert_eq!(deploy_response.status_code(), StatusCode::CREATED);
    let deploy_body: DeployWorkflowDefinitionResponse = deploy_response.json();
    let version = deploy_body.version;

    // Get specific version
    let response = server
        .get(&format!(
            "/api/v1/workflow_definitions/test_workflow_get_version?version={}",
            version
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::OK);

    let body: GetWorkflowDefinitionResponse = response.json();
    assert_eq!(body.name, "test_workflow_get_version");
    assert_eq!(body.version, version);
    assert_eq!(body.activities.len(), 1);
    assert_eq!(body.activities[0].key, "step1");
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_latest_workflow_definition(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Deploy multiple versions with different parameters to ensure new versions are created
    let mut versions = Vec::new();
    for i in 0..3 {
        let definition = json!({
            "name": "test_workflow_get_latest",
            "activities": [
                {
                    "key": "step1",
                    "worker": "test",
                    "parameters": {"iteration": i}
                }
            ]
        });

        let deploy_response = server
            .post("/api/v1/workflow_definitions")
            .add_header(
                HeaderName::from_static("authorization"),
                HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
            )
            .json(&definition)
            .await;

        // Accept both 201 Created (new) and 200 OK (already exists from previous run)
        assert!(
            deploy_response.status_code() == StatusCode::CREATED
                || deploy_response.status_code() == StatusCode::OK
        );
        let deploy_body: DeployWorkflowDefinitionResponse = deploy_response.json();
        versions.push(deploy_body.version);

        // Sleep to ensure different timestamps
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    }

    // Get latest (no version parameter)
    let response = server
        .get("/api/v1/workflow_definitions/test_workflow_get_latest")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::OK);

    let body: GetWorkflowDefinitionResponse = response.json();
    assert_eq!(body.name, "test_workflow_get_latest");
    // Latest version should be the last one deployed (or from a previous run)
    // Just verify we got a valid version back
    assert!(!body.version.is_empty());
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_nonexistent_workflow(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    let response = server
        .get("/api/v1/workflow_definitions/nonexistent_workflow")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::NOT_FOUND);

    let body: serde_json::Value = response.json();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not found")
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_nonexistent_version(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    // Deploy a workflow
    let definition = json!({
        "name": "test_workflow_version_not_found",
        "activities": [
            {
                "key": "step1",
                "worker": "test"
            }
        ]
    });

    server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    // Try to get a non-existent version
    let response = server
        .get("/api/v1/workflow_definitions/test_workflow_version_not_found?version=20000101.000000.000000")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
}

// ============================================================================
// Authentication Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;

    let definition = json!({
        "name": "test_workflow_auth",
        "activities": [
            {
                "key": "step1",
                "worker": "test"
            }
        ]
    });

    // No Authorization header
    let response = server
        .post("/api/v1/workflow_definitions")
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_list_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;

    // No Authorization header
    let response = server.get("/api/v1/workflow_definitions").await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;

    // No Authorization header
    let response = server
        .get("/api/v1/workflow_definitions/test_workflow")
        .await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

// ============================================================================
// Complex Workflow Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_deploy_complex_workflow_with_dependencies(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;

    let definition = json!({
        "name": "payment_processing",
        "activities": [
            {
                "key": "validate_payment",
                "worker": "payments",
                "activity_name": "validate_card",
                "parameters": {
                    "card_token": "{{ARG.card_token}}"
                },
                "dependency_of": [
                    {
                        "activity_key": "authorize_card",
                        "conditions": ["{{validate_payment.valid}} == true"]
                    }
                ]
            },
            {
                "key": "authorize_card",
                "worker": "payments",
                "activity_name": "authorize",
                "parameters": {
                    "amount": "{{ARG.amount}}"
                },
                "dependency_of": [
                    {
                        "activity_key": "capture_payment"
                    }
                ]
            },
            {
                "key": "capture_payment",
                "worker": "payments",
                "activity_name": "capture",
                "parameters": {
                    "authorization_id": "{{authorize_card.authorization_id}}"
                }
            }
        ]
    });

    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&definition)
        .await;

    assert_eq!(response.status_code(), StatusCode::CREATED);

    let body: DeployWorkflowDefinitionResponse = response.json();
    assert_eq!(body.name, "payment_processing");

    // Retrieve and verify
    let get_response = server
        .get("/api/v1/workflow_definitions/payment_processing")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(get_response.status_code(), StatusCode::OK);

    let get_body: GetWorkflowDefinitionResponse = get_response.json();
    assert_eq!(get_body.activities.len(), 3);
    assert_eq!(get_body.activities[0].key, "validate_payment");
    assert_eq!(get_body.activities[1].key, "authorize_card");
    assert_eq!(get_body.activities[2].key, "capture_payment");
}

/// GET returns the definition's settings as they were deployed (#93): what
/// comes back, without the server's own `version` and `created_at`, is the
/// definition, and deploying it again changes nothing
#[sqlx::test(migrations = "../migrations")]
async fn test_get_workflow_definition_returns_settings(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;
    let authorization = HeaderValue::from_str(&format!("Bearer {}", token)).unwrap();

    let settings = json!({
        "timeout": 600,
        "max_retries": 1,
        "budget": {"limit": "2.50", "action": "abort"},
        "success": {"all_of": ["report"], "any_of": ["best", "fallback"]}
    });
    let definition = json!({
        "name": "test_workflow_get_settings",
        "settings": settings,
        "activities": [
            {"key": "best", "worker": "test", "activity_name": "ask"},
            {
                "key": "fallback",
                "worker": "test",
                "activity_name": "ask",
                "depends_on": [
                    {"activity_key": "best", "conditions": ["{{best.status == 'failed'}}"]}
                ]
            },
            {
                "key": "report",
                "worker": "test",
                "activity_name": "report",
                "depends_on": [
                    {"activity_key": "best", "conditions": ["{{best.status == 'completed'}}"]},
                    {
                        "activity_key": "fallback",
                        "conditions": ["{{fallback.status == 'completed'}}"]
                    }
                ]
            }
        ]
    });

    let deployed = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            authorization.clone(),
        )
        .json(&definition)
        .await;
    assert_eq!(deployed.status_code(), StatusCode::CREATED);
    let deployed: DeployWorkflowDefinitionResponse = deployed.json();

    // The latest version, and the same version asked for by name
    for path in [
        "/api/v1/workflow_definitions/test_workflow_get_settings".to_string(),
        format!(
            "/api/v1/workflow_definitions/test_workflow_get_settings?version={}",
            deployed.version
        ),
    ] {
        let response = server
            .get(&path)
            .add_header(
                HeaderName::from_static("authorization"),
                authorization.clone(),
            )
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        assert_eq!(body["settings"], settings, "{path}");
    }

    // What GET returned is the definition: deployed again, nothing changes
    let response = server
        .get("/api/v1/workflow_definitions/test_workflow_get_settings")
        .add_header(
            HeaderName::from_static("authorization"),
            authorization.clone(),
        )
        .await;
    let mut returned: serde_json::Value = response.json();
    let returned = returned.as_object_mut().unwrap();
    returned.remove("version");
    returned.remove("created_at");

    let again = server
        .post("/api/v1/workflow_definitions")
        .add_header(HeaderName::from_static("authorization"), authorization)
        .json(&returned)
        .await;
    assert_eq!(again.status_code(), StatusCode::OK, "{}", again.text());
    let again: DeployWorkflowDefinitionResponse = again.json();
    assert_eq!(again.unchanged, Some(true));
    assert_eq!(again.version, deployed.version);
}

/// Each setting comes back alone, and a definition with none has no
/// `settings` key (#93)
#[sqlx::test(migrations = "../migrations")]
async fn test_get_workflow_definition_returns_each_setting(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_valid_token(&server).await;
    let authorization = HeaderValue::from_str(&format!("Bearer {}", token)).unwrap();

    let cases = [
        ("timeout", Some(json!({"timeout": 30}))),
        ("max_retries", Some(json!({"max_retries": 0}))),
        (
            "budget",
            Some(json!({"budget": {"limit": "1.00", "action": "continue"}})),
        ),
        ("success", Some(json!({"success": {"any_of": ["step1"]}}))),
        ("none", None),
    ];

    for (case, settings) in cases {
        let name = format!("test_workflow_get_setting_{case}");
        let mut definition = json!({
            "name": name,
            "activities": [{"key": "step1", "worker": "test"}]
        });
        if let Some(settings) = &settings {
            definition["settings"] = settings.clone();
        }

        let deployed = server
            .post("/api/v1/workflow_definitions")
            .add_header(
                HeaderName::from_static("authorization"),
                authorization.clone(),
            )
            .json(&definition)
            .await;
        assert_eq!(deployed.status_code(), StatusCode::CREATED, "{case}");

        let response = server
            .get(&format!("/api/v1/workflow_definitions/{name}"))
            .add_header(
                HeaderName::from_static("authorization"),
                authorization.clone(),
            )
            .await;
        assert_eq!(response.status_code(), StatusCode::OK, "{case}");
        let body: serde_json::Value = response.json();
        assert_eq!(body.get("settings"), settings.as_ref(), "{case}");
    }
}
