// ============================================================================
// Template errors fail the activity whose template is bad (#19 [template-hang])
//
// A template that cannot be resolved (here: a reference to a step that has
// not run, under strict undefined) fails its own activity, not the upstream
// completion event, and skips cascade so the workflow ends.
// ============================================================================

mod common;

use kruxiaflow_core::activity::{ActivityWorkerService, PendingActivityRecord};
use kruxiaflow_core::events::{EventSource, NewWorkflowEvent, WorkflowEventType, WorkflowStatus};
use kruxiaflow_core::orchestrator::{
    OrchestratorConfig,
    workflow_state::{WorkflowActivityStatus, WorkflowState, load_materialized_state},
};
use kruxiaflow_core::queue::{ActivityQueue, PostgresQueue, QueueConfig};
use kruxiaflow_core::workflow::WorkflowDefinition;
use kruxiaflow_core::{PostgresSubscriptionService, SubscriptionService};
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

async fn insert_workflow_definition(pool: &PgPool, definition: &WorkflowDefinition) -> Uuid {
    let activities_json =
        serde_json::to_value(&definition.activities).expect("Failed to serialize activities");
    let settings_json = definition
        .settings
        .as_ref()
        .map(|settings| serde_json::to_value(settings).expect("Failed to serialize settings"));
    sqlx::query_scalar(
        "INSERT INTO workflow_definitions (name, activities, settings) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(&definition.name)
    .bind(activities_json)
    .bind(settings_json)
    .fetch_one(pool)
    .await
    .expect("Failed to insert workflow definition")
}

/// Runs a workflow through the real orchestrator, completing whatever is
/// pending until nothing is. Every event must process without error: a
/// template error is not an event-processing failure.
async fn run_workflow(pool: &PgPool, yaml: &str) -> WorkflowState {
    run_workflow_with_id(pool, yaml).await.1
}

async fn run_workflow_with_id(pool: &PgPool, yaml: &str) -> (Uuid, WorkflowState) {
    let definition = WorkflowDefinition::from_yaml(yaml).expect("valid definition");
    let definition_id = insert_workflow_definition(pool, &definition).await;
    let workflow_id = Uuid::now_v7();

    let event_source: Arc<dyn EventSource> = Arc::new(common::settled_event_source(pool.clone()));
    let activity_queue: Arc<dyn kruxiaflow_core::queue::ActivityQueue> =
        Arc::new(PostgresQueue::new(pool.clone(), QueueConfig::default()));
    let subscription_service: Arc<dyn SubscriptionService> =
        Arc::new(PostgresSubscriptionService::new(pool.clone()));
    let config = OrchestratorConfig::new(pool.clone());

    event_source
        .publish(NewWorkflowEvent {
            workflow_id,
            event_type: WorkflowEventType::WorkflowCreated,
            activity_key: None,
            payload: json!({
                "definition_name": definition.name,
                "workflow_definition_id": definition_id,
            }),
            iteration: None,
        })
        .await
        .unwrap();

    for _ in 0..20 {
        loop {
            let events = event_source.poll("orchestrator").await.unwrap();
            if events.is_empty() {
                break;
            }
            for event in events {
                kruxiaflow_core::orchestrator::orchestrator::process_workflow_event(
                    &event,
                    &event_source,
                    &activity_queue,
                    &subscription_service,
                    &config,
                )
                .await
                .unwrap_or_else(|e| {
                    panic!("{:?} must process cleanly, got: {e}", event.event_type)
                });
                event_source
                    .update_position("orchestrator", event.cursor())
                    .await
                    .unwrap();
            }
        }

        let mut tx = pool.begin().await.unwrap();
        let state = load_materialized_state(&mut tx, workflow_id).await.unwrap();
        tx.commit().await.unwrap();

        // Completions carry the iteration for loop activities, as a worker's
        // do; without it a later round's completion would be dropped as a
        // duplicate of the first
        let pending: Vec<(String, Option<i32>)> = state
            .activities
            .values()
            .filter(|a| a.status == WorkflowActivityStatus::Pending)
            .map(|a| {
                let is_loop = definition
                    .activities
                    .iter()
                    .any(|d| d.key == a.key && d.is_loop_activity);
                (a.key.clone(), is_loop.then_some(a.iteration as i32))
            })
            .collect();
        if pending.is_empty() {
            return (workflow_id, state);
        }
        for (key, iteration) in pending {
            event_source
                .publish(NewWorkflowEvent {
                    workflow_id,
                    event_type: WorkflowEventType::ActivityCompleted,
                    activity_key: Some(key),
                    payload: json!({"outputs": {"result": {"value": 1}}}),
                    iteration,
                })
                .await
                .unwrap();
        }
    }
    panic!("workflow did not settle");
}

fn status(state: &WorkflowState, key: &str) -> WorkflowActivityStatus {
    state.activities[key].status
}

/// The issue's reproduction: first → second (references `later`, which has
/// not run) → later
#[sqlx::test(migrations = "../migrations")]
async fn test_bad_template_fails_its_own_activity_and_the_workflow(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: template_hang_repro
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: second
    worker: test
    activity_name: echo
    parameters:
      value: "{{ later.result.value }}"
    depends_on: [first]
  - key: later
    worker: test
    activity_name: echo
    depends_on: [second]
"#,
    )
    .await;

    assert_eq!(
        status(&state, "first"),
        WorkflowActivityStatus::Completed,
        "the upstream step succeeded"
    );
    assert_eq!(status(&state, "second"), WorkflowActivityStatus::Failed);
    let error = state.activities["second"]
        .error
        .as_deref()
        .unwrap_or_default();
    assert!(error.starts_with("TEMPLATE_ERROR:"), "{error}");
    assert!(
        error.contains("second"),
        "the error names the activity: {error}"
    );
    assert!(
        error.contains("undefined"),
        "the error says what is wrong: {error}"
    );
    assert_eq!(status(&state, "later"), WorkflowActivityStatus::Skipped);
    assert_eq!(
        state.status,
        WorkflowStatus::Failed,
        "the workflow fails instead of hanging"
    );
}

/// Skips cascade down a chain in one pass
#[sqlx::test(migrations = "../migrations")]
async fn test_skips_cascade_down_a_chain(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: skip_cascade
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: bad
    worker: test
    activity_name: echo
    parameters:
      value: "{{ nowhere.result.value }}"
    depends_on: [first]
  - key: a
    worker: test
    activity_name: echo
    depends_on: [bad]
  - key: b
    worker: test
    activity_name: echo
    depends_on: [a]
  - key: c
    worker: test
    activity_name: echo
    depends_on: [b]
  - key: nowhere
    worker: test
    activity_name: echo
    depends_on: [c]
"#,
    )
    .await;

    assert_eq!(status(&state, "bad"), WorkflowActivityStatus::Failed);
    for key in ["a", "b", "c", "nowhere"] {
        assert_eq!(
            status(&state, key),
            WorkflowActivityStatus::Skipped,
            "{key}"
        );
    }
    assert_eq!(state.status, WorkflowStatus::Failed);
}

/// The failure is an ordinary activity failure, so a `status == 'failed'`
/// branch can handle it, in a workflow whose success does not need the
/// activity that failed (#83)
#[sqlx::test(migrations = "../migrations")]
async fn test_failed_branch_runs_after_a_template_error(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: template_failure_branch
settings:
  success:
    any_of: [on_success, on_failure]
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: second
    worker: test
    activity_name: echo
    parameters:
      value: "{{ missing.result.value }}"
    depends_on: [first]
  - key: on_success
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: second
        conditions: ["{{ second.status == 'completed' }}"]
  - key: on_failure
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: second
        conditions: ["{{ second.status == 'failed' }}"]
  - key: missing
    worker: test
    activity_name: echo
    depends_on: [on_success]
"#,
    )
    .await;

    assert_eq!(status(&state, "second"), WorkflowActivityStatus::Failed);
    assert_eq!(
        status(&state, "on_failure"),
        WorkflowActivityStatus::Completed
    );
    assert_eq!(
        status(&state, "on_success"),
        WorkflowActivityStatus::Skipped
    );
    assert_eq!(status(&state, "missing"), WorkflowActivityStatus::Skipped);
    assert_eq!(state.status, WorkflowStatus::Completed);
}

/// A bad `delay` template fails the activity the same way
#[sqlx::test(migrations = "../migrations")]
async fn test_bad_delay_template_fails_its_own_activity(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: delay_template_error
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: wait
    worker: test
    activity_name: echo
    settings:
      delay: "{{ never.result.value }}"
    depends_on: [first]
  - key: never
    worker: test
    activity_name: echo
    depends_on: [wait]
"#,
    )
    .await;

    assert_eq!(status(&state, "first"), WorkflowActivityStatus::Completed);
    assert_eq!(status(&state, "wait"), WorkflowActivityStatus::Failed);
    let error = state.activities["wait"]
        .error
        .as_deref()
        .unwrap_or_default();
    assert!(
        error.starts_with("TEMPLATE_ERROR: Failed to resolve delay template for activity wait:"),
        "one prefix, naming the activity: {error}"
    );
    assert_eq!(status(&state, "never"), WorkflowActivityStatus::Skipped);
    assert_eq!(state.status, WorkflowStatus::Failed);
}

/// Events recorded for one activity, by type (runtime query: no offline
/// query cache entry needed)
async fn event_count(
    pool: &PgPool,
    workflow_id: Uuid,
    activity_key: &str,
    event_type: &str,
) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM workflow_events \
         WHERE workflow_id = $1 AND activity_key = $2 AND event_type::text = $3",
    )
    .bind(workflow_id)
    .bind(activity_key)
    .bind(event_type)
    .fetch_one(pool)
    .await
    .expect("count events")
}

/// The failed activity was never queued, so no ActivityScheduled is recorded
/// for it: only its ActivityFailed
#[sqlx::test(migrations = "../migrations")]
async fn test_no_activity_scheduled_event_for_a_template_failure(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let (workflow_id, state) = run_workflow_with_id(
        &pool,
        r#"
name: template_failure_events
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: second
    worker: test
    activity_name: echo
    parameters:
      value: "{{ later.result.value }}"
    depends_on: [first]
  - key: later
    worker: test
    activity_name: echo
    depends_on: [second]
"#,
    )
    .await;

    assert_eq!(status(&state, "second"), WorkflowActivityStatus::Failed);
    assert_eq!(
        event_count(&pool, workflow_id, "second", "ActivityScheduled").await,
        0
    );
    assert_eq!(
        event_count(&pool, workflow_id, "second", "ActivityFailed").await,
        1
    );
    assert_eq!(
        event_count(&pool, workflow_id, "first", "ActivityScheduled").await,
        1
    );
}

/// A dependency condition that cannot be evaluated fails the activity that
/// carries it, the same way as a bad parameter template, instead of failing
/// the upstream activity's completion event
#[sqlx::test(migrations = "../migrations")]
async fn test_bad_condition_template_fails_its_own_activity(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: condition_template_error
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: gate
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: first
        conditions: ["{{ later.result.value == 1 }}"]
  - key: later
    worker: test
    activity_name: echo
    depends_on: [gate]
"#,
    )
    .await;

    assert_eq!(
        status(&state, "first"),
        WorkflowActivityStatus::Completed,
        "the upstream step succeeded"
    );
    assert_eq!(status(&state, "gate"), WorkflowActivityStatus::Failed);
    let error = state.activities["gate"]
        .error
        .as_deref()
        .unwrap_or_default();
    assert!(error.starts_with("TEMPLATE_ERROR:"), "{error}");
    assert!(
        error.contains("condition"),
        "the error says it was a condition: {error}"
    );
    assert_eq!(status(&state, "later"), WorkflowActivityStatus::Skipped);
    assert_eq!(state.status, WorkflowStatus::Failed);
}

/// A condition on a skipped step that doesn't read its status is not
/// evaluated (#78): `classify` is skipped (its own condition is false), and
/// `act`'s condition reads `classify.result`, which a skipped step does not
/// have. `act` requires `classify` to have completed, so it is skipped, with
/// no template error, and the workflow completes.
#[sqlx::test(migrations = "../migrations")]
async fn test_condition_on_a_skipped_step_result_skips_its_activity(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: result_after_skip
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: classify
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: first
        conditions: ["{{ first.result.value == 2 }}"]
  - key: act
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: classify
        conditions: ["{{ classify.result.value == 1 }}"]
"#,
    )
    .await;

    assert_eq!(status(&state, "first"), WorkflowActivityStatus::Completed);
    assert_eq!(status(&state, "classify"), WorkflowActivityStatus::Skipped);
    assert_eq!(status(&state, "act"), WorkflowActivityStatus::Skipped);
    assert_eq!(state.activities["act"].error, None);
    assert_eq!(state.status, WorkflowStatus::Completed);
}

/// A condition that can only be evaluated after an earlier skip in the same
/// pass: `classify` is skipped (its own condition is false), which makes it
/// terminal. `act`'s condition reads `classify.status`, so it is evaluated
/// (#78), and then refers to its result, which a skipped step does not have.
/// The skip pass must fail `act` rather than leave it NotScheduled with
/// nothing left to wake it.
#[sqlx::test(migrations = "../migrations")]
async fn test_condition_unresolvable_after_a_skip_fails_its_activity(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: unresolvable_after_skip
activities:
  - key: first
    worker: test
    activity_name: echo
  - key: classify
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: first
        conditions: ["{{ first.result.value == 2 }}"]
  - key: act
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: classify
        conditions: ["{{ classify.status == 'skipped' and classify.result.value == 1 }}"]
"#,
    )
    .await;

    assert_eq!(status(&state, "first"), WorkflowActivityStatus::Completed);
    assert_eq!(status(&state, "classify"), WorkflowActivityStatus::Skipped);
    assert_eq!(
        status(&state, "act"),
        WorkflowActivityStatus::Failed,
        "not left NotScheduled"
    );
    assert!(
        state.activities["act"]
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("TEMPLATE_ERROR:")
    );
    assert_eq!(state.status, WorkflowStatus::Failed);
}

/// A template error in a later round of a loop fails that round's activity:
/// `tail`'s template resolves in round 1 and refers to a missing value from
/// round 2 on. The failure event carries the round's iteration, so it is
/// not mistaken for a duplicate of an earlier event, and the workflow fails
/// instead of hanging.
#[sqlx::test(migrations = "../migrations")]
async fn test_template_error_in_a_later_loop_round_fails_that_round(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: loop_round_template_error
activities:
  - key: head
    worker: test
    activity_name: echo
    settings:
      iteration_limit: 3
    depends_on:
      - activity_key: tail
        conditions: ["{{ tail.result.value == 1 }}"]
  - key: tail
    worker: test
    activity_name: echo
    parameters:
      value: "{% if tail.status == 'completed' %}{{ head.result.missing }}{% else %}ok{% endif %}"
    depends_on: [head]
"#,
    )
    .await;

    assert_eq!(status(&state, "tail"), WorkflowActivityStatus::Failed);
    let error = state.activities["tail"]
        .error
        .as_deref()
        .unwrap_or_default();
    assert!(error.starts_with("TEMPLATE_ERROR:"), "{error}");
    assert_eq!(state.activities["head"].iteration, 2, "failed in round 2");
    assert_eq!(state.status, WorkflowStatus::Failed);
}

/// A condition may read a sibling dependency that completes later. It is
/// evaluated only once every dependency is terminal, so the order the
/// dependencies complete in does not matter: here `a` completes a round
/// before `b`, and `target` runs once `b` has.
#[sqlx::test(migrations = "../migrations")]
async fn test_condition_on_a_later_sibling_dependency_waits_for_it(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let state = run_workflow(
        &pool,
        r#"
name: condition_on_a_later_sibling
activities:
  - key: a
    worker: test
    activity_name: echo
  - key: slow
    worker: test
    activity_name: echo
  - key: b
    worker: test
    activity_name: echo
    depends_on: [slow]
  - key: target
    worker: test
    activity_name: echo
    depends_on:
      - activity_key: a
        conditions: ["{{ b.result.value == 1 }}"]
      - b
"#,
    )
    .await;

    assert_eq!(
        status(&state, "target"),
        WorkflowActivityStatus::Completed,
        "error: {:?}",
        state.activities["target"].error
    );
    assert_eq!(state.status, WorkflowStatus::Completed);
}

/// The budget check on an LLM activity's retry resolves its parameters
/// again. If they no longer resolve (here the secret they use is gone, as
/// after an orchestrator restart without it), the activity fails with
/// `TEMPLATE_ERROR` and its queued retry is cancelled; the failure event
/// itself processes cleanly.
#[sqlx::test(migrations = "../migrations")]
async fn test_retry_whose_template_no_longer_resolves_fails_the_activity(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let definition = WorkflowDefinition::from_yaml(
        r#"
name: retry_template_error
activities:
  - key: ask
    worker: test
    activity_name: llm_prompt
    parameters:
      prompt: "Token {{ SECRET.token }}"
"#,
    )
    .expect("valid definition");
    let definition_id = insert_workflow_definition(&pool, &definition).await;
    let workflow_id = Uuid::now_v7();

    let event_source: Arc<dyn EventSource> = Arc::new(common::settled_event_source(pool.clone()));
    let activity_queue: Arc<dyn kruxiaflow_core::queue::ActivityQueue> =
        Arc::new(PostgresQueue::new(pool.clone(), QueueConfig::default()));
    let subscription_service: Arc<dyn SubscriptionService> =
        Arc::new(PostgresSubscriptionService::new(pool.clone()));
    let mut with_secret = OrchestratorConfig::new(pool.clone());
    with_secret
        .secrets
        .insert("token".to_string(), "t0ken".to_string());
    let without_secret = OrchestratorConfig::new(pool.clone());

    let process_all = |config: &OrchestratorConfig| {
        let event_source = event_source.clone();
        let activity_queue = activity_queue.clone();
        let subscription_service = subscription_service.clone();
        let config = config.clone();
        async move {
            loop {
                let events = event_source.poll("orchestrator").await.unwrap();
                if events.is_empty() {
                    break;
                }
                for event in events {
                    kruxiaflow_core::orchestrator::orchestrator::process_workflow_event(
                        &event,
                        &event_source,
                        &activity_queue,
                        &subscription_service,
                        &config,
                    )
                    .await
                    .unwrap_or_else(|e| {
                        panic!("{:?} must process cleanly, got: {e}", event.event_type)
                    });
                    event_source
                        .update_position("orchestrator", event.cursor())
                        .await
                        .unwrap();
                }
            }
        }
    };

    event_source
        .publish(NewWorkflowEvent {
            workflow_id,
            event_type: WorkflowEventType::WorkflowCreated,
            activity_key: None,
            payload: json!({
                "definition_name": definition.name,
                "workflow_definition_id": definition_id,
            }),
            iteration: None,
        })
        .await
        .unwrap();
    process_all(&with_secret).await;

    event_source
        .publish(NewWorkflowEvent {
            workflow_id,
            event_type: WorkflowEventType::ActivityFailed,
            activity_key: Some("ask".to_string()),
            payload: json!({"error_message": "rate limited", "will_retry": true, "attempt": 1}),
            iteration: None,
        })
        .await
        .unwrap();
    process_all(&without_secret).await;

    let mut tx = pool.begin().await.unwrap();
    let state = load_materialized_state(&mut tx, workflow_id).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(status(&state, "ask"), WorkflowActivityStatus::Failed);
    let error = state.activities["ask"].error.as_deref().unwrap_or_default();
    assert!(error.starts_with("TEMPLATE_ERROR:"), "{error}");
    assert_eq!(state.status, WorkflowStatus::Failed);
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM activity_queue WHERE workflow_id = $1 AND status = 'pending'",
    )
    .bind(workflow_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued, 0, "the queued retry is cancelled");
}

/// An LLM step whose parameters use a secret, retried immediately on a
/// retryable failure, driven through the real queue, worker service and
/// orchestrator. The orchestrator runs with the secret until the first
/// attempt is scheduled, and without it afterwards.
struct RetryHarness {
    pool: PgPool,
    workflow_id: Uuid,
    event_source: Arc<dyn EventSource>,
    activity_queue: Arc<dyn ActivityQueue>,
    subscription_service: Arc<dyn SubscriptionService>,
    worker: ActivityWorkerService,
    without_secret: OrchestratorConfig,
}

const RETRY_WORKER_ID: &str = "worker-1";

impl RetryHarness {
    async fn start(pool: PgPool) -> Self {
        let definition = WorkflowDefinition::from_yaml(
            r#"
name: claimed_retry_template_error
activities:
  - key: ask
    worker: test
    activity_name: llm_prompt
    parameters:
      prompt: "Token {{ SECRET.token }}"
    settings:
      retry:
        max_attempts: 3
        strategy: fixed
        base_seconds: 0
"#,
        )
        .expect("valid definition");
        let definition_id = insert_workflow_definition(&pool, &definition).await;
        let event_source: Arc<dyn EventSource> =
            Arc::new(common::settled_event_source(pool.clone()));
        let activity_queue: Arc<dyn ActivityQueue> =
            Arc::new(PostgresQueue::new(pool.clone(), QueueConfig::default()));
        let mut with_secret = OrchestratorConfig::new(pool.clone());
        with_secret
            .secrets
            .insert("token".to_string(), "t0ken".to_string());
        let harness = Self {
            workflow_id: Uuid::now_v7(),
            worker: ActivityWorkerService::new(activity_queue.clone(), event_source.clone()),
            subscription_service: Arc::new(PostgresSubscriptionService::new(pool.clone())),
            without_secret: OrchestratorConfig::new(pool.clone()),
            event_source,
            activity_queue,
            pool,
        };

        harness
            .event_source
            .publish(NewWorkflowEvent {
                workflow_id: harness.workflow_id,
                event_type: WorkflowEventType::WorkflowCreated,
                activity_key: None,
                payload: json!({
                    "definition_name": definition.name,
                    "workflow_definition_id": definition_id,
                }),
                iteration: None,
            })
            .await
            .unwrap();
        harness.process_all(&with_secret).await;
        harness
    }

    /// Processes every event in the stream; each must process cleanly
    async fn process_all(&self, config: &OrchestratorConfig) {
        loop {
            let events = self.event_source.poll("orchestrator").await.unwrap();
            if events.is_empty() {
                break;
            }
            for event in events {
                kruxiaflow_core::orchestrator::orchestrator::process_workflow_event(
                    &event,
                    &self.event_source,
                    &self.activity_queue,
                    &self.subscription_service,
                    config,
                )
                .await
                .unwrap_or_else(|e| {
                    panic!("{:?} must process cleanly, got: {e}", event.event_type)
                });
                self.event_source
                    .update_position("orchestrator", event.cursor())
                    .await
                    .unwrap();
            }
        }
    }

    async fn process_without_secret(&self) {
        self.process_all(&self.without_secret).await;
    }

    /// Claims the step's queue row, as a worker does
    async fn claim(&self) -> PendingActivityRecord {
        let mut claimed = self
            .worker
            .poll_activities("test", RETRY_WORKER_ID, 10)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1, "exactly one attempt is claimable");
        claimed.remove(0)
    }

    async fn fail(&self, activity_id: Uuid) -> bool {
        self.worker
            .fail_activity(
                activity_id,
                RETRY_WORKER_ID.to_string(),
                "RATE_LIMITED".to_string(),
                "rate limited".to_string(),
                true,
                None,
                None,
            )
            .await
            .unwrap()
    }

    async fn complete(&self, activity_id: Uuid) {
        self.worker
            .complete_activity(
                activity_id,
                RETRY_WORKER_ID.to_string(),
                json!({"result": {"value": 2}}),
                None,
                None,
            )
            .await
            .unwrap();
    }

    async fn state(&self) -> WorkflowState {
        let mut tx = self.pool.begin().await.unwrap();
        let state = load_materialized_state(&mut tx, self.workflow_id)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        state
    }

    /// The step's queue row: (status, retry_count)
    async fn queue_row(&self) -> (String, i32) {
        sqlx::query_as(
            "SELECT status::text, retry_count FROM activity_queue WHERE workflow_id = $1",
        )
        .bind(self.workflow_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// Every orchestrator-published `TEMPLATE_ERROR` failure of the step
    async fn template_error_events(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM workflow_events
             WHERE workflow_id = $1 AND event_type = 'ActivityFailed'
               AND payload->>'error_code' = 'TEMPLATE_ERROR'",
        )
        .bind(self.workflow_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

fn assert_template_error(state: &WorkflowState) {
    assert_eq!(status(state, "ask"), WorkflowActivityStatus::Failed);
    let error = state.activities["ask"].error.as_deref().unwrap_or_default();
    assert!(error.starts_with("TEMPLATE_ERROR:"), "{error}");
    assert!(state.activities["ask"].outputs.is_none());
    assert_eq!(state.status, WorkflowStatus::Failed);
}

/// A worker claims the retry before the orchestrator handles the first
/// attempt's failure, so there is no pending retry to cancel. The step
/// fails with `TEMPLATE_ERROR`, and the claimed attempt's later completion
/// is ignored: the step stays failed with no outputs.
#[sqlx::test(migrations = "../migrations")]
async fn test_claimed_retry_completing_after_its_template_error_is_ignored(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let harness = RetryHarness::start(pool).await;

    let first = harness.claim().await;
    assert_eq!(
        first.parameters["prompt"], "Token t0ken",
        "the queued row holds parameters resolved at scheduling"
    );
    assert!(harness.fail(first.id).await, "the queue requeues the retry");
    let retry = harness.claim().await;
    assert_eq!(retry.id, first.id, "the retry is the same queue row");
    assert_eq!(
        retry.parameters["prompt"], "Token t0ken",
        "the retry runs on the parameters resolved at scheduling"
    );

    harness.process_without_secret().await;
    assert_template_error(&harness.state().await);
    assert_eq!(harness.queue_row().await.0, "running", "the claim survives");

    harness.complete(retry.id).await;
    harness.process_without_secret().await;

    let state = harness.state().await;
    assert_template_error(&state);
    assert_eq!(state.activities["ask"].attempt, 2);
    assert_eq!(harness.queue_row().await, ("completed".to_string(), 1));
    assert_eq!(harness.template_error_events().await, 1);
}

/// The retry completes before the orchestrator handles the first attempt's
/// failure. The completion is processed first, so the step completes with
/// the retry's outputs; the `TEMPLATE_ERROR` failure published while
/// handling the first failure then arrives for a completed step and is
/// ignored.
#[sqlx::test(migrations = "../migrations")]
async fn test_retry_completed_before_its_template_error_completes_the_step(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let harness = RetryHarness::start(pool).await;

    let first = harness.claim().await;
    assert!(harness.fail(first.id).await, "the queue requeues the retry");
    let retry = harness.claim().await;
    harness.complete(retry.id).await;

    harness.process_without_secret().await;

    let state = harness.state().await;
    assert_eq!(status(&state, "ask"), WorkflowActivityStatus::Completed);
    let outputs = state.activities["ask"].outputs.as_ref().expect("outputs");
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].name, "result");
    assert_eq!(outputs[0].value, json!({"value": 2}));
    assert_eq!(state.status, WorkflowStatus::Completed);
    assert_eq!(harness.queue_row().await, ("completed".to_string(), 1));
    assert_eq!(
        harness.template_error_events().await,
        1,
        "the template failure is published, then ignored"
    );
}

/// A worker claims the retry before the orchestrator handles the first
/// attempt's failure, and the retry fails after the step has failed with
/// `TEMPLATE_ERROR`. That failure is ignored: the step keeps its
/// `TEMPLATE_ERROR` and the workflow stays failed. The queue has already
/// requeued a third attempt, and nothing cancels it: the workflow's failure
/// swept the queue while the retry was still claimed.
#[sqlx::test(migrations = "../migrations")]
async fn test_claimed_retry_failing_after_its_template_error_is_ignored(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let harness = RetryHarness::start(pool).await;

    let first = harness.claim().await;
    assert!(harness.fail(first.id).await, "the queue requeues the retry");
    let retry = harness.claim().await;

    harness.process_without_secret().await;
    assert_template_error(&harness.state().await);

    assert!(
        harness.fail(retry.id).await,
        "the queue requeues a third attempt"
    );
    harness.process_without_secret().await;

    let state = harness.state().await;
    assert_template_error(&state);
    assert_eq!(state.activities["ask"].attempt, 2);
    assert_eq!(harness.template_error_events().await, 1);
    assert_eq!(
        harness.queue_row().await,
        ("pending".to_string(), 2),
        "the third attempt stays claimable"
    );
}

/// The retry fails before the orchestrator handles the first attempt's
/// failure. Handling the first failure cancels the attempt the queue
/// requeued after the second, and handling the second publishes the same
/// `TEMPLATE_ERROR` failure again, which the event dedup drops. The step
/// fails with `TEMPLATE_ERROR` and nothing is left to run.
#[sqlx::test(migrations = "../migrations")]
async fn test_retry_failed_before_its_template_error_fails_the_step(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let harness = RetryHarness::start(pool).await;

    let first = harness.claim().await;
    assert!(harness.fail(first.id).await, "the queue requeues the retry");
    let retry = harness.claim().await;
    assert!(
        harness.fail(retry.id).await,
        "the queue requeues a third attempt"
    );

    harness.process_without_secret().await;

    let state = harness.state().await;
    assert_template_error(&state);
    assert_eq!(harness.template_error_events().await, 1);
    assert_eq!(
        harness.queue_row().await,
        ("failed".to_string(), 2),
        "the third attempt is cancelled before it runs"
    );
}
