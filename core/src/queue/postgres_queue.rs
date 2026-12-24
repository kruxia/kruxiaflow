use crate::events::{Announcer, NewWorkflowEvent, WorkflowEventType, insert_event};
use crate::queue::{
    Activity, ActivityQueue, ActivityResult, ActivitySettings, ActivityStatus, ActivitySummary,
    FailureEvent, QueueConfig, QueueError, QueuedActivity, Result, StaleActivityAction,
    StaleActivityInfo,
};
use async_trait::async_trait;
use sqlx::{PgConnection, PgPool};
use tracing::{debug, error, trace, warn};
use uuid::Uuid;

pub struct PostgresQueue {
    pool: PgPool,
    config: QueueConfig,
    /// Announces each activity written as pending, once committed
    announcer: Announcer,
}

impl PostgresQueue {
    /// A queue that announces nothing: workers find its activities on their
    /// poll timer. Production callers attach the process's announcer with
    /// [`with_announcer`](Self::with_announcer).
    pub fn new(pool: PgPool, config: QueueConfig) -> Self {
        Self {
            pool,
            config,
            announcer: Announcer::none(),
        }
    }

    /// Wake the workers of an activity's type when it is written as pending
    /// (scheduled, requeued for a retry, or reclaimed from a stale worker)
    pub fn with_announcer(mut self, announcer: Announcer) -> Self {
        self.announcer = announcer;
        self
    }

    fn extract_timeout(&self, settings: &Option<ActivitySettings>) -> u64 {
        settings
            .as_ref()
            .and_then(|s| s.timeout_seconds)
            .unwrap_or(self.config.default_timeout.as_secs())
    }

    fn extract_max_retries(&self, settings: &Option<ActivitySettings>) -> i32 {
        // max_attempts means total attempts; the max_retries column counts the
        // retries allowed after the first attempt.
        settings
            .as_ref()
            .and_then(|s| s.retry.as_ref())
            .map(|rc| rc.max_attempts.saturating_sub(1) as i32)
            .unwrap_or(self.config.default_max_retries as i32)
    }
}

#[async_trait]
impl ActivityQueue for PostgresQueue {
    #[tracing::instrument(skip(self, activities), level = "trace", fields(num_activities = activities.len()))]
    async fn schedule(&self, workflow_id: Uuid, activities: Vec<Activity>) -> Result<()> {
        for activity in activities {
            // Validate parameters are valid JSON
            if !activity.parameters.is_object() && !activity.parameters.is_array() {
                return Err(QueueError::InvalidParameters(format!(
                    "Activity parameters must be a JSON object or array for activity {}",
                    activity.key
                )));
            }

            // Validate activity key is not empty
            if activity.key.trim().is_empty() {
                return Err(QueueError::InvalidParameters(
                    "Activity key cannot be empty".to_string(),
                ));
            }

            let timeout = self.extract_timeout(&activity.settings);
            let max_retries = self.extract_max_retries(&activity.settings);

            let settings_json = activity
                .settings
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?;

            let output_definitions_json = activity
                .output_definitions
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?;

            // Idempotent insert - ON CONFLICT DO NOTHING
            // Use COALESCE($7, NOW()) to default scheduled_for to database NOW() if None
            // This ensures consistency with claim_next which uses NOW() for comparison
            let result = sqlx::query!(
                r#"
                INSERT INTO activity_queue (
                    workflow_id, activity_key, worker, name,
                    parameters, settings, scheduled_for, timeout_duration,
                    max_retries, output_definitions, iteration, signal_data
                ) VALUES ($1, $2, $3, $4,
                          $5, $6, COALESCE($7, NOW()), make_interval(secs => $8),
                          $9, $10, $11, $12)
                ON CONFLICT (workflow_id, activity_key, iteration) DO NOTHING
                "#,
                workflow_id,
                activity.key,
                activity.worker,
                activity.activity_name,
                activity.parameters,
                settings_json,
                activity.scheduled_for,
                timeout as f64,
                max_retries,
                output_definitions_json,
                activity.iteration,
                activity.signal_data
            )
            .execute(&self.pool)
            .await?;

            if result.rows_affected() > 0 {
                self.announcer.activity(&activity.worker);
                trace!(
                    workflow_id = %workflow_id,
                    activity_key = %activity.key,
                    "Activity scheduled"
                );
            } else {
                trace!(
                    workflow_id = %workflow_id,
                    activity_key = %activity.key,
                    "Activity already scheduled (idempotent)"
                );
            }
        }

        Ok(())
    }

    #[tracing::instrument(skip(self), level = "trace", fields(worker = %worker, max_activities = max_activities))]
    async fn claim_next(
        &self,
        worker_id: &str,
        worker: &str,
        max_activities: usize,
    ) -> Result<Vec<QueuedActivity>> {
        // Return early if max_activities is 0
        if max_activities == 0 {
            return Ok(vec![]);
        }

        // This query:
        // 1. Finds up to max_activities claimable activities for the specified worker
        // 2. Updates them to running status
        // 3. Sets claimed_by, claimed_at
        // 4. Increments retry_count if reclaiming a stale activity
        // 5. Uses FOR UPDATE SKIP LOCKED for safe concurrency
        // 6. Orders by scheduled_for for fair scheduling across all activity types
        //
        // Filtering by worker only (not activity name) ensures fair scheduling
        // across all activity types that this worker handles.
        let activities = sqlx::query!(
            r#"
            UPDATE activity_queue
            SET status = 'running'::activity_status,
                claimed_at = NOW(),
                claimed_by = $1::TEXT,
                retry_count = CASE
                    WHEN status = 'running'::activity_status THEN retry_count + 1
                    ELSE retry_count
                END
            WHERE id = ANY(
                SELECT id FROM activity_queue
                WHERE worker = $2
                AND (
                    -- Fresh pending activities
                    (status = 'pending'::activity_status AND scheduled_for <= NOW())
                    OR
                    -- Stale running activities (timeout expired, retries not exhausted)
                    (status = 'running'::activity_status
                     AND NOW() > claimed_at + timeout_duration
                     AND retry_count < max_retries)
                )
                ORDER BY scheduled_for ASC
                LIMIT $3
                FOR UPDATE SKIP LOCKED
            )
            RETURNING id, workflow_id, activity_key, worker, name as activity_name, parameters, 
                      settings, retry_count, claimed_at, output_definitions, iteration, signal_data
            "#,
            worker_id,
            worker,
            max_activities as i64
        )
        .fetch_all(&self.pool)
        .await?;

        let mut results = Vec::with_capacity(activities.len());

        for row in activities {
            let settings: Option<ActivitySettings> =
                row.settings.map(serde_json::from_value).transpose()?;

            let output_definitions = row
                .output_definitions
                .map(serde_json::from_value)
                .transpose()?;

            let queued = QueuedActivity {
                id: row.id,
                workflow_id: row.workflow_id,
                activity_key: row.activity_key,
                worker: row.worker,
                activity_name: row.activity_name,
                parameters: row.parameters,
                settings,
                retry_count: row.retry_count,
                claimed_at: row.claimed_at.unwrap(),
                output_definitions,
                iteration: row.iteration,
                signal_data: row.signal_data,
            };

            if queued.retry_count > 0 {
                warn!(
                    activity_id = %queued.id,
                    workflow_id = %queued.workflow_id,
                    retry_count = queued.retry_count,
                    "Reclaimed stale activity"
                );
            } else {
                debug!(
                    activity_id = %queued.id,
                    workflow_id = %queued.workflow_id,
                    "Claimed activity"
                );
            }

            results.push(queued);
        }

        if results.is_empty() {
            trace!(worker = %worker, "No claimable activities for worker");
        } else {
            trace!(worker = %worker, claimed_count = results.len(), "Activities claimed");
        }

        Ok(results)
    }

    async fn get_activity_summary(&self, activity_id: Uuid) -> Result<ActivitySummary> {
        let details = sqlx::query!(
            r#"
            SELECT workflow_id, activity_key, iteration, retry_count
            FROM activity_queue
            WHERE id = $1
            "#,
            activity_id
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(QueueError::ActivityNotFound(activity_id))?;

        Ok(ActivitySummary {
            workflow_id: details.workflow_id,
            activity_key: details.activity_key,
            iteration: details.iteration,
            attempt: details.retry_count + 1,
        })
    }

    #[tracing::instrument(skip(self, _result), level = "debug")]
    async fn complete(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        _result: ActivityResult,
    ) -> Result<()> {
        let mut conn = self.pool.acquire().await?;
        complete_on(&mut conn, activity_id, worker_id).await
    }

    #[tracing::instrument(skip(self, _result, event), level = "debug")]
    async fn complete_with_event(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        _result: ActivityResult,
        event: NewWorkflowEvent,
    ) -> Result<()> {
        // One statement, so the completion and its event commit together in
        // a single round trip
        let mut conn = self.pool.acquire().await?;
        let completed = sqlx::query_scalar!(
            r#"
            WITH done AS (
                UPDATE activity_queue
                SET status = 'completed'::activity_status,
                    completed_at = NOW()
                WHERE id = $1 AND claimed_by = $2 AND status = 'running'::activity_status
                RETURNING id
            ),
            event AS (
                INSERT INTO workflow_events (workflow_id, event_type, activity_key, payload, iteration)
                SELECT $3::uuid, $4::workflow_event_type, $5::text, $6::jsonb, $7::integer
                FROM done
                ON CONFLICT (workflow_id, event_type, activity_key, iteration, ((payload->>'attempt'))) DO NOTHING
            )
            SELECT EXISTS (SELECT 1 FROM done) AS "completed!"
            "#,
            activity_id,
            worker_id,
            event.workflow_id,
            event.event_type as WorkflowEventType,
            event.activity_key,
            event.payload,
            event.iteration
        )
        .fetch_one(&mut *conn)
        .await?;

        if completed {
            // A completion commits once, so its event is new: announce it
            self.announcer.events();
            debug!(
                activity_id = %activity_id,
                worker_id = %worker_id,
                "Activity marked as completed"
            );
            return Ok(());
        }
        not_completed(&mut conn, activity_id, worker_id).await?;
        // Already completed by this worker: its event is written if it was
        // missing, and dropped by the event dedup if not
        if insert_event(&mut *conn, &event).await? {
            self.announcer.events();
        }
        Ok(())
    }

    async fn heartbeat(&self, activity_id: Uuid, worker_id: &str) -> Result<()> {
        // Reset claimed_at to extend timeout deadline
        // Only update if status is 'running' - ignore heartbeats for completed activities
        let result = sqlx::query!(
            r#"
            UPDATE activity_queue
            SET claimed_at = NOW()
            WHERE id = $1
              AND claimed_by = $2::TEXT
              AND status = 'running'::activity_status
            RETURNING claimed_by
            "#,
            activity_id,
            worker_id
        )
        .fetch_optional(&self.pool)
        .await?;

        match result {
            Some(_) => {
                debug!(activity_id = %activity_id, "Heartbeat accepted");
                Ok(())
            }
            None => {
                // Check if activity exists and its status
                let exists = sqlx::query!(
                    r#"
                    SELECT id, status AS "status: ActivityStatus", claimed_by
                    FROM activity_queue
                    WHERE id = $1
                    "#,
                    activity_id
                )
                .fetch_optional(&self.pool)
                .await?;

                match exists {
                    Some(activity) => {
                        if activity.status == ActivityStatus::Completed
                            || activity.status == ActivityStatus::Failed
                        {
                            // Activity already finished - heartbeat no longer needed
                            // This is normal for race condition where completion/failure happens
                            // while heartbeat is in-flight. Return success silently.
                            debug!(
                                activity_id = %activity_id,
                                status = ?activity.status,
                                "Heartbeat received for finished activity (ignored)"
                            );
                            Ok(())
                        } else if activity.claimed_by.as_deref() != Some(worker_id) {
                            // Activity exists but claimed_by doesn't match
                            error!(
                                activity_id = %activity_id,
                                worker_id = %worker_id,
                                "Activity reclaimed by another worker"
                            );
                            Err(QueueError::ActivityReclaimed)
                        } else {
                            // Activity exists, correct worker, but wrong status
                            warn!(
                                activity_id = %activity_id,
                                status = ?activity.status,
                                "Activity not in running state"
                            );
                            Err(QueueError::InvalidStatus {
                                expected: "running".to_string(),
                                actual: format!("{:?}", activity.status),
                            })
                        }
                    }
                    None => {
                        // Activity doesn't exist at all
                        error!(activity_id = %activity_id, "Activity not found");
                        Err(QueueError::ActivityNotFound(activity_id))
                    }
                }
            }
        }
    }

    async fn fail(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        retryable: bool,
        result: ActivityResult,
    ) -> Result<bool> {
        // One transaction holds the row's FOR UPDATE lock from the read that
        // decides on a retry to the write
        let mut tx = self.pool.begin().await?;
        let failed = fail_on(&mut tx, activity_id, worker_id, retryable, &result).await?;
        tx.commit().await?;
        if failed.will_retry {
            self.announcer.activity(&failed.worker);
        }
        Ok(failed.will_retry)
    }

    async fn fail_with_event(
        &self,
        activity_id: Uuid,
        worker_id: &str,
        retryable: bool,
        result: ActivityResult,
        event: FailureEvent,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let failed = fail_on(&mut tx, activity_id, worker_id, retryable, &result).await?;
        let inserted = insert_event(&mut *tx, &event(failed.will_retry)).await?;
        tx.commit().await?;
        if failed.will_retry {
            self.announcer.activity(&failed.worker);
        }
        if inserted {
            self.announcer.events();
        }
        Ok(failed.will_retry)
    }

    async fn cancel_pending(
        &self,
        workflow_id: Uuid,
        activity_key: &str,
        iteration: Option<i32>,
    ) -> Result<bool> {
        let result = sqlx::query!(
            r#"
            UPDATE activity_queue
            SET status = 'failed'::activity_status,
                completed_at = NOW()
            WHERE workflow_id = $1
              AND activity_key = $2
              AND iteration IS NOT DISTINCT FROM $3
              AND status = 'pending'::activity_status
            "#,
            workflow_id,
            activity_key,
            iteration
        )
        .execute(&self.pool)
        .await?;

        let cancelled = result.rows_affected() > 0;
        if cancelled {
            debug!(
                workflow_id = %workflow_id,
                activity_key = %activity_key,
                iteration = ?iteration,
                "Pending activity cancelled"
            );
        }

        Ok(cancelled)
    }

    async fn cancel_workflow_pending(&self, workflow_id: Uuid) -> Result<u64> {
        let result = sqlx::query!(
            r#"
            UPDATE activity_queue
            SET status = 'failed'::activity_status,
                completed_at = NOW()
            WHERE workflow_id = $1
              AND status IN ('pending'::activity_status, 'waiting'::activity_status)
            "#,
            workflow_id
        )
        .execute(&self.pool)
        .await?;

        let cancelled = result.rows_affected();
        if cancelled > 0 {
            debug!(
                workflow_id = %workflow_id,
                cancelled = cancelled,
                "Cancelled unclaimed queue rows for terminal workflow"
            );
        }

        Ok(cancelled)
    }

    async fn next_due_in(&self, worker: &str) -> Result<Option<std::time::Duration>> {
        // Runs after an empty claim, so the worker's pending rows are the
        // future-dated ones; read through idx_queue_claimable (worker prefix)
        let seconds: Option<f64> = sqlx::query_scalar(
            r#"
            SELECT EXTRACT(EPOCH FROM MIN(scheduled_for) - NOW())::float8
            FROM activity_queue
            WHERE worker = $1
              AND status = 'pending'::activity_status
              AND scheduled_for > NOW()
            "#,
        )
        .bind(worker)
        .fetch_one(&self.pool)
        .await?;

        Ok(seconds
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(std::time::Duration::from_secs_f64))
    }

    async fn reclaim_stale_activities(&self, limit: i64) -> Result<Vec<StaleActivityInfo>> {
        // Use a transaction to ensure consistent handling of all stale activities
        let mut tx = self.pool.begin().await?;

        // Find all stale activities (running + timeout exceeded)
        // We need to handle two cases:
        // 1. Activities with retries remaining -> reset to pending
        // 2. Activities with no retries remaining -> mark as failed
        // An activity whose workflow has ended (completed, failed or
        // cancelled) is never run again, whatever retries it has left: it
        // was left to finish on its own, and it did not.
        let stale_activities = sqlx::query!(
            r#"
            SELECT id, workflow_id, activity_key, worker, iteration, retry_count, max_retries,
                   COALESCE(
                       (SELECT w.status::text IN ('completed', 'failed', 'cancelled')
                        FROM workflows w
                        WHERE w.id = activity_queue.workflow_id),
                       FALSE
                   ) AS "workflow_ended!"
            FROM activity_queue
            WHERE status = 'running'::activity_status
              AND claimed_at IS NOT NULL
              AND NOW() > claimed_at + timeout_duration
            ORDER BY claimed_at ASC
            LIMIT $1
            FOR UPDATE SKIP LOCKED
            "#,
            limit
        )
        .fetch_all(&mut *tx)
        .await?;

        if stale_activities.is_empty() {
            return Ok(vec![]);
        }

        let mut results = Vec::with_capacity(stale_activities.len());
        // Worker types with an activity reset to pending, announced after commit
        let mut requeued_workers = std::collections::BTreeSet::new();
        // Whether a failure's event was written, announced after commit
        let mut event_written = false;

        for activity in stale_activities {
            let has_retries =
                activity.retry_count < activity.max_retries && !activity.workflow_ended;

            if has_retries {
                requeued_workers.insert(activity.worker.clone());
                // Reset to pending for retry
                sqlx::query!(
                    r#"
                    UPDATE activity_queue
                    SET status = 'pending'::activity_status,
                        claimed_by = NULL,
                        claimed_at = NULL,
                        scheduled_for = NOW(),
                        retry_count = retry_count + 1
                    WHERE id = $1
                    "#,
                    activity.id
                )
                .execute(&mut *tx)
                .await?;

                warn!(
                    activity_id = %activity.id,
                    workflow_id = %activity.workflow_id,
                    activity_key = %activity.activity_key,
                    retry_count = activity.retry_count + 1,
                    max_retries = activity.max_retries,
                    "Reclaimed stale activity - reset to pending for retry"
                );

                results.push(StaleActivityInfo {
                    workflow_id: activity.workflow_id,
                    activity_key: activity.activity_key,
                    iteration: activity.iteration,
                    action: StaleActivityAction::ResetToPending,
                    retry_count: activity.retry_count + 1,
                    max_retries: activity.max_retries,
                });
            } else {
                // No retries remaining - mark as failed
                sqlx::query!(
                    r#"
                    UPDATE activity_queue
                    SET status = 'failed'::activity_status,
                        completed_at = NOW()
                    WHERE id = $1
                    "#,
                    activity.id
                )
                .execute(&mut *tx)
                .await?;

                warn!(
                    activity_id = %activity.id,
                    workflow_id = %activity.workflow_id,
                    activity_key = %activity.activity_key,
                    retry_count = activity.retry_count,
                    max_retries = activity.max_retries,
                    "Reclaimed stale activity - marked as failed (retries exhausted)"
                );

                let failed = StaleActivityInfo {
                    workflow_id: activity.workflow_id,
                    activity_key: activity.activity_key,
                    iteration: activity.iteration,
                    action: StaleActivityAction::MarkedFailed,
                    retry_count: activity.retry_count,
                    max_retries: activity.max_retries,
                };
                // The failure's event, in the transaction that marks the row:
                // nothing looks at a failed row again, so a row failed
                // without its event would leave its workflow running for good
                event_written |= insert_event(&mut *tx, &failed.timed_out_event()).await?;
                results.push(failed);
            }
        }

        tx.commit().await?;
        for worker in &requeued_workers {
            self.announcer.activity(worker);
        }
        if event_written {
            self.announcer.events();
        }

        Ok(results)
    }
}

/// Mark a running activity claimed by `worker_id` completed. An activity this
/// worker already completed is a success (a retried report).
async fn complete_on(conn: &mut PgConnection, activity_id: Uuid, worker_id: &str) -> Result<()> {
    // Verify the activity is claimed by this worker before completing
    // Use soft-delete (status='completed') instead of hard-delete to prevent
    // race condition with in-flight heartbeat requests
    let result = sqlx::query!(
        r#"
            UPDATE activity_queue
            SET status = 'completed'::activity_status,
                completed_at = NOW()
            WHERE id = $1 AND claimed_by = $2 AND status = 'running'::activity_status
            "#,
        activity_id,
        worker_id
    )
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() > 0 {
        debug!(
            activity_id = %activity_id,
            worker_id = %worker_id,
            "Activity marked as completed"
        );
        Ok(())
    } else {
        not_completed(conn, activity_id, worker_id).await
    }
}

/// Why an activity that wasn't running under `worker_id` didn't complete: a
/// success if this worker already completed it (a retried report), otherwise
/// the error.
async fn not_completed(conn: &mut PgConnection, activity_id: Uuid, worker_id: &str) -> Result<()> {
    // Check if activity exists to provide better error
    let exists = sqlx::query!(
        r#"
            SELECT id, claimed_by, status AS "status: ActivityStatus"
            FROM activity_queue
            WHERE id = $1
            "#,
        activity_id
    )
    .fetch_optional(&mut *conn)
    .await?;

    match exists {
        Some(activity) => {
            if activity.claimed_by.as_deref() != Some(worker_id) {
                error!(
                    activity_id = %activity_id,
                    expected_worker = ?activity.claimed_by,
                    actual_worker = %worker_id,
                    "Activity claimed by different worker"
                );
                Err(QueueError::ActivityReclaimed)
            } else if activity.status == ActivityStatus::Completed {
                // Activity already completed - this is idempotent, return success
                debug!(
                    activity_id = %activity_id,
                    "Activity already completed (idempotent)"
                );
                Ok(())
            } else {
                // Activity exists but status is wrong
                warn!(
                    activity_id = %activity_id,
                    status = ?activity.status,
                    "Activity not in running state"
                );
                Err(QueueError::InvalidStatus {
                    expected: "running".to_string(),
                    actual: format!("{:?}", activity.status),
                })
            }
        }
        None => {
            // Activity doesn't exist (shouldn't happen with soft-delete)
            debug!(
                activity_id = %activity_id,
                "Activity not found"
            );
            Err(QueueError::ActivityNotFound(activity_id))
        }
    }
}

/// Fail a running activity claimed by `worker_id`: requeue it with backoff if
/// it may be retried, or mark it failed. Returns whether it will be retried.
/// Locks the row (`FOR UPDATE`) until `conn`'s transaction ends.
/// What [`fail_on`] did to a failed activity
struct Failed {
    /// Requeued as pending for another attempt
    will_retry: bool,
    /// The activity's worker type, whose workers a retry wakes
    worker: String,
}

async fn fail_on(
    conn: &mut PgConnection,
    activity_id: Uuid,
    worker_id: &str,
    retryable: bool,
    result: &ActivityResult,
) -> Result<Failed> {
    // Get activity details to determine if we should retry
    // FOR UPDATE lock is held until transaction commits
    let activity = sqlx::query!(
        r#"
            SELECT id, workflow_id, activity_key, worker, status AS "status: ActivityStatus",
                   claimed_by, retry_count, max_retries, settings
            FROM activity_queue
            WHERE id = $1
            FOR UPDATE
            "#,
        activity_id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(QueueError::ActivityNotFound(activity_id))?;

    // Verify the activity is claimed by this worker
    if activity.claimed_by.as_deref() != Some(worker_id) {
        error!(
            activity_id = %activity_id,
            expected_worker = ?activity.claimed_by,
            actual_worker = %worker_id,
            "Activity claimed by different worker"
        );
        return Err(QueueError::ActivityReclaimed);
    }

    // Verify the activity is still running
    if activity.status != ActivityStatus::Running {
        warn!(
            activity_id = %activity_id,
            status = ?activity.status,
            "Activity not in running state"
        );
        return Err(QueueError::InvalidStatus {
            expected: "running".to_string(),
            actual: format!("{:?}", activity.status),
        });
    }

    // Determine if we should retry based on retryable flag and retry count
    let will_retry = retryable && (activity.retry_count < activity.max_retries);

    if will_retry {
        // Requeue with backoff. The retry policy's backoff shape lives only
        // in the settings JSONB (max_attempts was projected into max_retries
        // at schedule time); activities without a retry policy get the
        // default shape (exponential, base 2s, factor 2, cap 300s).
        let retry_policy = activity
            .settings
            .as_ref()
            .and_then(|v| serde_json::from_value::<ActivitySettings>(v.clone()).ok())
            .and_then(|s| s.retry)
            .unwrap_or_default();
        let failed_attempt = (activity.retry_count + 1).max(1) as u32;
        let backoff_seconds = retry_policy.backoff_seconds(failed_attempt);

        sqlx::query!(
            r#"
                UPDATE activity_queue
                SET status = 'pending'::activity_status,
                    claimed_by = NULL,
                    claimed_at = NULL,
                    scheduled_for = NOW() + make_interval(secs => $2),
                    retry_count = retry_count + 1
                WHERE id = $1
                "#,
            activity_id,
            backoff_seconds as f64
        )
        .execute(&mut *conn)
        .await?;

        debug!(
            activity_id = %activity_id,
            workflow_id = %activity.workflow_id,
            retry_count = activity.retry_count + 1,
            max_retries = activity.max_retries,
            backoff_seconds = backoff_seconds,
            "Activity requeued for retry with backoff"
        );
    } else {
        // Permanent failure - mark as failed (soft-delete)
        sqlx::query!(
            r#"
                UPDATE activity_queue
                SET status = 'failed'::activity_status,
                    completed_at = NOW()
                WHERE id = $1
                "#,
            activity_id
        )
        .execute(&mut *conn)
        .await?;

        warn!(
            activity_id = %activity_id,
            workflow_id = %activity.workflow_id,
            activity_key = %activity.activity_key,
            error = ?result.error,
            "Activity permanently failed"
        );
    }

    Ok(Failed {
        will_retry,
        worker: activity.worker,
    })
}
