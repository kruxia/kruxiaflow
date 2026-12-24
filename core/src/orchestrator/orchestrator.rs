use super::{
    ConsumerPacing, OrchestratorConfig, Result,
    dependency_evaluator::{
        ACTIVITIES_FAILED, find_ready_or_unresolvable_activities,
        find_skipped_or_unresolvable_activities, is_success_met, is_workflow_complete,
        status_to_string, success_out_of_reach,
    },
    window::InFlightWindow,
    workflow_state::{
        WorkflowActivityStatus, WorkflowBudget, apply_event_to_state, initialize_workflow_state,
        load_materialized_state_and_budget, load_workflow_definition,
        load_workflow_definition_by_id, payload_decimal, save_materialized_state,
    },
};
use crate::cost::{ActivityCostRecord, CostCalculator, CostTracker, UsageEntry};
use crate::events::{
    EventCursor, EventSource, NewWorkflowEvent, Wake, WakeReceiver, WorkflowEvent,
    WorkflowEventType, WorkflowStatus,
};
use crate::queue::{Activity, ActivityQueue, StaleActivityAction};
use crate::subscription::{
    ExpiredSubscription, NewSubscription, SubscriptionService, close_waits, discard_held_signals,
    take_held_signal,
};
use crate::workflow::template::{TemplateContext, resolve_template_value};
use crate::workflow::{BudgetAction, OnTimeout, apply_duration, parse_scheduled_for};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CONSUMER_ID: &str = "orchestrator";
const MAX_EVENT_PROCESSING_RETRIES: u32 = 5;

/// Backoff while the database is unreachable, for the poller and for a
/// handler's event alike. Each attempt can itself wait out the pool's
/// acquire timeout, so the cap keeps recovery within a few seconds of the
/// database coming back without hammering it while it is gone.
const OUTAGE_RETRY_MIN: std::time::Duration = std::time::Duration::from_millis(250);
const OUTAGE_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(5);

// Conditional span creation macro - only creates spans when profiling feature is enabled
#[cfg(feature = "profiling")]
macro_rules! profile_span {
    ($($tt:tt)*) => {
        tracing::debug_span!($($tt)*)
    };
}

#[cfg(not(feature = "profiling"))]
macro_rules! profile_span {
    ($($tt:tt)*) => {
        tracing::Span::none()
    };
}

/// Resolves when `token` is cancelled; never, without a token
async fn cancelled(token: &Option<CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// What a partition reports to the poller when it is done with an event
struct Resolved(EventCursor);

/// Everything a partition's handler needs to process events
#[derive(Clone)]
struct HandlerContext {
    event_source: Arc<dyn EventSource>,
    activity_queue: Arc<dyn ActivityQueue>,
    subscription_service: Arc<dyn SubscriptionService>,
    config: OrchestratorConfig,
    /// Cancelled when the orchestrator stops, for any reason
    stop: CancellationToken,
}

/// Which partition handles a workflow's events. Stable for the life of the
/// process, which is all that is needed: nothing is queued across a restart.
fn partition_of(workflow_id: Uuid, partitions: usize) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    workflow_id.hash(&mut hasher);
    (hasher.finish() % partitions as u64) as usize
}

/// One partition: handle its events one at a time, in the order received.
///
/// All events of a workflow reach the same partition in commit order, so
/// they are applied one at a time in that order. A failing event is retried
/// here, spaced by the minimum poll interval; later events of the partition
/// wait behind it so that none of the same workflow overtakes it. After the
/// last retry the event is replaced by a failure event and counts as
/// resolved. Failures that are the database being unreachable are not
/// counted: the event waits for the database, on a backoff, however long it
/// is gone. Every resolution is reported to the poller, which also takes it
/// as a cue to poll (see `run_orchestrator`).
async fn run_partition(
    mut events: mpsc::UnboundedReceiver<WorkflowEvent>,
    resolved: mpsc::UnboundedSender<Resolved>,
    ctx: HandlerContext,
) {
    loop {
        let event = tokio::select! {
            biased;
            _ = ctx.stop.cancelled() => return,
            event = events.recv() => match event {
                Some(event) => event,
                None => return,
            },
        };

        let mut failure_count = 0u32;
        let mut outage_retry = OUTAGE_RETRY_MIN;
        loop {
            let Err(e) = process_workflow_event(
                &event,
                &ctx.event_source,
                &ctx.activity_queue,
                &ctx.subscription_service,
                &ctx.config,
            )
            .await
            else {
                break;
            };

            // The database being out of reach says nothing about the event:
            // it is not counted toward poison (which would skip it, and with
            // the failure event unpublishable, hang its workflow), only
            // tried again once the database may be back
            if e.is_connection_error() {
                tracing::debug!(
                    event_id = %event.id,
                    workflow_id = %event.workflow_id,
                    error = %e,
                    retry_in_ms = outage_retry.as_millis() as u64,
                    "Database unreachable while processing event; retrying"
                );
                tokio::select! {
                    _ = ctx.stop.cancelled() => return,
                    _ = tokio::time::sleep(outage_retry) => {}
                }
                outage_retry = (outage_retry * 2).min(OUTAGE_RETRY_MAX);
                continue;
            }

            failure_count += 1;
            tracing::error!(
                event_id = %event.id,
                workflow_id = %event.workflow_id,
                event_type = ?event.event_type,
                failure_count,
                max_retries = MAX_EVENT_PROCESSING_RETRIES,
                error = %e,
                "Failed to process event"
            );

            if failure_count >= MAX_EVENT_PROCESSING_RETRIES {
                tracing::error!(
                    event_id = %event.id,
                    workflow_id = %event.workflow_id,
                    event_type = ?event.event_type,
                    failure_count,
                    "Poison message detected - publishing failure event after {} failed attempts",
                    MAX_EVENT_PROCESSING_RETRIES
                );
                // The poison event itself counts as resolved (skipped); the
                // failure event will be processed normally
                let _ = publish_failure_for_poison_event(&event, &ctx.event_source, &e.to_string())
                    .await;
                break;
            }

            // Unresolved: the event stays in the window, pinning the durable
            // cursor, and is tried again after a pause
            tokio::select! {
                _ = ctx.stop.cancelled() => return,
                _ = tokio::time::sleep(ctx.config.poll_interval_min) => {}
            }
        }

        if resolved.send(Resolved(event.cursor())).is_err() {
            return;
        }
    }
}

/// Run the orchestrator
/// Polls for events, evaluates dependencies, schedules activities
///
/// # Structure
///
/// One poller (this function) reads events in cursor order and hands each
/// to one of `partitions` handler tasks chosen by the workflow id
/// (`run_partition`). Events of different workflows are handled
/// concurrently; events of one workflow are handled one at a time in commit
/// order. With one partition every event is handled serially.
///
/// The poller reads ahead of the durable cursor. It keeps the cursor of the
/// last event it fetched in memory, and an [`InFlightWindow`] of the events
/// fetched but not yet acknowledged. The durable cursor is written only
/// through the contiguous resolved prefix of that window, so it never passes
/// an unresolved event: a failing event pins it until the event is retried
/// successfully or declared poison. The window is bounded by
/// `max_in_flight`; when it is full the poller waits for the front to move.
///
/// # Waiting
///
/// After a non-empty fetch the poller fetches again at once; after an empty
/// one it waits for the event source's wake signal, a handler finishing an
/// event, or a timer, whichever comes first. The wake only shortens the
/// wait: every wake and every timer tick runs the same catch-up fetch, so
/// the loop is correct without it.
///
/// A handler finishing counts as a wake because delivery is bounded by the
/// oldest writing transaction on the instance, and a handler's own
/// transaction holds back events that committed after it began writing.
/// When it ends nothing notifies, so the handler tells the poller.
///
/// How long the timer runs is decided by [`ConsumerPacing`]. An empty fetch
/// does not always mean the loop is caught up: committed events can be
/// waiting behind the delivery horizon, and nothing announces the moment
/// they are released. Before any wait longer than the minimum interval the
/// poller asks the event source, and while events are pending it retries on
/// a short backoff instead of the idle wait.
///
/// Delivery is at-least-once: a crash before the cursor write replays up to
/// a window of events, and orchestrators sharing a consumer id race, so
/// every event handler is replay-idempotent.
///
/// # Arguments
/// * `event_source` - Event source for polling workflow events
/// * `activity_queue` - Activity queue for scheduling activities
/// * `config` - Orchestrator configuration
/// * `shutdown_token` - Optional cancellation token for graceful shutdown
#[tracing::instrument(skip(
    event_source,
    activity_queue,
    subscription_service,
    config,
    shutdown_token
))]
pub async fn run_orchestrator(
    event_source: Arc<dyn EventSource>,
    activity_queue: Arc<dyn ActivityQueue>,
    subscription_service: Arc<dyn SubscriptionService>,
    config: OrchestratorConfig,
    shutdown_token: Option<CancellationToken>,
) -> Result<()> {
    let wake = event_source.wake();
    let poll_interval_max = config.effective_poll_interval_max(wake.is_some());
    let partitions = config.effective_partitions();
    let max_in_flight = config.effective_max_in_flight();

    if partitions < config.partitions {
        tracing::warn!(
            configured = config.partitions,
            running = partitions,
            pool_max_connections = config.pool.options().get_max_connections(),
            "Fewer orchestrator partitions than configured: the connection pool cannot serve more"
        );
    }

    tracing::info!(
        "Orchestrator starting with consumer_id={}, partitions={}, max_in_flight={}, \
         max_event_retries={}, event_wake={}, poll_interval_max={}ms",
        CONSUMER_ID,
        partitions,
        max_in_flight,
        MAX_EVENT_PROCESSING_RETRIES,
        if wake.is_some() { "notify" } else { "poll" },
        poll_interval_max.as_millis()
    );

    // Spawn background task to check for stuck workflows and stale activities
    let timeout_config = config.clone();
    let timeout_event_source = event_source.clone();
    let timeout_activity_queue = activity_queue.clone();
    let timeout_subscription_service = subscription_service.clone();
    let timeout_shutdown = shutdown_token.clone();
    tokio::spawn(async move {
        timeout_checker_task(
            timeout_config,
            timeout_event_source,
            timeout_activity_queue,
            timeout_subscription_service,
            timeout_shutdown,
        )
        .await;
    });

    // Handlers stop when the orchestrator does, whether it was asked to shut
    // down or the poller failed
    let stop = CancellationToken::new();
    let _stop_on_exit = stop.clone().drop_guard();

    let (resolved_tx, resolved_rx) = mpsc::unbounded_channel();
    let ctx = HandlerContext {
        event_source: event_source.clone(),
        activity_queue,
        subscription_service,
        config: config.clone(),
        stop: stop.clone(),
    };
    let mut handlers = JoinSet::new();
    let queues: Vec<mpsc::UnboundedSender<WorkflowEvent>> = (0..partitions)
        .map(|_| {
            let (queue_tx, queue_rx) = mpsc::unbounded_channel();
            handlers.spawn(run_partition(queue_rx, resolved_tx.clone(), ctx.clone()));
            queue_tx
        })
        .collect();
    drop(resolved_tx);

    let mut poller = Poller {
        event_source,
        pacing: ConsumerPacing::new(
            config.poll_interval_min,
            config.poll_interval_max,
            poll_interval_max,
            config.backoff_multiplier,
            wake.is_some(),
        ),
        wake,
        window: InFlightWindow::new(),
        fetch_cursor: None,
        resolved: resolved_rx,
        queues,
        max_in_flight,
        pending_ack: None,
    };

    let result = poller.run(&shutdown_token).await;

    // Let each handler finish the event it is on, then acknowledge what
    // resolved. Events still queued are read again at the next start.
    stop.cancel();
    while handlers.join_next().await.is_some() {}
    if result.is_ok() {
        tracing::info!("Shutdown requested, orchestrator stopping gracefully");
        poller.acknowledge_resolved().await?;
    }
    result
}

/// The orchestrator's reader: fetches events, dispatches them to partitions
/// and stores the durable cursor
struct Poller {
    event_source: Arc<dyn EventSource>,
    pacing: ConsumerPacing,
    wake: Option<WakeReceiver>,
    window: InFlightWindow,
    /// Cursor of the last event fetched; `None` until the first event, when
    /// fetching starts from the durable cursor
    fetch_cursor: Option<EventCursor>,
    resolved: mpsc::UnboundedReceiver<Resolved>,
    queues: Vec<mpsc::UnboundedSender<WorkflowEvent>>,
    max_in_flight: usize,
    /// End of the resolved prefix not yet written to the durable cursor
    pending_ack: Option<EventCursor>,
}

impl Poller {
    /// Run until shutdown is requested (`Ok`) or a fault that retrying
    /// cannot mend (`Err`).
    ///
    /// The database going away (a restarted or recreated PostgreSQL, a
    /// network drop) is waited out: the step is retried on a backoff until
    /// the database answers again. Nothing is lost meanwhile: the window,
    /// the fetch cursor and the unwritten acknowledgement stay as they were,
    /// and a failed fetch or cursor write has changed nothing.
    async fn run(&mut self, shutdown_token: &Option<CancellationToken>) -> Result<()> {
        let mut retry = OUTAGE_RETRY_MIN;
        let mut outage_since: Option<std::time::Instant> = None;
        loop {
            if let Some(token) = shutdown_token
                && token.is_cancelled()
            {
                return Ok(());
            }

            match self.step(shutdown_token).await {
                Ok(()) => {
                    if let Some(since) = outage_since.take() {
                        tracing::info!(
                            outage_secs = since.elapsed().as_secs(),
                            "Database reachable again; orchestrator resuming"
                        );
                        retry = OUTAGE_RETRY_MIN;
                    }
                }
                Err(e) if e.is_connection_error() => {
                    if outage_since.is_none() {
                        outage_since = Some(std::time::Instant::now());
                        tracing::warn!(
                            error = %e,
                            "Database unreachable; orchestrator waiting for it to come back"
                        );
                    } else {
                        tracing::debug!(error = %e, retry_in_ms = retry.as_millis() as u64,
                            "Database still unreachable");
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(retry) => {}
                        _ = cancelled(shutdown_token) => {}
                    }
                    retry = (retry * 2).min(OUTAGE_RETRY_MAX);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One turn of the loop: store the cursor, then fetch and dispatch, or
    /// wait when there is nothing to fetch or no room in the window
    async fn step(&mut self, shutdown_token: &Option<CancellationToken>) -> Result<()> {
        self.acknowledge_resolved().await?;

        // A full window: wait for the front to move
        let free = self.max_in_flight.saturating_sub(self.window.len());
        if free == 0 {
            tokio::select! {
                resolved = self.resolved.recv() => self.note_resolved(resolved)?,
                _ = cancelled(shutdown_token) => {}
            }
            return Ok(());
        }

        let events = self
            .event_source
            .poll_after(CONSUMER_ID, self.fetch_cursor, free)
            .await?;

        if events.is_empty() {
            return self.wait_for_events(shutdown_token).await;
        }

        tracing::trace!("Polled {} events", events.len());
        for event in events {
            self.dispatch(event)?;
        }
        self.pacing.progressed();
        // Drain: the next step fetches again at once
        Ok(())
    }

    /// Record a fetched event and hand it to its workflow's partition
    fn dispatch(&mut self, event: WorkflowEvent) -> Result<()> {
        let cursor = event.cursor();
        self.fetch_cursor = Some(cursor);
        self.window.push(cursor);

        // ActivityScheduled and ActivityWaiting are for observability only;
        // the handler ignores them, so they resolve here
        if matches!(
            event.event_type,
            WorkflowEventType::ActivityScheduled | WorkflowEventType::ActivityWaiting
        ) {
            self.pending_ack = self.window.resolve(cursor).or(self.pending_ack);
            return Ok(());
        }

        let partition = partition_of(event.workflow_id, self.queues.len());
        self.queues[partition]
            .send(event)
            .map_err(|_| handlers_stopped())
    }

    /// After an empty fetch: wait for a wake, a handler finishing, or the
    /// pacing timer
    async fn wait_for_events(&mut self, shutdown_token: &Option<CancellationToken>) -> Result<()> {
        // The first empty fetch after progress or a wake waits the minimum
        // interval and asks nothing, which keeps the check below off the
        // busy path. After that the poller is caught up, unless committed
        // events are waiting behind the delivery horizon. If the check
        // itself fails, retry soon: the next fetch reports a database that
        // is really down.
        let interval = match self.pacing.linger() {
            Some(interval) => interval,
            None => {
                let pending = match self
                    .event_source
                    .has_pending_events_after(CONSUMER_ID, self.fetch_cursor)
                    .await
                {
                    Ok(pending) => pending,
                    Err(e) => {
                        tracing::debug!(error = %e, "Pending-events check failed");
                        true
                    }
                };
                self.pacing.caught_up(pending)
            }
        };
        tracing::trace!("No events found, waiting up to {:?}", interval);

        let wake = async {
            match self.wake.as_mut() {
                Some(wake) => wake.wait(interval).await,
                None => {
                    tokio::time::sleep(interval).await;
                    Wake::TimedOut
                }
            }
        };
        tokio::select! {
            woken = wake => {
                if woken == Wake::Woken {
                    self.pacing.woken();
                }
            }
            resolved = self.resolved.recv() => {
                self.note_resolved(resolved)?;
                self.pacing.woken();
            }
            _ = cancelled(shutdown_token) => {}
        }
        Ok(())
    }

    /// Mark one reported event resolved
    fn note_resolved(&mut self, resolved: Option<Resolved>) -> Result<()> {
        let Resolved(cursor) = resolved.ok_or_else(handlers_stopped)?;
        self.pending_ack = self.window.resolve(cursor).or(self.pending_ack);
        Ok(())
    }

    /// Take in every resolution reported so far and store the durable
    /// cursor through the resolved prefix: one forward-only write, however
    /// many events resolved
    async fn acknowledge_resolved(&mut self) -> Result<()> {
        while let Ok(resolved) = self.resolved.try_recv() {
            self.note_resolved(Some(resolved))?;
        }
        if let Some(cursor) = self.pending_ack {
            self.event_source
                .update_position(CONSUMER_ID, cursor)
                .await?;
            self.pending_ack = None;
        }
        Ok(())
    }
}

/// The handlers are gone while the poller is still running: they only stop
/// when the orchestrator does, so one of them panicked
fn handlers_stopped() -> super::OrchestratorError {
    super::OrchestratorError::InternalError(
        "orchestrator event handler stopped unexpectedly".into(),
    )
}

/// Compute scheduled_for timestamp based on activity settings
///
/// Handles both relative delays (e.g., "5s", "30m") and absolute timestamps (ISO 8601).
/// Templates are resolved using the provided context.
///
/// Applies every time the orchestrator schedules the activity: its first
/// run, and each later round of a loop, so a `delay` spaces a loop's rounds
/// out. A retry is not scheduled here: the queue reschedules it with the
/// retry backoff.
///
/// Returns:
/// - Some(DateTime) if activity should be delayed
/// - None if activity should execute immediately
fn compute_scheduled_for(
    activity_def: &crate::workflow::ActivityDefinition,
    template_context: &TemplateContext,
) -> Result<Option<DateTime<Utc>>> {
    let settings = match &activity_def.settings {
        Some(s) => s,
        None => return Ok(None), // No settings = immediate execution
    };

    // Case 1: delay (relative with flexible units)
    if let Some(delay_str) = &settings.delay {
        // Resolve template (in case of "{{INPUT.delay}}m")
        let delay_value = serde_json::Value::String(delay_str.clone());
        let resolved_value =
            resolve_template_value(&delay_value, template_context).map_err(|e| {
                super::OrchestratorError::TemplateFailed(format!(
                    "Failed to resolve delay template for activity {}: {}",
                    activity_def.key, e
                ))
            })?;

        let resolved_delay = resolved_value.as_str().ok_or_else(|| {
            super::OrchestratorError::TemplateFailed(format!(
                "Resolved delay template for activity {} is not a string: {}",
                activity_def.key, resolved_value
            ))
        })?;

        // Apply duration to current time
        let scheduled_time = apply_duration(Utc::now(), resolved_delay).map_err(|e| {
            super::OrchestratorError::TemplateFailed(format!(
                "Failed to parse duration '{}' for activity {}: {}",
                resolved_delay, activity_def.key, e
            ))
        })?;

        tracing::debug!(
            "Activity {} scheduled with delay {} (resolved: {}) -> {}",
            activity_def.key,
            delay_str,
            resolved_delay,
            scheduled_time
        );

        return Ok(Some(scheduled_time));
    }

    // Case 2: scheduled_for (absolute)
    if let Some(template) = &settings.scheduled_for {
        // Resolve template to get ISO 8601 string
        let scheduled_value = serde_json::Value::String(template.clone());
        let resolved_value =
            resolve_template_value(&scheduled_value, template_context).map_err(|e| {
                super::OrchestratorError::TemplateFailed(format!(
                    "Failed to resolve scheduled_for template for activity {}: {}",
                    activity_def.key, e
                ))
            })?;

        let resolved_timestamp = resolved_value.as_str().ok_or_else(|| {
            super::OrchestratorError::TemplateFailed(format!(
                "Resolved scheduled_for template for activity {} is not a string: {}",
                activity_def.key, resolved_value
            ))
        })?;

        // Parse ISO 8601 to DateTime
        let dt = parse_scheduled_for(resolved_timestamp).map_err(|e| {
            super::OrchestratorError::TemplateFailed(format!(
                "Failed to parse timestamp '{}' for activity {}: {}",
                resolved_timestamp, activity_def.key, e
            ))
        })?;

        // Validate not in the past (warning, not error)
        if dt < Utc::now() {
            tracing::warn!(
                "Activity {} scheduled in the past: {} (will execute immediately)",
                activity_def.key,
                dt
            );
        }

        tracing::debug!(
            "Activity {} scheduled for absolute time {} (resolved: {})",
            activity_def.key,
            template,
            dt
        );

        return Ok(Some(dt));
    }

    // Case 3: No scheduling (immediate execution)
    Ok(None)
}

/// Build TemplateContext from WorkflowState for resolving template expressions
fn build_template_context(
    state: &super::workflow_state::WorkflowState,
    workflow_id: uuid::Uuid,
    secrets: &HashMap<String, String>,
) -> TemplateContext {
    let mut context = TemplateContext::new();

    // Add workflow inputs from input field
    if let serde_json::Value::Object(input_obj) = &state.input {
        let inputs: HashMap<String, serde_json::Value> = input_obj
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        context = context.with_inputs(inputs);
    }

    // Add secrets (from environment variables KRUXIAFLOW_SECRET_*)
    context = context.with_secrets(secrets.clone());

    // Add activity outputs, iteration outputs, and status
    for (activity_key, activity_state) in &state.activities {
        // Add all activities to context, even if they don't have outputs yet
        // This ensures iteration-scoped activities are always available as arrays
        // and status is always accessible for conditional dependencies
        let outputs = activity_state.outputs.clone().unwrap_or_default();
        context.add_activity_state(
            activity_key.clone(),
            outputs,
            activity_state.iteration_outputs.clone(),
            activity_state.iteration,
            activity_state.accumulated_cost_usd,
            status_to_string(activity_state.status),
        );
    }

    // Add workflow-level variables
    context.workflow.insert(
        "id".to_string(),
        serde_json::Value::String(workflow_id.to_string()),
    );
    context.workflow.insert(
        "status".to_string(),
        serde_json::Value::String(state.status.to_string()),
    );

    context
}

/// `{{SIGNAL}}` for an activity: when it waits for a signal, the data the
/// signal carried, or null when it carried none (or the wait timed out with
/// `on_timeout: continue`). Undefined for an activity that doesn't wait.
///
/// An activity's templates are resolved only once its wait is over, so the
/// data in state is this round's.
fn signal_for(
    state: &super::workflow_state::WorkflowState,
    activity: &crate::workflow::ActivityDefinition,
) -> Option<serde_json::Value> {
    activity
        .settings
        .as_ref()
        .and_then(|s| s.wait_for_signal.as_ref())?;
    Some(
        state
            .activities
            .get(&activity.key)
            .and_then(|s| s.signal_data.clone())
            .unwrap_or(serde_json::Value::Null),
    )
}

/// Handle ActivityFailed event.
///
/// The queue is the single retry authority: it decided retry-vs-terminal from
/// its own `retry_count`/`max_retries` columns and already requeued the row
/// (with backoff, original parameters) before this event was published — the
/// decision arrives in the payload's `will_retry`. This function follows that
/// decision instead of re-deriving it from workflow state: on retry it updates
/// state bookkeeping (attempt, error, status) and re-checks the budget for LLM
/// activities, cancelling the queued attempt if the budget is exhausted; on
/// terminal failure it returns false so the caller applies the failure to state
/// and the workflow can complete as failed without any restart.
/// A retry whose parameters no longer resolve is cancelled and the activity
/// fails with `TEMPLATE_ERROR` through a new terminal `ActivityFailed`.
/// Returns true if this event is fully handled (the activity will be retried,
/// or its template failure is in flight), false if it fails permanently.
#[allow(clippy::too_many_arguments)]
async fn handle_activity_failed(
    state: &mut super::workflow_state::WorkflowState,
    definition: &crate::workflow::WorkflowDefinition,
    workflow_budget: &WorkflowBudget,
    event: &WorkflowEvent,
    event_source: &Arc<dyn EventSource>,
    activity_queue: &Arc<dyn ActivityQueue>,
    pool: &sqlx::PgPool,
    secrets: &HashMap<String, String>,
) -> Result<bool> {
    let activity_key = event
        .activity_key
        .as_ref()
        .ok_or_else(|| super::OrchestratorError::MissingActivityKey)?;

    // Get activity definition
    let activity_def = definition
        .activities
        .iter()
        .find(|a| &a.key == activity_key)
        .ok_or_else(|| {
            super::OrchestratorError::ActivityNotFound(format!(
                "Activity definition not found: {}",
                activity_key
            ))
        })?;

    // Worker-reported failures carry `error_message`; orchestrator-internal
    // publishers (poison, timeout, signal expiry) carry `error`.
    let error_message = event
        .payload
        .get("error_message")
        .or_else(|| event.payload.get("error"))
        .and_then(|e| e.as_str())
        .unwrap_or("Unknown error");

    // Absent means terminal: every internal publisher is terminal by
    // construction; only the queue's decision can grant a retry.
    let will_retry = event
        .payload
        .get("will_retry")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Get current attempt number (before mutable borrow)
    let current_attempt = state
        .activities
        .get(activity_key)
        .map(|a| a.attempt)
        .unwrap_or(1);

    if !will_retry {
        tracing::error!(
            workflow_id = %state.workflow_id,
            activity_key = %activity_key,
            attempt = current_attempt,
            error = %error_message,
            "Activity failed permanently (not retryable or max attempts reached)"
        );
        return Ok(false); // Don't retry - let it fail permanently
    }

    // Build template context for resolving parameters (before mutating state);
    // {{ACTIVITY.*}} is the activity being retried, and {{SIGNAL}} the data
    // that ended its wait, if it waits
    let mut template_context = build_template_context(state, state.workflow_id, secrets);
    template_context.set_current_activity(activity_def);
    template_context.set_signal(signal_for(state, activity_def));

    // Bookkeeping: mirror in state what the queue already did to its row.
    let activity_state = state.activities.get_mut(activity_key).ok_or_else(|| {
        super::OrchestratorError::ActivityNotFound(format!(
            "Activity state not found: {}",
            activity_key
        ))
    })?;

    activity_state.set_error(error_message.to_string());
    activity_state.increment_attempt();
    let attempt = activity_state.attempt;

    // Reset status to Pending so the retried attempt's completion/failure
    // events pass the duplicate guard.
    activity_state.status = WorkflowActivityStatus::Pending;

    // Budget gate: a retry of a budgeted activity must not run once the cost
    // recorded so far (this failed attempt's included) has reached a budget,
    // whatever worker runs the activity (#62).
    if let Some(refusal) = budget_refusal(
        pool,
        state.workflow_id,
        activity_def,
        definition,
        workflow_budget,
    )
    .await?
    {
        // The queue already requeued the row; withdraw that attempt so the
        // budget is enforced, then fail permanently.
        let cancelled = activity_queue
            .cancel_pending(state.workflow_id, activity_key, event.iteration)
            .await?;

        if cancelled {
            tracing::warn!(
                workflow_id = %state.workflow_id,
                activity_key = %activity_key,
                reason = %refusal.reason,
                "Cancelled queued retry: budget reached"
            );
            record_budget_abort(pool, state.workflow_id, activity_key, attempt, &refusal).await;
            return Ok(false); // Don't retry, let it fail permanently
        }

        // A worker claimed the retry before the cancel landed: the attempt
        // in flight runs, and the next decision point enforces the budget.
        tracing::warn!(
            workflow_id = %state.workflow_id,
            activity_key = %activity_key,
            reason = %refusal.reason,
            "Budget reached but retry already claimed; allowing in-flight attempt"
        );
    }

    // LLM activities are also gated on an estimate of the retry's own cost,
    // and only they need resolved parameters (the queued row keeps its
    // original parameters — resolution here feeds the budget estimator,
    // nothing else).
    let activity_name_str = activity_def.activity_name.as_deref().unwrap_or("");
    if activity_name_str == "llm_prompt" || activity_name_str == "embedding" {
        let params_value = serde_json::to_value(
            activity_def
                .parameters
                .as_ref()
                .unwrap_or(&Default::default()),
        )
        .map_err(|e| {
            super::OrchestratorError::TemplateFailed(format!(
                "Failed to serialize parameters: {}",
                e
            ))
        })?;

        let resolved_params = match resolve_template_value(&params_value, &template_context) {
            Ok(resolved) => resolved,
            Err(e) => {
                // The budget cannot be checked: cancel the retry and fail the
                // activity with the template error, not this event (#19).
                // A worker may have claimed the retry before this cancel; the
                // outcome then depends on which event is processed first:
                // - the TEMPLATE_ERROR failure published here: the activity
                //   fails, and the retry's completion or failure is ignored
                //   (if that failure requeued another attempt, the row stays
                //   claimable and its result is ignored too);
                // - the retry's completion: the activity completes with its
                //   outputs, and the TEMPLATE_ERROR failure is ignored;
                // - the retry's failure: the activity fails. A retryable one
                //   comes back to this branch, which withdraws the attempt the
                //   queue requeued (if this cancel has not already) and
                //   publishes this failure again; the event dedup drops the copy.
                activity_queue
                    .cancel_pending(state.workflow_id, activity_key, event.iteration)
                    .await?;
                fail_unresolvable_activity(
                    state,
                    activity_def,
                    &format!("Failed to resolve templates in activity {activity_key}: {e}"),
                    event_source,
                )
                .await?;
                return Ok(true); // Handled: the terminal failure is in flight
            }
        };

        let (_params_w_budget, should_schedule) = enrich_llm_activity_params_w_budget(
            activity_name_str,
            resolved_params,
            activity_def,
            definition,
            activity_key,
            state.workflow_id,
            attempt,
            pool,
        )
        .await?;

        if !should_schedule {
            // The queue already requeued the row; cancel that pending attempt
            // so the exhausted budget is enforced, then fail permanently.
            let cancelled = activity_queue
                .cancel_pending(state.workflow_id, activity_key, event.iteration)
                .await?;

            if cancelled {
                tracing::warn!(
                    workflow_id = %state.workflow_id,
                    activity_key = %activity_key,
                    "Cancelled queued retry due to budget constraint"
                );
                return Ok(false); // Don't retry, let it fail permanently
            }

            // A worker claimed the retry before the cancel landed — let the
            // in-flight attempt run; the next decision point enforces the budget.
            tracing::warn!(
                workflow_id = %state.workflow_id,
                activity_key = %activity_key,
                "Budget exhausted but retry already claimed; allowing in-flight attempt"
            );
        }
    }

    tracing::info!(
        workflow_id = %state.workflow_id,
        activity_key = %activity_key,
        worker = %activity_def.worker,
        attempt = attempt,
        error = %error_message,
        "Activity retry requeued by queue with backoff"
    );

    // Publish ActivityScheduled event for observability
    // For looping activities, include iteration to avoid unique constraint violation
    let iteration = if activity_def.is_loop_activity {
        Some(activity_state.iteration as i32)
    } else {
        None
    };

    let scheduled_event = NewWorkflowEvent {
        workflow_id: state.workflow_id,
        event_type: WorkflowEventType::ActivityScheduled,
        activity_key: Some(activity_key.clone()),
        payload: json!({
            "worker": activity_def.worker,
            "activity_name": activity_def.activity_name,
            "attempt": activity_state.attempt,
        }),
        iteration,
    };
    event_source.publish(scheduled_event).await?;

    Ok(true) // Retry already requeued by the queue
}

/// Handle a failed attempt of an activity whose workflow has already ended
/// (cancelled, or failed from outside the activity flow).
///
/// The queue decides retries before the orchestrator sees the failure, and it
/// does not know the workflow has ended: a retryable failure has already been
/// requeued. That retry is withdrawn here, and the failure is then terminal.
/// If a worker has claimed the retry before it could be withdrawn, that
/// attempt is in flight like any other running activity: it is left to
/// finish, and the activity stays pending so its report is recorded.
///
/// Returns true if the event is fully handled (an attempt is in flight),
/// false if the activity fails permanently.
async fn retry_in_ended_workflow(
    state: &mut super::workflow_state::WorkflowState,
    event: &WorkflowEvent,
    activity_queue: &Arc<dyn ActivityQueue>,
) -> Result<bool> {
    let will_retry = event
        .payload
        .get("will_retry")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !will_retry {
        return Ok(false);
    }
    let activity_key = event
        .activity_key
        .as_ref()
        .ok_or_else(|| super::OrchestratorError::MissingActivityKey)?;

    let withdrawn = activity_queue
        .cancel_pending(state.workflow_id, activity_key, event.iteration)
        .await?;
    if withdrawn {
        tracing::info!(
            workflow_id = %state.workflow_id,
            activity_key = %activity_key,
            status = %state.status,
            "Withdrew the retry of an activity whose workflow has ended"
        );
        return Ok(false);
    }

    tracing::warn!(
        workflow_id = %state.workflow_id,
        activity_key = %activity_key,
        status = %state.status,
        "Workflow has ended but the retry was already claimed; allowing in-flight attempt"
    );
    if let Some(activity_state) = state.activities.get_mut(activity_key) {
        let error_message = event
            .payload
            .get("error_message")
            .or_else(|| event.payload.get("error"))
            .and_then(|e| e.as_str())
            .unwrap_or("Unknown error");
        activity_state.set_error(error_message.to_string());
        activity_state.increment_attempt();
        activity_state.status = WorkflowActivityStatus::Pending;
    }
    Ok(true)
}

/// Process a workflow event and advance workflow execution.
///
/// # Methodology
///
/// This function implements the **event-driven orchestration loop** through a multi-phase process
/// that updates workflow state incrementally and schedules ready activities.
///
/// ## Architecture Overview
///
/// **Event-Driven**: Workflow progresses one event at a time (not polling/scanning)
/// **Transactional**: All state changes within a single ACID transaction **Concurrent-Safe**:
/// PostgreSQL advisory locks prevent race conditions **Incremental**: Applies one event to existing
/// state (not replaying all events)
///
/// ## Processing Phases
///
/// ### Phase 0: Event Filter
/// - Skip `ActivityScheduled` events (observability-only, not orchestration)
/// - Prevents duplicate scheduling and performance degradation
///
/// ### Phase 1: Transaction & Locking
/// **Purpose**: Ensure exclusive access to workflow state during evaluation
///
/// 1. Begin PostgreSQL transaction
/// 2. Acquire advisory lock: `pg_advisory_xact_lock(hash(workflow_id))`
///    - Serializes concurrent events for same workflow
///    - Automatically released on transaction commit/rollback
///    - Different workflows can process in parallel
///
/// ### Phase 2: Load Workflow Definition
/// **Purpose**: Get immutable workflow structure with precomputed metadata
///
/// - **Standard events**: Load via JOIN with workflows table
/// - **WorkflowCreated**: Load by definition_id from event payload (workflow row may not exist yet)
/// - Definition contains: activities, dependencies, loop metadata (`is_loop_activity`,
///   `is_back_edge`)
/// - **Performance**: Metadata precomputed at registration (O(1) lookups, not O(V+E) graph
///   traversal)
///
/// ### Phase 3: Load/Initialize Workflow State
/// **Purpose**: Get current execution state (activity statuses, outputs, iteration counters)
///
/// - **WorkflowCreated**: Initialize new state from definition + event payload
/// - **Other events**: Load materialized state from workflows table (O(1), not O(n) event replay)
/// - State includes: activity statuses, outputs, iteration counters, accumulated costs
///
/// ### Phase 4: Retry Logic (ActivityFailed Events Only)
/// **Purpose**: Handle activity failures with exponential backoff retry
///
/// 1. Check if activity has retry settings configured
/// 2. Check if max retry attempts exceeded
/// 3. If retriable:
///    - Increment attempt counter
///    - Calculate exponential backoff delay
///    - Publish `ActivityScheduled` event for retry
///    - Save state and **exit early** (don't mark as failed yet)
/// 4. If not retriable:
///    - Fall through to mark as permanently failed
///
/// ### Phase 5: Iteration Management (ActivityCompleted Events Only)
/// **Purpose**: Handle loop iteration for activities marked with `is_loop_activity = true`
///
/// **BEFORE applying event to state**:
/// 1. Check if activity is a loop activity (precomputed flag)
/// 2. If `iteration_scoped = true`:
///    - Extract outputs from event payload
///    - Archive to `iteration_outputs` map (grouped by name)
/// 3. Increment iteration counter for ALL loop activities (regardless of `iteration_scoped`)
/// 4. Iteration counter and outputs preserved across loop iterations
///
/// **Why before event application?**: Allows proper sequencing of archive → increment → apply
///
/// ### Phase 6: Apply Event to State
/// **Purpose**: Update workflow state based on event type
///
/// - `WorkflowCreated`: Set initial status
/// - `ActivityCompleted`: Update activity status, outputs, completion time, cost
/// - `ActivityFailed`: Update activity status, error message
/// - `ActivityScheduled`: Update activity status to Pending
/// - State mutations are incremental (not full replay)
///
/// ### Phase 7: Record LLM Costs (ActivityCompleted Events Only)
/// **Purpose**: Track token usage and costs for LLM activities
///
/// 1. Check if activity is LLM-based (`llm_prompt` or `embedding`)
/// 2. Extract usage metrics from event payload (prompt_tokens, completion_tokens, cost_usd)
/// 3. Insert into `llm_activity_costs` table for observability
/// 4. **Non-blocking**: Failures logged but don't fail workflow
///
/// ### Phase 8: Dependency Evaluation
/// **Purpose**: Find activities that are now ready to execute
///
/// 1. **For each activity** in definition:
///    - Check status gate (NotScheduled or Completed+loop)
///    - Check iteration limit (for loop activities)
///    - Evaluate dependencies:
///      - **Root activities** (no dependencies): Always ready
///      - **Forward dependencies**: Check completion + conditions
///      - **Back-edge dependencies**: Check loop conditions (iteration 0 auto-satisfied)
///    - Require ALL applicable dependencies satisfied (AND semantics)
/// 2. Return list of ready activities
///
/// **Performance**: O(D × C) per activity, no graph traversal (uses precomputed metadata)
///
/// ### Phase 9: Activity Scheduling
/// **Purpose**: Enqueue ready activities for worker execution
///
/// #### 9a. Budget Gate (Budgeted Activities)
/// For each ready activity that is budgeted (#62): a built-in LLM activity,
/// one run by a worker other than `std`, or one whose definition has
/// `settings.budget`
/// 1. Compare cost already recorded with the limits: the workflow's cost with
///    the workflow's limit, the activity's own cost with its own limit
/// 2. If a limit is reached and the action is `abort`:
///    - Skip scheduling (don't send to queue); see `budget_refusal`
///    - Fail the activity with "Budget exceeded before execution" (terminal
///      `ActivityFailed`, `BUDGET_EXCEEDED`); see `fail_unscheduled_activity`
///
/// #### 9b. Template Resolution
/// For each ready activity:
/// 1. Build template context:
///    - Workflow inputs (`INPUT.*`)
///    - Activity outputs (iteration-scoped as arrays, non-scoped as single values)
///    - Current activity info (`ACTIVITY.iteration`, `ACTIVITY.accumulated_cost_usd`)
/// 2. Resolve parameter templates via MiniJinja:
///    - `{{INPUT.topic}}` → actual input value
///    - `{{search.results | last}}` → latest iteration result
///    - `{{ACTIVITY.iteration}}` → current iteration number
/// 3. A template error fails that activity (terminal `ActivityFailed`,
///    `TEMPLATE_ERROR`), not the event; see `fail_unresolvable_activity`
///
/// #### 9c. Budget Enrichment (LLM Activities Only)
/// For `llm_prompt` and `embedding` activities:
/// 1. Check accumulated cost plus an estimate of the call vs budget limit
/// 2. If budget exceeded:
///    - Skip scheduling (don't send to queue)
///    - Fail the activity with "Budget exceeded before execution" (terminal
///      `ActivityFailed`, `BUDGET_EXCEEDED`)
/// 3. If budget OK:
///    - Enrich parameters with budget info
///    - Continue scheduling
///
/// #### 9d. Queue Scheduling
/// 1. Construct `Activity` objects with resolved parameters
/// 2. Include iteration number for loop activities
/// 3. Send to activity queue for worker consumption
/// 4. **Immediately** update state to `Pending` (prevents race if activity completes before event
///    processed)
/// 5. Initialize `iteration_outputs` map for first-time `iteration_scoped` activities
///
/// #### 9e. Event Publishing
/// For each scheduled activity:
/// 1. Publish `ActivityScheduled` event (observability)
/// 2. Include iteration number for loop activities (prevents unique constraint violations)
/// 3. **Note**: Orchestrator skips these events (Phase 0 filter)
///
/// ### Phase 10: Mark Skipped Activities
/// **Purpose**: Identify activities that can never execute due to unsatisfied conditions
///
/// 1. Find `NotScheduled` activities where:
///    - All dependencies are terminal (Completed/Failed/Skipped)
///    - No applicable dependencies (all conditions false)
///    - Not after a loop that is still running: an activity that depends on a
///      loop member without being one (a loop's exit step) waits until no loop
///      member is scheduled, running or waiting (#27)
/// 2. Mark as `Skipped` (terminal state)
/// 3. Allows workflow completion when conditional branches not taken
/// 4. If anything was skipped, go back to Phase 8: a skip can make another
///    activity ready, and no later event may come to schedule it (#25)
///
/// ### Phase 11: Workflow Completion Check
/// **Purpose**: Detect when workflow has reached terminal state
///
/// 1. Check if **all activities** are terminal (Completed/Failed/Skipped)
/// 2. If complete and **not already terminal**:
///    - Publish `WorkflowCompleted` or `WorkflowFailed` event
///    - Update workflow status in state
///    - Prevent duplicate completion events
///
/// ### Phase 12: State Persistence
/// **Purpose**: Atomically persist all state changes
///
/// 1. Save updated state to workflows table (materialized state column)
/// 2. Includes: activity statuses, outputs, iteration counters, accumulated costs
/// 3. **O(1) write**: Single UPDATE, not O(n) event inserts
///
/// ### Phase 13: Transaction Commit
/// **Purpose**: Make all changes visible and release lock
///
/// 1. Commit PostgreSQL transaction
/// 2. Advisory lock automatically released
/// 3. All state changes become visible to concurrent workflow events
///
/// ## Concurrency & Safety
///
/// **Advisory Locks**:
/// - Serialize events for same workflow (prevents race conditions)
/// - Different workflows process in parallel (no global lock)
/// - Transaction-scoped (automatic cleanup on error)
///
/// **Immediate State Updates**:
/// - Activities marked `Pending` immediately after scheduling
/// - Prevents race: activity completes before `ActivityScheduled` event processed
/// - Ensures state consistency
///
/// **Idempotency**:
/// - Events can be processed multiple times safely
/// - Status gates prevent duplicate scheduling
/// - Completion events only published once (terminal state check)
///
/// ## Loop Handling
///
/// **First Iteration** (iteration 0):
/// - Back-edge dependencies automatically satisfied
/// - Activity scheduled when forward dependencies met
/// - Iteration counter = 0
///
/// **Subsequent Iterations** (iteration 1+):
/// - ActivityCompleted → archive outputs → increment counter → apply event
/// - Back-edge conditions evaluated
/// - If conditions pass → re-schedule (loop back)
/// - If conditions fail or limit exceeded → don't schedule (exit loop)
///
/// **Iteration-Scoped Storage**:
/// - `iteration_scoped = true`: Outputs stored as arrays (one per iteration)
/// - `iteration_scoped = false`: Only latest output stored
/// - Template access: `{{activity.output}}` returns array or single value accordingly
///
/// ## Performance Characteristics
///
/// **Per Event**:
/// - Transaction overhead: ~1-5ms (network + lock)
/// - State load: O(1) (single SELECT)
/// - Dependency evaluation: O(A × D × C) where A=activities, D=dependencies, C=conditions
///   - No graph traversal (uses precomputed metadata)
///   - Typically <1ms for workflows with <100 activities
/// - Scheduling: O(R) where R=ready activities
/// - State save: O(1) (single UPDATE)
/// - Total: **~5-20ms** for typical workflows
///
/// **Scalability**:
/// - Different workflows process in parallel (advisory lock per workflow)
/// - No global bottlenecks
/// - Throughput: **100+ workflows/sec** (limited by database, not orchestration logic)
///
/// ## Error Handling
///
/// **Transaction Rollback**:
/// - Any error → transaction rolled back
/// - State changes discarded
/// - Advisory lock released
/// - Event can be retried (idempotent)
///
/// **Template Errors**:
/// - Invalid template syntax → workflow fails
/// - Error message includes activity key and template expression
///
/// **Budget Exceeded**:
/// - Activity marked as Failed
/// - Workflow can continue if other paths exist
/// - Only budgeted activities are refused; the `std` worker's free
///   activities, and steps that do not depend on a refused one, still run
///
/// **Cost Recording Failures**:
/// - Logged but don't fail workflow (non-critical)
#[tracing::instrument(
    skip(event, event_source, activity_queue, subscription_service, config),
    fields(
        workflow_id = %event.workflow_id,
        event_type = ?event.event_type
    )
)]
pub async fn process_workflow_event(
    event: &WorkflowEvent,
    event_source: &Arc<dyn EventSource>,
    activity_queue: &Arc<dyn ActivityQueue>,
    subscription_service: &Arc<dyn SubscriptionService>,
    config: &OrchestratorConfig,
) -> Result<()> {
    // Skip ActivityScheduled and ActivityWaiting events - they are for observability only, not orchestration
    // Processing them causes duplicate scheduling and performance issues
    if event.event_type == WorkflowEventType::ActivityScheduled
        || event.event_type == WorkflowEventType::ActivityWaiting
    {
        tracing::trace!(
            "Skipping {:?} event for workflow {}",
            event.event_type,
            event.workflow_id
        );
        return Ok(());
    }

    let event_start = std::time::Instant::now();

    // Begin transaction with workflow-level advisory lock
    let tx_start = std::time::Instant::now();
    let tx_span = profile_span!("begin_transaction");
    let mut tx = {
        let _enter = tx_span.enter();
        config.pool.begin().await?
    };
    tracing::trace!(
        "Transaction started in {:?} for workflow {}",
        tx_start.elapsed(),
        event.workflow_id
    );

    // Acquire exclusive lock for this workflow (prevents concurrent evaluation)
    // Uses hash of workflow_id to get a 64-bit integer for pg_advisory_xact_lock
    let lock_start = std::time::Instant::now();
    let lock_span = profile_span!("acquire_advisory_lock");
    {
        let _enter = lock_span.enter();
        sqlx::query!(
            "SELECT pg_advisory_xact_lock(hashtext($1::text))",
            event.workflow_id.to_string()
        )
        .execute(&mut *tx)
        .await?;
    }
    tracing::trace!(
        "Advisory lock acquired in {:?} for workflow {}",
        lock_start.elapsed(),
        event.workflow_id
    );

    tracing::debug!(
        "Processing event {} for workflow {}",
        event.event_type,
        event.workflow_id
    );

    // 1. Load workflow definition
    let def_start = std::time::Instant::now();
    let definition_span = profile_span!("load_workflow_definition");
    let definition = {
        let _enter = definition_span.enter();
        // For WorkflowCreated events, load definition by ID from event payload
        // (workflow row might not exist yet in test scenarios)
        if event.event_type == WorkflowEventType::WorkflowCreated {
            if let Some(definition_id) = event.payload.get("workflow_definition_id") {
                if let Some(definition_id_str) = definition_id.as_str() {
                    let def_uuid = uuid::Uuid::parse_str(definition_id_str).map_err(|e| {
                        super::OrchestratorError::WorkflowDefinitionNotFound(format!(
                            "Invalid workflow_definition_id: {}",
                            e
                        ))
                    })?;
                    load_workflow_definition_by_id(&mut tx, def_uuid).await?
                } else {
                    load_workflow_definition(&mut tx, event.workflow_id).await?
                }
            } else {
                // Fallback to normal join-based loading (production path)
                load_workflow_definition(&mut tx, event.workflow_id).await?
            }
        } else {
            load_workflow_definition(&mut tx, event.workflow_id).await?
        }
    };
    tracing::trace!(
        "Workflow definition loaded in {:?} for workflow {}",
        def_start.elapsed(),
        event.workflow_id
    );

    // 2. Load materialized state from workflows table (O(1), not O(n))
    //    Special case: WorkflowCreated needs to initialize state first
    let state_start = std::time::Instant::now();
    let state_span = profile_span!("load_workflow_state");
    let (mut state, mut workflow_budget) = {
        let _enter = state_span.enter();
        if event.event_type == WorkflowEventType::WorkflowCreated {
            // Replay guard: WorkflowCreated initializes state, and re-running
            // it would WIPE activity progress back to not_scheduled (event
            // delivery is at-least-once: crash replay, multiple
            // orchestrators sharing a consumer). If state is already initialized, this event was
            // fully processed — its queue inserts autocommit before the
            // state save, so nothing is lost by skipping.
            // The row, when it exists (it does outside tests), also carries
            // the workflow's budget.
            let existing = load_materialized_state_and_budget(&mut tx, event.workflow_id)
                .await
                .ok();
            if let Some((existing, _)) = &existing
                && !existing.activities.is_empty()
            {
                tracing::debug!(
                    workflow_id = %event.workflow_id,
                    "Ignoring duplicate WorkflowCreated event, state already initialized"
                );
                tx.commit().await?;
                return Ok(());
            }
            let workflow_budget = existing.map(|(_, budget)| budget).unwrap_or_default();

            // Initialize new workflow state
            let initial_state_data = event.payload.get("state_data").cloned();

            // Extract workflow_definition_id and input from payload
            let workflow_definition_id = event
                .payload
                .get("workflow_definition_id")
                .and_then(|v| v.as_str())
                .and_then(|s| uuid::Uuid::parse_str(s).ok());

            let input = event.payload.get("input").cloned();

            let state = initialize_workflow_state(
                &mut tx,
                event.workflow_id,
                &definition,
                initial_state_data,
                workflow_definition_id,
                input,
            )
            .await?;
            (state, workflow_budget)
        } else {
            // Load existing materialized state
            load_materialized_state_and_budget(&mut tx, event.workflow_id).await?
        }
    };

    tracing::trace!(
        "Workflow state loaded in {:?} for workflow {}",
        state_start.elapsed(),
        event.workflow_id
    );

    // 3. Handle ActivityFailed event with retry logic BEFORE applying to state
    if event.event_type == WorkflowEventType::ActivityFailed {
        // Only process if the activity is in a state where failure makes sense.
        // A duplicate event (e.g., from event replay) should not trigger another
        // retry or re-fail an activity that has already moved on.
        let activity_key = event
            .activity_key
            .as_ref()
            .ok_or_else(|| super::OrchestratorError::MissingActivityKey)?;
        let current_status = state.activities.get(activity_key).map(|a| a.status);

        match current_status {
            Some(
                WorkflowActivityStatus::Running
                | WorkflowActivityStatus::Waiting
                | WorkflowActivityStatus::Pending,
            ) => {
                // Expected states for a failure event — proceed with retry logic
            }
            Some(status) => {
                tracing::debug!(
                    activity_key = %activity_key,
                    status = ?status,
                    "Ignoring duplicate ActivityFailed event, activity is not running or waiting"
                );
                tx.commit().await?;
                return Ok(());
            }
            None => {
                // Activity not in state — shouldn't happen, but let it fall through
                // to apply_event_to_state which will handle the missing key
            }
        }

        // Record any spend reported with the failure BEFORE retry handling: a
        // failed attempt that made LLM calls still spent the money, and writing
        // the rows first means the retry's budget check sees them. The retry
        // path commits and returns early, so this cannot wait for the generic
        // recording step below. The failed attempt number is still current here
        // (increment happens inside handle_activity_failed).
        if let Some(activity_def) = definition
            .activities
            .iter()
            .find(|a| &a.key == activity_key)
        {
            match record_reported_activity_cost(
                &mut tx,
                event,
                &state,
                activity_def,
                &workflow_budget,
                config,
            )
            .await
            {
                Ok(totals) => {
                    // apply_event_to_state accumulates nothing for failures (and
                    // never runs on the retry path), so add the full total here.
                    let total = totals.total();
                    if total != Decimal::ZERO
                        && let Some(activity_state) = state.activities.get_mut(activity_key)
                    {
                        activity_state.add_cost(total);
                    }
                    workflow_budget.recorded_cost += totals.recorded();
                }
                Err(e) => {
                    tracing::error!(
                        workflow_id = %event.workflow_id,
                        activity_key = %activity_key,
                        error = %e,
                        "Failed to record activity cost for failed activity"
                    );
                    // Don't fail event processing, just log the error
                }
            }
        }

        let retry_start = std::time::Instant::now();
        let retry_handled = if state.status.is_terminal() {
            // The workflow has ended (cancelled, or failed from outside)
            // while this attempt was running. The queue has already requeued
            // a retry if the failure allowed one; nothing more runs for an
            // ended workflow, so the retry is withdrawn.
            retry_in_ended_workflow(&mut state, event, activity_queue).await?
        } else {
            handle_activity_failed(
                &mut state,
                &definition,
                &workflow_budget,
                event,
                event_source,
                activity_queue,
                &config.pool,
                &config.secrets,
            )
            .await?
        };

        if retry_handled {
            // Retry scheduled, or a template failure in flight - save state
            // and exit early
            tracing::trace!(
                "Activity retry scheduled in {:?} for workflow {}",
                retry_start.elapsed(),
                event.workflow_id
            );

            save_materialized_state(&mut tx, event.workflow_id, &state).await?;
            tx.commit().await?;
            return Ok(());
        }
        // Otherwise, fall through to mark as permanently failed
    }

    // 2.4. Stale completion of an earlier loop round: a loop activity already
    // re-scheduled (Pending again) passes the status guard below, so a replayed
    // completion from its previous round would be applied as a new one,
    // advancing the iteration and giving its dependents spurious new input
    // (#18). Completions carry the iteration they were scheduled with; one
    // that doesn't match the activity's current iteration is a replay.
    if event.event_type == WorkflowEventType::ActivityCompleted
        && let Some(activity_key) = event.activity_key.as_ref()
        && let Some(event_iteration) = event.iteration
        && let Some(current) = state.activities.get(activity_key)
        && definition
            .activities
            .iter()
            .any(|a| &a.key == activity_key && a.is_loop_activity)
        && i64::from(event_iteration) != i64::from(current.iteration)
    {
        tracing::debug!(
            activity_key = %activity_key,
            event_iteration,
            current_iteration = current.iteration,
            "Ignoring ActivityCompleted from an earlier loop iteration"
        );
        tx.commit().await?;
        return Ok(());
    }

    // 2.5. Duplicate/replay guard for completions (mirrors the ActivityFailed
    // guard above). Event delivery is at-least-once — crash replay and
    // multiple orchestrators sharing a consumer position can both deliver a
    // completion twice — and the
    // iteration management and cost recording below must run exactly once.
    // apply_event_to_state has its own internal guard, but it cannot protect
    // these two side effects.
    if event.event_type == WorkflowEventType::ActivityCompleted
        && let Some(activity_key) = event.activity_key.as_ref()
        && let Some(current) = state.activities.get(activity_key)
        && !matches!(
            current.status,
            WorkflowActivityStatus::Running
                | WorkflowActivityStatus::Waiting
                | WorkflowActivityStatus::Pending
        )
    {
        tracing::debug!(
            activity_key = %activity_key,
            status = ?current.status,
            "Ignoring duplicate ActivityCompleted event, activity is not running or waiting"
        );
        tx.commit().await?;
        return Ok(());
    }

    // 3. Apply THIS event to update state incrementally (just 1 event, not n events)
    let apply_start = std::time::Instant::now();
    let apply_span = profile_span!("apply_event_to_state");

    // Handle iteration management BEFORE applying event for ActivityCompleted
    // This allows us to archive outputs and increment iteration counter
    if event.event_type == WorkflowEventType::ActivityCompleted
        && let Some(activity_key) = &event.activity_key
        && let Some(activity_def) = definition
            .activities
            .iter()
            .find(|a| &a.key == activity_key)
        && let Some(activity_state) = state.activities.get_mut(activity_key)
    {
        // Check if this is a loop activity (precomputed during validation)
        if activity_def.is_loop_activity {
            tracing::debug!(
                "Activity {} is a loop activity (iteration={})",
                activity_key,
                activity_state.iteration
            );

            // Archive outputs BEFORE incrementing iteration
            // Only for iteration_scoped activities
            if activity_def.iteration_scoped
                // Get outputs from event payload and convert to Vec<ActivityOutput>
                && let Some(outputs) = event.payload.get("outputs") 
                && let serde_json::Value::Object(outputs_map) = outputs
            {
                let current_outputs: Vec<crate::workflow::ActivityOutput> = outputs_map
                    .iter()
                    .map(|(name, value)| {
                        crate::workflow::ActivityOutput::value(name.clone(), value.clone())
                    })
                    .collect();

                activity_state.archive_iteration_outputs(current_outputs);

                tracing::debug!(
                    "Archived iteration {} outputs for {}",
                    activity_state.iteration,
                    activity_key
                );
            }

            // Increment iteration counter for ALL looping activities
            activity_state.increment_iteration();

            tracing::debug!(
                "Incremented iteration counter for {} to {}",
                activity_key,
                activity_state.iteration
            );
        }
    }

    // A signal (or a timeout that continues) ends the activity's current wait.
    // It runs now, in this pass, instead of waiting again, and its subscription
    // is deleted so that the next wait (a later loop round) can create one.
    // Only a signal for the wait that is open counts: the activity is waiting,
    // in the loop round the event carries. A replay of an earlier round's
    // signal, or a duplicate once the activity has moved on, changes nothing.
    let signaled_activity = (event.event_type == WorkflowEventType::ActivitySignaled)
        .then_some(event.activity_key.as_ref())
        .flatten()
        .filter(|key| {
            state
                .activities
                .get(key.as_str())
                .is_some_and(|a| a.ends_wait(event.iteration))
        })
        .cloned();

    {
        let _enter = apply_span.enter();
        apply_event_to_state(&mut state, event)?;
    }

    if let Some(key) = &signaled_activity {
        subscription_service
            .delete_subscription(event.workflow_id, key)
            .await
            .map_err(|e| {
                super::OrchestratorError::InternalError(format!(
                    "Failed to delete signal subscription for activity {key}: {e}"
                ))
            })?;
    }
    tracing::trace!(
        "Event applied to state in {:?} for workflow {}",
        apply_start.elapsed(),
        event.workflow_id
    );

    // 3.5. Record costs for completed activities: built-in LLM usage, external
    // usage entries, and lump-sum cost reports all become activity_costs rows
    // here, before dependents are scheduled, so the next budget check sees them.
    if event.event_type == WorkflowEventType::ActivityCompleted {
        let cost_start = std::time::Instant::now();
        if let Some(activity_key) = &event.activity_key
            && let Some(activity_def) = definition
                .activities
                .iter()
                .find(|a| &a.key == activity_key)
        {
            match record_reported_activity_cost(
                &mut tx,
                event,
                &state,
                activity_def,
                &workflow_budget,
                config,
            )
            .await
            {
                Ok(totals) => {
                    // apply_event_to_state already accumulated the explicit
                    // payload costs; add only the server-computed portion so
                    // ACTIVITY.accumulated_cost_usd matches the recorded rows.
                    if totals.computed != Decimal::ZERO
                        && let Some(activity_state) = state.activities.get_mut(activity_key)
                    {
                        activity_state.add_cost(totals.computed);
                    }
                    workflow_budget.recorded_cost += totals.recorded();
                }
                Err(e) => {
                    tracing::error!(
                        workflow_id = %event.workflow_id,
                        activity_key = %activity_key,
                        error = %e,
                        "Failed to record activity cost"
                    );
                    // Don't fail the workflow, just log the error
                }
            }
        }

        tracing::trace!(
            "Cost recording completed in {:?} for workflow {}",
            cost_start.elapsed(),
            event.workflow_id
        );
    }

    // 3.6. Early exit for terminal workflow states
    // If workflow is already Completed, Failed or Cancelled, skip all scheduling logic
    // This prevents errors in scheduling from blocking workflow state persistence
    // and avoids scheduling activities for workflows that should not run anymore
    let is_terminal = state.status.is_terminal();

    if is_terminal {
        tracing::info!(
            workflow_id = %event.workflow_id,
            workflow_name = %state.definition_name,
            status = %state.status,
            "Workflow in terminal state, skipping activity scheduling"
        );

        // A workflow failed from outside the activity flow (e.g. the workflow
        // timeout with nothing claimed), or cancelled, may still have
        // unclaimed queue rows; cancel them so a worker that comes back later
        // doesn't execute (and spend) work for a dead workflow. Rows a worker
        // has claimed are left: a running activity finishes on its own, and
        // what it reports is still recorded. Gated on the event that ends
        // the workflow so replays of other events don't re-run the sweep; the
        // sweep itself is idempotent. Best-effort: never blocks persistence.
        if matches!(
            event.event_type,
            WorkflowEventType::WorkflowFailed | WorkflowEventType::WorkflowCancelled
        ) {
            let swept = match activity_queue
                .cancel_workflow_pending(event.workflow_id)
                .await
            {
                Ok(cancelled) => {
                    if cancelled > 0 {
                        tracing::info!(
                            workflow_id = %event.workflow_id,
                            cancelled = cancelled,
                            "Cancelled unclaimed queue rows for ended workflow"
                        );
                    }
                    true
                }
                Err(e) => {
                    tracing::error!(
                        workflow_id = %event.workflow_id,
                        error = %e,
                        "Failed to cancel queue rows for ended workflow"
                    );
                    false
                }
            };

            // A workflow that ended early shows what became of each
            // activity: one that had not started (not scheduled, waiting for
            // a signal, or queued and now withdrawn) is skipped. One a worker
            // is running stays pending, so that its completion or failure is
            // recorded when it reports. Only when this event is what ended
            // the workflow, not a request that arrived after it had ended.
            //
            // A workflow fails early when its success goes out of reach (#83)
            // and when it passes its timeout; one that failed with every
            // activity ended has nothing left to mark.
            let ended_by_this_event = match event.event_type {
                WorkflowEventType::WorkflowCancelled => state.status == WorkflowStatus::Cancelled,
                _ => state.status == WorkflowStatus::Failed,
            };
            if ended_by_this_event {
                let running: std::collections::HashSet<String> = sqlx::query_scalar!(
                    r#"
                    SELECT activity_key
                    FROM activity_queue
                    WHERE workflow_id = $1 AND status = 'running'::activity_status
                    "#,
                    event.workflow_id
                )
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();

                for activity_state in state.activities.values_mut() {
                    let skip = match activity_state.status {
                        WorkflowActivityStatus::NotScheduled | WorkflowActivityStatus::Waiting => {
                            true
                        }
                        // Queued rows are withdrawn only if the sweep ran: if
                        // it failed, a worker may still claim one and report
                        WorkflowActivityStatus::Pending | WorkflowActivityStatus::Running => {
                            swept && !running.contains(&activity_state.key)
                        }
                        _ => false,
                    };
                    if skip {
                        activity_state.status = WorkflowActivityStatus::Skipped;
                    }
                }
            }
        }

        // Signals still held for this workflow's waits (`hold_early`, #42)
        // can never be delivered now. Gated on the event that ends the
        // workflow, so replays of other events don't repeat the delete.
        if matches!(
            event.event_type,
            WorkflowEventType::WorkflowCompleted
                | WorkflowEventType::WorkflowFailed
                | WorkflowEventType::WorkflowCancelled
        ) {
            let discarded = discard_held_signals(&mut tx, event.workflow_id).await?;
            if discarded > 0 {
                tracing::info!(
                    workflow_id = %event.workflow_id,
                    discarded = discarded,
                    "Discarded held signals for ended workflow"
                );
            }

            // So can a wait still open: nothing runs when its signal arrives.
            // One with no timeout would otherwise stay open for good (#70).
            let closed = close_waits(&mut tx, event.workflow_id).await?;
            if closed > 0 {
                tracing::info!(
                    workflow_id = %event.workflow_id,
                    closed = closed,
                    "Closed open signal waits for ended workflow"
                );
            }
        }

        // Save the terminal state and return early
        save_materialized_state(&mut tx, event.workflow_id, &state).await?;
        tx.commit().await?;
        return Ok(());
    }

    // Steps 4 to 5.5 repeat until a pass skips nothing. Skipping is applied
    // after scheduling, and a skip can make another activity ready: a
    // `status == 'skipped'` branch, or a dependent whose other inputs are
    // done. Skipping publishes no event, so only another pass schedules that
    // activity (#25). Each extra pass follows at least one new skip, so the
    // loop ends.
    loop {
        // 3.9. A workflow fails at the moment its success can no longer be
        // reached, and nothing more is scheduled (#83): without
        // `settings.success` when an activity has failed, with it when an
        // activity it needs has failed or been skipped. Checked before each
        // scheduling pass, so nothing is scheduled in the pass that finds it.
        //
        // The pass that processes the `WorkflowFailed` published here
        // withdraws the queue rows no worker has claimed, closes signal waits
        // and marks what had not started as skipped. An activity a worker is
        // running is left to finish, and what it reports is recorded.
        if let Some(reason) = success_out_of_reach(&definition, &state)? {
            event_source
                .publish(NewWorkflowEvent {
                    workflow_id: event.workflow_id,
                    event_type: WorkflowEventType::WorkflowFailed,
                    activity_key: None,
                    payload: json!({ "reason": reason }),
                    iteration: None,
                })
                .await?;
            state.status = WorkflowStatus::Failed;
            tracing::info!(
                workflow_id = %event.workflow_id,
                workflow_name = %state.definition_name,
                reason = %reason,
                "Workflow failed: its success can no longer be reached"
            );
            break;
        }

        // 4. Find ready activities (using updated state)
        let eval_start = std::time::Instant::now();
        let eval_span = profile_span!(
            "evaluate_dependencies",
            num_activities = state.activities.len()
        );
        let ready_activities = {
            let _enter = eval_span.enter();

            // Log activity state distribution for observability
            let mut state_counts = std::collections::HashMap::new();
            for activity in state.activities.values() {
                *state_counts.entry(&activity.status).or_insert(0) += 1;
            }
            tracing::debug!(
                "Activity state distribution: not_scheduled={}, pending={}, completed={}, failed={}",
                state_counts
                    .get(&WorkflowActivityStatus::NotScheduled)
                    .unwrap_or(&0),
                state_counts
                    .get(&WorkflowActivityStatus::Pending)
                    .unwrap_or(&0),
                state_counts
                    .get(&WorkflowActivityStatus::Completed)
                    .unwrap_or(&0),
                state_counts
                    .get(&WorkflowActivityStatus::Failed)
                    .unwrap_or(&0)
            );

            let (mut ready, mut unresolvable) =
                find_ready_or_unresolvable_activities(&definition, &state)?;

            // The activity whose wait this event ended was already scheduled: its
            // dependencies were evaluated when the wait began. It runs now, without
            // re-evaluating them against state its own wait has changed (a
            // self-loop's `{{self.status == 'completed'}}` no longer holds). For
            // the same reason a condition that no longer resolves does not fail it.
            if let Some(key) = &signaled_activity
                && state
                    .activities
                    .get(key)
                    .is_some_and(|a| a.status == WorkflowActivityStatus::NotScheduled)
                && let Some(activity) = definition.activities.iter().find(|a| &a.key == key)
            {
                unresolvable.retain(|(a, _)| &a.key != key);
                if !ready.iter().any(|a| &a.key == key) {
                    ready.push(activity);
                }
            }
            (ready, unresolvable)
        };
        let (ready_activities, unresolvable_activities) = ready_activities;

        // Activities failed in this pass without being scheduled: for a
        // template error (#19), a budget, or a signal wait that could not be
        // opened (#79). Their `ActivityFailed` is in flight; they are not
        // queued, and no ActivityScheduled is published for them
        let mut failed_unscheduled: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        // Dependency conditions that cannot be evaluated fail their activity, not
        // this event (#19)
        for (activity, error) in &unresolvable_activities {
            fail_unresolvable_activity(&mut state, activity, error, event_source).await?;
        }
        tracing::trace!(
            "Dependencies evaluated in {:?} for workflow {} ({} ready)",
            eval_start.elapsed(),
            event.workflow_id,
            ready_activities.len()
        );

        tracing::debug!(
            "Found {} ready activities for workflow {}",
            ready_activities.len(),
            event.workflow_id
        );

        // 5. Schedule ready activities to queue
        if !ready_activities.is_empty() {
            let schedule_start = std::time::Instant::now();
            tracing::debug!(
                "Scheduling {} activities for workflow {}: [{}]",
                ready_activities.len(),
                event.workflow_id,
                ready_activities
                    .iter()
                    .map(|a| a.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );

            let schedule_span =
                profile_span!("schedule_activities", count = ready_activities.len());
            {
                let _enter = schedule_span.enter();

                // Build template context for resolving parameters
                let context_span = profile_span!("build_template_context");
                let mut template_context = {
                    let _enter = context_span.enter();
                    build_template_context(&state, event.workflow_id, &config.secrets)
                };

                // Resolve templates in activity parameters
                let mut activities_to_schedule = Vec::new();
                for a in &ready_activities {
                    // {{ACTIVITY.*}} is the activity being scheduled, and {{SIGNAL}}
                    // the data that ended its wait, if it waits
                    template_context.set_current_activity(a);
                    template_context.set_signal(signal_for(&state, a));

                    // Compute iteration for loop activities
                    let iteration = if a.is_loop_activity {
                        state.activities.get(&a.key).map(|s| s.iteration as i32)
                    } else {
                        None
                    };

                    // Budget gate, for a budgeted activity (an LLM built-in,
                    // one on a worker other than `std`, or one that declares a
                    // budget; #62): it is not scheduled once the cost recorded so
                    // far has reached a budget whose action is `abort`. It
                    // fails without running, as an LLM activity refused on its
                    // estimate does below, through a terminal `ActivityFailed`
                    // (#79): its dependents are then evaluated the usual way (a
                    // `status == 'failed'` branch runs, others are skipped);
                    // activities that do not depend on it, and activities that
                    // are not budgeted, are not affected.
                    // Before anything else: a refused activity takes no held
                    // signal and opens no wait, and one whose wait has just
                    // ended is checked here as it runs.
                    if let Some(refusal) = budget_refusal(
                        &config.pool,
                        event.workflow_id,
                        a,
                        &definition,
                        &workflow_budget,
                    )
                    .await?
                    {
                        tracing::warn!(
                            workflow_id = %event.workflow_id,
                            activity_key = %a.key,
                            reason = %refusal.reason,
                            "Activity not scheduled: budget reached"
                        );
                        let attempt = state.activities.get(&a.key).map(|s| s.attempt).unwrap_or(1);
                        record_budget_abort(
                            &config.pool,
                            event.workflow_id,
                            &a.key,
                            attempt,
                            &refusal,
                        )
                        .await;
                        fail_unscheduled_activity(
                            &mut state,
                            a,
                            BUDGET_EXCEEDED,
                            &format!("Budget exceeded before execution: {}", refusal.reason),
                            event_source,
                        )
                        .await?;
                        failed_unscheduled.insert(a.key.clone());
                        continue;
                    }

                    // A wait that holds early signals (`hold_early`, #42) first
                    // takes the oldest signal held for it: the activity then runs
                    // with that signal's data, without waiting. Taken on this
                    // pass's transaction, so the held signal is consumed only if
                    // this state is saved, and a signal sent meanwhile is held
                    // back until then (see `take_held_signal`).
                    let held_signal =
                        match a.settings.as_ref().and_then(|s| s.wait_for_signal.as_ref()) {
                            Some(wait_settings)
                                if wait_settings.hold_early
                                    && signaled_activity.as_deref() != Some(a.key.as_str()) =>
                            {
                                take_held_signal(
                                    &mut tx,
                                    event.workflow_id,
                                    &a.key,
                                    &wait_settings.event_name,
                                )
                                .await?
                            }
                            _ => None,
                        };
                    if let (Some(data), Some(wait_settings)) = (
                        &held_signal,
                        a.settings.as_ref().and_then(|s| s.wait_for_signal.as_ref()),
                    ) {
                        tracing::info!(
                            workflow_id = %event.workflow_id,
                            activity_key = %a.key,
                            "Activity takes a held signal instead of waiting"
                        );
                        if let Some(activity_state) = state.activities.get_mut(&a.key) {
                            activity_state.signal_data = Some(data.clone());
                        }
                        // {{SIGNAL}} is the held signal's data
                        template_context.set_signal(signal_for(&state, a));

                        // The signal's event, for the workflow's history and its
                        // observers, as when a waiting activity is signaled. The
                        // orchestrator has already acted on this signal: when it
                        // reads the event back, the activity is not waiting, so
                        // the event changes nothing. If this pass fails and is
                        // retried, the dedup index drops the second copy.
                        event_source
                            .publish(NewWorkflowEvent {
                                workflow_id: event.workflow_id,
                                event_type: WorkflowEventType::ActivitySignaled,
                                activity_key: Some(a.key.clone()),
                                payload: json!({
                                    "event_name": wait_settings.event_name,
                                    "signal_data": data,
                                    "held": true,
                                }),
                                iteration,
                            })
                            .await?;
                    }

                    // An activity that begins to wait for a signal is not resolved
                    // now: its parameters (and `{{SIGNAL}}`) are resolved when the
                    // wait ends, so a template can use the signal's data, and a
                    // budget is checked when it runs. Waiting is decided from its
                    // settings, before any of its templates. Not for the activity
                    // whose wait this event just ended, or one that just took a
                    // held signal.
                    if let Some(wait_settings) =
                        a.settings.as_ref().and_then(|s| s.wait_for_signal.as_ref())
                        && signaled_activity.as_deref() != Some(a.key.as_str())
                        && held_signal.is_none()
                    {
                        // Activity needs to wait for an external signal before executing
                        // Create a subscription instead of scheduling to queue
                        let new_sub = NewSubscription {
                            workflow_id: event.workflow_id,
                            activity_key: a.key.clone(),
                            event_name: wait_settings.event_name.clone(),
                            on_timeout: wait_settings.on_timeout.clone(),
                            timeout_seconds: wait_settings.timeout_seconds,
                            iteration,
                        };

                        match subscription_service.create_subscription(new_sub).await {
                            Ok(sub_id) => {
                                tracing::info!(
                                    workflow_id = %event.workflow_id,
                                    activity_key = %a.key,
                                    event_name = %wait_settings.event_name,
                                    timeout_seconds = ?wait_settings.timeout_seconds,
                                    subscription_id = %sub_id,
                                    "Activity now waiting for signal"
                                );

                                // Mark activity as Waiting in state
                                if let Some(activity_state) = state.activities.get_mut(&a.key) {
                                    activity_state.status = WorkflowActivityStatus::Waiting;
                                    activity_state.started_at = Some(chrono::Utc::now());
                                }

                                // Publish ActivityWaiting event
                                let waiting_event = NewWorkflowEvent {
                                    workflow_id: event.workflow_id,
                                    event_type: WorkflowEventType::ActivityWaiting,
                                    activity_key: Some(a.key.clone()),
                                    // A wait with no timeout: both null
                                    payload: json!({
                                        "event_name": wait_settings.event_name,
                                        "timeout_seconds": wait_settings.timeout_seconds,
                                        "on_timeout": wait_settings
                                            .timeout_seconds
                                            .map(|_| format!("{:?}", wait_settings.on_timeout)),
                                    }),
                                    iteration,
                                };
                                event_source.publish(waiting_event).await?;
                            }
                            Err(e) => {
                                tracing::error!(
                                    workflow_id = %event.workflow_id,
                                    activity_key = %a.key,
                                    "Failed to create subscription: {}",
                                    e
                                );
                                // The activity fails, through a terminal
                                // `ActivityFailed` (#79)
                                fail_unscheduled_activity(
                                    &mut state,
                                    a,
                                    "SIGNAL_SUBSCRIPTION_FAILED",
                                    &format!("Failed to create signal subscription: {}", e),
                                    event_source,
                                )
                                .await?;
                                failed_unscheduled.insert(a.key.clone());
                            }
                        }
                        continue;
                    }

                    // Resolve template expressions in parameters
                    let params_value =
                        serde_json::to_value(a.parameters.as_ref().unwrap_or(&Default::default()))
                            .map_err(|e| {
                                super::OrchestratorError::TemplateFailed(format!(
                                    "Failed to serialize parameters: {}",
                                    e
                                ))
                            })?;

                    // Debug: Log input parameters before resolution
                    if a.key == "store_passages"
                        && let Some(obj) = params_value.as_object()
                    {
                        tracing::info!(
                            activity = %a.key,
                            param_keys = ?obj.keys().collect::<Vec<_>>(),
                            has_embeddings_file_key = obj.contains_key("embeddings_file"),
                            embeddings_file_template = ?obj.get("embeddings_file"),
                            "Input parameters BEFORE template resolution"
                        );
                    }

                    // Debug: Log dependency activity outputs for template resolution
                    for dep in a.depends_on.iter().flatten() {
                        if let Some(dep_state) = state.activities.get(&dep.activity_key)
                            && let Some(outputs) = &dep_state.outputs
                        {
                            let output_names: Vec<_> = outputs.iter().map(|o| &o.name).collect();
                            tracing::info!(
                                activity = %a.key,
                                dependency = %dep.activity_key,
                                output_names = ?output_names,
                                "Template context: dependency outputs"
                            );
                            // Log the actual output values for debugging
                            for output in outputs {
                                tracing::debug!(
                                    activity = %a.key,
                                    dependency = %dep.activity_key,
                                    output_name = %output.name,
                                    output_value_type = ?output.value.as_object().map(|o| o.keys().collect::<Vec<_>>()).unwrap_or_default(),
                                    output_value_preview = %format!("{:.200}", output.value),
                                    "Template context: output detail"
                                );
                            }
                        }
                    }

                    let resolved_params =
                        match resolve_template_value(&params_value, &template_context) {
                            Ok(resolved) => {
                                // Debug: Log resolved embeddings-related fields
                                if a.key == "store_passages"
                                    && let Some(obj) = resolved.as_object()
                                {
                                    tracing::info!(
                                        activity = %a.key,
                                        embeddings_type = ?obj.get("embeddings").map(|v| match v {
                                            serde_json::Value::Null => "null",
                                            serde_json::Value::Array(_) => "array",
                                            _ => "other",
                                        }),
                                        embeddings_file = ?obj.get("embeddings_file"),
                                        "Resolved store_passages parameters"
                                    );
                                }
                                resolved
                            }
                            Err(e) => {
                                // This activity fails, not the event being processed
                                // (#19): retrying cannot change a template, and the
                                // upstream activity whose completion is being handled
                                // did succeed
                                fail_unresolvable_activity(
                                    &mut state,
                                    a,
                                    &format!(
                                        "Failed to resolve templates in activity {}: {}",
                                        a.key, e
                                    ),
                                    event_source,
                                )
                                .await?;
                                failed_unscheduled.insert(a.key.clone());
                                continue;
                            }
                        };

                    // Enrich LLM activity parameters with budget information
                    let activity_name_str = a.activity_name.as_deref().unwrap_or("");
                    let (params_w_budget, should_schedule) = enrich_llm_activity_params_w_budget(
                        activity_name_str,
                        resolved_params,
                        a,
                        &definition,
                        &a.key,
                        event.workflow_id,
                        state.activities.get(&a.key).map(|s| s.attempt).unwrap_or(1),
                        &config.pool,
                    )
                    .await?;

                    // Only schedule if budget check passed
                    if !should_schedule {
                        tracing::warn!("Skipping LLM activity {} due to budget constraint", a.key);
                        // The activity fails for the budget, through a terminal
                        // `ActivityFailed` (#79)
                        fail_unscheduled_activity(
                            &mut state,
                            a,
                            BUDGET_EXCEEDED,
                            "Budget exceeded before execution",
                            event_source,
                        )
                        .await?;
                        failed_unscheduled.insert(a.key.clone());
                        continue;
                    }

                    // Compute scheduled_for based on activity settings (a `delay`
                    // or `scheduled_for` template can fail like parameters, #19)
                    let scheduled_for = match compute_scheduled_for(a, &template_context) {
                        Ok(scheduled_for) => scheduled_for,
                        Err(super::OrchestratorError::TemplateFailed(error)) => {
                            fail_unresolvable_activity(&mut state, a, &error, event_source).await?;
                            failed_unscheduled.insert(a.key.clone());
                            continue;
                        }
                        Err(other) => return Err(other),
                    };

                    // Get signal_data from activity state if present
                    let signal_data = state
                        .activities
                        .get(&a.key)
                        .and_then(|s| s.signal_data.clone());

                    // Copy streaming config from activity definition into
                    // settings, and give an activity without a retry policy
                    // of its own the workflow's `max_retries` (#87): the
                    // queue takes the number of tries from `settings.retry`
                    let settings = {
                        let mut s = a.settings.clone().unwrap_or_default();
                        s.streaming = a.streaming.clone();
                        s.retry = definition.retry_policy_for(a);
                        Some(s)
                    };

                    activities_to_schedule.push(Activity {
                        key: a.key.clone(),
                        worker: a.worker.clone(),
                        activity_name: a.activity_name.clone().unwrap_or_default(),
                        parameters: params_w_budget,
                        settings,
                        scheduled_for,
                        output_definitions: a.output_definitions.clone(),
                        iteration,
                        signal_data,
                    });
                }

                // Log info when activities are started
                for activity in &activities_to_schedule {
                    tracing::info!(
                        workflow_id = %event.workflow_id,
                        activity_key = %activity.key,
                        worker = %activity.worker,
                        activity_name = %activity.activity_name,
                        iteration = ?activity.iteration,
                        "Activity started"
                    );
                }

                activity_queue
                    .schedule(event.workflow_id, activities_to_schedule)
                    .await?;

                // Update state immediately to mark activities as Pending
                // This prevents race condition where activity completes before ActivityScheduled event is processed
                // (Only for activities that were actually scheduled, not those entering Waiting state)
                for activity in &ready_activities {
                    // Failed without being scheduled: its failure is already in flight
                    if failed_unscheduled.contains(&activity.key) {
                        continue;
                    }
                    if let Some(activity_state) = state.activities.get_mut(&activity.key) {
                        // Skip activities that entered Waiting state (already handled above)
                        if activity_state.status == WorkflowActivityStatus::Waiting {
                            continue;
                        }
                        // Check if this is a loop-back (re-execution)
                        let is_loop_back =
                            activity_state.status == WorkflowActivityStatus::Completed;

                        if is_loop_back {
                            tracing::debug!(
                                "Activity {} is looping back (iteration={})",
                                activity.key,
                                activity_state.iteration
                            );

                            // Reset status for next iteration
                            // Note: iteration counter and iteration_outputs are preserved
                            activity_state.status = WorkflowActivityStatus::Pending;
                            activity_state.started_at = Some(chrono::Utc::now());
                            activity_state.completed_at = None;
                            // Don't reset outputs - they're either in iteration_outputs (iteration_scoped)
                            // or will be overwritten on next completion (non-iteration_scoped)
                        } else {
                            // First execution
                            activity_state.status = WorkflowActivityStatus::Pending;
                            activity_state.started_at = Some(chrono::Utc::now());

                            // Initialize iteration_outputs if iteration_scoped
                            if activity.iteration_scoped
                                && activity_state.iteration_outputs.is_none()
                            {
                                activity_state.iteration_outputs =
                                    Some(std::collections::HashMap::new());
                                tracing::debug!(
                                    "Initialized iteration_outputs for iteration_scoped activity {}",
                                    activity.key
                                );
                            }
                        }
                    }
                }

                // Publish ActivityScheduled events (for external observers)
                // Note: Orchestrator skips these events to avoid duplicate processing
                for activity in &ready_activities {
                    // Never queued: failed without being scheduled (#19, #79)
                    if failed_unscheduled.contains(&activity.key) {
                        continue;
                    }
                    // Skip activities that entered Waiting state (they got ActivityWaiting events instead)
                    if state
                        .activities
                        .get(&activity.key)
                        .is_some_and(|s| s.status == WorkflowActivityStatus::Waiting)
                    {
                        continue;
                    }

                    tracing::debug!(
                        "Publishing ActivityScheduled event for {} in workflow {}",
                        activity.key,
                        event.workflow_id
                    );

                    // For looping activities, include iteration to avoid unique constraint violation
                    let iteration = if activity.is_loop_activity {
                        state
                            .activities
                            .get(&activity.key)
                            .map(|s| s.iteration as i32)
                    } else {
                        None
                    };

                    let scheduled_event = NewWorkflowEvent {
                        workflow_id: event.workflow_id,
                        event_type: WorkflowEventType::ActivityScheduled,
                        activity_key: Some(activity.key.clone()),
                        payload: json!({
                            "worker": activity.worker,
                            "activity_name": activity.activity_name,
                        }),
                        iteration,
                    };
                    event_source.publish(scheduled_event).await?;
                }
            }
            tracing::trace!(
                "Activities scheduled and events published in {:?} for workflow {}",
                schedule_start.elapsed(),
                event.workflow_id
            );
        } else {
            tracing::debug!(
                "No activities ready to schedule for workflow {} (event: {:?})",
                event.workflow_id,
                event.event_type
            );
        }

        // 5.5. Mark activities as Skipped if they can never be scheduled. Repeat
        // until nothing changes: skipping one activity can make its dependents
        // skippable (#19). A skip can also make a dependent's condition
        // evaluable for the first time, and unresolvable (a condition on a
        // skipped step's result): that activity is failed, like in step 4
        let mut skipped_any = false;
        loop {
            let (skipped_activities, unresolvable_activities) =
                find_skipped_or_unresolvable_activities(&definition, &state)?;
            for (activity, error) in &unresolvable_activities {
                fail_unresolvable_activity(&mut state, activity, error, event_source).await?;
            }
            if skipped_activities.is_empty() {
                break;
            }
            tracing::debug!(
                "Marking {} activities as skipped for workflow {}: [{}]",
                skipped_activities.len(),
                event.workflow_id,
                skipped_activities
                    .iter()
                    .map(|a| a.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );

            for activity in skipped_activities {
                if let Some(activity_state) = state.activities.get_mut(&activity.key) {
                    activity_state.status = WorkflowActivityStatus::Skipped;
                    skipped_any = true;
                }
            }
        }
        if !skipped_any {
            break;
        }
    }

    // 6. Check for workflow completion
    // Only publish completion event if workflow is not already in a terminal state
    // This prevents publishing WorkflowCompleted/WorkflowFailed multiple times
    let is_terminal_state = state.status.is_terminal();

    if is_workflow_complete(&state) && !is_terminal_state {
        tracing::debug!(
            "Workflow {} completing with final status",
            event.workflow_id
        );

        // Every activity has ended. Success was still in reach in the last
        // pass (3.9), so it holds unless that pass's own skips lost it
        let succeeded = is_success_met(&definition, &state);
        let completion_event = if !succeeded {
            let reason = success_out_of_reach(&definition, &state)?
                .unwrap_or_else(|| ACTIVITIES_FAILED.to_string());
            NewWorkflowEvent {
                workflow_id: event.workflow_id,
                event_type: WorkflowEventType::WorkflowFailed,
                activity_key: None,
                payload: json!({ "reason": reason }),
                iteration: None,
            }
        } else {
            NewWorkflowEvent {
                workflow_id: event.workflow_id,
                event_type: WorkflowEventType::WorkflowCompleted,
                activity_key: None,
                payload: json!({}),
                iteration: None,
            }
        };

        event_source.publish(completion_event).await?;

        // Update workflow status in memory (will be persisted by save_materialized_state)
        let new_status = if succeeded {
            WorkflowStatus::Completed
        } else {
            WorkflowStatus::Failed
        };

        state.status = new_status;

        // Log workflow completion at info level
        tracing::info!(
            workflow_id = %event.workflow_id,
            workflow_name = %state.definition_name,
            status = %new_status,
            "Workflow completed"
        );
    }

    // 7. Save updated materialized state back to workflows table
    let save_start = std::time::Instant::now();
    let save_span = profile_span!("save_workflow_state");
    {
        let _enter = save_span.enter();
        save_materialized_state(&mut tx, event.workflow_id, &state).await?;
    }
    tracing::trace!(
        "Workflow state saved in {:?} for workflow {}",
        save_start.elapsed(),
        event.workflow_id
    );

    // Commit transaction (releases advisory lock automatically)
    let commit_start = std::time::Instant::now();
    let commit_span = profile_span!("commit_transaction");
    {
        let _enter = commit_span.enter();
        tx.commit().await?;
    }
    tracing::trace!(
        "Transaction committed in {:?} for workflow {}",
        commit_start.elapsed(),
        event.workflow_id
    );

    tracing::trace!(
        "Total event processing time: {:?} for workflow {} (event: {:?})",
        event_start.elapsed(),
        event.workflow_id,
        event.event_type
    );

    Ok(())
}

/// The worker that runs the engine's own activities. Apart from the LLM
/// activities, nothing it runs costs anything.
const STD_WORKER: &str = "std";

/// The `error_code` of the `ActivityFailed` event for an activity a budget
/// refused before it was scheduled.
const BUDGET_EXCEEDED: &str = "BUDGET_EXCEEDED";

/// Whether a budget can stop an activity from running. An activity is
/// *budgeted* when it may spend:
///
/// - it is a built-in LLM activity (`llm_prompt`, `embedding`);
/// - it is run by a worker other than `std`. Such a worker can report a cost
///   for anything it runs, and the engine cannot tell in advance whether it
///   will, so a workflow's budget alone is enough to stop it (#62);
/// - or its definition declares a budget (`settings.budget`, with or without
///   a limit of its own), which is how a `std` activity is made budgeted.
///
/// The `std` worker's other activities cost nothing, so they are not
/// budgeted and are never refused for budget, whatever has been spent: a
/// spent budget stops the activities that could spend more, and the steps
/// that depend on them, not the rest of the workflow. An activity on another
/// worker that spends nothing is exempted with `budget: {action: continue}`
/// (see [`effective_budget_action`]).
fn is_budgeted(activity_def: &crate::workflow::ActivityDefinition) -> bool {
    matches!(
        activity_def.activity_name.as_deref(),
        Some("llm_prompt") | Some("embedding")
    ) || activity_def.worker != STD_WORKER
        || activity_def
            .settings
            .as_ref()
            .is_some_and(|s| s.budget.is_some())
}

/// What a spent budget does to a budgeted activity: the action its own
/// `settings.budget` states, otherwise the workflow's, otherwise the default
/// (`abort`), which is also what a limit given only at submission gets. A
/// budget with a limit always states one (`abort` by default); one without a
/// limit follows the workflow unless it says otherwise.
fn effective_budget_action(
    activity_def: &crate::workflow::ActivityDefinition,
    workflow_def: &crate::workflow::WorkflowDefinition,
) -> BudgetAction {
    let workflow_action = workflow_def
        .settings
        .as_ref()
        .and_then(|s| s.budget.as_ref())
        .and_then(|b| b.action.clone())
        .unwrap_or_default();
    match activity_def
        .settings
        .as_ref()
        .and_then(|s| s.budget.as_ref())
    {
        Some(budget) => budget.action_or(workflow_action),
        None => workflow_action,
    }
}

/// Why an activity may not be scheduled: the cost already recorded has
/// reached a budget whose action is `abort`.
#[derive(Debug)]
struct BudgetRefusal {
    /// For the activity's error and the logs
    reason: String,
    activity_limit: Option<Decimal>,
    workflow_limit: Option<Decimal>,
}

/// The budget gate a budgeted activity passes before it is scheduled, and
/// before a retry of it runs (#62). An activity that is not budgeted (see
/// [`is_budgeted`]) is never refused here.
///
/// It compares cost already recorded with the limits: the workflow's cost with
/// the workflow's limit, and the activity's own cost (all attempts and loop
/// rounds) with its `settings.budget.limit`, if it has one. A limit is reached
/// when the cost equals or passes it. It needs no estimate of what the
/// activity will spend, so it holds for an activity run by any worker;
/// `llm_prompt` and `embedding` are checked on an estimate as well, in
/// [`enrich_llm_activity_params_w_budget`].
///
/// The workflow's figures come with its state (`workflow_budget`), so this
/// costs no query unless the activity has a limit of its own.
async fn budget_refusal(
    pool: &sqlx::PgPool,
    workflow_id: uuid::Uuid,
    activity_def: &crate::workflow::ActivityDefinition,
    workflow_def: &crate::workflow::WorkflowDefinition,
    workflow_budget: &WorkflowBudget,
) -> Result<Option<BudgetRefusal>> {
    let activity_limit = activity_def
        .settings
        .as_ref()
        .and_then(|s| s.budget.as_ref())
        .and_then(|b| b.limit);

    if !is_budgeted(activity_def) {
        return Ok(None);
    }
    if activity_limit.is_none() && workflow_budget.limit.is_none() {
        return Ok(None);
    }
    if effective_budget_action(activity_def, workflow_def) != BudgetAction::Abort {
        return Ok(None);
    }

    if let Some(limit) = workflow_budget.reached() {
        return Ok(Some(BudgetRefusal {
            reason: format!(
                "workflow cost {} has reached the workflow budget of {}",
                usd(workflow_budget.recorded_cost),
                usd(limit)
            ),
            activity_limit,
            workflow_limit: workflow_budget.limit,
        }));
    }

    if let Some(limit) = activity_limit {
        let activity_cost = sqlx::query_scalar!(
            "SELECT get_activity_cost($1, $2)",
            workflow_id,
            activity_def.key
        )
        .fetch_one(pool)
        .await?
        .unwrap_or(Decimal::ZERO);

        if activity_cost >= limit {
            return Ok(Some(BudgetRefusal {
                reason: format!(
                    "activity cost {} has reached the activity budget of {}",
                    usd(activity_cost),
                    usd(limit)
                ),
                activity_limit,
                workflow_limit: workflow_budget.limit,
            }));
        }
    }

    Ok(None)
}

/// Record a budget refusal as a zero-cost line item, so the abort shows in
/// the cost endpoints and analytics and not only in logs. Recording it never
/// fails orchestration.
async fn record_budget_abort(
    pool: &sqlx::PgPool,
    workflow_id: uuid::Uuid,
    activity_key: &str,
    attempt: u32,
    refusal: &BudgetRefusal,
) {
    let result = CostTracker::new(pool.clone())
        .record_cost(ActivityCostRecord {
            workflow_id,
            activity_key: activity_key.to_string(),
            attempt,
            cost_usd: Decimal::ZERO,
            estimated_cost_usd: None,
            prompt_tokens: None,
            output_tokens: None,
            total_tokens: None,
            cached_tokens: None,
            provider: None,
            model: None,
            activity_budget_limit_usd: refusal.activity_limit,
            workflow_budget_limit_usd: refusal.workflow_limit,
            budget_exceeded: true,
            budget_action: Some("abort".to_string()),
            budget_event: Some("abort".to_string()),
        })
        .await;

    if let Err(e) = result {
        tracing::error!(
            workflow_id = %workflow_id,
            activity_key = %activity_key,
            "Failed to record budget abort event: {}",
            e
        );
    }
}

/// An amount in dollars for a message: at least two decimal places, and as
/// many more as the amount has (`$1.00`, `$0.0015`).
fn usd(amount: Decimal) -> String {
    let amount = amount.normalize();
    if amount.scale() < 2 {
        format!("${amount:.2}")
    } else {
        format!("${amount}")
    }
}

/// Enrich LLM activity parameters with budget information before scheduling
/// Returns enriched parameters and whether to proceed with scheduling
#[allow(clippy::too_many_arguments)]
async fn enrich_llm_activity_params_w_budget(
    activity_name: &str,
    mut params: serde_json::Value,
    activity_def: &crate::workflow::ActivityDefinition,
    workflow_def: &crate::workflow::WorkflowDefinition,
    activity_key: &str,
    workflow_id: uuid::Uuid,
    attempt: u32,
    pool: &sqlx::PgPool,
) -> Result<(serde_json::Value, bool)> {
    // Only process LLM activities
    if activity_name != "llm_prompt" && activity_name != "embedding" {
        return Ok((params, true)); // Not an LLM activity, proceed without enrichment
    }

    // Extract model list from parameters and parse into (provider, model) tuples
    let model_strings: Vec<String> = match params.get("model") {
        Some(serde_json::Value::String(single_model)) => vec![single_model.clone()],
        Some(serde_json::Value::Array(model_array)) => model_array
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => {
            // No model specified, cannot enrich
            return Ok((params, true));
        }
    };

    if model_strings.is_empty() {
        return Ok((params, true));
    }

    // Parse model strings into (provider, model) tuples
    let model_list: Vec<(String, String)> = model_strings
        .iter()
        .filter_map(|model_str| {
            let parts: Vec<&str> = model_str.split('/').collect();
            if parts.len() == 2 {
                Some((parts[0].to_string(), parts[1].to_string()))
            } else {
                tracing::warn!("Invalid model format: {}", model_str);
                None
            }
        })
        .collect();

    if model_list.is_empty() {
        return Ok((params, true));
    }

    tracing::debug!(
        "Enriching LLM activity {} with budget info for models: {:?}",
        activity_key,
        model_strings
    );

    // Extract budget limits from activity settings
    let activity_budget_limit = activity_def
        .settings
        .as_ref()
        .and_then(|s| s.budget.as_ref())
        .and_then(|b| b.limit);

    // Workflow-level budget limit, persisted at submission from the
    // definition's settings.budget.limit
    let workflow_budget_limit: Option<Decimal> = sqlx::query_scalar!(
        "SELECT budget_limit_usd FROM workflows WHERE id = $1",
        workflow_id
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| {
        super::OrchestratorError::CostTrackingFailed(format!(
            "Failed to get workflow budget limit: {}",
            e
        ))
    })?
    .flatten();

    // Query pricing for all models in batch
    let cost_calculator = CostCalculator::new(pool.clone());
    let model_pricing = cost_calculator
        .batch_get_pricing(&model_list)
        .await
        .map_err(|e| {
            super::OrchestratorError::CostTrackingFailed(format!("Failed to get pricing: {}", e))
        })?;

    // Get cumulative cost for this activity (across retry attempts)
    let cost_tracker = CostTracker::new(pool.clone());
    let budget_status = cost_tracker
        .get_budget_status(
            workflow_id,
            activity_key,
            activity_budget_limit,
            workflow_budget_limit,
        )
        .await
        .map_err(|e| {
            super::OrchestratorError::CostTrackingFailed(format!(
                "Failed to get budget status: {}",
                e
            ))
        })?;
    let cumulative_cost = budget_status.activity_cost;

    // Pre-execution abort check (only if budget enforcement action is Abort).
    // The activity's own budget action wins; otherwise the workflow-level
    // budget action, so a workflow-only budget still enforces; otherwise the
    // default, so a limit given only at submission does too.
    if effective_budget_action(activity_def, workflow_def) == BudgetAction::Abort {
        // Check if we should abort before scheduling
        // Find the cheapest model in the chain
        let mut cheapest_estimate = None;
        for (provider, model) in &model_list {
            let model_key = format!("{}/{}", provider, model);
            if let Some(pricing) = model_pricing.get(&model_key) {
                // Conservative estimate: assume 1000 input tokens and max_tokens output
                let estimated_input_tokens = 1000;
                let estimated_output_tokens = params
                    .get("max_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(4096);

                let input_cost = Decimal::from(estimated_input_tokens)
                    * pricing.input_price_per_million
                    / Decimal::from(1_000_000);
                let output_cost = Decimal::from(estimated_output_tokens)
                    * pricing.output_price_per_million
                    / Decimal::from(1_000_000);
                let estimate = input_cost + output_cost;

                if cheapest_estimate.is_none() || estimate < cheapest_estimate.unwrap() {
                    cheapest_estimate = Some(estimate);
                }
            }
        }

        // Check each limit against its own cumulative spend: the activity limit
        // against this activity's cost across attempts, the workflow limit
        // against the whole workflow's cost (which includes external activities)
        if let Some(estimate) = cheapest_estimate {
            let activity_exceeds = activity_budget_limit
                .is_some_and(|limit| budget_status.activity_cost + estimate > limit);
            let workflow_exceeds = workflow_budget_limit
                .is_some_and(|limit| budget_status.workflow_cost + estimate > limit);

            if activity_exceeds || workflow_exceeds {
                tracing::warn!(
                    "Aborting LLM activity {}: cheapest model estimate ${:.6} + cumulative (activity ${:.6}, workflow ${:.6}) exceeds budget (activity {:?}, workflow {:?})",
                    activity_key,
                    estimate,
                    budget_status.activity_cost,
                    budget_status.workflow_cost,
                    activity_budget_limit,
                    workflow_budget_limit
                );

                // Record the enforcement event as a zero-cost line item so the
                // abort is visible to cost endpoints and analytics, not only
                // logs. Never fail orchestration over event recording.
                if let Err(e) = cost_tracker
                    .record_cost(ActivityCostRecord {
                        workflow_id,
                        activity_key: activity_key.to_string(),
                        attempt,
                        cost_usd: Decimal::ZERO,
                        estimated_cost_usd: Some(estimate),
                        prompt_tokens: None,
                        output_tokens: None,
                        total_tokens: None,
                        cached_tokens: None,
                        provider: None,
                        model: None,
                        activity_budget_limit_usd: activity_budget_limit,
                        workflow_budget_limit_usd: workflow_budget_limit,
                        budget_exceeded: true,
                        budget_action: Some("abort".to_string()),
                        budget_event: Some("abort".to_string()),
                    })
                    .await
                {
                    tracing::error!(
                        workflow_id = %workflow_id,
                        activity_key = %activity_key,
                        "Failed to record budget abort event: {}",
                        e
                    );
                }

                return Ok((params, false)); // Don't schedule
            }
        }
    }

    // Enrich parameters with budget information
    if let Some(obj) = params.as_object_mut() {
        obj.insert(
            "model_pricing".to_string(),
            serde_json::to_value(&model_pricing)?,
        );

        if let Some(limit) = activity_budget_limit {
            obj.insert(
                "activity_budget_limit_usd".to_string(),
                serde_json::to_value(limit)?,
            );
        }

        if let Some(limit) = workflow_budget_limit {
            obj.insert(
                "workflow_budget_limit_usd".to_string(),
                serde_json::to_value(limit)?,
            );
        }

        obj.insert(
            "cumulative_activity_cost_usd".to_string(),
            serde_json::to_value(cumulative_cost)?,
        );
    }

    Ok((params, true))
}

/// Record built-in LLM activity cost after completion (usage reported inside
/// `outputs.result.usage`). Returns the cost recorded, or `None` if the
/// completion carried no usage and no row was written.
async fn record_llm_activity_cost(
    event: &WorkflowEvent,
    state: &super::workflow_state::WorkflowState,
    activity_def: &crate::workflow::ActivityDefinition,
    spend: &mut BudgetedSpend,
    config: &OrchestratorConfig,
) -> Result<Option<Decimal>> {
    let activity_key = event
        .activity_key
        .as_ref()
        .ok_or_else(|| super::OrchestratorError::MissingActivityKey)?;

    // Extract usage information from activity outputs
    let usage = event
        .payload
        .get("outputs")
        .and_then(|o| o.get("result"))
        .and_then(|r| r.get("usage"));

    if usage.is_none() {
        tracing::debug!(
            "No usage information found for LLM activity {}",
            activity_key
        );
        return Ok(None);
    }

    let usage = usage.unwrap();

    // Extract token counts
    let prompt_tokens = usage
        .get("prompt_tokens")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);
    let cached_tokens = usage
        .get("cached_tokens")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);

    // Extract provider and model
    let provider = event
        .payload
        .get("outputs")
        .and_then(|o| o.get("result"))
        .and_then(|r| r.get("provider"))
        .and_then(|p| p.as_str())
        .ok_or_else(|| {
            super::OrchestratorError::InvalidEvent(
                "Missing provider in activity output".to_string(),
            )
        })?;

    let model = event
        .payload
        .get("outputs")
        .and_then(|o| o.get("result"))
        .and_then(|r| r.get("model"))
        .and_then(|m| m.as_str())
        .ok_or_else(|| {
            super::OrchestratorError::InvalidEvent("Missing model in activity output".to_string())
        })?;

    // Calculate cost using CostCalculator
    let cost_calculator = CostCalculator::new(config.pool.clone());
    let cost = cost_calculator
        .calculate_llm_cost(
            provider,
            model,
            prompt_tokens.unwrap_or(0),
            output_tokens.unwrap_or(0),
            cached_tokens,
        )
        .await
        .map_err(|e| super::OrchestratorError::CostTrackingFailed(e.to_string()))?;

    // Get activity attempt number
    let attempt = state
        .activities
        .get(activity_key)
        .map(|a| a.attempt)
        .unwrap_or(1);

    // Get budget action from activity settings
    let budget_action = activity_def
        .settings
        .as_ref()
        .and_then(|s| s.budget.as_ref())
        .and_then(|b| b.action.as_ref())
        .map(|action| match action {
            BudgetAction::Abort => "abort",
            BudgetAction::Continue => "continue",
        });

    // Fallback-chain downgrade marker: the worker reports the models it
    // skipped for budget reasons before a cheaper model succeeded.
    let budget_downgraded = event
        .payload
        .get("outputs")
        .and_then(|o| o.get("result"))
        .and_then(|r| r.get("budget_skipped_models"))
        .and_then(|v| v.as_array())
        .is_some_and(|models| !models.is_empty());

    // Record the cost
    let cost_tracker = CostTracker::new(config.pool.clone());
    let record = ActivityCostRecord {
        workflow_id: event.workflow_id,
        activity_key: activity_key.clone(),
        attempt,
        cost_usd: cost,
        estimated_cost_usd: None, // We don't have estimated cost at completion time
        prompt_tokens,
        output_tokens,
        total_tokens: Some(prompt_tokens.unwrap_or(0) + output_tokens.unwrap_or(0)),
        cached_tokens,
        provider: Some(provider.to_string()),
        model: Some(model.to_string()),
        activity_budget_limit_usd: spend.activity_limit,
        workflow_budget_limit_usd: spend.workflow_limit,
        budget_exceeded: spend.add(cost),
        budget_action: budget_action.map(String::from),
        budget_event: budget_downgraded.then(|| "downgrade".to_string()),
    };

    cost_tracker
        .record_cost(record)
        .await
        .map_err(|e| super::OrchestratorError::CostTrackingFailed(e.to_string()))?;

    tracing::info!(
        workflow_id = %event.workflow_id,
        activity_key = %activity_key,
        cost_usd = %cost,
        provider = %provider,
        model = %model,
        "Recorded LLM activity cost"
    );

    Ok(Some(cost))
}

/// Cost totals recorded from a worker-reported completion/failure payload,
/// split by origin so callers can reconcile in-memory accumulated cost:
/// `apply_event_to_state` already accumulates the explicit portion for
/// completed activities, while the computed portion is only known here.
#[derive(Debug, Default)]
struct ReportedCostTotals {
    /// Costs explicit in the payload (per-entry `cost_usd` + lump remainder)
    explicit: Decimal,
    /// Costs computed server-side from the `llm_models` catalog
    computed: Decimal,
    /// Cost of a built-in `llm_prompt`/`embedding` completion, computed from
    /// the usage in its output. Recorded, but not part of [`Self::total`]:
    /// the activity's accumulated cost in workflow state has never counted it.
    builtin: Decimal,
}

impl ReportedCostTotals {
    fn total(&self) -> Decimal {
        self.explicit + self.computed
    }

    /// Everything this event added to the workflow's recorded cost
    fn recorded(&self) -> Decimal {
        self.explicit + self.computed + self.builtin
    }
}

/// Running cost against the budgets while one event's cost rows are written,
/// so each row can say whether a budget had been reached once it was added
/// (`activity_costs.budget_exceeded`).
struct BudgetedSpend {
    activity_limit: Option<Decimal>,
    workflow_limit: Option<Decimal>,
    activity_cost: Decimal,
    workflow_cost: Decimal,
}

impl BudgetedSpend {
    /// Start from the cost recorded before this event. The activity's own
    /// cost is read only if it has a budget of its own.
    async fn before_event(
        conn: &mut sqlx::PgConnection,
        workflow_id: uuid::Uuid,
        activity_def: &crate::workflow::ActivityDefinition,
        workflow_budget: &WorkflowBudget,
    ) -> Result<Self> {
        let activity_limit = activity_def
            .settings
            .as_ref()
            .and_then(|s| s.budget.as_ref())
            .and_then(|b| b.limit);
        let activity_cost = if activity_limit.is_some() {
            sqlx::query_scalar!(
                "SELECT get_activity_cost($1, $2)",
                workflow_id,
                activity_def.key
            )
            .fetch_one(&mut *conn)
            .await?
            .unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };
        Ok(Self {
            activity_limit,
            workflow_limit: workflow_budget.limit,
            activity_cost,
            workflow_cost: workflow_budget.recorded_cost,
        })
    }

    /// Add one row's cost. Returns whether a budget is reached with it.
    fn add(&mut self, cost: Decimal) -> bool {
        self.activity_cost += cost;
        self.workflow_cost += cost;
        self.activity_limit
            .is_some_and(|limit| self.activity_cost >= limit)
            || self
                .workflow_limit
                .is_some_and(|limit| self.workflow_cost >= limit)
    }
}

/// Single writer for activity cost rows from completion/failure event payloads.
///
/// Handles, in order:
/// - Worker-reported `usage` entries (external activities): one `activity_costs`
///   row per entry, using the entry's explicit `cost_usd` or computing it from
///   the catalog; an unknown provider/model records the entry at cost 0 with a
///   warning — a completed activity's spend must never be rejected.
///   A top-level `cost_usd` > 0 alongside entries is the not-covered-by-entries
///   remainder and gets its own row (null provider/model).
/// - Built-in `llm_prompt`/`embedding` completions (usage inside
///   `outputs.result.usage`): the pre-existing server-computed path.
/// - Lump-only reporters: one row (null provider/model) so the spend counts
///   against budgets and cost history.
///
/// Rows are written before the orchestrator schedules dependents, so the next
/// budget check sees the spend. Each row's `budget_exceeded` says whether a
/// budget (the activity's own, or the workflow's as `workflow_budget` has it
/// before this event) was reached once the row's cost was added (#62).
async fn record_reported_activity_cost(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &WorkflowEvent,
    state: &super::workflow_state::WorkflowState,
    activity_def: &crate::workflow::ActivityDefinition,
    workflow_budget: &WorkflowBudget,
    config: &OrchestratorConfig,
) -> Result<ReportedCostTotals> {
    let mut totals = ReportedCostTotals::default();

    let activity_key = event
        .activity_key
        .as_ref()
        .ok_or_else(|| super::OrchestratorError::MissingActivityKey)?;

    // Parse reported usage entries leniently — the API validated the wire shape,
    // and a malformed payload must not fail completion processing.
    let entries: Vec<UsageEntry> = match event.payload.get("usage") {
        Some(value) => match serde_json::from_value(value.clone()) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!(
                    workflow_id = %event.workflow_id,
                    activity_key = %activity_key,
                    error = %e,
                    "Ignoring malformed usage entries in event payload"
                );
                Vec::new()
            }
        },
        None => Vec::new(),
    };

    let lump = event
        .payload
        .get("cost_usd")
        .and_then(payload_decimal)
        .filter(|c| *c > Decimal::ZERO);

    let builtin_llm = entries.is_empty()
        && event.event_type == WorkflowEventType::ActivityCompleted
        && matches!(
            activity_def.activity_name.as_deref(),
            Some("llm_prompt") | Some("embedding")
        );
    if entries.is_empty() && lump.is_none() && !builtin_llm {
        return Ok(totals);
    }

    // Budget snapshot columns, and the running cost each row is checked against
    let mut spend =
        BudgetedSpend::before_event(tx, event.workflow_id, activity_def, workflow_budget).await?;

    if builtin_llm {
        // Built-in LLM activities report usage inside outputs.result.usage —
        // keep the existing server-computed path for them.
        if let Some(cost) =
            record_llm_activity_cost(event, state, activity_def, &mut spend, config).await?
        {
            totals.builtin = cost;
            return Ok(totals);
        }

        if lump.is_none() {
            return Ok(totals);
        }
    }

    let attempt = state
        .activities
        .get(activity_key)
        .map(|a| a.attempt)
        .unwrap_or(1);

    let budget_action = activity_def
        .settings
        .as_ref()
        .and_then(|s| s.budget.as_ref())
        .and_then(|b| b.action.as_ref())
        .map(|action| match action {
            BudgetAction::Abort => "abort".to_string(),
            BudgetAction::Continue => "continue".to_string(),
        });

    // Batch pricing lookup for entries that need server-side computation
    let to_price: Vec<(String, String)> = entries
        .iter()
        .filter(|e| e.cost_usd.is_none())
        .map(|e| (e.provider.clone(), e.model.clone()))
        .collect();
    let pricing = if to_price.is_empty() {
        HashMap::new()
    } else {
        CostCalculator::new(config.pool.clone())
            .batch_get_pricing(&to_price)
            .await
            .map_err(|e| {
                super::OrchestratorError::CostTrackingFailed(format!(
                    "Failed to get pricing: {}",
                    e
                ))
            })?
    };

    let cost_tracker = CostTracker::new(config.pool.clone());

    for entry in &entries {
        let cost = match entry.cost_usd {
            Some(cost) => {
                totals.explicit += cost;
                cost
            }
            None => {
                let key = format!("{}/{}", entry.provider, entry.model);
                match pricing.get(&key) {
                    Some(model_pricing) => {
                        let cost = CostCalculator::calculate_usage_entry_cost(model_pricing, entry);
                        totals.computed += cost;
                        cost
                    }
                    None => {
                        // Catalog-freshness problem the worker cannot fix: record
                        // at cost 0 rather than losing the row. The structured
                        // counter field makes this alertable in log aggregation.
                        tracing::warn!(
                            monotonic_counter.kruxiaflow_unknown_model_usage = 1u64,
                            workflow_id = %event.workflow_id,
                            activity_key = %activity_key,
                            provider = %entry.provider,
                            model = %entry.model,
                            "Unknown provider/model in reported usage; recording entry at cost 0"
                        );
                        Decimal::ZERO
                    }
                }
            }
        };

        cost_tracker
            .record_cost(ActivityCostRecord {
                workflow_id: event.workflow_id,
                activity_key: activity_key.clone(),
                attempt,
                cost_usd: cost,
                estimated_cost_usd: None,
                prompt_tokens: Some(entry.input_tokens),
                output_tokens: Some(entry.output_tokens),
                total_tokens: Some(entry.input_tokens + entry.output_tokens),
                cached_tokens: Some(entry.cache_read_tokens),
                provider: Some(entry.provider.clone()),
                model: Some(entry.model.clone()),
                activity_budget_limit_usd: spend.activity_limit,
                workflow_budget_limit_usd: spend.workflow_limit,
                budget_exceeded: spend.add(cost),
                budget_action: budget_action.clone(),
                budget_event: None,
            })
            .await
            .map_err(|e| super::OrchestratorError::CostTrackingFailed(e.to_string()))?;
    }

    // Lump row: total activity cost for lump-only reporters, or the
    // not-covered-by-entries remainder when usage entries are present.
    if let Some(lump_cost) = lump {
        cost_tracker
            .record_cost(ActivityCostRecord {
                workflow_id: event.workflow_id,
                activity_key: activity_key.clone(),
                attempt,
                cost_usd: lump_cost,
                estimated_cost_usd: None,
                prompt_tokens: None,
                output_tokens: None,
                total_tokens: None,
                cached_tokens: None,
                provider: None,
                model: None,
                activity_budget_limit_usd: spend.activity_limit,
                workflow_budget_limit_usd: spend.workflow_limit,
                budget_exceeded: spend.add(lump_cost),
                budget_action: budget_action.clone(),
                budget_event: None,
            })
            .await
            .map_err(|e| super::OrchestratorError::CostTrackingFailed(e.to_string()))?;
        totals.explicit += lump_cost;
    }

    tracing::info!(
        workflow_id = %event.workflow_id,
        activity_key = %activity_key,
        attempt = attempt,
        usage_entries = entries.len(),
        total_cost_usd = %totals.total(),
        "Recorded reported activity cost"
    );

    Ok(totals)
}

/// Fail an activity whose templates (parameters, `delay`, `scheduled_for`)
/// cannot be resolved, instead of failing the event being processed (#19).
///
/// A template error is deterministic: retrying the event cannot fix it, and
/// the event being processed (usually an upstream activity's completion) did
/// succeed.
///
/// Instead the activity fails with `TEMPLATE_ERROR` and the template error as
/// its message, through a terminal `ActivityFailed`: see
/// [`fail_unscheduled_activity`].
async fn fail_unresolvable_activity(
    state: &mut super::workflow_state::WorkflowState,
    activity_def: &crate::workflow::ActivityDefinition,
    error: &str,
    event_source: &Arc<dyn EventSource>,
) -> Result<()> {
    tracing::error!(
        workflow_id = %state.workflow_id,
        activity_key = %activity_def.key,
        error = %error,
        "Template resolution failed; failing the activity"
    );
    fail_unscheduled_activity(
        state,
        activity_def,
        "TEMPLATE_ERROR",
        &format!("TEMPLATE_ERROR: {error}"),
        event_source,
    )
    .await
}

/// Fail an activity the orchestrator will not schedule: its templates do not
/// resolve, a budget refuses it, or its signal wait cannot be opened.
///
/// The failure goes the way a worker's failure does, so that everything that
/// follows a failure follows this one (#79): the activity is marked `Pending`
/// (a failure is in flight, so nothing schedules it again or skips it
/// meanwhile) and a terminal `ActivityFailed` is published. When that event is
/// processed the activity becomes `Failed` with `message` as its error, its
/// dependents are evaluated (a `status == 'failed'` branch runs, others are
/// skipped) and the workflow fails if nothing else is left to run.
///
/// Setting the activity `Failed` in place instead does none of that: the pass
/// that refuses it has already chosen what to schedule, and no event follows
/// to start another, so a dependent that picks the failure is never scheduled
/// and the workflow never ends.
///
/// The caller keeps the activity out of this pass's scheduling bookkeeping
/// (`failed_unscheduled` in `process_workflow_event`).
async fn fail_unscheduled_activity(
    state: &mut super::workflow_state::WorkflowState,
    activity_def: &crate::workflow::ActivityDefinition,
    error_code: &str,
    message: &str,
    event_source: &Arc<dyn EventSource>,
) -> Result<()> {
    let activity_key = &activity_def.key;
    let workflow_id = state.workflow_id;
    let activity_state = state.activities.get_mut(activity_key).ok_or_else(|| {
        super::OrchestratorError::ActivityNotFound(format!(
            "Activity state not found: {}",
            activity_key
        ))
    })?;
    activity_state.status = WorkflowActivityStatus::Pending;

    // For looping activities, include iteration to avoid unique constraint violation
    let iteration = if activity_def.is_loop_activity {
        Some(activity_state.iteration as i32)
    } else {
        None
    };
    event_source
        .publish(NewWorkflowEvent {
            workflow_id,
            event_type: WorkflowEventType::ActivityFailed,
            activity_key: Some(activity_key.clone()),
            payload: json!({
                "error": message,
                "error_code": error_code,
                "will_retry": false,
            }),
            iteration,
        })
        .await?;
    Ok(())
}

/// Publish a failure event when a poison message is detected
///
/// When the orchestrator cannot process an event (typically ActivityCompleted)
/// after multiple retries, this publishes an ActivityFailed event so the workflow
/// can continue processing with the activity marked as failed.
///
/// This is better than failing the entire workflow - other branches may still succeed.
async fn publish_failure_for_poison_event(
    event: &WorkflowEvent,
    event_source: &Arc<dyn EventSource>,
    error: &str,
) -> Result<()> {
    // Only handle events that relate to specific activities
    let activity_key = match &event.activity_key {
        Some(key) => key.clone(),
        None => {
            tracing::warn!(
                workflow_id = %event.workflow_id,
                event_id = %event.id,
                event_type = ?event.event_type,
                "Cannot publish ActivityFailed for poison event - no activity_key (event type: {:?})",
                event.event_type
            );
            return Ok(());
        }
    };

    tracing::warn!(
        workflow_id = %event.workflow_id,
        event_id = %event.id,
        event_type = ?event.event_type,
        activity_key = %activity_key,
        "Publishing ActivityFailed event for poison message"
    );

    // Publish ActivityFailed event with orchestrator error
    let failed_event = NewWorkflowEvent {
        workflow_id: event.workflow_id,
        event_type: WorkflowEventType::ActivityFailed,
        activity_key: Some(activity_key.clone()),
        payload: json!({
            "error": format!("ORCHESTRATOR_ERROR: Failed to process {} event after {} attempts: {}",
                event.event_type, MAX_EVENT_PROCESSING_RETRIES, error),
            "error_code": "ORCHESTRATOR_PROCESSING_ERROR",
            "poison_event_id": event.id,
            "original_event_type": format!("{:?}", event.event_type),
            "will_retry": false,
        }),
        iteration: event.iteration,
    };

    event_source.publish(failed_event).await?;

    tracing::info!(
        workflow_id = %event.workflow_id,
        activity_key = %activity_key,
        "Published ActivityFailed event for poison message - workflow will process failure normally"
    );

    Ok(())
}

/// Background task to check for stuck workflows and stale activities
async fn timeout_checker_task(
    config: OrchestratorConfig,
    event_source: Arc<dyn EventSource>,
    activity_queue: Arc<dyn ActivityQueue>,
    subscription_service: Arc<dyn SubscriptionService>,
    shutdown_token: Option<CancellationToken>,
) {
    tracing::info!(
        "Timeout checker starting (check_interval={}s)",
        config.timeout_check_interval.as_secs()
    );

    loop {
        // Check if shutdown has been requested
        if let Some(ref token) = shutdown_token
            && token.is_cancelled()
        {
            tracing::info!("Shutdown requested, timeout checker stopping");
            return;
        }

        // Sleep for the check interval, but stop at once on shutdown: this
        // task holds the event source, and with it the LISTEN connection
        tokio::select! {
            _ = cancelled(&shutdown_token) => {
                tracing::info!("Shutdown requested, timeout checker stopping");
                return;
            }
            _ = tokio::time::sleep(config.timeout_check_interval) => {}
        }

        // Check for workflows past their definition's timeout
        if let Err(e) = check_and_timeout_stuck_workflows(&config, &event_source).await {
            tracing::error!("Failed to check for stuck workflows: {}", e);
        }

        // Check for stale activities (activity-level timeout)
        if let Err(e) = check_and_reclaim_stale_activities(&activity_queue, &event_source).await {
            tracing::error!("Failed to check for stale activities: {}", e);
        }

        // Check for expired signal subscriptions
        if let Err(e) =
            check_and_handle_expired_subscriptions(&subscription_service, &event_source).await
        {
            tracing::error!("Failed to check for expired subscriptions: {}", e);
        }
    }
}

/// Fail running workflows past their deadline (`timeout_at`, fixed at
/// submission from the definition's `settings.timeout`). A workflow without a
/// deadline is never timed out and never read here: the query runs on a
/// partial index of running workflows that have one. There is no server-wide
/// workflow timeout.
pub async fn check_and_timeout_stuck_workflows(
    config: &OrchestratorConfig,
    event_source: &Arc<dyn EventSource>,
) -> Result<()> {
    let stuck_workflows = sqlx::query!(
        r#"
        SELECT id, definition_name,
               EXTRACT(EPOCH FROM timeout_at - created_at)::float8 AS "timeout_secs!"
        FROM workflows
        WHERE status = 'running'
          AND timeout_at IS NOT NULL
          AND timeout_at < NOW()
        ORDER BY timeout_at
        LIMIT 100
        "#
    )
    .fetch_all(&config.pool)
    .await?;

    if stuck_workflows.is_empty() {
        return Ok(());
    }

    tracing::warn!(
        "Found {} workflows past their definition's timeout, timing out",
        stuck_workflows.len()
    );

    // Publish timeout events for each stuck workflow
    for workflow in stuck_workflows {
        let timeout_secs = workflow.timeout_secs;
        tracing::warn!(
            "Timing out workflow {} ({}, timeout {}s)",
            workflow.id,
            workflow.definition_name,
            timeout_secs
        );

        // Diagnose WHY it hung so the dead-letter is self-explaining: queued
        // work nobody ever claimed almost always means no worker was polling
        let unclaimed: i64 = sqlx::query_scalar!(
            r#"
            SELECT COUNT(*) AS "count!"
            FROM activity_queue
            WHERE workflow_id = $1
              AND status = 'pending'::activity_status
              AND claimed_by IS NULL
            "#,
            workflow.id
        )
        .fetch_one(&config.pool)
        .await
        .unwrap_or(0);

        let reason = if unclaimed > 0 {
            format!(
                "Workflow timeout after {}s: {} queued activit{} never claimed by any worker — is a worker for this queue running?",
                timeout_secs as u64,
                unclaimed,
                if unclaimed == 1 { "y was" } else { "ies were" }
            )
        } else {
            format!(
                "Workflow timeout after {}s: activities stopped making progress",
                timeout_secs as u64
            )
        };

        // Publish WorkflowFailed event with timeout reason
        let timeout_event = NewWorkflowEvent {
            workflow_id: workflow.id,
            event_type: WorkflowEventType::WorkflowFailed,
            activity_key: None,
            payload: json!({
                "reason": reason,
                "timeout_seconds": timeout_secs,
            }),
            iteration: None,
        };

        if let Err(e) = event_source.publish(timeout_event).await {
            tracing::error!(
                "Failed to publish timeout event for workflow {}: {}",
                workflow.id,
                e
            );
        }
    }

    Ok(())
}

/// Check for stale running activities and reclaim them
///
/// Activities that have been running longer than their timeout are either:
/// - Reset to pending (if retries remain) - workers will pick them up again
/// - Marked as failed (if retries exhausted) - we emit ActivityFailed event
async fn check_and_reclaim_stale_activities(
    activity_queue: &Arc<dyn ActivityQueue>,
    event_source: &Arc<dyn EventSource>,
) -> Result<()> {
    // Reclaim up to 100 stale activities per check
    let reclaimed = activity_queue.reclaim_stale_activities(100).await?;

    if reclaimed.is_empty() {
        return Ok(());
    }

    tracing::info!("Reclaimed {} stale activities", reclaimed.len());

    // For activities that were marked as failed, emit ActivityFailed events
    // so the orchestrator can update workflow state
    for activity in reclaimed {
        match activity.action {
            StaleActivityAction::ResetToPending => {
                // Activity will be picked up by a worker - no event needed
                // The worker will emit ActivityCompleted or ActivityFailed when done
                tracing::debug!(
                    workflow_id = %activity.workflow_id,
                    activity_key = %activity.activity_key,
                    retry_count = activity.retry_count,
                    "Stale activity reset to pending for retry"
                );
            }
            StaleActivityAction::MarkedFailed => {
                // Emit ActivityFailed event so orchestrator updates workflow state
                let failed_event = NewWorkflowEvent {
                    workflow_id: activity.workflow_id,
                    event_type: WorkflowEventType::ActivityFailed,
                    activity_key: Some(activity.activity_key.clone()),
                    payload: json!({
                        "error": format!(
                            "Activity timed out after {} retries (max_retries={})",
                            activity.retry_count,
                            activity.max_retries
                        ),
                        "error_code": "ACTIVITY_TIMEOUT",
                        "retry_count": activity.retry_count,
                        "max_retries": activity.max_retries,
                        "will_retry": false,
                        "attempt": activity.retry_count + 1,
                    }),
                    iteration: activity.iteration,
                };

                if let Err(e) = event_source.publish(failed_event).await {
                    tracing::error!(
                        workflow_id = %activity.workflow_id,
                        activity_key = %activity.activity_key,
                        error = %e,
                        "Failed to publish ActivityFailed event for timed out activity"
                    );
                } else {
                    tracing::warn!(
                        workflow_id = %activity.workflow_id,
                        activity_key = %activity.activity_key,
                        "Published ActivityFailed event for timed out activity"
                    );
                }
            }
        }
    }

    Ok(())
}

/// Check for expired signal subscriptions and handle them based on their on_timeout action
///
/// When an activity is waiting for a signal and the timeout expires:
/// - Continue: Publish ActivitySignaled event with null data (activity proceeds without signal)
/// - Skip: Publish ActivitySignaled event with on_timeout=skip (activity is skipped)
/// - Fail: Publish ActivityFailed event (activity fails)
///
/// Also recovers any subscriptions that were marked expired but not fully processed
/// (e.g., due to a server crash between marking expired and publishing events).
async fn check_and_handle_expired_subscriptions(
    subscription_service: &Arc<dyn SubscriptionService>,
    event_source: &Arc<dyn EventSource>,
) -> Result<()> {
    // First, recover any previously-expired-but-unprocessed subscriptions (crash recovery)
    let recovered = subscription_service
        .recover_expired(100)
        .await
        .map_err(|e| {
            super::OrchestratorError::InternalError(format!(
                "Failed to recover expired subscriptions: {}",
                e
            ))
        })?;

    if !recovered.is_empty() {
        tracing::warn!(
            "Recovering {} expired-but-unprocessed signal subscriptions",
            recovered.len()
        );
        process_expired_subscriptions(&recovered, subscription_service, event_source).await;
    }

    // Then, mark newly expired subscriptions
    let expired = subscription_service
        .expire_subscriptions(100)
        .await
        .map_err(|e| {
            super::OrchestratorError::InternalError(format!(
                "Failed to expire subscriptions: {}",
                e
            ))
        })?;

    if !expired.is_empty() {
        tracing::info!("Found {} expired signal subscriptions", expired.len());
        process_expired_subscriptions(&expired, subscription_service, event_source).await;
    }

    Ok(())
}

/// Publish timeout events for expired subscriptions and delete them on success.
async fn process_expired_subscriptions(
    expired: &[ExpiredSubscription],
    subscription_service: &Arc<dyn SubscriptionService>,
    event_source: &Arc<dyn EventSource>,
) {
    for sub in expired {
        let event = match sub.on_timeout {
            OnTimeout::Continue => {
                tracing::info!(
                    workflow_id = %sub.workflow_id,
                    activity_key = %sub.activity_key,
                    event_name = %sub.event_name,
                    "Signal subscription timed out, continuing without signal data"
                );
                NewWorkflowEvent {
                    workflow_id: sub.workflow_id,
                    event_type: WorkflowEventType::ActivitySignaled,
                    activity_key: Some(sub.activity_key.clone()),
                    payload: json!({
                        "event_name": sub.event_name,
                        "reason": "timeout",
                        "on_timeout": "continue",
                    }),
                    iteration: sub.iteration,
                }
            }
            OnTimeout::Skip => {
                tracing::info!(
                    workflow_id = %sub.workflow_id,
                    activity_key = %sub.activity_key,
                    event_name = %sub.event_name,
                    "Signal subscription timed out, skipping activity"
                );
                NewWorkflowEvent {
                    workflow_id: sub.workflow_id,
                    event_type: WorkflowEventType::ActivitySignaled,
                    activity_key: Some(sub.activity_key.clone()),
                    payload: json!({
                        "event_name": sub.event_name,
                        "reason": "timeout",
                        "on_timeout": "skip",
                    }),
                    iteration: sub.iteration,
                }
            }
            OnTimeout::Fail => {
                tracing::warn!(
                    workflow_id = %sub.workflow_id,
                    activity_key = %sub.activity_key,
                    event_name = %sub.event_name,
                    "Signal subscription timed out, failing activity"
                );
                NewWorkflowEvent {
                    workflow_id: sub.workflow_id,
                    event_type: WorkflowEventType::ActivityFailed,
                    activity_key: Some(sub.activity_key.clone()),
                    payload: json!({
                        "error": format!("Signal '{}' not received before timeout", sub.event_name),
                        "error_code": "SIGNAL_TIMEOUT",
                        "event_name": sub.event_name,
                        "on_timeout": "fail",
                        "will_retry": false,
                    }),
                    iteration: sub.iteration,
                }
            }
        };

        // Only delete the subscription after the event is successfully published.
        // If publish fails, the subscription stays marked as expired and will be
        // retried on the next cycle via recover_expired. Deleted by id: once the
        // event is out, the step can run and open its next loop round's wait
        // under the same key before this delete runs.
        match event_source.publish(event).await {
            Ok(_) => {
                if let Err(e) = subscription_service.delete_subscription_by_id(sub.id).await {
                    tracing::error!(
                        workflow_id = %sub.workflow_id,
                        activity_key = %sub.activity_key,
                        "Failed to delete expired subscription after publishing its timeout event: {}",
                        e
                    );
                }
            }
            Err(e) => {
                tracing::error!(
                    workflow_id = %sub.workflow_id,
                    activity_key = %sub.activity_key,
                    "Failed to publish timeout event, will retry on next cycle: {}",
                    e
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::WorkflowStatus;
    use crate::orchestrator::workflow_state::{
        ActivityState, WorkflowActivityStatus, WorkflowState,
    };
    use crate::workflow::{
        ActivityDefinition, ActivityOutput, ActivitySettings, OutputType, StreamingConfig,
    };
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Duration;
    use uuid::Uuid;

    fn create_activity_def(key: &str, settings: Option<ActivitySettings>) -> ActivityDefinition {
        ActivityDefinition {
            key: key.to_string(),
            worker: "test".to_string(),
            activity_name: Some("test_activity".to_string()),
            parameters: Some(HashMap::new()),
            settings,
            depends_on: None,
            dependency_of: None,
            output_definitions: None,
            iteration_scoped: false,
            iteration_limit: None,
            is_loop_activity: false,
            streaming: Default::default(),
        }
    }

    fn create_test_workflow_state(
        activities: Vec<(&str, WorkflowActivityStatus, Option<Vec<ActivityOutput>>)>,
        input: serde_json::Value,
    ) -> WorkflowState {
        let activities_map = activities
            .into_iter()
            .map(|(key, status, outputs)| {
                (
                    key.to_string(),
                    ActivityState {
                        key: key.to_string(),
                        status,
                        outputs,
                        error: None,
                        started_at: None,
                        completed_at: None,
                        attempt: 0,
                        last_error: None,
                        accumulated_cost_usd: Decimal::ZERO,
                        iteration: 0,
                        iteration_outputs: None,
                        signal_data: None,
                        completion_seq: 0,
                    },
                )
            })
            .collect();

        WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test_workflow".to_string(),
            status: WorkflowStatus::Running,
            activities: activities_map,
            state_data: json!({}),
            input,
            error_message: None,
        }
    }

    // =========================================================================
    // compute_scheduled_for tests
    // =========================================================================

    #[test]
    fn test_compute_scheduled_for_no_settings() {
        let activity_def = create_activity_def("test", None);
        let context = TemplateContext::new();

        let result = compute_scheduled_for(&activity_def, &context).unwrap();
        assert!(
            result.is_none(),
            "No settings should result in immediate execution"
        );
    }

    #[test]
    fn test_compute_scheduled_for_empty_settings() {
        let settings = ActivitySettings {
            timeout_seconds: Some(30),
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: None,
            scheduled_for: None,
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        let result = compute_scheduled_for(&activity_def, &context).unwrap();
        assert!(
            result.is_none(),
            "Settings without delay/scheduled_for should result in immediate execution"
        );
    }

    #[test]
    fn test_compute_scheduled_for_with_delay_seconds() {
        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: Some("10s".to_string()),
            scheduled_for: None,
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        let before = Utc::now();
        let result = compute_scheduled_for(&activity_def, &context)
            .unwrap()
            .unwrap();
        let after = Utc::now();

        // Result should be ~10 seconds in the future
        let expected_min = before + chrono::Duration::seconds(9);
        let expected_max = after + chrono::Duration::seconds(11);

        assert!(
            result >= expected_min && result <= expected_max,
            "Scheduled time {:?} should be ~10 seconds after {:?}",
            result,
            before
        );
    }

    #[test]
    fn test_compute_scheduled_for_with_delay_minutes() {
        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: Some("5m".to_string()),
            scheduled_for: None,
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        let before = Utc::now();
        let result = compute_scheduled_for(&activity_def, &context)
            .unwrap()
            .unwrap();

        // Result should be ~5 minutes in the future
        let expected_min = before + chrono::Duration::minutes(4);
        let expected_max = before + chrono::Duration::minutes(6);

        assert!(
            result >= expected_min && result <= expected_max,
            "Scheduled time {:?} should be ~5 minutes after {:?}",
            result,
            before
        );
    }

    #[test]
    fn test_compute_scheduled_for_with_absolute_time() {
        let future_time = Utc::now() + chrono::Duration::hours(1);
        let iso_time = future_time.to_rfc3339();

        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: None,
            scheduled_for: Some(iso_time.clone()),
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        let result = compute_scheduled_for(&activity_def, &context)
            .unwrap()
            .unwrap();

        // Result should be within a second of the specified time
        let diff = (result - future_time).num_seconds().abs();
        assert!(
            diff <= 1,
            "Scheduled time should match specified absolute time (diff: {}s)",
            diff
        );
    }

    #[test]
    fn test_compute_scheduled_for_with_template_delay() {
        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: Some("{{INPUT.delay_value}}".to_string()),
            scheduled_for: None,
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));

        let mut inputs = HashMap::new();
        inputs.insert("delay_value".to_string(), json!("30s"));
        let context = TemplateContext::new().with_inputs(inputs);

        let before = Utc::now();
        let result = compute_scheduled_for(&activity_def, &context)
            .unwrap()
            .unwrap();

        // Result should be ~30 seconds in the future
        let expected_min = before + chrono::Duration::seconds(29);
        let expected_max = before + chrono::Duration::seconds(31);

        assert!(
            result >= expected_min && result <= expected_max,
            "Template-resolved delay should work correctly"
        );
    }

    // =========================================================================
    // build_template_context tests
    // =========================================================================

    #[test]
    fn test_build_template_context_empty_state() {
        let state = create_test_workflow_state(vec![], json!({}));
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);

        assert!(context.inputs.is_empty());
        assert!(context.activity_states.is_empty());
        assert_eq!(
            context.workflow.get("id").unwrap().as_str().unwrap(),
            workflow_id.to_string()
        );
    }

    #[test]
    fn test_build_template_context_with_inputs() {
        let input = json!({
            "topic": "rust programming",
            "max_results": 10
        });
        let state = create_test_workflow_state(vec![], input);
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);

        assert_eq!(
            context.inputs.get("topic").unwrap().as_str().unwrap(),
            "rust programming"
        );
        assert_eq!(
            context.inputs.get("max_results").unwrap().as_i64().unwrap(),
            10
        );
    }

    #[test]
    fn test_build_template_context_with_activity_outputs() {
        let state = create_test_workflow_state(
            vec![(
                "search",
                WorkflowActivityStatus::Completed,
                Some(vec![ActivityOutput {
                    name: "results".to_string(),
                    output_type: OutputType::Value,
                    value: json!(["result1", "result2"]),
                }]),
            )],
            json!({}),
        );
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);

        // Verify activity was added to context
        assert!(context.activity_states.contains_key("search"));
    }

    #[test]
    fn test_build_template_context_workflow_status() {
        let state = create_test_workflow_state(vec![], json!({}));
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);

        assert_eq!(
            context.workflow.get("status").unwrap().as_str().unwrap(),
            "running"
        );
    }

    #[test]
    fn test_build_template_context_with_multiple_activities() {
        let state = create_test_workflow_state(
            vec![
                (
                    "activity1",
                    WorkflowActivityStatus::Completed,
                    Some(vec![ActivityOutput {
                        name: "output1".to_string(),
                        output_type: OutputType::Value,
                        value: json!("value1"),
                    }]),
                ),
                (
                    "activity2",
                    WorkflowActivityStatus::Completed,
                    Some(vec![ActivityOutput {
                        name: "output2".to_string(),
                        output_type: OutputType::Value,
                        value: json!("value2"),
                    }]),
                ),
                ("activity3", WorkflowActivityStatus::Pending, None),
            ],
            json!({}),
        );
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);

        // All activities should be in context, even pending ones
        assert!(context.activity_states.contains_key("activity1"));
        assert!(context.activity_states.contains_key("activity2"));
        assert!(context.activity_states.contains_key("activity3"));
    }

    #[test]
    fn test_build_template_context_with_iteration_state() {
        let mut activities_map = HashMap::new();
        activities_map.insert(
            "loop_activity".to_string(),
            ActivityState {
                key: "loop_activity".to_string(),
                status: WorkflowActivityStatus::Completed,
                outputs: Some(vec![ActivityOutput {
                    name: "result".to_string(),
                    output_type: OutputType::Value,
                    value: json!("iteration_2_result"),
                }]),
                error: None,
                started_at: None,
                completed_at: None,
                attempt: 0,
                last_error: None,
                accumulated_cost_usd: Decimal::new(150, 2), // $1.50
                iteration: 2,
                iteration_outputs: Some({
                    let mut map = HashMap::new();
                    map.insert(
                        "result".to_string(),
                        vec![json!("iter0"), json!("iter1"), json!("iteration_2_result")],
                    );
                    map
                }),
                signal_data: None,
                completion_seq: 0,
            },
        );

        let state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: activities_map,
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);

        // Verify iteration context is captured
        assert!(context.activity_states.contains_key("loop_activity"));
    }

    #[test]
    fn test_build_template_context_with_secrets() {
        let state = create_test_workflow_state(vec![], json!({}));
        let workflow_id = state.workflow_id;
        let mut secrets = HashMap::new();
        secrets.insert(
            "db_url".to_string(),
            "postgres://secret:pass@localhost/db".to_string(),
        );
        secrets.insert("api_key".to_string(), "sk-12345".to_string());

        let context = build_template_context(&state, workflow_id, &secrets);

        // Verify secrets are in context
        assert_eq!(
            context.secrets.get("db_url").unwrap(),
            "postgres://secret:pass@localhost/db"
        );
        assert_eq!(context.secrets.get("api_key").unwrap(), "sk-12345");
    }

    // =========================================================================
    // Mock definitions
    // =========================================================================

    use crate::queue::{
        ActivityResult as QueueActivityResult, ActivitySummary, QueuedActivity, StaleActivityInfo,
    };
    use crate::subscription::{ActivitySubscription, SignalRequest};
    use async_trait::async_trait;
    use mockall::mock;

    mock! {
        pub EventSrc {}

        #[async_trait]
        impl EventSource for EventSrc {
            async fn publish(&self, event: NewWorkflowEvent) -> std::result::Result<(), crate::events::EventError>;
            async fn poll(&self, consumer_id: &str) -> std::result::Result<Vec<WorkflowEvent>, crate::events::EventError>;
            async fn update_position(&self, consumer_id: &str, cursor: EventCursor) -> std::result::Result<(), crate::events::EventError>;
        }
    }

    mock! {
        pub ActivityQ {}

        #[async_trait]
        impl ActivityQueue for ActivityQ {
            async fn schedule(&self, workflow_id: Uuid, activities: Vec<Activity>) -> std::result::Result<(), crate::queue::QueueError>;
            async fn claim_next(&self, worker_id: &str, worker: &str, max_activities: usize) -> std::result::Result<Vec<QueuedActivity>, crate::queue::QueueError>;
            async fn get_activity_summary(&self, activity_id: Uuid) -> std::result::Result<ActivitySummary, crate::queue::QueueError>;
            async fn complete(&self, activity_id: Uuid, worker_id: &str, result: QueueActivityResult) -> std::result::Result<(), crate::queue::QueueError>;
            async fn fail(&self, activity_id: Uuid, worker_id: &str, retryable: bool, result: QueueActivityResult) -> std::result::Result<bool, crate::queue::QueueError>;
            async fn complete_with_event(&self, activity_id: Uuid, worker_id: &str, result: QueueActivityResult, event: NewWorkflowEvent) -> std::result::Result<(), crate::queue::QueueError>;
            async fn fail_with_event(&self, activity_id: Uuid, worker_id: &str, retryable: bool, result: QueueActivityResult, event: crate::queue::FailureEvent) -> std::result::Result<bool, crate::queue::QueueError>;
            async fn heartbeat(&self, activity_id: Uuid, worker_id: &str) -> std::result::Result<(), crate::queue::QueueError>;
            async fn cancel_pending(&self, workflow_id: Uuid, activity_key: &str, iteration: Option<i32>) -> std::result::Result<bool, crate::queue::QueueError>;
            async fn cancel_workflow_pending(&self, workflow_id: Uuid) -> std::result::Result<u64, crate::queue::QueueError>;
            async fn reclaim_stale_activities(&self, limit: i64) -> std::result::Result<Vec<StaleActivityInfo>, crate::queue::QueueError>;
        }
    }

    mock! {
        pub SubSvc {}

        #[async_trait]
        impl SubscriptionService for SubSvc {
            async fn create_subscription(&self, subscription: NewSubscription) -> std::result::Result<Uuid, crate::subscription::SubscriptionError>;
            async fn signal_activity(&self, request: SignalRequest) -> std::result::Result<Option<ActivitySubscription>, crate::subscription::SubscriptionError>;
            async fn get_signal_data(&self, workflow_id: Uuid, activity_key: &str) -> std::result::Result<Option<serde_json::Value>, crate::subscription::SubscriptionError>;
            async fn expire_subscriptions(&self, limit: i64) -> std::result::Result<Vec<ExpiredSubscription>, crate::subscription::SubscriptionError>;
            async fn recover_expired(&self, limit: i64) -> std::result::Result<Vec<ExpiredSubscription>, crate::subscription::SubscriptionError>;
            async fn delete_subscription(&self, workflow_id: Uuid, activity_key: &str) -> std::result::Result<(), crate::subscription::SubscriptionError>;
            async fn release_signal(&self, subscription_id: Uuid) -> std::result::Result<(), crate::subscription::SubscriptionError>;
            async fn delete_subscription_by_id(&self, id: Uuid) -> std::result::Result<(), crate::subscription::SubscriptionError>;
        }
    }

    fn create_test_event(
        event_type: WorkflowEventType,
        activity_key: Option<&str>,
    ) -> WorkflowEvent {
        WorkflowEvent {
            id: Uuid::now_v7(),
            position: 1,
            tx: 1,
            workflow_id: Uuid::now_v7(),
            event_type,
            activity_key: activity_key.map(|k| k.to_string()),
            payload: json!({}),
            timestamp: Utc::now(),
            iteration: None,
        }
    }

    // =========================================================================
    // publish_failure_for_poison_event tests
    // =========================================================================

    #[tokio::test]
    async fn test_publish_failure_with_activity_key() {
        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|event| {
            assert_eq!(event.event_type, WorkflowEventType::ActivityFailed);
            assert_eq!(event.activity_key, Some("step_a".to_string()));
            let error_str = event.payload["error"].as_str().unwrap();
            assert!(error_str.contains("ORCHESTRATOR_ERROR"));
            assert!(error_str.contains("test error"));
            Ok(())
        });

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let event = create_test_event(WorkflowEventType::ActivityCompleted, Some("step_a"));

        let result = publish_failure_for_poison_event(&event, &arc_es, "test error").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_publish_failure_without_activity_key() {
        let mut mock_es = MockEventSrc::new();
        // publish should NOT be called
        mock_es.expect_publish().times(0);

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let event = create_test_event(WorkflowEventType::WorkflowCreated, None);

        let result = publish_failure_for_poison_event(&event, &arc_es, "some error").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_publish_failure_payload_content() {
        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|event| {
            assert_eq!(
                event.payload["error_code"].as_str().unwrap(),
                "ORCHESTRATOR_PROCESSING_ERROR"
            );
            assert!(event.payload["poison_event_id"].as_str().is_some());
            assert!(event.payload["original_event_type"].as_str().is_some());
            Ok(())
        });

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let event = create_test_event(WorkflowEventType::ActivityCompleted, Some("step_b"));

        publish_failure_for_poison_event(&event, &arc_es, "error details")
            .await
            .unwrap();
    }

    // =========================================================================
    // check_and_reclaim_stale_activities tests
    // =========================================================================

    #[tokio::test]
    async fn test_reclaim_stale_empty() {
        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .times(1)
            .returning(|_| Ok(vec![]));

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(0);

        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let result = check_and_reclaim_stale_activities(&arc_q, &arc_es).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_reclaim_stale_reset_to_pending() {
        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .times(1)
            .returning(|_| {
                Ok(vec![StaleActivityInfo {
                    workflow_id: Uuid::now_v7(),
                    activity_key: "step_a".to_string(),
                    iteration: None,
                    action: StaleActivityAction::ResetToPending,
                    retry_count: 1,
                    max_retries: 3,
                }])
            });

        let mut mock_es = MockEventSrc::new();
        // ResetToPending does NOT publish events
        mock_es.expect_publish().times(0);

        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let result = check_and_reclaim_stale_activities(&arc_q, &arc_es).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_reclaim_stale_marked_failed() {
        let workflow_id = Uuid::now_v7();
        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .times(1)
            .returning(move |_| {
                Ok(vec![StaleActivityInfo {
                    workflow_id,
                    activity_key: "step_b".to_string(),
                    iteration: None,
                    action: StaleActivityAction::MarkedFailed,
                    retry_count: 3,
                    max_retries: 3,
                }])
            });

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|event| {
            assert_eq!(event.event_type, WorkflowEventType::ActivityFailed);
            assert_eq!(event.activity_key, Some("step_b".to_string()));
            assert_eq!(
                event.payload["error_code"].as_str().unwrap(),
                "ACTIVITY_TIMEOUT"
            );
            Ok(())
        });

        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let result = check_and_reclaim_stale_activities(&arc_q, &arc_es).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_reclaim_stale_mixed_actions() {
        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .times(1)
            .returning(|_| {
                Ok(vec![
                    StaleActivityInfo {
                        workflow_id: Uuid::now_v7(),
                        activity_key: "reset_me".to_string(),
                        iteration: None,
                        action: StaleActivityAction::ResetToPending,
                        retry_count: 1,
                        max_retries: 3,
                    },
                    StaleActivityInfo {
                        workflow_id: Uuid::now_v7(),
                        activity_key: "fail_me".to_string(),
                        iteration: Some(2),
                        action: StaleActivityAction::MarkedFailed,
                        retry_count: 5,
                        max_retries: 5,
                    },
                ])
            });

        let mut mock_es = MockEventSrc::new();
        // Only MarkedFailed publishes an event
        mock_es.expect_publish().times(1).returning(|event| {
            assert_eq!(event.activity_key, Some("fail_me".to_string()));
            assert_eq!(event.iteration, Some(2));
            Ok(())
        });

        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        check_and_reclaim_stale_activities(&arc_q, &arc_es)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_reclaim_stale_publish_error_is_not_fatal() {
        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .times(1)
            .returning(|_| {
                Ok(vec![StaleActivityInfo {
                    workflow_id: Uuid::now_v7(),
                    activity_key: "step_c".to_string(),
                    iteration: None,
                    action: StaleActivityAction::MarkedFailed,
                    retry_count: 3,
                    max_retries: 3,
                }])
            });

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|_| {
            Err(crate::events::EventError::Database(sqlx::Error::Protocol(
                "publish failed".to_string(),
            )))
        });

        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        // Should not propagate publish error (it's logged but ignored)
        let result = check_and_reclaim_stale_activities(&arc_q, &arc_es).await;
        assert!(result.is_ok());
    }

    // =========================================================================
    // check_and_handle_expired_subscriptions tests
    // =========================================================================

    #[tokio::test]
    async fn test_expired_subscriptions_none() {
        let mut mock_sub = MockSubSvc::new();
        mock_sub
            .expect_recover_expired()
            .times(1)
            .returning(|_| Ok(vec![]));
        mock_sub
            .expect_expire_subscriptions()
            .times(1)
            .returning(|_| Ok(vec![]));

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(0);

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let result = check_and_handle_expired_subscriptions(&arc_sub, &arc_es).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_expired_subscriptions_recovered_and_new() {
        let wf_id = Uuid::now_v7();
        let mut mock_sub = MockSubSvc::new();

        // Return one recovered subscription
        mock_sub
            .expect_recover_expired()
            .times(1)
            .returning(move |_| {
                Ok(vec![ExpiredSubscription {
                    id: Uuid::now_v7(),
                    workflow_id: wf_id,
                    activity_key: "recovered_step".to_string(),
                    event_name: "approval".to_string(),
                    on_timeout: OnTimeout::Fail,
                    iteration: None,
                }])
            });

        // Return one newly expired subscription
        let wf_id2 = Uuid::now_v7();
        mock_sub
            .expect_expire_subscriptions()
            .times(1)
            .returning(move |_| {
                Ok(vec![ExpiredSubscription {
                    id: Uuid::now_v7(),
                    workflow_id: wf_id2,
                    activity_key: "new_expired".to_string(),
                    event_name: "signal".to_string(),
                    on_timeout: OnTimeout::Continue,
                    iteration: None,
                }])
            });

        // delete_subscription_by_id called once per successful publish
        mock_sub
            .expect_delete_subscription_by_id()
            .times(2)
            .returning(|_| Ok(()));

        let mut mock_es = MockEventSrc::new();
        // Two publishes: one for recovered, one for newly expired
        mock_es.expect_publish().times(2).returning(|_| Ok(()));

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        check_and_handle_expired_subscriptions(&arc_sub, &arc_es)
            .await
            .unwrap();
    }

    // =========================================================================
    // process_expired_subscriptions tests
    // =========================================================================

    #[tokio::test]
    async fn test_process_expired_continue() {
        let wf_id = Uuid::now_v7();
        let mut mock_sub = MockSubSvc::new();
        mock_sub
            .expect_delete_subscription_by_id()
            .times(1)
            .returning(|_| Ok(()));

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|event| {
            assert_eq!(event.event_type, WorkflowEventType::ActivitySignaled);
            assert_eq!(event.iteration, Some(2));
            assert_eq!(event.payload["on_timeout"].as_str().unwrap(), "continue");
            assert_eq!(event.payload["reason"].as_str().unwrap(), "timeout");
            Ok(())
        });

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let expired = vec![ExpiredSubscription {
            id: Uuid::now_v7(),
            workflow_id: wf_id,
            activity_key: "wait_step".to_string(),
            event_name: "approval".to_string(),
            on_timeout: OnTimeout::Continue,
            iteration: Some(2),
        }];

        process_expired_subscriptions(&expired, &arc_sub, &arc_es).await;
    }

    #[tokio::test]
    async fn test_process_expired_skip() {
        let mut mock_sub = MockSubSvc::new();
        mock_sub
            .expect_delete_subscription_by_id()
            .times(1)
            .returning(|_| Ok(()));

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|event| {
            assert_eq!(event.event_type, WorkflowEventType::ActivitySignaled);
            assert_eq!(event.iteration, Some(2));
            assert_eq!(event.payload["on_timeout"].as_str().unwrap(), "skip");
            Ok(())
        });

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let expired = vec![ExpiredSubscription {
            id: Uuid::now_v7(),
            workflow_id: Uuid::now_v7(),
            activity_key: "skip_step".to_string(),
            event_name: "signal".to_string(),
            on_timeout: OnTimeout::Skip,
            iteration: Some(2),
        }];

        process_expired_subscriptions(&expired, &arc_sub, &arc_es).await;
    }

    #[tokio::test]
    async fn test_process_expired_fail() {
        let mut mock_sub = MockSubSvc::new();
        mock_sub
            .expect_delete_subscription_by_id()
            .times(1)
            .returning(|_| Ok(()));

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|event| {
            assert_eq!(event.event_type, WorkflowEventType::ActivityFailed);
            assert_eq!(event.iteration, Some(2));
            assert_eq!(
                event.payload["error_code"].as_str().unwrap(),
                "SIGNAL_TIMEOUT"
            );
            let error_msg = event.payload["error"].as_str().unwrap();
            assert!(error_msg.contains("not received before timeout"));
            Ok(())
        });

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let expired = vec![ExpiredSubscription {
            id: Uuid::now_v7(),
            workflow_id: Uuid::now_v7(),
            activity_key: "fail_step".to_string(),
            event_name: "required_signal".to_string(),
            on_timeout: OnTimeout::Fail,
            iteration: Some(2),
        }];

        process_expired_subscriptions(&expired, &arc_sub, &arc_es).await;
    }

    #[tokio::test]
    async fn test_process_expired_publish_error_skips_delete() {
        let mut mock_sub = MockSubSvc::new();
        // delete should NOT be called when publish fails
        mock_sub.expect_delete_subscription_by_id().times(0);

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(1).returning(|_| {
            Err(crate::events::EventError::Database(sqlx::Error::Protocol(
                "connection lost".to_string(),
            )))
        });

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let expired = vec![ExpiredSubscription {
            id: Uuid::now_v7(),
            workflow_id: Uuid::now_v7(),
            activity_key: "step".to_string(),
            event_name: "signal".to_string(),
            on_timeout: OnTimeout::Fail,
            iteration: None,
        }];

        // Should not panic — error is logged and subscription is retained for retry
        process_expired_subscriptions(&expired, &arc_sub, &arc_es).await;
    }

    #[tokio::test]
    async fn test_process_expired_multiple_subscriptions() {
        let mut mock_sub = MockSubSvc::new();
        mock_sub
            .expect_delete_subscription_by_id()
            .times(3)
            .returning(|_| Ok(()));

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(3).returning(|_| Ok(()));

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);
        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);

        let expired = vec![
            ExpiredSubscription {
                id: Uuid::now_v7(),
                workflow_id: Uuid::now_v7(),
                activity_key: "a".to_string(),
                event_name: "sig".to_string(),
                on_timeout: OnTimeout::Continue,
                iteration: None,
            },
            ExpiredSubscription {
                id: Uuid::now_v7(),
                workflow_id: Uuid::now_v7(),
                activity_key: "b".to_string(),
                event_name: "sig".to_string(),
                on_timeout: OnTimeout::Skip,
                iteration: None,
            },
            ExpiredSubscription {
                id: Uuid::now_v7(),
                workflow_id: Uuid::now_v7(),
                activity_key: "c".to_string(),
                event_name: "sig".to_string(),
                on_timeout: OnTimeout::Fail,
                iteration: None,
            },
        ];

        process_expired_subscriptions(&expired, &arc_sub, &arc_es).await;
    }

    /// An event source whose publish does what the orchestrator does with a
    /// loop step's timeout that continues: it ends that round's wait (deleting
    /// its row) and the step's next round opens a new one
    struct NextRoundOnPublish {
        subs: crate::subscription::PostgresSubscriptionService,
    }

    #[async_trait]
    impl EventSource for NextRoundOnPublish {
        async fn publish(
            &self,
            event: NewWorkflowEvent,
        ) -> std::result::Result<(), crate::events::EventError> {
            let key = event.activity_key.clone().unwrap_or_default();
            self.subs
                .delete_subscription(event.workflow_id, &key)
                .await
                .expect("delete the ended wait");
            self.subs
                .create_subscription(NewSubscription {
                    workflow_id: event.workflow_id,
                    activity_key: key,
                    event_name: "go".to_string(),
                    on_timeout: OnTimeout::Continue,
                    timeout_seconds: Some(3600),
                    iteration: event.iteration.map(|r| r + 1),
                })
                .await
                .expect("open the next round's wait");
            Ok(())
        }
        async fn poll(
            &self,
            _consumer_id: &str,
        ) -> std::result::Result<Vec<WorkflowEvent>, crate::events::EventError> {
            Ok(Vec::new())
        }
        async fn update_position(
            &self,
            _consumer_id: &str,
            _cursor: EventCursor,
        ) -> std::result::Result<(), crate::events::EventError> {
            Ok(())
        }
    }

    /// The expiry checker removes only the subscription it expired: a later
    /// round's wait, opened before the checker gets to its delete, stays open
    #[sqlx::test(migrations = "../migrations")]
    async fn test_expiry_keeps_next_rounds_subscription(pool: sqlx::PgPool) {
        let def_id: Uuid = sqlx::query_scalar(
            "INSERT INTO workflow_definitions (name, activities) VALUES ('w', '[]') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let wf = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO workflows (id, definition_name, workflow_definition_id, input, status, activities, state_data) \
             VALUES ($1, 'w', $2, '{}', 'running', '{}', '{}')",
        )
        .bind(wf)
        .bind(def_id)
        .execute(&pool)
        .await
        .unwrap();

        let subs = crate::subscription::PostgresSubscriptionService::new(pool.clone());
        subs.create_subscription(NewSubscription {
            workflow_id: wf,
            activity_key: "poll".to_string(),
            event_name: "go".to_string(),
            on_timeout: OnTimeout::Continue,
            timeout_seconds: Some(0),
            iteration: Some(0),
        })
        .await
        .unwrap();

        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(subs);
        let arc_es: Arc<dyn EventSource> = Arc::new(NextRoundOnPublish {
            subs: crate::subscription::PostgresSubscriptionService::new(pool.clone()),
        });
        check_and_handle_expired_subscriptions(&arc_sub, &arc_es)
            .await
            .unwrap();

        let rounds: Vec<Option<i32>> = sqlx::query_scalar(
            "SELECT iteration FROM activity_event_subscriptions WHERE workflow_id = $1",
        )
        .bind(wf)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rounds, vec![Some(1)]);
    }

    // =========================================================================
    // compute_scheduled_for error path tests
    // =========================================================================

    #[test]
    fn test_compute_scheduled_for_invalid_delay_format() {
        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: Some("invalid_duration".to_string()),
            scheduled_for: None,
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        let result = compute_scheduled_for(&activity_def, &context);
        assert!(result.is_err(), "Invalid delay format should return error");
    }

    #[test]
    fn test_compute_scheduled_for_invalid_scheduled_for_format() {
        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: None,
            scheduled_for: Some("not-a-timestamp".to_string()),
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        let result = compute_scheduled_for(&activity_def, &context);
        assert!(
            result.is_err(),
            "Invalid timestamp format should return error"
        );
    }

    #[test]
    fn test_compute_scheduled_for_past_scheduled_time() {
        let past_time = Utc::now() - chrono::Duration::hours(1);
        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: None,
            scheduled_for: Some(past_time.to_rfc3339()),
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        // Past time is a warning, not an error — should return Ok with the past time
        let result = compute_scheduled_for(&activity_def, &context).unwrap();
        assert!(result.is_some());
        let scheduled = result.unwrap();
        assert!(scheduled < Utc::now());
    }

    #[test]
    fn test_compute_scheduled_for_delay_precedence_over_scheduled_for() {
        // When both delay and scheduled_for are set, delay takes precedence
        let future_time = Utc::now() + chrono::Duration::hours(5);
        let settings = ActivitySettings {
            timeout_seconds: None,
            retry: None,
            budget: None,
            cache: false,
            cache_ttl: None,
            iteration_limit: None,
            delay: Some("2s".to_string()),
            scheduled_for: Some(future_time.to_rfc3339()),
            wait_for_signal: None,
            ..Default::default()
        };
        let activity_def = create_activity_def("test", Some(settings));
        let context = TemplateContext::new();

        let before = Utc::now();
        let result = compute_scheduled_for(&activity_def, &context)
            .unwrap()
            .unwrap();

        // Should be ~2 seconds from now (from delay), not ~5 hours (from scheduled_for)
        let max_expected = before + chrono::Duration::seconds(5);
        assert!(
            result < max_expected,
            "delay should take precedence over scheduled_for"
        );
    }

    // =========================================================================
    // build_template_context edge case tests
    // =========================================================================

    #[test]
    fn test_build_template_context_with_non_object_input() {
        // If input is not a JSON object, inputs should be empty
        let state = create_test_workflow_state(vec![], json!("just a string"));
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);
        assert!(
            context.inputs.is_empty(),
            "Non-object input should result in empty inputs"
        );
    }

    #[test]
    fn test_build_template_context_with_error_state() {
        let mut activities_map = HashMap::new();
        activities_map.insert(
            "failed_step".to_string(),
            ActivityState {
                key: "failed_step".to_string(),
                status: WorkflowActivityStatus::Failed,
                outputs: None,
                error: Some("something went wrong".to_string()),
                started_at: None,
                completed_at: None,
                attempt: 3,
                last_error: Some("something went wrong".to_string()),
                accumulated_cost_usd: Decimal::new(250, 4), // $0.0250
                iteration: 0,
                iteration_outputs: None,
                signal_data: None,
                completion_seq: 0,
            },
        );

        let state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: activities_map,
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };
        let workflow_id = state.workflow_id;
        let secrets = HashMap::new();

        let context = build_template_context(&state, workflow_id, &secrets);

        // Failed activities should still be present in context
        assert!(context.activity_states.contains_key("failed_step"));
    }

    // =========================================================================
    // timeout_checker_task tests
    // =========================================================================

    #[tokio::test]
    async fn test_timeout_checker_task_shutdown() {
        // Test that the timeout checker task stops when shutdown is requested
        let config = OrchestratorConfig {
            poll_interval_min: Duration::from_millis(10),
            poll_interval_max: Duration::from_millis(50),
            wake_poll_interval_max: Duration::from_millis(50),
            partitions: 4,
            max_in_flight: 256,
            backoff_multiplier: 1.5,
            timeout_check_interval: Duration::from_millis(50),
            pool: {
                // We need a PgPool but it won't actually be used since we cancel immediately
                // Use a placeholder that will fail on connect - the task should stop before using it
                sqlx::PgPool::connect_lazy("postgres://invalid:5432/test").unwrap()
            },
            secrets: HashMap::new(),
        };

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().times(0);
        let mut mock_q = MockActivityQ::new();
        mock_q.expect_reclaim_stale_activities().times(0);
        let mut mock_sub = MockSubSvc::new();
        mock_sub.expect_recover_expired().times(0);
        mock_sub.expect_expire_subscriptions().times(0);

        let shutdown_token = CancellationToken::new();
        // Cancel immediately so the task exits on first loop iteration
        shutdown_token.cancel();

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);

        // This should return quickly due to shutdown
        let handle = tokio::spawn(timeout_checker_task(
            config,
            arc_es,
            arc_q,
            arc_sub,
            Some(shutdown_token),
        ));

        let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(
            result.is_ok(),
            "timeout_checker_task should exit on shutdown"
        );
    }

    #[tokio::test]
    async fn test_timeout_checker_task_no_shutdown_token() {
        // Test with no shutdown token - task runs until we drop it
        let config = OrchestratorConfig {
            poll_interval_min: Duration::from_millis(10),
            poll_interval_max: Duration::from_millis(50),
            wake_poll_interval_max: Duration::from_millis(50),
            partitions: 4,
            max_in_flight: 256,
            backoff_multiplier: 1.5,
            timeout_check_interval: Duration::from_millis(10),
            pool: sqlx::PgPool::connect_lazy("postgres://invalid:5432/test").unwrap(),
            secrets: HashMap::new(),
        };

        let mut mock_es = MockEventSrc::new();
        mock_es.expect_publish().returning(|_| Ok(()));
        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .returning(|_| Ok(vec![]));
        let mut mock_sub = MockSubSvc::new();
        mock_sub.expect_recover_expired().returning(|_| Ok(vec![]));
        mock_sub
            .expect_expire_subscriptions()
            .returning(|_| Ok(vec![]));

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);

        let handle = tokio::spawn(timeout_checker_task(
            config, arc_es, arc_q, arc_sub, None, // No shutdown token
        ));

        // Let it run for a bit then abort
        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.abort();

        // Task should have been running (will error with JoinError::Cancelled)
        let result = handle.await;
        assert!(result.is_err()); // Cancelled
    }

    // =========================================================================
    // run_orchestrator tests
    // =========================================================================

    #[tokio::test]
    async fn test_run_orchestrator_immediate_shutdown() {
        let config = OrchestratorConfig {
            poll_interval_min: Duration::from_millis(10),
            poll_interval_max: Duration::from_millis(50),
            wake_poll_interval_max: Duration::from_millis(50),
            partitions: 4,
            max_in_flight: 256,
            backoff_multiplier: 1.5,
            timeout_check_interval: Duration::from_secs(60),
            pool: sqlx::PgPool::connect_lazy("postgres://invalid:5432/test").unwrap(),
            secrets: HashMap::new(),
        };

        let mut mock_es = MockEventSrc::new();
        // poll should not be called since shutdown is immediate
        mock_es.expect_poll().times(0);
        mock_es.expect_publish().returning(|_| Ok(()));

        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .returning(|_| Ok(vec![]));

        let mut mock_sub = MockSubSvc::new();
        mock_sub.expect_recover_expired().returning(|_| Ok(vec![]));
        mock_sub
            .expect_expire_subscriptions()
            .returning(|_| Ok(vec![]));

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);

        let shutdown_token = CancellationToken::new();
        shutdown_token.cancel(); // Cancel before running

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_orchestrator(arc_es, arc_q, arc_sub, config, Some(shutdown_token)),
        )
        .await;

        assert!(
            result.is_ok(),
            "Should complete quickly on immediate shutdown"
        );
        assert!(result.unwrap().is_ok());
    }

    #[tokio::test]
    async fn test_run_orchestrator_empty_poll_with_shutdown() {
        let config = OrchestratorConfig {
            poll_interval_min: Duration::from_millis(1),
            poll_interval_max: Duration::from_millis(10),
            wake_poll_interval_max: Duration::from_millis(10),
            partitions: 4,
            max_in_flight: 256,
            backoff_multiplier: 1.5,
            timeout_check_interval: Duration::from_secs(60),
            pool: sqlx::PgPool::connect_lazy("postgres://invalid:5432/test").unwrap(),
            secrets: HashMap::new(),
        };

        let mut mock_es = MockEventSrc::new();
        // Return empty events, then shutdown will be detected
        mock_es.expect_poll().returning(|_| Ok(vec![]));
        mock_es.expect_publish().returning(|_| Ok(()));

        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .returning(|_| Ok(vec![]));

        let mut mock_sub = MockSubSvc::new();
        mock_sub.expect_recover_expired().returning(|_| Ok(vec![]));
        mock_sub
            .expect_expire_subscriptions()
            .returning(|_| Ok(vec![]));

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);

        let shutdown_token = CancellationToken::new();
        let token_clone = shutdown_token.clone();

        // Cancel after a short delay
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token_clone.cancel();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_orchestrator(arc_es, arc_q, arc_sub, config, Some(shutdown_token)),
        )
        .await;

        assert!(result.is_ok(), "Should stop after shutdown token cancelled");
        assert!(result.unwrap().is_ok());
    }

    #[tokio::test]
    async fn test_run_orchestrator_poll_error() {
        let config = OrchestratorConfig {
            poll_interval_min: Duration::from_millis(1),
            poll_interval_max: Duration::from_millis(10),
            wake_poll_interval_max: Duration::from_millis(10),
            partitions: 4,
            max_in_flight: 256,
            backoff_multiplier: 1.5,
            timeout_check_interval: Duration::from_secs(60),
            pool: sqlx::PgPool::connect_lazy("postgres://invalid:5432/test").unwrap(),
            secrets: HashMap::new(),
        };

        let mut mock_es = MockEventSrc::new();
        // poll returns an error
        mock_es.expect_poll().returning(|_| {
            Err(crate::events::EventError::Invalid(
                "connection refused".to_string(),
            ))
        });
        mock_es.expect_publish().returning(|_| Ok(()));

        let mut mock_q = MockActivityQ::new();
        mock_q
            .expect_reclaim_stale_activities()
            .returning(|_| Ok(vec![]));

        let mut mock_sub = MockSubSvc::new();
        mock_sub.expect_recover_expired().returning(|_| Ok(vec![]));
        mock_sub
            .expect_expire_subscriptions()
            .returning(|_| Ok(vec![]));

        let arc_es: Arc<dyn EventSource> = Arc::new(mock_es);
        let arc_q: Arc<dyn ActivityQueue> = Arc::new(mock_q);
        let arc_sub: Arc<dyn SubscriptionService> = Arc::new(mock_sub);

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_orchestrator(arc_es, arc_q, arc_sub, config, None),
        )
        .await;

        assert!(result.is_ok(), "Should return on poll error");
        assert!(result.unwrap().is_err(), "Poll error should propagate");
    }

    // =========================================================================
    // Streaming config propagation tests
    // =========================================================================

    #[test]
    fn test_streaming_config_copied_from_definition_to_settings() {
        // Simulate the orchestrator's pattern for copying streaming config
        let activity_def = ActivityDefinition {
            key: "llm_step".to_string(),
            worker: "std".to_string(),
            activity_name: Some("llm_prompt".to_string()),
            parameters: Some(HashMap::new()),
            settings: Some(ActivitySettings {
                timeout_seconds: Some(15),
                ..Default::default()
            }),
            depends_on: None,
            dependency_of: None,
            output_definitions: None,
            iteration_scoped: false,
            iteration_limit: None,
            is_loop_activity: false,
            streaming: StreamingConfig::Simple(true),
        };

        // This is the pattern used in the orchestrator at the scheduling sites
        let settings = {
            let mut s = activity_def.settings.clone().unwrap_or_default();
            s.streaming = activity_def.streaming.clone();
            Some(s)
        };

        let settings = settings.unwrap();
        assert!(
            settings.streaming.is_enabled(),
            "Streaming should be copied from definition to settings"
        );
        assert_eq!(
            settings.timeout_seconds,
            Some(15),
            "Other settings should be preserved"
        );
    }

    #[test]
    fn test_streaming_config_copied_when_settings_none() {
        // When activity definition has no settings, default settings should be created
        let activity_def = ActivityDefinition {
            key: "llm_step".to_string(),
            worker: "std".to_string(),
            activity_name: Some("llm_prompt".to_string()),
            parameters: None,
            settings: None, // No settings defined
            depends_on: None,
            dependency_of: None,
            output_definitions: None,
            iteration_scoped: false,
            iteration_limit: None,
            is_loop_activity: false,
            streaming: StreamingConfig::Simple(true),
        };

        let settings = {
            let mut s = activity_def.settings.clone().unwrap_or_default();
            s.streaming = activity_def.streaming.clone();
            Some(s)
        };

        let settings = settings.unwrap();
        assert!(
            settings.streaming.is_enabled(),
            "Streaming should be set even when original settings were None"
        );
    }

    #[test]
    fn test_streaming_disabled_not_copied_unnecessarily() {
        // When streaming is disabled on the definition, it stays disabled in settings
        let activity_def = ActivityDefinition {
            key: "echo_step".to_string(),
            worker: "std".to_string(),
            activity_name: Some("echo".to_string()),
            parameters: None,
            settings: Some(ActivitySettings {
                cache: true,
                ..Default::default()
            }),
            depends_on: None,
            dependency_of: None,
            output_definitions: None,
            iteration_scoped: false,
            iteration_limit: None,
            is_loop_activity: false,
            streaming: StreamingConfig::Disabled,
        };

        let settings = {
            let mut s = activity_def.settings.clone().unwrap_or_default();
            s.streaming = activity_def.streaming.clone();
            Some(s)
        };

        let settings = settings.unwrap();
        assert!(
            settings.streaming.is_disabled(),
            "Streaming should remain disabled"
        );
        assert!(settings.cache, "Other settings should be preserved");
    }
}
