use super::{OrchestratorError, Result};
use crate::events::{WorkflowEvent, WorkflowEventType, WorkflowStatus};
use crate::workflow::{ActivityOutput, WorkflowDefinition};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use std::collections::HashMap;
use uuid::Uuid;

/// Complete workflow state (stored in workflows table)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkflowState {
    pub workflow_id: Uuid,
    pub definition_name: String,
    pub status: WorkflowStatus,
    pub activities: HashMap<String, ActivityState>,
    pub state_data: serde_json::Value,
    pub input: serde_json::Value,
    /// Why the workflow failed, for workflow-LEVEL failures (e.g. timeout with
    /// nothing claimed). Activity-level failures carry their reason on the
    /// activity's `error`; API read paths prefer that and fall back to this,
    /// so a dead-letter always has a why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// State of individual activity
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActivityState {
    pub key: String,
    pub status: WorkflowActivityStatus,
    /// Structured outputs with type information (Value, File, or Folder)
    pub outputs: Option<Vec<ActivityOutput>>,
    pub error: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,

    /// Current attempt number (1-based)
    #[serde(default = "default_attempt")]
    pub attempt: u32,

    /// Last error message from failed attempt
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,

    /// Accumulated cost in USD across all attempts
    #[serde(default)]
    pub accumulated_cost_usd: Decimal,

    /// Current iteration number (0-based) - tracked for ALL loop activities
    #[serde(default)]
    pub iteration: u32,

    /// History of outputs from all iterations (only for iteration_scoped activities)
    /// Outputs are grouped by name: { "output_name": [value0, value1, value2, ...] }
    /// This matches the template access pattern: {{activity.output_name}} returns the array
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iteration_outputs: Option<HashMap<String, Vec<Value>>>,

    /// The loop round (0-based) each entry of `iteration_outputs` came from:
    /// same keys, same positions. A round that left an output out has no entry
    /// for it, so a value's position alone doesn't give its round. `None` in
    /// state saved before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration_output_rounds: Option<HashMap<String, Vec<u32>>>,

    /// Signal data received when activity was signaled (only for activities with wait_for_signal)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_data: Option<Value>,

    /// Workflow-wide sequence number of this activity's latest completion:
    /// one more than the highest sequence number in the workflow at the time.
    /// 0 means never completed, or loaded from state saved without one.
    /// Lets loop members tell new input from input left over from an earlier
    /// round (see `dependency_evaluator::has_new_input`).
    #[serde(default)]
    pub completion_seq: u64,
}

fn default_attempt() -> u32 {
    1
}

impl ActivityState {
    /// Increment the attempt counter for retry
    pub fn increment_attempt(&mut self) {
        self.attempt += 1;
    }

    /// Set the last error message
    pub fn set_error(&mut self, error: String) {
        self.last_error = Some(error.clone());
        self.error = Some(error);
    }

    /// Add cost to accumulated total
    pub fn add_cost(&mut self, cost: Decimal) {
        self.accumulated_cost_usd += cost;
    }

    /// Whether a signal for loop round `round` ends this activity's wait: it
    /// is waiting, and in that round. A signal with no round (outside a loop)
    /// is checked on the status alone.
    pub fn ends_wait(&self, round: Option<i32>) -> bool {
        self.status == WorkflowActivityStatus::Waiting
            && round.is_none_or(|r| i64::from(r) == i64::from(self.iteration))
    }

    /// Increment iteration counter (for ALL looping activities, regardless of iteration_scoped)
    /// NOTE: accumulated_cost_usd is NOT reset - it tracks total across all iterations
    pub fn increment_iteration(&mut self) {
        self.iteration += 1;
    }

    /// Archive outputs to iteration history (only for iteration_scoped activities)
    pub fn archive_iteration_outputs(&mut self, current_outputs: Vec<ActivityOutput>) {
        // Only archive if iteration_outputs is initialized (iteration_scoped activities)
        if let Some(history) = &mut self.iteration_outputs {
            let rounds = self.iteration_output_rounds.get_or_insert_default();
            for output in current_outputs {
                let values = history.entry(output.name.clone()).or_default();
                let value_rounds = rounds.entry(output.name).or_default();
                // Values archived before rounds were recorded count from 0
                value_rounds.extend(value_rounds.len() as u32..values.len() as u32);
                value_rounds.push(self.iteration);
                values.push(output.value);
            }
        }
    }

    /// Get the latest value for a specific output across all iterations
    pub fn get_latest_output_value(&self, output_name: &str) -> Option<&Value> {
        self.iteration_outputs.as_ref()?.get(output_name)?.last()
    }

    /// Get all values for a specific output across all iterations
    pub fn get_output_values(&self, output_name: &str) -> Option<&Vec<Value>> {
        self.iteration_outputs.as_ref()?.get(output_name)
    }
}

/// Activity status in workflow (different from queue status)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowActivityStatus {
    NotScheduled, // Not yet in queue
    Waiting,      // Waiting for external signal before scheduling
    Pending,      // In queue, waiting for worker
    Running,      // Worker executing
    Completed,    // Finished successfully
    Failed,       // Failed permanently
    Skipped,      // Skipped due to unsatisfied conditional dependencies
}

/// Load workflow definition from database
pub async fn load_workflow_definition(
    tx: &mut PgConnection,
    workflow_id: Uuid,
) -> Result<WorkflowDefinition> {
    let row = sqlx::query!(
        r#"SELECT wd.id, wd.name, wd.activities, wd.settings, wd.created_at
           FROM workflows w
           JOIN workflow_definitions wd ON wd.id = w.workflow_definition_id
           WHERE w.id = $1"#,
        workflow_id
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| OrchestratorError::WorkflowDefinitionNotFound(workflow_id.to_string()))?;

    // Parse activities JSONB array
    let activities = serde_json::from_value(row.activities)
        .map_err(|e| OrchestratorError::StateDeserialization(e.to_string()))?;

    let settings = row
        .settings
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| OrchestratorError::StateDeserialization(e.to_string()))?;

    let mut definition = WorkflowDefinition {
        name: row.name,
        activities,
        settings,
    };
    // A stored definition may mark only each back-edge's two ends; mark
    // every step on the cycle
    definition.mark_loop_members();
    Ok(definition)
}

/// Load workflow definition by definition ID (for WorkflowCreated events in tests)
pub async fn load_workflow_definition_by_id(
    tx: &mut PgConnection,
    definition_id: Uuid,
) -> Result<WorkflowDefinition> {
    let row = sqlx::query!(
        r#"SELECT id, name, activities, settings, created_at
           FROM workflow_definitions
           WHERE id = $1"#,
        definition_id
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| OrchestratorError::WorkflowDefinitionNotFound(definition_id.to_string()))?;

    // Parse activities JSONB array
    let activities = serde_json::from_value(row.activities)
        .map_err(|e| OrchestratorError::StateDeserialization(e.to_string()))?;

    let settings = row
        .settings
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| OrchestratorError::StateDeserialization(e.to_string()))?;

    let mut definition = WorkflowDefinition {
        name: row.name,
        activities,
        settings,
    };
    // A stored definition may mark only each back-edge's two ends; mark
    // every step on the cycle
    definition.mark_loop_members();
    Ok(definition)
}

/// A workflow's budget as its row records it: the limit fixed at submission
/// and the cost recorded so far.
///
/// Read with the workflow's state, in the same query, so that checking a
/// budget before scheduling an activity costs no extra round trip (#62).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkflowBudget {
    /// `workflows.budget_limit_usd`: the submission's limit, or the
    /// definition's `settings.budget.limit`. `None`: no workflow budget
    pub limit: Option<Decimal>,
    /// `workflows.total_cost_usd`: the sum of the workflow's `activity_costs`
    /// rows, kept by a trigger. The orchestrator adds what it records itself
    /// during a pass, so the figure stays current within it
    pub recorded_cost: Decimal,
}

impl WorkflowBudget {
    /// The limit, if the recorded cost has reached it: nothing is left to spend
    pub fn reached(&self) -> Option<Decimal> {
        self.limit.filter(|limit| self.recorded_cost >= *limit)
    }
}

/// Load materialized state from workflows table (O(1))
/// Reconstructs WorkflowState from table columns (1:1 mapping with struct)
pub async fn load_materialized_state(
    tx: &mut PgConnection,
    workflow_id: Uuid,
) -> Result<WorkflowState> {
    Ok(load_materialized_state_and_budget(tx, workflow_id).await?.0)
}

/// [`load_materialized_state`], with the workflow's budget from the same row
pub async fn load_materialized_state_and_budget(
    tx: &mut PgConnection,
    workflow_id: Uuid,
) -> Result<(WorkflowState, WorkflowBudget)> {
    let row = sqlx::query!(
        r#"SELECT id, definition_name, status AS "status: WorkflowStatus", activities, state_data, input, error_message,
                  budget_limit_usd, total_cost_usd
           FROM workflows WHERE id = $1"#,
        workflow_id
    )
    .fetch_one(&mut *tx)
    .await?;

    // Deserialize activities from its own column
    let activities: HashMap<String, ActivityState> = serde_json::from_value(row.activities)
        .map_err(|e| OrchestratorError::StateDeserialization(e.to_string()))?;

    let budget = WorkflowBudget {
        limit: row.budget_limit_usd,
        recorded_cost: row.total_cost_usd.unwrap_or(Decimal::ZERO),
    };

    // Reconstruct WorkflowState from columns (1:1 mapping)
    Ok((
        WorkflowState {
            workflow_id: row.id,
            definition_name: row.definition_name,
            status: row.status,
            activities,
            state_data: row.state_data,
            input: row.input,
            error_message: row.error_message,
        },
        budget,
    ))
}

/// Save updated state to workflows table
/// Stores activities and state_data in separate JSONB columns (1:1 with WorkflowState struct)
pub async fn save_materialized_state(
    tx: &mut PgConnection,
    workflow_id: Uuid,
    state: &WorkflowState,
) -> Result<()> {
    // Serialize activities and state_data separately to their respective columns
    let activities_json = serde_json::to_value(&state.activities)
        .map_err(|e| OrchestratorError::StateSerialization(e.to_string()))?;

    sqlx::query!(
        r#"UPDATE workflows
           SET activities = $1, state_data = $2, status = $3, error_message = $4, updated_at = NOW()
           WHERE id = $5"#,
        activities_json,
        state.state_data,
        state.status as WorkflowStatus,
        state.error_message,
        workflow_id
    )
    .execute(&mut *tx)
    .await?;

    Ok(())
}

/// Initialize workflow state when WorkflowCreated event is consumed
/// Handles both production (workflow row exists) and test (row doesn't exist) scenarios
pub async fn initialize_workflow_state(
    tx: &mut PgConnection,
    workflow_id: Uuid,
    definition: &WorkflowDefinition,
    initial_state_data: Option<serde_json::Value>,
    workflow_definition_id: Option<Uuid>,
    input: Option<serde_json::Value>,
) -> Result<WorkflowState> {
    // Initialize all activities as NotScheduled, with iteration_outputs for iteration_scoped activities
    let mut activities = HashMap::new();
    for activity in &definition.activities {
        activities.insert(
            activity.key.clone(),
            ActivityState {
                key: activity.key.clone(),
                status: WorkflowActivityStatus::NotScheduled,
                outputs: None,
                error: None,
                started_at: None,
                completed_at: None,
                attempt: 1,
                last_error: None,
                accumulated_cost_usd: Decimal::ZERO,
                iteration: 0,
                // Initialize iteration_outputs for iteration_scoped activities
                iteration_output_rounds: None,
                iteration_outputs: if activity.iteration_scoped {
                    Some(HashMap::new())
                } else {
                    None
                },
                signal_data: None,
                completion_seq: 0,
            },
        );
    }

    let state = WorkflowState {
        workflow_id,
        definition_name: definition.name.clone(),
        status: WorkflowStatus::Running,
        activities: activities.clone(),
        state_data: initial_state_data.unwrap_or_else(|| json!({})),
        input: input.clone().unwrap_or_else(|| json!({})),
        error_message: None,
    };

    // Serialize activities and state_data for storage
    let activities_json = serde_json::to_value(&state.activities)
        .map_err(|e| OrchestratorError::StateSerialization(e.to_string()))?;

    // UPSERT: Insert if workflow doesn't exist (test scenario), update if it does (production)
    // In production, WorkflowService creates the row before publishing the event
    // In tests, the row might not exist yet
    if let Some(def_id) = workflow_definition_id {
        sqlx::query!(
            r#"INSERT INTO workflows (id, definition_name, workflow_definition_id, input, status, 
                                      activities, state_data, created_at, updated_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, NOW(), NOW())
               ON CONFLICT (id) DO UPDATE
               SET activities = $6, state_data = $7, status = $5, updated_at = NOW()"#,
            workflow_id,
            state.definition_name,
            def_id,
            input.unwrap_or_else(|| json!({})),
            state.status as WorkflowStatus,
            activities_json,
            state.state_data
        )
        .execute(&mut *tx)
        .await?;
    } else {
        // Fallback to UPDATE only (production path where row already exists)
        save_materialized_state(tx, workflow_id, &state).await?;
    }

    Ok(state)
}

/// Parse a Decimal from a JSON payload value (Decimal serializes as a string,
/// but tolerate plain numbers from hand-built payloads)
pub(crate) fn payload_decimal(value: &Value) -> Option<Decimal> {
    if let Some(s) = value.as_str() {
        s.parse::<Decimal>().ok()
    } else if let Some(n) = value.as_f64() {
        Decimal::from_f64_retain(n)
    } else {
        None
    }
}

/// Sum the costs explicitly present in an event payload: per-usage-entry
/// `cost_usd` values plus the top-level `cost_usd` (which is the total activity
/// cost when no usage entries are present, and the not-covered-by-entries
/// remainder otherwise). Server-computed entry costs are NOT included here —
/// the orchestrator's recording step adds those to the activity state so that
/// `ACTIVITY.accumulated_cost_usd` and recorded costs never disagree.
pub(crate) fn explicit_reported_cost(payload: &Value) -> Decimal {
    let mut total = Decimal::ZERO;
    if let Some(entries) = payload.get("usage").and_then(|u| u.as_array()) {
        for entry in entries {
            if let Some(cost) = entry.get("cost_usd").and_then(payload_decimal) {
                total += cost;
            }
        }
    }
    if let Some(cost) = payload.get("cost_usd").and_then(payload_decimal) {
        total += cost;
    }
    total
}

/// Apply a single event to update state incrementally (not full reconstruction)
pub fn apply_event_to_state(state: &mut WorkflowState, event: &WorkflowEvent) -> Result<()> {
    match event.event_type {
        WorkflowEventType::WorkflowCreated => {
            // Initial state setup (if any custom state data in payload)
            if let Some(initial_state) = event.payload.get("state_data") {
                state.state_data = initial_state.clone();
            }
        }
        WorkflowEventType::ActivityScheduled => {
            let activity_key = event
                .activity_key
                .as_ref()
                .ok_or(OrchestratorError::MissingActivityKey)?;

            if let Some(activity) = state.activities.get_mut(activity_key) {
                activity.status = WorkflowActivityStatus::Pending;
                activity.started_at = Some(Utc::now());
            }
        }
        WorkflowEventType::ActivityCompleted => {
            let activity_key = event
                .activity_key
                .as_ref()
                .ok_or(OrchestratorError::MissingActivityKey)?;

            // Order completions across the workflow, so a loop member can tell
            // whether a dependency completed again since it last ran
            let completion_seq = state
                .activities
                .values()
                .map(|a| a.completion_seq)
                .max()
                .unwrap_or(0)
                + 1;

            if let Some(activity) = state.activities.get_mut(activity_key) {
                activity.status = WorkflowActivityStatus::Completed;
                activity.completion_seq = completion_seq;

                // Convert flat outputs object to Vec<ActivityOutput>
                // Event payload has: {"outputs": {"response": {...}, "data": {...}}}
                // We need: [ActivityOutput { name: "response", type: "value", value: {...} }, ...]
                activity.outputs = event.payload.get("outputs").and_then(|v| {
                    if let Value::Object(outputs_map) = v {
                        let outputs: Vec<ActivityOutput> = outputs_map
                            .iter()
                            .map(|(name, value)| ActivityOutput::value(name.clone(), value.clone()))
                            .collect();
                        Some(outputs)
                    } else {
                        None
                    }
                });

                // Accumulate the costs explicitly reported in the payload
                // (usage entries + lump). Server-computed entry costs are added
                // by the orchestrator's cost-recording step.
                let reported = explicit_reported_cost(&event.payload);
                if reported != Decimal::ZERO {
                    activity.add_cost(reported);
                }

                activity.completed_at = Some(Utc::now());
            }
        }
        WorkflowEventType::ActivityFailed => {
            let activity_key = event
                .activity_key
                .as_ref()
                .ok_or(OrchestratorError::MissingActivityKey)?;

            if let Some(activity) = state.activities.get_mut(activity_key) {
                // Only apply if the activity is in a state where failure is valid.
                // The orchestrator's retry logic already guards against duplicates,
                // but this protects against re-applying during event replay as well.
                if matches!(
                    activity.status,
                    WorkflowActivityStatus::Running
                        | WorkflowActivityStatus::Waiting
                        | WorkflowActivityStatus::Pending
                ) {
                    activity.status = WorkflowActivityStatus::Failed;
                    // Worker-reported failures carry `error_message`;
                    // orchestrator-internal publishers carry `error`.
                    activity.error = event
                        .payload
                        .get("error_message")
                        .or_else(|| event.payload.get("error"))
                        .and_then(|e| e.as_str())
                        .map(String::from);
                    activity.completed_at = Some(Utc::now());
                } else {
                    tracing::debug!(
                        activity_key = %activity_key,
                        status = ?activity.status,
                        "Ignoring duplicate ActivityFailed in apply_event_to_state"
                    );
                }
            }
        }
        WorkflowEventType::WorkflowCompleted => {
            // A cancelled workflow stays cancelled
            if state.status != WorkflowStatus::Cancelled {
                state.status = WorkflowStatus::Completed;
            }
        }
        WorkflowEventType::WorkflowCancelled => {
            // A cancel request ends a workflow that has not ended. One that
            // arrives after the workflow completed or failed changes nothing:
            // the request lost the race, and the status that was reached
            // stands. A replay finds the workflow already cancelled.
            if !state.status.is_terminal() {
                state.status = WorkflowStatus::Cancelled;
                if state.error_message.is_none() {
                    state.error_message =
                        Some(match event.payload.get("reason").and_then(|v| v.as_str()) {
                            Some(reason) if !reason.trim().is_empty() => {
                                format!("Workflow cancelled: {reason}")
                            }
                            _ => "Workflow cancelled".to_string(),
                        });
                }
            }
        }
        WorkflowEventType::WorkflowFailed => {
            // A cancelled workflow stays cancelled: a failure from outside
            // (its timeout) that was already on its way when the
            // cancel was processed does not turn it into a failed one
            if state.status == WorkflowStatus::Cancelled {
                return Ok(());
            }
            state.status = WorkflowStatus::Failed;
            // Persist the workflow-level reason so dead-letters are
            // self-explaining even when no activity ever ran (e.g. timeout
            // with nothing claimed). First reason wins; replays don't
            // overwrite it.
            if state.error_message.is_none() {
                state.error_message = event
                    .payload
                    .get("reason")
                    .or_else(|| event.payload.get("error_message"))
                    .or_else(|| event.payload.get("error"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
            }
        }
        WorkflowEventType::WorkflowUpdated => {
            // WorkflowUpdated doesn't modify state directly
            // State is updated by individual activity events
        }
        WorkflowEventType::ActivityWaiting => {
            let activity_key = event
                .activity_key
                .as_ref()
                .ok_or(OrchestratorError::MissingActivityKey)?;

            if let Some(activity) = state.activities.get_mut(activity_key) {
                // Only forward transitions — a replayed event (at-least-once
                // delivery) must not drag an activity that already ran back
                // to Waiting.
                if matches!(
                    activity.status,
                    WorkflowActivityStatus::NotScheduled | WorkflowActivityStatus::Pending
                ) {
                    activity.status = WorkflowActivityStatus::Waiting;
                    activity.started_at = Some(Utc::now());
                } else {
                    tracing::debug!(
                        activity_key = %activity_key,
                        status = ?activity.status,
                        "Ignoring duplicate ActivityWaiting event"
                    );
                }
            }
        }
        WorkflowEventType::ActivitySignaled => {
            let activity_key = event
                .activity_key
                .as_ref()
                .ok_or(OrchestratorError::MissingActivityKey)?;

            if let Some(activity) = state.activities.get_mut(activity_key) {
                // Only a signal for the open wait counts: a duplicate or replayed
                // event (crash recovery) must not revert an activity that has
                // moved past the wait, or end a later loop round's wait.
                if activity.ends_wait(event.iteration) {
                    let on_timeout = event.payload.get("on_timeout").and_then(|v| v.as_str());
                    if on_timeout == Some("skip") {
                        activity.status = WorkflowActivityStatus::Skipped;
                    } else {
                        activity.signal_data = event.payload.get("signal_data").cloned();
                        activity.status = WorkflowActivityStatus::NotScheduled;
                    }
                } else {
                    tracing::debug!(
                        activity_key = %activity_key,
                        status = ?activity.status,
                        "Ignoring duplicate ActivitySignaled event, activity is no longer waiting"
                    );
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_increment_iteration() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::NotScheduled,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::from(5),
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: Some(HashMap::new()),
            signal_data: None,
            completion_seq: 0,
        };

        assert_eq!(state.iteration, 0);
        assert_eq!(state.accumulated_cost_usd, Decimal::from(5));

        state.increment_iteration();

        assert_eq!(state.iteration, 1);
        // Cost should NOT be reset
        assert_eq!(state.accumulated_cost_usd, Decimal::from(5));
    }

    #[test]
    fn test_archive_iteration_outputs() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::NotScheduled,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: Some(HashMap::new()),
            signal_data: None,
            completion_seq: 0,
        };

        // Archive first iteration
        state.archive_iteration_outputs(vec![
            ActivityOutput::value("result".to_string(), json!("value1")),
            ActivityOutput::value("score".to_string(), json!(10)),
        ]);

        // Archive second iteration
        state.archive_iteration_outputs(vec![
            ActivityOutput::value("result".to_string(), json!("value2")),
            ActivityOutput::value("score".to_string(), json!(20)),
        ]);

        // Check that outputs are grouped by name as arrays
        let history = state.iteration_outputs.as_ref().unwrap();
        assert_eq!(
            history.get("result").unwrap(),
            &vec![json!("value1"), json!("value2")]
        );
        assert_eq!(history.get("score").unwrap(), &vec![json!(10), json!(20)]);
    }

    #[test]
    fn test_archive_records_the_round_of_each_output() {
        // State saved before rounds were recorded, two rounds in
        let mut state: ActivityState = serde_json::from_value(json!({
            "key": "test",
            "status": "completed",
            "outputs": null,
            "error": null,
            "started_at": null,
            "completed_at": null,
            "iteration": 2,
            "iteration_outputs": {"result": ["a", "b"]}
        }))
        .unwrap();
        let value = |name: &str, v: &str| ActivityOutput::value(name.to_string(), json!(v));

        state.archive_iteration_outputs(vec![value("error", "oops")]);
        state.increment_iteration();
        state.archive_iteration_outputs(vec![value("result", "d")]);

        let rounds = state.iteration_output_rounds.unwrap();
        assert_eq!(rounds["result"], vec![0, 1, 3]);
        assert_eq!(rounds["error"], vec![2]);
    }

    #[test]
    fn test_get_latest_output_value() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::NotScheduled,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: Some(HashMap::new()),
            signal_data: None,
            completion_seq: 0,
        };

        state.archive_iteration_outputs(vec![ActivityOutput::value(
            "result".to_string(),
            json!("value1"),
        )]);
        state.archive_iteration_outputs(vec![ActivityOutput::value(
            "result".to_string(),
            json!("value2"),
        )]);

        let latest = state.get_latest_output_value("result");
        assert_eq!(latest, Some(&json!("value2")));
    }

    #[test]
    fn test_get_output_values() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::NotScheduled,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: Some(HashMap::new()),
            signal_data: None,
            completion_seq: 0,
        };

        state.archive_iteration_outputs(vec![ActivityOutput::value(
            "result".to_string(),
            json!("value1"),
        )]);
        state.archive_iteration_outputs(vec![ActivityOutput::value(
            "result".to_string(),
            json!("value2"),
        )]);

        let all_values = state.get_output_values("result");
        assert_eq!(all_values, Some(&vec![json!("value1"), json!("value2")]));
    }

    #[test]
    fn test_non_iteration_scoped_state() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::NotScheduled,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: None, // Not iteration-scoped
            signal_data: None,
            completion_seq: 0,
        };

        // Archive should do nothing for non-iteration-scoped activities
        state.archive_iteration_outputs(vec![ActivityOutput::value(
            "result".to_string(),
            json!("value1"),
        )]);

        assert!(state.iteration_outputs.is_none());
        assert_eq!(state.get_latest_output_value("result"), None);
        assert_eq!(state.get_output_values("result"), None);
    }

    #[test]
    fn test_default_attempt_value() {
        // Test that serde default gives us 1
        assert_eq!(default_attempt(), 1);
    }

    #[test]
    fn test_apply_event_activity_waiting() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::NotScheduled,
                    outputs: None,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivityWaiting,
            activity_key: Some("step1".to_string()),
            payload: json!({}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::Waiting);
        assert!(activity.started_at.is_some());
    }

    #[test]
    fn test_apply_event_activity_signaled_with_data() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::Waiting,
                    outputs: None,
                    error: None,
                    started_at: Some(chrono::Utc::now()),
                    completed_at: None,
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivitySignaled,
            activity_key: Some("step1".to_string()),
            payload: json!({"signal_data": {"approved": true}}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::NotScheduled);
        assert_eq!(activity.signal_data, Some(json!({"approved": true})));
    }

    #[test]
    fn test_apply_event_activity_signaled_skip() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::Waiting,
                    outputs: None,
                    error: None,
                    started_at: Some(chrono::Utc::now()),
                    completed_at: None,
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivitySignaled,
            activity_key: Some("step1".to_string()),
            payload: json!({"on_timeout": "skip"}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::Skipped);
    }

    #[test]
    fn test_apply_event_activity_signaled_duplicate_ignored() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::Completed,
                    outputs: None,
                    error: None,
                    started_at: Some(chrono::Utc::now()),
                    completed_at: Some(chrono::Utc::now()),
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivitySignaled,
            activity_key: Some("step1".to_string()),
            payload: json!({"signal_data": {"late": true}}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        // Should remain Completed, not affected by duplicate signal
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::Completed);
        assert!(activity.signal_data.is_none());
    }

    #[test]
    fn test_apply_event_activity_failed_duplicate_ignored() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::Completed,
                    outputs: None,
                    error: None,
                    started_at: Some(chrono::Utc::now()),
                    completed_at: Some(chrono::Utc::now()),
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivityFailed,
            activity_key: Some("step1".to_string()),
            payload: json!({"error": "duplicate failure"}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        // Should remain Completed - duplicate failure ignored
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::Completed);
    }

    #[test]
    fn test_apply_event_activity_completed_with_f64_cost() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::Running,
                    outputs: None,
                    error: None,
                    started_at: Some(chrono::Utc::now()),
                    completed_at: None,
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivityCompleted,
            activity_key: Some("step1".to_string()),
            payload: json!({
                "outputs": {"response": "hello"},
                "cost_usd": 0.015  // f64, not string
            }),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::Completed);
        assert!(activity.accumulated_cost_usd > Decimal::ZERO);
        assert!(activity.completed_at.is_some());
    }

    #[test]
    fn test_apply_event_activity_completed_with_string_cost() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::Running,
                    outputs: None,
                    error: None,
                    started_at: Some(chrono::Utc::now()),
                    completed_at: None,
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivityCompleted,
            activity_key: Some("step1".to_string()),
            payload: json!({
                "outputs": {"data": [1, 2, 3]},
                "cost_usd": "0.025"
            }),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.accumulated_cost_usd, Decimal::new(25, 3));
    }

    #[test]
    fn test_apply_event_activity_completed_with_outputs() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::Running,
                    outputs: None,
                    error: None,
                    started_at: Some(chrono::Utc::now()),
                    completed_at: None,
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivityCompleted,
            activity_key: Some("step1".to_string()),
            payload: json!({
                "outputs": {"response": "hello", "count": 42}
            }),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::Completed);
        assert!(activity.outputs.is_some());
        let outputs = activity.outputs.as_ref().unwrap();
        assert_eq!(outputs.len(), 2);
    }

    #[test]
    fn test_apply_event_workflow_completed() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::new(),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::WorkflowCompleted,
            activity_key: None,
            payload: json!({}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        assert_eq!(state.status, WorkflowStatus::Completed);
    }

    #[test]
    fn test_apply_event_workflow_failed() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::new(),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::WorkflowFailed,
            activity_key: None,
            payload: json!({}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        assert_eq!(state.status, WorkflowStatus::Failed);
    }

    #[test]
    fn test_apply_event_workflow_updated() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::new(),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::WorkflowUpdated,
            activity_key: None,
            payload: json!({}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        // WorkflowUpdated doesn't change state directly
        assert_eq!(state.status, WorkflowStatus::Running);
    }

    #[test]
    fn test_apply_event_workflow_created_with_state_data() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::new(),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::WorkflowCreated,
            activity_key: None,
            payload: json!({"state_data": {"key": "value"}}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        assert_eq!(state.state_data, json!({"key": "value"}));
    }

    #[test]
    fn test_apply_event_activity_scheduled() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([(
                "step1".to_string(),
                ActivityState {
                    key: "step1".to_string(),
                    status: WorkflowActivityStatus::NotScheduled,
                    outputs: None,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    attempt: 1,
                    last_error: None,
                    accumulated_cost_usd: Decimal::ZERO,
                    iteration: 0,
                    iteration_output_rounds: None,
                    iteration_outputs: None,
                    signal_data: None,
                    completion_seq: 0,
                },
            )]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivityScheduled,
            activity_key: Some("step1".to_string()),
            payload: json!({}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &event).unwrap();
        let activity = state.activities.get("step1").unwrap();
        assert_eq!(activity.status, WorkflowActivityStatus::Pending);
        assert!(activity.started_at.is_some());
    }

    #[test]
    fn test_apply_event_missing_activity_key() {
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::new(),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };

        let event = WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: state.workflow_id,
            event_type: WorkflowEventType::ActivityScheduled,
            activity_key: None, // Missing!
            payload: json!({}),
            timestamp: Utc::now(),
            iteration: None,
        };

        let result = apply_event_to_state(&mut state, &event);
        assert!(result.is_err());
    }

    #[test]
    fn test_activity_state_set_error() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::Running,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: None,
            signal_data: None,
            completion_seq: 0,
        };

        state.set_error("something went wrong".to_string());
        assert_eq!(state.error, Some("something went wrong".to_string()));
        assert_eq!(state.last_error, Some("something went wrong".to_string()));
    }

    #[test]
    fn test_activity_state_add_cost() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::Running,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: None,
            signal_data: None,
            completion_seq: 0,
        };

        state.add_cost(Decimal::new(15, 3)); // 0.015
        assert_eq!(state.accumulated_cost_usd, Decimal::new(15, 3));

        state.add_cost(Decimal::new(10, 3)); // 0.010
        assert_eq!(state.accumulated_cost_usd, Decimal::new(25, 3));
    }

    #[test]
    fn test_activity_state_increment_attempt() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::Running,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: None,
            signal_data: None,
            completion_seq: 0,
        };

        state.increment_attempt();
        assert_eq!(state.attempt, 2);
        state.increment_attempt();
        assert_eq!(state.attempt, 3);
    }

    #[test]
    fn test_workflow_activity_status_serde() {
        let status = WorkflowActivityStatus::Waiting;
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, "\"waiting\"");

        let deserialized: WorkflowActivityStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, WorkflowActivityStatus::Waiting);
    }

    #[test]
    fn test_activity_state_serde_default_attempt() {
        // Test that deserializing an ActivityState without an attempt field gives default of 1
        let json = json!({
            "key": "test",
            "status": "running",
            "outputs": null,
            "error": null,
            "started_at": null,
            "completed_at": null,
            "accumulated_cost_usd": "0",
            "iteration": 0
        });

        let state: ActivityState = serde_json::from_value(json).unwrap();
        assert_eq!(state.attempt, 1); // default_attempt()
    }

    #[test]
    fn test_iteration_counter_without_scoping() {
        let mut state = ActivityState {
            key: "test".to_string(),
            status: WorkflowActivityStatus::NotScheduled,
            outputs: None,
            error: None,
            started_at: None,
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: None, // Not iteration-scoped
            signal_data: None,
            completion_seq: 0,
        };

        // Iteration counter should still work even without iteration_outputs
        state.increment_iteration();
        assert_eq!(state.iteration, 1);

        state.increment_iteration();
        assert_eq!(state.iteration, 2);
    }

    /// #18: every completion gets the next workflow-wide sequence number, so a
    /// loop member can tell a dependency's new completion from an old one
    #[test]
    fn test_completions_get_increasing_sequence_numbers() {
        let running = |key: &str| ActivityState {
            key: key.to_string(),
            status: WorkflowActivityStatus::Running,
            outputs: None,
            error: None,
            started_at: Some(Utc::now()),
            completed_at: None,
            attempt: 1,
            last_error: None,
            accumulated_cost_usd: Decimal::ZERO,
            iteration: 0,
            iteration_output_rounds: None,
            iteration_outputs: None,
            signal_data: None,
            completion_seq: 0,
        };
        let mut state = WorkflowState {
            workflow_id: Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: WorkflowStatus::Running,
            activities: HashMap::from([
                ("head".to_string(), running("head")),
                ("tail".to_string(), running("tail")),
            ]),
            state_data: json!({}),
            input: json!({}),
            error_message: None,
        };
        let completed = |key: &str| WorkflowEvent {
            id: Uuid::now_v7(),
            position: 0,
            tx: 0,
            workflow_id: Uuid::nil(),
            event_type: WorkflowEventType::ActivityCompleted,
            activity_key: Some(key.to_string()),
            payload: json!({"outputs": {}}),
            timestamp: Utc::now(),
            iteration: None,
        };

        apply_event_to_state(&mut state, &completed("head")).unwrap();
        apply_event_to_state(&mut state, &completed("tail")).unwrap();
        state.activities.get_mut("head").unwrap().status = WorkflowActivityStatus::Running;
        apply_event_to_state(&mut state, &completed("head")).unwrap();

        assert_eq!(state.activities["head"].completion_seq, 3);
        assert_eq!(state.activities["tail"].completion_seq, 2);
    }

    /// State without `completion_seq` loads, with 0
    #[test]
    fn test_activity_state_without_completion_seq_deserializes() {
        let json = json!({
            "key": "a", "status": "completed", "outputs": null, "error": null,
            "started_at": null, "completed_at": null, "attempt": 1, "last_error": null,
            "accumulated_cost_usd": "0", "iteration": 2, "iteration_outputs": null,
            "signal_data": null
        });
        let state: ActivityState = serde_json::from_value(json).unwrap();
        assert_eq!(state.completion_seq, 0);
        assert_eq!(state.iteration, 2);
    }
}
