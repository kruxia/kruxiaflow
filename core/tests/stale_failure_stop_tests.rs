//! An activity that passes its timeout with no retries left is marked failed
//! on its queue row, and its `ActivityFailed` event is what fails the step in
//! its workflow. Both commit together, or neither does: if the engine stops
//! before the event is written, the row is still running and past its
//! timeout, so the next sweep reclaims it again and writes the event (#85).
//! Once they commit, the event is announced, so the orchestrator is woken
//! for it.
//!
//! As two separate writes, a stop between them left the row failed with no
//! event. The sweep looks only at running rows, so nothing found it again,
//! and its workflow stayed `running` for good.
//!
//! The engine is stopped by a trigger that makes the next event insert fail
//! once, as a stop just before the event is written would.
mod common;

use kruxiaflow_core::events::{EventSource, EventWake, Wake};
use kruxiaflow_core::orchestrator::{
    OrchestratorConfig,
    orchestrator::process_workflow_event,
    workflow_state::{WorkflowActivityStatus, WorkflowState, load_materialized_state},
};
use kruxiaflow_core::queue::{
    ActivityQueue, PostgresQueue, QueueConfig, StaleActivityAction, StaleActivityInfo,
};
use kruxiaflow_core::subscription::{PostgresSubscriptionService, SubscriptionService};
use kruxiaflow_core::workflow::{
    WorkflowDefinition, WorkflowDefinitionRepository, WorkflowService,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// `pump` is tried once
const ONE_TRY: &str = r#"
name: stale_failure_one_try
activities:
  - key: pump
    worker: shop
    activity_name: stroke
    settings:
      timeout_seconds: 60
      retry:
        max_attempts: 1
"#;

/// `pump` is tried up to three times
const THREE_TRIES: &str = r#"
name: stale_failure_three_tries
activities:
  - key: pump
    worker: shop
    activity_name: stroke
    settings:
      timeout_seconds: 60
      retry:
        max_attempts: 3
        strategy: fixed
        base_seconds: 1
"#;

/// With a wake attached, a wake arrives well within this
const WAKE_WITHIN: Duration = Duration::from_secs(5);
/// How long to wait to be sure nothing arrives
const QUIET: Duration = Duration::from_millis(200);

/// Make the next insert into `workflow_events` fail, once. The sequence
/// isn't rolled back with the failed transaction, so the trigger fires only
/// the first time.
async fn stop_before_next_event(pool: &PgPool) {
    for statement in [
        "CREATE SEQUENCE stop_before_event",
        "CREATE FUNCTION stop_before_event() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           IF nextval('stop_before_event') = 1 THEN \
             RAISE EXCEPTION 'engine stopped'; \
           END IF; \
           RETURN NEW; \
         END $$",
        "CREATE TRIGGER stop_before_event BEFORE INSERT ON workflow_events \
         FOR EACH ROW EXECUTE FUNCTION stop_before_event()",
    ] {
        sqlx::query(statement).execute(pool).await.unwrap();
    }
}

/// A workflow whose `pump` a worker has claimed and stopped reporting on
struct Run {
    pool: PgPool,
    wf: Uuid,
    es: Arc<dyn EventSource>,
    q: Arc<dyn ActivityQueue>,
    subs: Arc<dyn SubscriptionService>,
    cfg: OrchestratorConfig,
}

impl Run {
    /// Store and submit the definition, process the events that follow, and
    /// have a worker claim `pump` long enough ago that its timeout has passed
    async fn with_stale_pump(pool: PgPool, yaml: &str, queue: PostgresQueue) -> Run {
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
            q: Arc::new(queue),
            subs: Arc::new(PostgresSubscriptionService::new(pool.clone())),
            cfg: OrchestratorConfig::new(pool.clone()),
            wf: created.id,
            pool,
        };
        run.process_all().await;

        let claimed = run.q.claim_next("worker_01", "shop", 1).await.unwrap();
        assert_eq!(claimed.len(), 1, "pump is queued for its worker");
        sqlx::query(
            "UPDATE activity_queue SET claimed_at = NOW() - INTERVAL '1 hour' \
             WHERE workflow_id = $1",
        )
        .bind(run.wf)
        .execute(&run.pool)
        .await
        .unwrap();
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
                process_workflow_event(&e, &self.es, &self.q, &self.subs, &self.cfg)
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

    /// `pump`'s queue row: its status, and the worker that holds it
    async fn row(&self) -> (String, Option<String>) {
        sqlx::query_as("SELECT status::text, claimed_by FROM activity_queue WHERE workflow_id = $1")
            .bind(self.wf)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// The payloads of `pump`'s `ActivityFailed` events
    async fn failures(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT payload FROM workflow_events \
             WHERE workflow_id = $1 AND event_type = 'ActivityFailed' ORDER BY id",
        )
        .bind(self.wf)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

fn queue(pool: &PgPool) -> PostgresQueue {
    PostgresQueue::new(pool.clone(), QueueConfig::default())
}

fn actions(reclaimed: &[StaleActivityInfo]) -> Vec<&StaleActivityAction> {
    reclaimed.iter().map(|r| &r.action).collect()
}

/// A timeout's failure stopped before its event is written is not recorded:
/// the row is still running, the next sweep fails it with its event, and the
/// workflow ends
#[sqlx::test(migrations = "../migrations")]
async fn test_timeout_failure_stopped_before_its_event_is_not_recorded(pool: PgPool) {
    let run = Run::with_stale_pump(pool.clone(), ONE_TRY, queue(&pool)).await;
    stop_before_next_event(&pool).await;

    let stopped = run.q.reclaim_stale_activities(100).await;
    assert!(stopped.is_err(), "the event insert was refused");
    assert_eq!(
        run.row().await,
        ("running".to_string(), Some("worker_01".to_string())),
        "the failure was recorded without its event"
    );
    assert!(run.failures().await.is_empty());

    // The next sweep finds the row again, still past its timeout
    let reclaimed = run.q.reclaim_stale_activities(100).await.unwrap();
    assert!(
        matches!(actions(&reclaimed)[..], [StaleActivityAction::MarkedFailed]),
        "{reclaimed:?}"
    );
    assert_eq!(run.row().await.0, "failed");
    assert_eq!(
        run.failures().await,
        vec![json!({
            "error": "Activity timed out after 0 retries (max_retries=0)",
            "error_code": "ACTIVITY_TIMEOUT",
            "retry_count": 0,
            "max_retries": 0,
            "will_retry": false,
            "attempt": 1,
        })]
    );

    // Nothing is left to reclaim, and the failure has one event
    assert!(
        run.q
            .reclaim_stale_activities(100)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(run.failures().await.len(), 1);

    // The event the queue wrote is the one that fails the step, and with it
    // the workflow: nobody else publishes it
    run.process_all().await;
    let state = run.state().await;
    assert_eq!(
        state.activities["pump"].status,
        WorkflowActivityStatus::Failed
    );
    assert_eq!(state.status.to_string(), "failed");
}

/// A timeout with a try left requeues the row and writes no event: the next
/// attempt's report is what the workflow hears of it
#[sqlx::test(migrations = "../migrations")]
async fn test_timeout_with_a_try_left_writes_no_event(pool: PgPool) {
    let run = Run::with_stale_pump(pool.clone(), THREE_TRIES, queue(&pool)).await;

    let reclaimed = run.q.reclaim_stale_activities(100).await.unwrap();
    assert!(
        matches!(
            actions(&reclaimed)[..],
            [StaleActivityAction::ResetToPending]
        ),
        "{reclaimed:?}"
    );
    assert_eq!(run.row().await, ("pending".to_string(), None));
    assert!(run.failures().await.is_empty());

    run.process_all().await;
    assert_eq!(run.state().await.status.to_string(), "running");
}

/// A timeout's failure event, written in the sweep's transaction, wakes the
/// orchestrator once it commits
#[sqlx::test(migrations = "../migrations")]
async fn test_timeout_failure_wakes_the_orchestrator(pool: PgPool) {
    let wake = EventWake::connect(&pool).await.expect("LISTEN");
    let run = Run::with_stale_pump(
        pool.clone(),
        ONE_TRY,
        queue(&pool).with_announcer(wake.announcer()),
    )
    .await;
    let mut rx = wake.subscribe();
    assert_eq!(rx.wait(QUIET).await, Wake::TimedOut);

    let reclaimed = run.q.reclaim_stale_activities(100).await.unwrap();
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(rx.wait(WAKE_WITHIN).await, Wake::Woken);
}
