//! A workflow's `max_retries` through the real orchestrator (#87).
//!
//! Each definition is parsed from YAML, stored by
//! `WorkflowDefinitionRepository` and submitted by `WorkflowService`, and its
//! `WorkflowCreated` event is processed by `process_workflow_event`: what is
//! asserted is the row the queue holds for each activity, which is what a
//! worker's failures are counted against.
mod common;

use kruxiaflow_core::events::EventSource;
use kruxiaflow_core::orchestrator::OrchestratorConfig;
use kruxiaflow_core::queue::{ActivityQueue, PostgresQueue, QueueConfig};
use kruxiaflow_core::workflow::{
    WorkflowDefinition, WorkflowDefinitionRepository, WorkflowService,
};
use kruxiaflow_core::{PostgresSubscriptionService, SubscriptionService};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::Arc;

/// What the queue holds for an activity: the retries it allows after the
/// first try, and the `retry` it was queued with
type Queued = BTreeMap<String, (i32, Value)>;

/// Deploy and submit a workflow, let the orchestrator schedule its first
/// activities, and return what was queued for each
async fn queued(pool: &PgPool, yaml: &str) -> Queued {
    let definition = WorkflowDefinition::from_yaml(yaml).expect("definition parses");
    let name = definition.name.clone();
    WorkflowDefinitionRepository::new(pool.clone())
        .store(definition)
        .await
        .expect("store definition");
    let created = WorkflowService::new(pool.clone())
        .submit_workflow(&name, None, json!({}), None, None)
        .await
        .expect("submit workflow");

    let event_source: Arc<dyn EventSource> = Arc::new(common::settled_event_source(pool.clone()));
    let queue: Arc<dyn ActivityQueue> =
        Arc::new(PostgresQueue::new(pool.clone(), QueueConfig::default()));
    let subscriptions: Arc<dyn SubscriptionService> =
        Arc::new(PostgresSubscriptionService::new(pool.clone()));
    let config = OrchestratorConfig::new(pool.clone());

    for event in event_source.poll("orchestrator").await.expect("poll") {
        kruxiaflow_core::orchestrator::orchestrator::process_workflow_event(
            &event,
            &event_source,
            &queue,
            &subscriptions,
            &config,
        )
        .await
        .expect("process event");
    }

    let rows: Vec<(String, i32, Option<Value>)> = sqlx::query_as(
        "SELECT activity_key, max_retries, settings -> 'retry' FROM activity_queue \
         WHERE workflow_id = $1",
    )
    .bind(created.id)
    .fetch_all(pool)
    .await
    .expect("queued activities");

    rows.into_iter()
        .map(|(key, max_retries, retry)| (key, (max_retries, retry.unwrap_or(Value::Null))))
        .collect()
}

/// An activity without `retry` takes the workflow's `max_retries`; one with
/// `retry` keeps its own
#[sqlx::test(migrations = "../migrations")]
async fn test_workflow_max_retries_is_queued_for_activities_without_retry(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let queued = queued(
        &pool,
        r#"
name: workflow_max_retries
settings:
  max_retries: 1
activities:
  - key: no_settings
    activity_name: echo
  - key: other_settings
    activity_name: echo
    settings:
      timeout_seconds: 30
  - key: own_retry
    activity_name: echo
    settings:
      retry:
        max_attempts: 5
        strategy: fixed
        base_seconds: 7
"#,
    )
    .await;

    assert_eq!(
        queued.keys().collect::<Vec<_>>(),
        ["no_settings", "other_settings", "own_retry"]
    );

    // One retry after the first try, with the default backoff
    for key in ["no_settings", "other_settings"] {
        let (max_retries, retry) = &queued[key];
        assert_eq!(*max_retries, 1, "{key}");
        assert_eq!(retry["max_attempts"], 2, "{key}: {retry}");
        assert_eq!(retry["strategy"], "exponential", "{key}: {retry}");
    }

    let (max_retries, retry) = &queued["own_retry"];
    assert_eq!(*max_retries, 4);
    assert_eq!(retry["max_attempts"], 5);
    assert_eq!(retry["strategy"], "fixed");
    assert_eq!(retry["base_seconds"], 7);
}

/// `max_retries: 0` is one try: before #87 it was accepted and the activity
/// was tried four times
#[sqlx::test(migrations = "../migrations")]
async fn test_workflow_max_retries_zero_is_one_try(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let queued = queued(
        &pool,
        r#"
name: no_retries
settings:
  max_retries: 0
activities:
  - key: step
    activity_name: echo
"#,
    )
    .await;

    let (max_retries, retry) = &queued["step"];
    assert_eq!(*max_retries, 0);
    assert_eq!(retry["max_attempts"], 1);
}

/// A definition that says nothing about retries leaves it to the queue
/// (`KRUXIAFLOW_QUEUE_DEFAULT_MAX_RETRIES`), and is queued without a `retry`
#[sqlx::test(migrations = "../migrations")]
async fn test_queue_default_applies_without_max_retries(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let queued = queued(
        &pool,
        r#"
name: queue_default
settings:
  timeout: 600
activities:
  - key: step
    activity_name: echo
"#,
    )
    .await;

    let (max_retries, retry) = &queued["step"];
    assert_eq!(
        *max_retries,
        QueueConfig::default().default_max_retries as i32
    );
    assert!(retry.is_null(), "{retry}");
}
