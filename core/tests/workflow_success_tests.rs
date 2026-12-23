//! A workflow fails at the moment its success can no longer be reached, and
//! from then on nothing is scheduled (#83 [workflow-success]).
//!
//! - Without `settings.success`, success is that no activity failed: the
//!   first activity to fail for good fails the workflow.
//! - With it, the failure of an activity the setting does not need is not
//!   the workflow's failure: the workflow carries on, a step conditioned on
//!   that failure runs, and the workflow ends `completed` if what the
//!   setting names completed. The workflow fails when an activity `all_of`
//!   names, or every activity `any_of` names, has failed or been skipped.
//!
//! Each definition is stored by `WorkflowDefinitionRepository` and submitted
//! by `WorkflowService`, and every event is processed by
//! `process_workflow_event`.
mod common;

use kruxiaflow_core::events::{EventSource, NewWorkflowEvent, WorkflowEventType};
use kruxiaflow_core::orchestrator::{
    OrchestratorConfig,
    workflow_state::{WorkflowActivityStatus, WorkflowState, load_materialized_state},
};
use kruxiaflow_core::queue::{ActivityQueue, PostgresQueue, QueueConfig};
use kruxiaflow_core::subscription::{PostgresSubscriptionService, SubscriptionService};
use kruxiaflow_core::workflow::{
    WorkflowDefinition, WorkflowDefinitionRepository, WorkflowService,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

use WorkflowActivityStatus::{Completed, Failed, Pending, Skipped};

/// Two roots, each on a worker of its own so that a test can claim one, and
/// a step after each. No `settings.success`.
const TWO_ROOTS: &str = r#"
name: two_roots
activities:
  - key: a
    worker: wa
    activity_name: run
  - key: b
    worker: wb
    activity_name: run
    outputs: [result]
  - key: after_a
    worker: w
    activity_name: run
    depends_on: [a]
  - key: after_b
    worker: w
    activity_name: run
    depends_on: [b]
"#;

/// The example of #83: `fallback` answers when `best` fails, and `deliver`
/// delivers whichever answer there is. Success is that `deliver` completed.
const FALLBACK: &str = r#"
name: answer_with_fallback
settings:
  success:
    all_of: [deliver]
activities:
  - key: best
    worker: wa
    activity_name: ask
    outputs: [result]
  - key: fallback
    worker: wb
    activity_name: ask
    outputs: [result]
    depends_on:
      - activity_key: best
        conditions: ["{{best.status == 'failed'}}"]
  - key: deliver
    worker: w
    activity_name: deliver
    depends_on:
      - activity_key: best
        conditions: ["{{best.status == 'completed'}}"]
      - activity_key: fallback
        conditions: ["{{fallback.status == 'completed'}}"]
"#;

/// Success needs `deliver`, which needs `draft`. `optional` is not needed,
/// and `tidy` runs when it fails.
const NEEDED_AND_OPTIONAL: &str = r#"
name: needed_and_optional
settings:
  success:
    all_of: [deliver]
activities:
  - key: draft
    worker: wa
    activity_name: run
  - key: deliver
    worker: w
    activity_name: run
    depends_on: [draft]
  - key: optional
    worker: wb
    activity_name: run
  - key: tidy
    worker: w
    activity_name: run
    depends_on:
      - activity_key: optional
        conditions: ["{{optional.status == 'failed'}}"]
"#;

/// Success is that one of the two publishes.
const ANY_OF: &str = r#"
name: publish_somewhere
settings:
  success:
    any_of: [web, email]
activities:
  - key: web
    worker: wa
    activity_name: publish
  - key: email
    worker: wb
    activity_name: publish
"#;

/// Success needs `publish`, which runs only if the check passed. `log`
/// follows the check whatever it found.
const CHECKED: &str = r#"
name: publish_if_checked
settings:
  success:
    all_of: [publish]
activities:
  - key: check
    worker: w
    activity_name: check
    outputs: [result]
  - key: publish
    worker: w
    activity_name: publish
    depends_on:
      - activity_key: check
        conditions: ["{{check.result.ok == true}}"]
  - key: log
    worker: w
    activity_name: log
    depends_on: [check]
"#;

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
    async fn submit(pool: &PgPool, yaml: &str) -> Run {
        let pool = common::unshared_pool(pool).await;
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
            subs: Arc::new(PostgresSubscriptionService::new(pool.clone())),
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

    async fn publish(&self, event_type: WorkflowEventType, key: Option<&str>, payload: Value) {
        self.es
            .publish(NewWorkflowEvent {
                workflow_id: self.wf,
                event_type,
                activity_key: key.map(String::from),
                payload,
                iteration: None,
            })
            .await
            .unwrap();
        self.process_all().await;
    }

    /// A worker's completion of `key`, with `result` as its output
    async fn complete(&self, key: &str, result: Value) {
        let payload = json!({ "outputs": { "result": result } });
        self.publish(WorkflowEventType::ActivityCompleted, Some(key), payload)
            .await;
    }

    /// A worker's failure of `key`, for good
    async fn fail(&self, key: &str) {
        let payload = json!({ "error_message": format!("{key} broke"), "will_retry": false });
        self.publish(WorkflowEventType::ActivityFailed, Some(key), payload)
            .await;
    }

    async fn state(&self) -> WorkflowState {
        let mut tx = self.pool.begin().await.unwrap();
        let s = load_materialized_state(&mut tx, self.wf).await.unwrap();
        tx.commit().await.unwrap();
        s
    }

    /// The workflow's status, and each named activity's
    async fn statuses<const N: usize>(
        &self,
        keys: [&str; N],
    ) -> (String, [WorkflowActivityStatus; N]) {
        let state = self.state().await;
        (
            state.status.to_string(),
            keys.map(|key| state.activities[key].status),
        )
    }

    /// The keys a worker of `worker` gets when it asks for work
    async fn claim(&self, worker: &str) -> Vec<String> {
        self.q
            .claim_next("test-worker", worker, 10)
            .await
            .expect("claim")
            .into_iter()
            .map(|activity| activity.activity_key)
            .collect()
    }

    /// How many times `key` was scheduled
    async fn times_scheduled(&self, key: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM workflow_events \
             WHERE workflow_id = $1 AND activity_key = $2 AND event_type = 'ActivityScheduled'",
        )
        .bind(self.wf)
        .bind(key)
        .fetch_one(&self.pool)
        .await
        .expect("events of the activity")
    }

    /// How many `WorkflowFailed` events the workflow has
    async fn times_failed(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM workflow_events \
             WHERE workflow_id = $1 AND event_type = 'WorkflowFailed'",
        )
        .bind(self.wf)
        .fetch_one(&self.pool)
        .await
        .expect("events of the workflow")
    }
}

// ============================================================================
// Without `settings.success`
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn without_a_success_list_the_first_failure_fails_the_workflow_at_once(pool: PgPool) {
    let run = Run::submit(&pool, TWO_ROOTS).await;

    run.fail("a").await;

    let state = run.state().await;
    assert_eq!(state.status.to_string(), "failed");
    assert_eq!(
        state.error_message.as_deref(),
        Some("One or more activities failed")
    );
    assert_eq!(run.times_failed().await, 1);
    // What had not started is skipped, the root still in the queue included,
    // and no worker can claim it any more
    let (_, statuses) = run.statuses(["a", "b", "after_a", "after_b"]).await;
    assert_eq!(statuses, [Failed, Skipped, Skipped, Skipped]);
    assert!(run.claim("wb").await.is_empty(), "b was still claimable");
    assert_eq!(run.times_scheduled("after_a").await, 0);
    assert_eq!(run.times_scheduled("after_b").await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn an_activity_a_worker_is_running_when_the_workflow_fails_finishes_and_nothing_follows(
    pool: PgPool,
) {
    let run = Run::submit(&pool, TWO_ROOTS).await;
    assert_eq!(run.claim("wb").await, ["b"]);

    run.fail("a").await;

    // `b` is left to its worker: it is not skipped
    assert_eq!(
        run.statuses(["a", "b", "after_b"]).await,
        ("failed".to_string(), [Failed, Pending, Skipped])
    );

    // What it reports is recorded, and the step after it does not run
    run.complete("b", json!({ "done": true })).await;

    let state = run.state().await;
    assert_eq!(state.status.to_string(), "failed");
    assert_eq!(state.activities["b"].status, Completed);
    assert!(
        state.activities["b"].outputs.is_some(),
        "b's output is kept"
    );
    assert_eq!(state.activities["after_b"].status, Skipped);
    assert_eq!(run.times_scheduled("after_b").await, 0);
    assert_eq!(run.times_failed().await, 1);
}

#[sqlx::test(migrations = "../migrations")]
async fn a_failure_that_will_be_tried_again_does_not_fail_the_workflow(pool: PgPool) {
    let run = Run::submit(&pool, TWO_ROOTS).await;

    let payload = json!({ "error_message": "a broke", "will_retry": true });
    run.publish(WorkflowEventType::ActivityFailed, Some("a"), payload)
        .await;

    let (status, [a, b]) = run.statuses(["a", "b"]).await;
    assert_eq!(status, "running");
    assert_ne!(a, Failed);
    assert_eq!(b, Pending);
    assert_eq!(run.claim("wb").await, ["b"]);
}

/// A workflow that fails from outside its activities (its timeout) also
/// shows what became of each of them
#[sqlx::test(migrations = "../migrations")]
async fn a_workflow_failed_from_outside_skips_what_had_not_started(pool: PgPool) {
    let run = Run::submit(&pool, TWO_ROOTS).await;
    assert_eq!(run.claim("wb").await, ["b"]);

    let payload = json!({ "reason": "Workflow timeout exceeded" });
    run.publish(WorkflowEventType::WorkflowFailed, None, payload)
        .await;

    let state = run.state().await;
    assert_eq!(state.status.to_string(), "failed");
    assert_eq!(
        state.error_message.as_deref(),
        Some("Workflow timeout exceeded")
    );
    // `a` was queued and is withdrawn; `b` is with its worker
    let (_, statuses) = run.statuses(["a", "b", "after_a", "after_b"]).await;
    assert_eq!(statuses, [Skipped, Pending, Skipped, Skipped]);
    assert!(run.claim("wa").await.is_empty());
}

// ============================================================================
// With `settings.success`
// ============================================================================

#[sqlx::test(migrations = "../migrations")]
async fn a_workflow_that_routes_round_a_failure_ends_completed(pool: PgPool) {
    let run = Run::submit(&pool, FALLBACK).await;

    run.fail("best").await;

    // Success is still in reach: the step conditioned on the failure runs
    assert_eq!(
        run.statuses(["best", "fallback", "deliver"]).await.0,
        "running"
    );
    assert_eq!(run.claim("wb").await, ["fallback"]);

    run.complete("fallback", json!("an answer")).await;
    assert_eq!(run.claim("w").await, ["deliver"]);
    run.complete("deliver", json!(null)).await;

    let state = run.state().await;
    assert_eq!(state.status.to_string(), "completed");
    assert_eq!(run.times_failed().await, 0);
    // The failure is still there to see
    assert_eq!(state.activities["best"].status, Failed);
    assert_eq!(
        state.activities["best"].error.as_deref(),
        Some("best broke")
    );
    assert_eq!(state.activities["fallback"].status, Completed);
    assert_eq!(state.activities["deliver"].status, Completed);
}

#[sqlx::test(migrations = "../migrations")]
async fn the_route_round_a_failure_is_not_taken_when_nothing_fails(pool: PgPool) {
    let run = Run::submit(&pool, FALLBACK).await;

    run.complete("best", json!("an answer")).await;
    assert_eq!(run.claim("w").await, ["deliver"]);
    run.complete("deliver", json!(null)).await;

    assert_eq!(
        run.statuses(["best", "fallback", "deliver"]).await,
        ("completed".to_string(), [Completed, Skipped, Completed])
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn the_failure_of_an_activity_success_needs_fails_the_workflow_at_once(pool: PgPool) {
    let run = Run::submit(&pool, NEEDED_AND_OPTIONAL).await;

    // `deliver` cannot complete without `draft`
    run.fail("draft").await;

    let state = run.state().await;
    assert_eq!(state.status.to_string(), "failed");
    assert_eq!(
        state.error_message.as_deref(),
        Some("One or more activities failed")
    );
    let (_, statuses) = run.statuses(["draft", "deliver", "optional", "tidy"]).await;
    assert_eq!(statuses, [Failed, Skipped, Skipped, Skipped]);
    assert!(
        run.claim("wb").await.is_empty(),
        "optional was still claimable"
    );
    assert_eq!(run.times_scheduled("deliver").await, 0);
}

#[sqlx::test(migrations = "../migrations")]
async fn the_failure_of_an_activity_success_does_not_need_leaves_the_workflow_running(
    pool: PgPool,
) {
    let run = Run::submit(&pool, NEEDED_AND_OPTIONAL).await;

    run.fail("optional").await;

    assert_eq!(
        run.statuses(["draft", "optional", "tidy"]).await,
        ("running".to_string(), [Pending, Failed, Pending])
    );
    assert_eq!(run.claim("w").await, ["tidy"]);
    run.complete("tidy", json!(null)).await;
    run.complete("draft", json!(null)).await;
    run.complete("deliver", json!(null)).await;

    let (status, statuses) = run.statuses(["draft", "deliver", "optional", "tidy"]).await;
    assert_eq!(status, "completed");
    assert_eq!(statuses, [Completed, Completed, Failed, Completed]);
}

/// The workflow ends when every activity has ended, not as soon as what its
/// success names has completed
#[sqlx::test(migrations = "../migrations")]
async fn a_workflow_whose_success_is_met_ends_only_when_every_activity_has(pool: PgPool) {
    let run = Run::submit(&pool, NEEDED_AND_OPTIONAL).await;

    run.complete("draft", json!(null)).await;
    run.complete("deliver", json!(null)).await;
    assert_eq!(run.statuses(["deliver", "optional"]).await.0, "running");

    run.fail("optional").await;
    assert_eq!(
        run.statuses(["tidy"]).await,
        ("running".to_string(), [Pending])
    );

    run.complete("tidy", json!(null)).await;
    assert_eq!(run.statuses(["tidy"]).await.0, "completed");
}

#[sqlx::test(migrations = "../migrations")]
async fn with_any_of_one_completion_is_success(pool: PgPool) {
    let run = Run::submit(&pool, ANY_OF).await;

    run.fail("web").await;
    assert_eq!(
        run.statuses(["web", "email"]).await,
        ("running".to_string(), [Failed, Pending])
    );

    run.complete("email", json!(null)).await;
    assert_eq!(
        run.statuses(["web", "email"]).await,
        ("completed".to_string(), [Failed, Completed])
    );
}

#[sqlx::test(migrations = "../migrations")]
async fn with_any_of_the_workflow_fails_when_the_last_of_them_does(pool: PgPool) {
    let run = Run::submit(&pool, ANY_OF).await;

    run.fail("web").await;
    run.fail("email").await;

    let state = run.state().await;
    assert_eq!(state.status.to_string(), "failed");
    assert_eq!(
        state.error_message.as_deref(),
        Some("One or more activities failed")
    );
    assert_eq!(run.times_failed().await, 1);
}

/// Success can be lost with nothing failed: an activity it names is on a
/// branch that was not taken. The workflow fails in the pass that finds it,
/// before anything else is scheduled, and says which activity did not
/// complete.
#[sqlx::test(migrations = "../migrations")]
async fn a_needed_activity_that_is_skipped_fails_the_workflow_and_nothing_else_is_scheduled(
    pool: PgPool,
) {
    let run = Run::submit(&pool, CHECKED).await;

    run.complete("check", json!({ "ok": false })).await;

    let state = run.state().await;
    assert_eq!(state.status.to_string(), "failed");
    assert_eq!(
        state.error_message.as_deref(),
        Some("The success condition was not met: `publish` did not complete")
    );
    let (_, statuses) = run.statuses(["check", "publish", "log"]).await;
    assert_eq!(statuses, [Completed, Skipped, Skipped]);
    // `log` was ready in that pass, and was not scheduled
    assert_eq!(run.times_scheduled("log").await, 0);
    assert!(run.claim("w").await.is_empty());
}

#[sqlx::test(migrations = "../migrations")]
async fn a_needed_activity_on_the_branch_taken_completes_the_workflow(pool: PgPool) {
    let run = Run::submit(&pool, CHECKED).await;

    run.complete("check", json!({ "ok": true })).await;
    run.complete("publish", json!(null)).await;
    run.complete("log", json!(null)).await;

    assert_eq!(
        run.statuses(["check", "publish", "log"]).await,
        ("completed".to_string(), [Completed, Completed, Completed])
    );
}
