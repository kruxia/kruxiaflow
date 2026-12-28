//! Integration tests for output retrieval API
//!
//! Tests activity output, workflow output, and file download endpoints.

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use bcrypt::hash;
use kruxiaflow_api::dto::{
    DeleteWorkflowFilesResponse, GetActivityOutputResponse, GetWorkflowOutputResponse,
    UploadActivityFileResponse,
};
use kruxiaflow_api::handlers::workflows::SubmitWorkflowResponse;
use kruxiaflow_api::{AppState, AppStateBuild, app_router};
use kruxiaflow_core::PostgresSubscriptionService;
use kruxiaflow_core::WorkflowStatus;
use kruxiaflow_core::events::PostgresEventSource;
use kruxiaflow_core::queue::{PostgresQueue, QueueConfig};
use kruxiaflow_oauth::{AuthConfig, PostgresAuthService};
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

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
    sqlx::query(
        "INSERT INTO oauth_clients (client_id, client_secret_hash, name, created_at)
         VALUES ($1, $2, $3, NOW())
         ON CONFLICT (client_id) DO NOTHING",
    )
    .bind("test-client")
    .bind(hash("test-secret", 4).unwrap()) // min cost: real hashing strength is not under test
    .bind("Test Client")
    .execute(&pool)
    .await
    .expect("Failed to create test client");

    let queue = Arc::new(PostgresQueue::new(pool.clone(), QueueConfig::default()));
    let event_source = Arc::new(PostgresEventSource::new(pool.clone()));
    let workflow_storage = Arc::new(kruxiaflow_core::storage::PostgresStorage::new(pool.clone()));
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
        "0.3.0-test".to_string(),
        AppStateBuild {
            timestamp: "2025-12-05T00:00:00Z".to_string(),
            git_hash: "test123".to_string(),
        },
        vec!["workflows".to_string(), "testing".to_string()],
    )
}

/// Helper to create test server
async fn setup_test_server(pool: PgPool) -> TestServer {
    let state = setup_test_state(pool).await;
    let app = app_router(state);
    TestServer::new(app).expect("Failed to create test server")
}

/// Helper to get OAuth token
async fn get_test_token(server: &TestServer) -> String {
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

/// Helper to deploy a test workflow definition
async fn deploy_test_workflow(server: &TestServer, token: &str, name: &str) -> String {
    let response = server
        .post("/api/v1/workflow_definitions")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&json!({
            "name": name,
            "activities": [
                {
                    "key": "step1",
                    "worker": "test",
                    "activity_name": "echo",
                    "parameters": {}
                },
                {
                    "key": "step2",
                    "worker": "test",
                    "activity_name": "echo",
                    "parameters": {},
                    "depends_on": ["step1"]
                }
            ]
        }))
        .await;

    // Accept both 201 Created (new) and 200 OK (already exists/unchanged)
    if response.status_code() != StatusCode::CREATED && response.status_code() != StatusCode::OK {
        let error_text = response.text();
        panic!(
            "Workflow definition deployment failed with status {}: {}",
            response.status_code(),
            error_text
        );
    }

    let body: serde_json::Value = response.json();
    body["version"].as_str().unwrap().to_string()
}

/// Helper to submit a workflow
async fn submit_workflow(server: &TestServer, token: &str, def_name: &str) -> Uuid {
    let response = server
        .post("/api/v1/workflows")
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .json(&json!({
            "definition_name": def_name,
            "input": {"key": "value"}
        }))
        .await;

    if response.status_code() != StatusCode::CREATED {
        let error_text = response.text();
        panic!(
            "Workflow submission failed with status {}: {}",
            response.status_code(),
            error_text
        );
    }

    let body: SubmitWorkflowResponse = response.json();
    body.workflow_id
}

/// Helper to mark workflow as completed with activity outputs
async fn complete_workflow_with_output(pool: &PgPool, workflow_id: Uuid) {
    // Update workflow to completed status with activity outputs
    sqlx::query(
        r#"
        UPDATE workflows
        SET status = 'completed',
            activities = jsonb_set(
                jsonb_set(
                    activities,
                    '{step1}',
                    '{"status": "completed", "outputs": {"result": "step1 output"}, "completed_at": "2025-12-05T10:00:00Z", "depends_on": []}'::jsonb
                ),
                '{step2}',
                '{"status": "completed", "outputs": {"result": "step2 output"}, "completed_at": "2025-12-05T10:01:00Z", "depends_on": [{"activity_key": "step1"}]}'::jsonb
            ),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(workflow_id)
    .execute(pool)
    .await
    .expect("Failed to update workflow");
}

/// Helper to mark a single activity as completed
async fn complete_activity_with_output(pool: &PgPool, workflow_id: Uuid, activity_key: &str) {
    let output_json = json!({
        "status": "completed",
        "outputs": {"result": format!("{} output", activity_key)},
        "completed_at": "2025-12-05T10:00:00Z",
        "depends_on": []
    });

    sqlx::query(
        r#"
        UPDATE workflows
        SET activities = jsonb_set(activities, $2::text[], $3::jsonb),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(workflow_id)
    .bind([activity_key])
    .bind(output_json)
    .execute(pool)
    .await
    .expect("Failed to update activity");
}

/// Helper to add an activity in pending state (not completed)
async fn add_pending_activity(
    pool: &PgPool,
    workflow_id: Uuid,
    activity_key: &str,
    depends_on: Vec<&str>,
) {
    let deps: Vec<serde_json::Value> = depends_on
        .iter()
        .map(|k| json!({"activity_key": *k}))
        .collect();

    let state_json = json!({
        "status": "pending",
        "depends_on": deps
    });

    sqlx::query(
        r#"
        UPDATE workflows
        SET activities = jsonb_set(activities, $2::text[], $3::jsonb),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(workflow_id)
    .bind([activity_key])
    .bind(state_json)
    .execute(pool)
    .await
    .expect("Failed to add pending activity");
}

// ============================================================================
// Activity Output Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_get_activity_output_success(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_activity_output";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Complete the activity
    complete_activity_with_output(&pool, workflow_id, "step1").await;

    // Get activity output
    let response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/output",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::OK);

    let body: GetActivityOutputResponse = response.json();
    assert_eq!(body.workflow_id, workflow_id);
    assert_eq!(body.activity_key, "step1");
    assert!(body.output.is_some());
    assert_eq!(body.output.as_ref().unwrap()["result"], "step1 output");
}

/// Replace one activity's stored state.
async fn set_activity_state(
    pool: &PgPool,
    workflow_id: Uuid,
    activity_key: &str,
    state: serde_json::Value,
) {
    sqlx::query(
        "UPDATE workflows SET activities = jsonb_set(activities, $2::text[], $3::jsonb) WHERE id = $1",
    )
    .bind(workflow_id)
    .bind([activity_key])
    .bind(state)
    .execute(pool)
    .await
    .expect("Failed to set activity state");
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_activity_output_returns_every_loop_round(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_test_token(&server).await;
    let auth = HeaderValue::from_str(&format!("Bearer {}", token)).unwrap();

    let def_name = "test_activity_output_rounds";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;
    let url = format!("/api/v1/workflows/{workflow_id}/activities/step1/output");
    let get = |query: &str| {
        server
            .get(&format!("{url}{query}"))
            .add_header(HeaderName::from_static("authorization"), auth.clone())
    };

    // Three rounds; only round 1 returned `error`
    let looped = |status: &str| {
        json!({
            "status": status,
            "iteration": 3,
            "outputs": [{"name": "result", "type": "value", "value": "round 2"}],
            "iteration_outputs": {"result": ["round 0", "round 1", "round 2"], "error": ["oops"]},
            "iteration_output_rounds": {"result": [0, 1, 2], "error": [1]},
        })
    };
    let expected = json!([
        {"iteration": 0, "outputs": {"result": "round 0"}},
        {"iteration": 1, "outputs": {"result": "round 1", "error": "oops"}},
        {"iteration": 2, "outputs": {"result": "round 2"}},
    ]);

    // Between rounds, after a failure and at the end, the rounds are readable
    for status in ["pending", "failed", "skipped", "completed"] {
        set_activity_state(&pool, workflow_id, "step1", looped(status)).await;
        let response = get("?iterations=all").await;
        assert_eq!(response.status_code(), StatusCode::OK, "{status}");
        let body: serde_json::Value = response.json();
        assert_eq!(body["status"], status);
        assert_eq!(body["iterations"], expected, "{status}");
        assert_eq!(body["output"][0]["value"], "round 2");
        assert!(body["workflow_status"].is_string());
    }

    // Without the parameter nothing changes: no history, and an activity that
    // has not completed has no output
    let body: serde_json::Value = get("").await.json();
    assert!(body.get("iterations").is_none());
    assert!(body.get("workflow_status").is_none());
    set_activity_state(&pool, workflow_id, "step1", looped("pending")).await;
    assert_eq!(get("").await.status_code(), StatusCode::BAD_REQUEST);

    // An unknown value is refused
    assert_eq!(
        get("?iterations=some").await.status_code(),
        StatusCode::BAD_REQUEST
    );

    // An activity without a history has no `iterations`, and still has to
    // complete first
    complete_activity_with_output(&pool, workflow_id, "step1").await;
    let body: serde_json::Value = get("?iterations=all").await.json();
    assert!(body.get("iterations").is_none());
    add_pending_activity(&pool, workflow_id, "step1", vec![]).await;
    assert_eq!(
        get("?iterations=all").await.status_code(),
        StatusCode::BAD_REQUEST
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_activity_output_not_completed(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_activity_output_not_completed";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Add activity in pending state (not completed)
    add_pending_activity(&pool, workflow_id, "step1", vec![]).await;

    // Try to get output for non-completed activity
    let response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/output",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);

    let body: serde_json::Value = response.json();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not completed")
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_activity_output_workflow_not_found(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    let nonexistent_id = Uuid::now_v7();

    let response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/output",
            nonexistent_id
        ))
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
async fn test_get_activity_output_activity_not_found(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_activity_not_found";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Try to get output for non-existent activity
    let response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/nonexistent/output",
            workflow_id
        ))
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
async fn test_get_activity_output_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;

    let workflow_id = Uuid::now_v7();

    let response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/output",
            workflow_id
        ))
        .await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

// ============================================================================
// Workflow Output Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_get_workflow_output_success(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_workflow_output";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Complete the workflow
    complete_workflow_with_output(&pool, workflow_id).await;

    // Get workflow output
    let response = server
        .get(&format!("/api/v1/workflows/{}/output", workflow_id))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::OK);

    let body: GetWorkflowOutputResponse = response.json();
    assert_eq!(body.workflow_id, workflow_id);
    assert_eq!(body.status, WorkflowStatus::Completed);
    assert!(body.outputs.contains_key("step1"));
    assert!(body.outputs.contains_key("step2"));

    // step2 should be terminal (step1 is depended on by step2)
    assert!(body.terminal_outputs.contains(&"step2".to_string()));
    assert!(!body.terminal_outputs.contains(&"step1".to_string()));
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_workflow_output_not_completed(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow (not completed)
    let def_name = "test_workflow_output_not_completed";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Try to get output for non-completed workflow
    let response = server
        .get(&format!("/api/v1/workflows/{}/output", workflow_id))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);

    let body: serde_json::Value = response.json();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not completed")
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_workflow_output_not_found(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    let nonexistent_id = Uuid::now_v7();

    let response = server
        .get(&format!("/api/v1/workflows/{}/output", nonexistent_id))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_get_workflow_output_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;

    let workflow_id = Uuid::now_v7();

    let response = server
        .get(&format!("/api/v1/workflows/{}/output", workflow_id))
        .await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

// ============================================================================
// File Download Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_download_file_not_found(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_file_download";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Try to download non-existent file
    let response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/files/nonexistent.txt",
            workflow_id
        ))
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
async fn test_download_file_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;

    let workflow_id = Uuid::now_v7();

    let response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/files/test.txt",
            workflow_id
        ))
        .await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

// ============================================================================
// End-to-End Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_output_retrieval_end_to_end(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_test_token(&server).await;

    // Deploy workflow definition
    let def_name = "test_output_e2e";
    deploy_test_workflow(&server, &token, def_name).await;

    // Submit workflow
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Add both activities to the workflow state (simulating orchestrator scheduling)
    add_pending_activity(&pool, workflow_id, "step1", vec![]).await;
    add_pending_activity(&pool, workflow_id, "step2", vec!["step1"]).await;

    // Complete first activity only
    complete_activity_with_output(&pool, workflow_id, "step1").await;

    // Can get output for completed activity
    let response1 = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/output",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;
    assert_eq!(response1.status_code(), StatusCode::OK);

    // Cannot get output for incomplete activity (returns 400 Bad Request)
    let response2 = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step2/output",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;
    assert_eq!(response2.status_code(), StatusCode::BAD_REQUEST);

    // Cannot get workflow output (workflow not completed)
    let response3 = server
        .get(&format!("/api/v1/workflows/{}/output", workflow_id))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;
    assert_eq!(response3.status_code(), StatusCode::BAD_REQUEST);

    // Complete the workflow
    complete_workflow_with_output(&pool, workflow_id).await;

    // Now can get workflow output
    let response4 = server
        .get(&format!("/api/v1/workflows/{}/output", workflow_id))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;
    assert_eq!(response4.status_code(), StatusCode::OK);

    let body: GetWorkflowOutputResponse = response4.json();
    assert_eq!(body.outputs.len(), 2);
    assert!(body.terminal_outputs.contains(&"step2".to_string()));
}

// ============================================================================
// File Upload Tests
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn test_upload_file_success(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_file_upload";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Upload a file
    let file_content = b"Hello, World! This is a test file.";
    let response = server
        .post(&format!(
            "/api/v1/workflows/{}/activities/step1/files/test.txt",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .add_header(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/plain"),
        )
        .bytes(file_content.to_vec().into())
        .await;

    assert_eq!(response.status_code(), StatusCode::CREATED);

    let body: UploadActivityFileResponse = response.json();
    assert_eq!(body.workflow_id, workflow_id);
    assert_eq!(body.activity_key, "step1");
    assert_eq!(body.filename, "test.txt");
    assert_eq!(body.size, file_content.len() as i64);
    assert_eq!(body.content_type, Some("text/plain".to_string()));
}

#[sqlx::test(migrations = "../migrations")]
async fn test_upload_and_download_file_roundtrip(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_file_roundtrip";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Upload a JSONL file
    let file_content = br#"{"id":1,"text":"first passage"}
{"id":2,"text":"second passage"}
{"id":3,"text":"third passage"}"#;

    let upload_response = server
        .post(&format!(
            "/api/v1/workflows/{}/activities/step1/files/passages.jsonl",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .add_header(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/x-ndjson"),
        )
        .bytes(file_content.to_vec().into())
        .await;

    assert_eq!(upload_response.status_code(), StatusCode::CREATED);

    let upload_body: UploadActivityFileResponse = upload_response.json();
    assert_eq!(upload_body.filename, "passages.jsonl");
    assert_eq!(
        upload_body.content_type,
        Some("application/x-ndjson".to_string())
    );

    // Download the file
    let download_response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/files/passages.jsonl",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(download_response.status_code(), StatusCode::OK);
    assert_eq!(
        download_response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "application/x-ndjson"
    );
    assert_eq!(download_response.as_bytes().as_ref(), file_content);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_upload_file_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;

    let workflow_id = Uuid::now_v7();

    let response = server
        .post(&format!(
            "/api/v1/workflows/{}/activities/step1/files/test.txt",
            workflow_id
        ))
        .bytes(b"test content".to_vec().into())
        .await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_upload_file_binary_content(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_binary_upload";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Upload binary content (simulating PDF or image)
    let binary_content: Vec<u8> = (0..256).map(|i| i as u8).collect();

    let response = server
        .post(&format!(
            "/api/v1/workflows/{}/activities/step1/files/data.bin",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .add_header(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/octet-stream"),
        )
        .bytes(binary_content.clone().into())
        .await;

    assert_eq!(response.status_code(), StatusCode::CREATED);

    let body: UploadActivityFileResponse = response.json();
    assert_eq!(body.size, binary_content.len() as i64);

    // Verify download returns same content
    let download_response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/files/data.bin",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(download_response.status_code(), StatusCode::OK);
    assert_eq!(
        download_response.as_bytes().as_ref(),
        binary_content.as_slice()
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_upload_file_overwrite_existing(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;

    // Deploy and submit workflow
    let def_name = "test_file_overwrite";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;

    // Upload initial file
    let initial_content = b"initial content";
    let response1 = server
        .post(&format!(
            "/api/v1/workflows/{}/activities/step1/files/test.txt",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .bytes(initial_content.to_vec().into())
        .await;

    assert_eq!(response1.status_code(), StatusCode::CREATED);

    // Upload new content to same filename (overwrite)
    let new_content = b"updated content with more data";
    let response2 = server
        .post(&format!(
            "/api/v1/workflows/{}/activities/step1/files/test.txt",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .bytes(new_content.to_vec().into())
        .await;

    assert_eq!(response2.status_code(), StatusCode::CREATED);

    let body: UploadActivityFileResponse = response2.json();
    assert_eq!(body.size, new_content.len() as i64);

    // Verify download returns new content
    let download_response = server
        .get(&format!(
            "/api/v1/workflows/{}/activities/step1/files/test.txt",
            workflow_id
        ))
        .add_header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
        )
        .await;

    assert_eq!(download_response.status_code(), StatusCode::OK);
    assert_eq!(download_response.as_bytes().as_ref(), new_content);
}

// ============================================================================
// File Delete Tests (#64)
// ============================================================================

fn file_path(workflow_id: Uuid, activity_key: &str, filename: &str) -> String {
    format!("/api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}")
}

fn bearer(token: &str) -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static("authorization"),
        HeaderValue::from_str(&format!("Bearer {}", token)).unwrap(),
    )
}

async fn upload_file(server: &TestServer, token: &str, path: &str) {
    let (name, value) = bearer(token);
    let response = server
        .post(path)
        .add_header(name, value)
        .bytes(b"content".to_vec().into())
        .await;
    assert_eq!(response.status_code(), StatusCode::CREATED);
}

async fn download_status(server: &TestServer, token: &str, path: &str) -> StatusCode {
    let (name, value) = bearer(token);
    server.get(path).add_header(name, value).await.status_code()
}

async fn large_object_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM pg_largeobject_metadata")
        .fetch_one(pool)
        .await
        .expect("Failed to count large objects")
}

#[sqlx::test(migrations = "../migrations")]
async fn test_delete_file_removes_it_and_its_content(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_test_token(&server).await;
    let workflow_id = Uuid::now_v7();
    let one = file_path(workflow_id, "step1", "one.txt");
    let two = file_path(workflow_id, "step1", "two.txt");
    upload_file(&server, &token, &one).await;
    upload_file(&server, &token, &two).await;
    assert_eq!(large_object_count(&pool).await, 2);

    let (name, value) = bearer(&token);
    let response = server.delete(&one).add_header(name, value).await;

    assert_eq!(response.status_code(), StatusCode::NO_CONTENT);
    assert!(response.as_bytes().is_empty());
    assert_eq!(
        download_status(&server, &token, &one).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(large_object_count(&pool).await, 1);
    // The other file of the activity is untouched
    assert_eq!(download_status(&server, &token, &two).await, StatusCode::OK);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_delete_file_that_is_not_there(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;
    let workflow_id = Uuid::now_v7();
    let path = file_path(workflow_id, "step1", "one.txt");

    // A file that never was
    let (name, value) = bearer(&token);
    let response = server.delete(&path).add_header(name, value).await;
    assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = response.json();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("'one.txt' not found")
    );

    // A delete that succeeded, sent again
    upload_file(&server, &token, &path).await;
    let (name, value) = bearer(&token);
    let response = server.delete(&path).add_header(name, value).await;
    assert_eq!(response.status_code(), StatusCode::NO_CONTENT);
    let (name, value) = bearer(&token);
    let response = server.delete(&path).add_header(name, value).await;
    assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_delete_file_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;
    let path = file_path(Uuid::now_v7(), "step1", "one.txt");
    upload_file(&server, &token, &path).await;

    let response = server.delete(&path).await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        download_status(&server, &token, &path).await,
        StatusCode::OK
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn test_delete_workflow_files_removes_them_all_and_says_how_many(pool: PgPool) {
    let server = setup_test_server(pool.clone()).await;
    let token = get_test_token(&server).await;
    let workflow_id = Uuid::now_v7();
    let other_workflow = Uuid::now_v7();
    let files = [
        file_path(workflow_id, "step1", "one.txt"),
        file_path(workflow_id, "step1", "two.txt"),
        file_path(workflow_id, "step2", "three.txt"),
    ];
    for path in &files {
        upload_file(&server, &token, path).await;
    }
    let kept = file_path(other_workflow, "step1", "keep.txt");
    upload_file(&server, &token, &kept).await;

    let (name, value) = bearer(&token);
    let response = server
        .delete(&format!("/api/v1/workflows/{workflow_id}/files"))
        .add_header(name, value)
        .await;

    assert_eq!(response.status_code(), StatusCode::OK);
    let body: DeleteWorkflowFilesResponse = response.json();
    assert_eq!(body.workflow_id, workflow_id);
    assert_eq!(body.deleted, 3);
    for path in &files {
        assert_eq!(
            download_status(&server, &token, path).await,
            StatusCode::NOT_FOUND
        );
    }
    // Another workflow's file is untouched, and it is the only content left
    assert_eq!(
        download_status(&server, &token, &kept).await,
        StatusCode::OK
    );
    assert_eq!(large_object_count(&pool).await, 1);

    // Sent again, and for an id no workflow has: nothing to delete
    for id in [workflow_id, Uuid::now_v7()] {
        let (name, value) = bearer(&token);
        let response = server
            .delete(&format!("/api/v1/workflows/{id}/files"))
            .add_header(name, value)
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body: DeleteWorkflowFilesResponse = response.json();
        assert_eq!(body.deleted, 0);
    }
}

/// Only the files go: the workflow and what its activities put out are kept.
#[sqlx::test(migrations = "../migrations")]
async fn test_delete_workflow_files_keeps_the_workflow(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;
    let def_name = "test_delete_files_keeps_workflow";
    deploy_test_workflow(&server, &token, def_name).await;
    let workflow_id = submit_workflow(&server, &token, def_name).await;
    upload_file(&server, &token, &file_path(workflow_id, "step1", "one.txt")).await;

    let (name, value) = bearer(&token);
    let response = server
        .delete(&format!("/api/v1/workflows/{workflow_id}/files"))
        .add_header(name, value)
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);

    let (name, value) = bearer(&token);
    let response = server
        .get(&format!("/api/v1/workflows/{workflow_id}"))
        .add_header(name, value)
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_delete_workflow_files_requires_authentication(pool: PgPool) {
    let server = setup_test_server(pool).await;
    let token = get_test_token(&server).await;
    let workflow_id = Uuid::now_v7();
    let path = file_path(workflow_id, "step1", "one.txt");
    upload_file(&server, &token, &path).await;

    let response = server
        .delete(&format!("/api/v1/workflows/{workflow_id}/files"))
        .await;

    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        download_status(&server, &token, &path).await,
        StatusCode::OK
    );
}

/// The routes are in the API description clients are generated from.
#[sqlx::test(migrations = "../migrations")]
async fn test_delete_routes_are_in_the_openapi_description(pool: PgPool) {
    let server = setup_test_server(pool).await;

    let spec: serde_json::Value = server.get("/api/v1/openapi.json").await.json();

    let paths = &spec["paths"];
    assert!(
        paths["/api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}"]
            ["delete"]
            .is_object()
    );
    assert!(paths["/api/v1/workflows/{workflow_id}/files"]["delete"].is_object());
    assert!(spec["components"]["schemas"]["DeleteWorkflowFilesResponse"].is_object());
}
