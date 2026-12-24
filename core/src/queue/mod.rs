pub mod config;
pub mod error;
pub mod models;
pub mod monitor;
pub mod postgres_queue;

pub use config::QueueConfig;
pub use error::{QueueError, Result};
pub use models::*;
pub use monitor::QueueMonitor;
pub use postgres_queue::PostgresQueue;

use crate::events::NewWorkflowEvent;
use async_trait::async_trait;
use uuid::Uuid;

/// Builds an activity failure's event from whether the activity will be
/// retried, which the queue decides inside the transaction
pub type FailureEvent = Box<dyn FnOnce(bool) -> NewWorkflowEvent + Send>;

/// Activity details for event publishing
#[derive(Debug, Clone, Default)]
pub struct ActivitySummary {
    pub workflow_id: Uuid,
    pub activity_key: String,
    pub iteration: Option<i32>,
    /// Current attempt (1-indexed: retry_count + 1 at read time)
    pub attempt: i32,
}

/// Activity Queue interface for scheduling and claiming activities
#[async_trait]
pub trait ActivityQueue: Send + Sync {
    /// Schedule activities to the queue (idempotent via UNIQUE constraint)
    async fn schedule(&self, workflow_id: Uuid, activities: Vec<Activity>) -> Result<()>;

    /// Claim next pending activities for the given worker (includes stale activity detection)
    ///
    /// Claims up to `max_activities` activities for the specified worker, regardless of
    /// activity type. Activities are claimed in `scheduled_for` order for fair scheduling
    /// across all activity types.
    async fn claim_next(
        &self,
        worker_id: &str,
        worker: &str,
        max_activities: usize,
    ) -> Result<Vec<QueuedActivity>>;

    /// Get activity details (workflow_id, activity_key) for event publishing
    async fn get_activity_summary(&self, activity_id: Uuid) -> Result<ActivitySummary>;

    /// Complete an activity and remove it from queue
    async fn complete(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        result: ActivityResult,
    ) -> Result<()>;

    /// Fail an activity (remove from queue or requeue for retry based on retry settings)
    ///
    /// Returns true if the activity will be retried, false if it's permanently failed.
    async fn fail(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        retryable: bool,
        result: ActivityResult,
    ) -> Result<bool>;

    /// Complete an activity and write its `ActivityCompleted` event in the
    /// same transaction: both are recorded or neither is. An engine that stops
    /// partway leaves the activity running under the worker's claim, so the
    /// claim timeout runs it again and a retried report succeeds.
    async fn complete_with_event(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        result: ActivityResult,
        event: NewWorkflowEvent,
    ) -> Result<()>;

    /// Fail an activity, as [`ActivityQueue::fail`], and write the event that
    /// `event` builds from whether it will be retried, in the same
    /// transaction: both are recorded or neither is.
    async fn fail_with_event(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        retryable: bool,
        result: ActivityResult,
        event: FailureEvent,
    ) -> Result<bool>;

    /// Send heartbeat for long-running activity (extends timeout deadline)
    async fn heartbeat(&self, activity_id: Uuid, worker_id: &str) -> Result<()>;

    /// Cancel a pending (not yet claimed) activity, marking it failed.
    ///
    /// Used by the orchestrator to withdraw a retry the queue has already
    /// requeued when a post-failure check (e.g. budget exhaustion) determines
    /// the retry must not run. Returns true if a pending row was cancelled;
    /// false if there was nothing to cancel (already claimed or terminal).
    async fn cancel_pending(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
        iteration: Option<i32>,
    ) -> Result<bool>;

    /// Cancel ALL of a workflow's unclaimed queue rows (pending or waiting),
    /// marking them failed. Returns the number of rows cancelled.
    ///
    /// Used when a workflow goes terminal (e.g. failed by the workflow
    /// timeout with nothing claimed): without this, its queued rows stay
    /// claimable and a worker that comes back later executes work for a dead
    /// workflow — the replay guards discard the results, but the work (and
    /// any LLM spend) is wasted. Claimed (`running`) rows are left alone:
    /// in-flight work drains normally and its completion events are ignored
    /// by the terminal-state guards.
    async fn cancel_workflow_pending(&self, workflow_id: Uuid) -> Result<u64>;

    /// Reclaim stale running activities that have exceeded their timeout.
    ///
    /// This is a background maintenance operation that:
    /// - Finds activities where status='running' AND NOW() > claimed_at + timeout_duration
    /// - If retry_count < max_retries: resets to pending for retry
    /// - If retry_count >= max_retries, or its workflow has ended: marks as
    ///   failed, and writes its terminal `ActivityFailed` event
    ///   ([`StaleActivityInfo::timed_out_event`]) in the same transaction, so
    ///   both are recorded or neither is. An engine that stops partway leaves
    ///   the activity running and past its timeout, and the next call
    ///   reclaims it again.
    ///
    /// Returns information about all reclaimed activities. The caller
    /// publishes nothing for them.
    async fn reclaim_stale_activities(&self, limit: i64) -> Result<Vec<StaleActivityInfo>>;

    /// Time until the earliest pending activity for `worker` that is
    /// scheduled for later (a delay, a `scheduled_for`, a retry backoff)
    /// becomes claimable. `None` when no such activity exists, or when the
    /// queue cannot tell.
    ///
    /// A worker that has just been told there is nothing to claim uses this
    /// to bound how long it waits before polling again: the passing of time
    /// makes such an activity claimable, and nothing announces it. The value
    /// is a duration measured by the queue's own clock, so the caller's clock
    /// does not matter.
    async fn next_due_in(&self, worker: &str) -> Result<Option<std::time::Duration>> {
        let _ = worker;
        Ok(None)
    }
}
