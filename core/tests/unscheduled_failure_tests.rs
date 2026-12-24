//! A step on the failure branch of an activity the orchestrator does not
//! schedule (#79 [budget-failure-edge]).
//!
//! The orchestrator refuses to schedule an activity in three cases besides a
//! template error: a budget is reached, an LLM activity's estimate would pass
//! a budget, and a signal wait cannot be opened. In each the activity fails
//! through a terminal `ActivityFailed`, so a dependent whose condition picks
//! the failure (`"{{step.status == 'failed'}}"`) runs and the workflow ends.
//! In v0.13.0 the activity was set failed in place: the dependent was never
//! scheduled and the workflow stayed `running`.
//!
//! A step runs after a failure only in a workflow that can still succeed
//! (#83), so each definition names the failure branch as its success
//! (`settings.success`), and ends `completed`. Without that setting the
//! refusal fails the workflow at once: see `workflow_success_tests`.
//!
//! In each definition here the failure branch is the refused activity's only
//! dependent. A sibling that is skipped would hide the fault: a skip makes
//! the orchestrator evaluate the workflow once more, which schedules the
//! failure branch by accident.
//!
//! Each definition is stored by `WorkflowDefinitionRepository` and submitted
//! by `WorkflowService`, so the workflow's budget is the one production
//! records, and every event is processed by `process_workflow_event`.
mod common;

use async_trait::async_trait;
use kruxiaflow_core::events::{EventSource, NewWorkflowEvent, WorkflowEventType};
use kruxiaflow_core::orchestrator::{
    OrchestratorConfig,
    workflow_state::{WorkflowActivityStatus, WorkflowState, load_materialized_state},
};
use kruxiaflow_core::queue::{ActivityQueue, PostgresQueue, QueueConfig};
use kruxiaflow_core::subscription::{
    ActivitySubscription, ExpiredSubscription, NewSubscription, PostgresSubscriptionService,
    SignalOutcome, SignalRequest, SubscriptionError, SubscriptionService,
};
use kruxiaflow_core::workflow::{
    WorkflowDefinition, WorkflowDefinitionRepository, WorkflowService,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

/// The issue's workflow. `first` spends more than the workflow's budget, so
/// `second`, run by an external worker, is refused before it is scheduled.
/// `swept` is exempt from the budget and picks the failure.
const BUDGET_GATE: &str = r#"
name: budget_failure_edge
settings:
  budget:
    limit: 0.01
    action: abort
  success:
    all_of: [first, swept]
activities:
  - key: first
    worker: w
    activity_name: first
    outputs:
      - result
  - key: second
    worker: w
    activity_name: second
    outputs:
      - result
    depends_on:
      - first
  - key: swept
    worker: w
    activity_name: swept
    settings:
      budget:
        action: continue
    outputs:
      - result
    depends_on:
      - activity_key: second
        conditions:
          - "{{second.status == 'failed'}}"
"#;

/// Nothing has been spent, but the cheapest estimate of `ask` passes the
/// workflow's budget, so it is refused on its estimate. `swept` is not
/// budgeted (the `std` worker, not an LLM activity).
const LLM_ESTIMATE: &str = r#"
name: llm_estimate_failure_edge
settings:
  budget:
    limit: 0.000001
    action: abort
  success:
    all_of: [swept]
activities:
  - key: ask
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-sonnet-20241022
      prompt: "hello"
      max_tokens: 1000
    outputs:
      - result
  - key: swept
    activity_name: http_request
    outputs:
      - result
    depends_on:
      - activity_key: ask
        conditions:
          - "{{ask.status == 'failed'}}"
"#;

/// `gate` waits for a signal before it runs; `swept` picks its failure.
const SIGNAL_WAIT: &str = r#"
name: wait_failure_edge
settings:
  success:
    all_of: [swept]
activities:
  - key: gate
    activity_name: http_request
    settings:
      wait_for_signal:
        event_name: approval
    outputs:
      - result
  - key: swept
    activity_name: http_request
    outputs:
      - result
    depends_on:
      - activity_key: gate
        conditions:
          - "{{gate.status == 'failed'}}"
"#;

/// A subscription service that cannot open a wait, and is otherwise the
/// PostgreSQL one.
struct NoNewSubscriptions(PostgresSubscriptionService);

#[async_trait]
impl SubscriptionService for NoNewSubscriptions {
    async fn create_subscription(&self, _: NewSubscription) -> Result<Uuid, SubscriptionError> {
        Err(SubscriptionError::Database(sqlx::Error::Protocol(
            "subscriptions are refused in this test".to_string(),
        )))
    }

    async fn signal_activity(
        &self,
        request: SignalRequest,
    ) -> Result<Option<ActivitySubscription>, SubscriptionError> {
        self.0.signal_activity(request).await
    }

    async fn hold_signal(
        &self,
        request: SignalRequest,
    ) -> Result<SignalOutcome, SubscriptionError> {
        self.0.hold_signal(request).await
    }

    async fn release_signal(&self, subscription_id: Uuid) -> Result<(), SubscriptionError> {
        self.0.release_signal(subscription_id).await
    }

    async fn get_signal_data(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
    ) -> Result<Option<Value>, SubscriptionError> {
        self.0.get_signal_data(workflow_id, activity_key).await
    }

    async fn expire_subscriptions(
        &self,
        limit: i64,
    ) -> Result<Vec<ExpiredSubscription>, SubscriptionError> {
        self.0.expire_subscriptions(limit).await
    }

    async fn recover_expired(
        &self,
        limit: i64,
    ) -> Result<Vec<ExpiredSubscription>, SubscriptionError> {
        self.0.recover_expired(limit).await
    }

    async fn delete_subscription(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
    ) -> Result<(), SubscriptionError> {
        self.0.delete_subscription(workflow_id, activity_key).await
    }

    async fn delete_subscription_by_id(&self, id: Uuid) -> Result<(), SubscriptionError> {
        self.0.delete_subscription_by_id(id).await
    }
}

struct Run {
    pool: PgPool,
    wf: Uuid,
    es: Arc<dyn EventSource>,
    q: Arc<dyn ActivityQueue>,
    subs: Arc<dyn SubscriptionService>,
    cfg: OrchestratorConfig,
}

impl Run {
    /// Store and submit the definition, and process the events that follow
    async fn submit(pool: PgPool, yaml: &str, subs: Arc<dyn SubscriptionService>) -> Run {
        let def = WorkflowDefinition::from_yaml(yaml).expect("definition parses");
        WorkflowDefinitionRepository::new(pool.clone())
            .store(def.clone())
            .await
            .expect("store definition");
        let created = WorkflowService::new(pool.clone())
            .submit_workflow(&def.name, None, json!({}), None, None)
            .await
            .expect("submit workflow");
        let run = Run {
            es: Arc::new(common::settled_event_source(pool.clone())),
            q: Arc::new(PostgresQueue::new(pool.clone(), QueueConfig::default())),
            subs,
            cfg: OrchestratorConfig::new(pool.clone()),
            wf: created.id,
            pool,
        };
        run.process_all().await;
        run
    }

    /// Process events until none is left, the orchestrator's own included
    async fn process_all(&self) {
        loop {
            let events = self.es.poll("orchestrator").await.unwrap();
            if events.is_empty() {
                break;
            }
            for e in events {
                kruxiaflow_core::orchestrator::orchestrator::process_workflow_event(
                    &e, &self.es, &self.q, &self.subs, &self.cfg,
                )
                .await
                .expect("process event");
                self.es
                    .update_position("orchestrator", e.cursor())
                    .await
                    .unwrap();
            }
        }
    }

    async fn state(&self) -> WorkflowState {
        let mut tx = self.pool.begin().await.unwrap();
        let s = load_materialized_state(&mut tx, self.wf).await.unwrap();
        tx.commit().await.unwrap();
        s
    }

    /// Publish and process a worker's completion of `key`, which reports
    /// `cost_usd` if given
    async fn complete(&self, key: &str, cost_usd: Option<&str>) {
        let mut payload = json!({ "outputs": { "result": { "ok": true } } });
        if let Some(cost) = cost_usd {
            payload["cost_usd"] = json!(cost);
        }
        self.es
            .publish(NewWorkflowEvent {
                workflow_id: self.wf,
                event_type: WorkflowEventType::ActivityCompleted,
                activity_key: Some(key.to_string()),
                payload,
                iteration: None,
            })
            .await
            .unwrap();
        self.process_all().await;
    }

    /// The events recorded for `key`, in order: each event's type, and its
    /// `error_code` if it has one
    async fn events(&self, key: &str) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT event_type::text, payload->>'error_code' FROM workflow_events \
             WHERE workflow_id = $1 AND activity_key = $2 ORDER BY id",
        )
        .bind(self.wf)
        .bind(key)
        .fetch_all(&self.pool)
        .await
        .expect("events of the activity")
    }

    /// Whether `key` is in the activity queue, for a worker to claim
    async fn queued(&self, key: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM activity_queue \
             WHERE workflow_id = $1 AND activity_key = $2)",
        )
        .bind(self.wf)
        .bind(key)
        .fetch_one(&self.pool)
        .await
        .expect("activity queue")
    }

    /// What must hold once the orchestrator has refused `refused` and the
    /// events that follow are processed: `swept`, on its failure branch, is
    /// queued, and `refused` failed through one terminal `ActivityFailed`
    /// with `error_code` and was never scheduled. Then `swept` completes and
    /// the workflow ends as completed: `swept` is what its success needs.
    async fn assert_failure_branch_runs(&self, refused: &str, error_code: &str, error: &str) {
        let state = self.state().await;
        let activity = &state.activities[refused];
        assert_eq!(activity.status, WorkflowActivityStatus::Failed);
        let message = activity.error.as_deref().unwrap_or_default();
        assert!(message.starts_with(error), "{message}");

        // The failure branch is scheduled, not left behind (#79)
        assert_eq!(
            state.activities["swept"].status,
            WorkflowActivityStatus::Pending,
            "the step that picks the failure is scheduled"
        );
        assert!(self.queued("swept").await, "swept is not in the queue");
        assert_eq!(state.status.to_string(), "running");

        // The failure is an event, like any other activity's
        assert!(activity.completed_at.is_some(), "a failure has an end time");
        assert_eq!(
            self.events(refused).await,
            vec![("ActivityFailed".to_string(), Some(error_code.to_string()))],
            "{refused} fails through one event, and is never scheduled"
        );
        assert!(!self.queued(refused).await, "{refused} was queued");

        self.complete("swept", None).await;
        let state = self.state().await;
        assert_eq!(
            state.activities["swept"].status,
            WorkflowActivityStatus::Completed
        );
        assert_eq!(
            state.status.to_string(),
            "completed",
            "the workflow ends, as completed: what its success names completed"
        );
        assert_eq!(
            state.activities[refused].status,
            WorkflowActivityStatus::Failed,
            "the refused activity is still failed"
        );
    }
}

fn postgres_subscriptions(pool: &PgPool) -> Arc<dyn SubscriptionService> {
    Arc::new(PostgresSubscriptionService::new(pool.clone()))
}

/// A budget refuses an external worker's activity before it is scheduled:
/// the step that picks the failure runs, and the workflow ends
#[sqlx::test(migrations = "../migrations")]
async fn test_failure_branch_runs_after_a_budget_refusal(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let run = Run::submit(pool.clone(), BUDGET_GATE, postgres_subscriptions(&pool)).await;

    // `first` reports more than the workflow's limit of $0.01
    run.complete("first", Some("0.024")).await;

    run.assert_failure_branch_runs(
        "second",
        "BUDGET_EXCEEDED",
        "Budget exceeded before execution: workflow cost $0.024 has reached the workflow budget of $0.01",
    )
    .await;
}

/// An `llm_prompt` is refused on its estimate: the step that picks the
/// failure runs, and the workflow ends
#[sqlx::test(migrations = "../migrations")]
async fn test_failure_branch_runs_after_an_llm_estimate_refusal(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    // The estimate needs the model's price
    sqlx::query(
        "INSERT INTO llm_providers (name, display_name, supports_completion) \
         VALUES ('anthropic', 'Anthropic', true) ON CONFLICT (name) DO NOTHING",
    )
    .execute(&pool)
    .await
    .expect("insert provider");
    sqlx::query(
        "INSERT INTO llm_models (provider, name, display_name, input_price_per_million, \
                                 output_price_per_million, supports_completion) \
         VALUES ('anthropic', 'claude-3-5-sonnet-20241022', 'Claude 3.5 Sonnet', 3.00, 15.00, true) \
         ON CONFLICT (provider, name) DO UPDATE SET \
             input_price_per_million = EXCLUDED.input_price_per_million, \
             output_price_per_million = EXCLUDED.output_price_per_million",
    )
    .execute(&pool)
    .await
    .expect("insert model");

    // `ask` is refused as the workflow starts
    let run = Run::submit(pool.clone(), LLM_ESTIMATE, postgres_subscriptions(&pool)).await;

    run.assert_failure_branch_runs("ask", "BUDGET_EXCEEDED", "Budget exceeded before execution")
        .await;
}

/// A step's signal wait cannot be opened: the step that picks the failure
/// runs, and the workflow ends
#[sqlx::test(migrations = "../migrations")]
async fn test_failure_branch_runs_after_a_signal_wait_cannot_open(pool: PgPool) {
    let pool = common::unshared_pool(&pool).await;
    let subs: Arc<dyn SubscriptionService> = Arc::new(NoNewSubscriptions(
        PostgresSubscriptionService::new(pool.clone()),
    ));

    // `gate` fails as the workflow starts, when it would begin to wait
    let run = Run::submit(pool, SIGNAL_WAIT, subs).await;

    run.assert_failure_branch_runs(
        "gate",
        "SIGNAL_SUBSCRIPTION_FAILED",
        "Failed to create signal subscription:",
    )
    .await;
}
