use super::{OrchestratorError, Result, WorkflowActivityStatus, WorkflowState};
use crate::workflow::template::{TemplateContext, resolve_template_value, template_reads};
use crate::workflow::{ActivityDefinition, ActivityRelationship, WorkflowDefinition};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Default maximum iterations if not specified
/// Provides safety bound for Pattern 2 (conditional-only) loops
const DEFAULT_MAX_ITERATIONS: u32 = 100;

/// Find activities that are ready to be scheduled
/// An activity is ready when:
/// - Status is NotScheduled (not already in queue) OR
/// - Status is Completed and should loop back
/// - All activities in `depends_on` list are Completed
/// - All conditions on `depends_on` relationships are satisfied
/// - For a completed loop member: nothing upstream of it in the same loop is
///   still able to run this round (see [`is_upstream_of_round_unsettled`])
/// - For an activity after a loop (it depends on a step of a loop it isn't
///   part of): that loop has ended (see [`waits_for_a_running_loop`])
pub fn find_ready_activities<'a>(
    definition: &'a WorkflowDefinition,
    state: &WorkflowState,
) -> Result<Vec<&'a ActivityDefinition>> {
    let mut ready = Vec::new();

    for activity in &definition.activities {
        // Check if activity is ready (handles both first execution and loop-back)
        if is_activity_ready(activity, definition, state)? {
            ready.push(activity);
        }
    }

    hold_back_unsettled_loop_members(definition, state, &mut ready);
    hold_back_steps_after_running_loops(definition, state, &mut ready);
    Ok(ready)
}

/// A completed loop member waits for the rest of its round upstream (#28):
/// drop it from `ready` while something upstream of it in the same loop can
/// still run this round (see [`is_upstream_of_round_unsettled`]). The graph is
/// only built while such a member is otherwise ready to run again, not on
/// every evaluation. Used by both readiness functions, so the orchestrator's
/// path ([`find_ready_or_unresolvable_activities`]) applies it too.
fn hold_back_unsettled_loop_members<'a>(
    definition: &'a WorkflowDefinition,
    state: &WorkflowState,
    ready: &mut Vec<&'a ActivityDefinition>,
) {
    if ready
        .iter()
        .any(|a| a.is_loop_activity && is_completed(state, &a.key))
    {
        let graph = DependencyGraph::new(definition);
        let ready_keys: HashSet<&str> = ready.iter().map(|a| a.key.as_str()).collect();
        ready.retain(|a| !is_upstream_of_round_unsettled(a, &graph, state, &ready_keys));
    }
}

/// An activity after a loop waits for the loop to end (#40): drop it from
/// `ready` while the loop it depends on can still go another round (see
/// [`waits_for_a_running_loop`]). The graph is only built while such an
/// activity is otherwise ready. Used by both readiness functions, after
/// [`hold_back_unsettled_loop_members`], so `ready` holds the loop steps that
/// are actually scheduled in this pass.
fn hold_back_steps_after_running_loops<'a>(
    definition: &'a WorkflowDefinition,
    state: &WorkflowState,
    ready: &mut Vec<&'a ActivityDefinition>,
) {
    let depends_on_a_loop = |activity: &ActivityDefinition| {
        is_never_scheduled(state, &activity.key)
            && get_dependencies(activity)
                .iter()
                .any(|dep| !dep.is_back_edge && is_loop_member(definition, &dep.activity_key))
    };
    if ready.iter().any(|a| depends_on_a_loop(a)) {
        let graph = DependencyGraph::new(definition);
        let ready_keys: HashSet<&str> = ready.iter().map(|a| a.key.as_str()).collect();
        ready.retain(|a| !waits_for_a_running_loop(a, definition, &graph, state, &ready_keys));
    }
}

/// Whether an activity after a loop, otherwise ready, must wait because the
/// loop it depends on is still running (#40).
///
/// An activity after a loop depends on a step of a loop it isn't part of: a
/// loop's exit step, a step that takes the loop's result, or the head of a
/// later loop. That loop step completes once per round, and every completion
/// but the last is followed by another round. Run after an earlier round,
/// the activity would take that round's output, and since it runs once (or,
/// as the head of a later loop, starts its own loop once) it would never see
/// the rounds after it. So it waits until the loop has ended, and then runs
/// (or is skipped) on the loop's last round, conditions or not. The skip side
/// already waited for this (#27, #38); this is the run side.
///
/// The loop is still running while any of its steps is in flight (`Pending`,
/// `Running`, `Waiting`) or is being scheduled in this pass (`ready_keys`).
/// Its steps are the dependency and every activity on a cycle with it.
/// Activities of other loops, and steps of the same loop the activity is
/// itself part of, never hold it back.
///
/// Only an activity that has never been scheduled waits, like on the skip
/// side: it is decided once. A later loop's head that has started its own
/// loop (it can only have done so once the earlier loop ended) follows its
/// back-edge from then on.
///
/// Cannot hang a workflow: the activity is held back only by a loop step that
/// is in flight (its completion or failure is a later event, which evaluates
/// the activity again) or that is scheduled in this same pass.
fn waits_for_a_running_loop(
    activity: &ActivityDefinition,
    definition: &WorkflowDefinition,
    graph: &DependencyGraph<'_>,
    state: &WorkflowState,
    ready_keys: &HashSet<&str>,
) -> bool {
    if !is_never_scheduled(state, &activity.key) {
        return false;
    }
    for dep in get_dependencies(activity) {
        let dep_key = dep.activity_key.as_str();
        if dep.is_back_edge
            || !is_loop_member(definition, dep_key)
            || (activity.is_loop_activity && in_same_loop(graph, &activity.key, dep_key))
        {
            continue;
        }
        let downstream_of_dep = reach_from(graph, dep_key);
        let running = definition.activities.iter().find(|member| {
            let key = member.key.as_str();
            member.is_loop_activity
                && (key == dep_key
                    || (downstream_of_dep.contains(key) && in_same_loop(graph, key, dep_key)))
                && (ready_keys.contains(key)
                    || state.activities.get(key).is_some_and(|s| {
                        matches!(
                            s.status,
                            WorkflowActivityStatus::Pending
                                | WorkflowActivityStatus::Running
                                | WorkflowActivityStatus::Waiting
                        )
                    }))
        });
        if let Some(running) = running {
            tracing::trace!(
                "Activity {} not ready: {} of the loop it depends on (through {}) can still run",
                activity.key,
                running.key,
                dep_key
            );
            return true;
        }
    }
    false
}

/// Activities ready to schedule, and activities whose conditions could not
/// be evaluated (with the error)
pub type ReadyOrUnresolvable<'a> = (
    Vec<&'a ActivityDefinition>,
    Vec<(&'a ActivityDefinition, String)>,
);

/// Like [`find_ready_activities`], but an activity whose dependency
/// conditions cannot be evaluated (a template error, such as a reference to
/// an undefined value) is returned separately with the error, instead of
/// failing the whole evaluation (#19). The orchestrator fails that activity;
/// a deterministic template error must not fail the event being processed.
pub fn find_ready_or_unresolvable_activities<'a>(
    definition: &'a WorkflowDefinition,
    state: &WorkflowState,
) -> Result<ReadyOrUnresolvable<'a>> {
    let mut ready = Vec::new();
    let mut unresolvable = Vec::new();
    for activity in &definition.activities {
        match is_activity_ready(activity, definition, state) {
            Ok(true) => ready.push(activity),
            Ok(false) => {}
            Err(OrchestratorError::TemplateFailed(error)) => unresolvable.push((activity, error)),
            Err(other) => return Err(other),
        }
    }
    hold_back_unsettled_loop_members(definition, state, &mut ready);
    hold_back_steps_after_running_loops(definition, state, &mut ready);
    Ok((ready, unresolvable))
}

/// Whether `key` has never been scheduled (`NotScheduled`, or no state yet)
fn is_never_scheduled(state: &WorkflowState, key: &str) -> bool {
    state
        .activities
        .get(key)
        .is_none_or(|s| s.status == WorkflowActivityStatus::NotScheduled)
}

fn is_completed(state: &WorkflowState, key: &str) -> bool {
    state
        .activities
        .get(key)
        .is_some_and(|s| s.status == WorkflowActivityStatus::Completed)
}

/// The definition's dependency graph, for the traversals loop rounds need
struct DependencyGraph<'a> {
    /// Activity → its forward (non-back-edge) dependencies
    forward_deps: HashMap<&'a str, Vec<&'a str>>,
    /// Activity → activities that depend on it through a forward dependency
    forward_dependents: HashMap<&'a str, Vec<&'a str>>,
    /// Activity → activities that depend on it through any dependency,
    /// back-edges included
    all_dependents: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> DependencyGraph<'a> {
    fn new(definition: &'a WorkflowDefinition) -> Self {
        let mut graph = DependencyGraph {
            forward_deps: HashMap::new(),
            forward_dependents: HashMap::new(),
            all_dependents: HashMap::new(),
        };
        for activity in &definition.activities {
            for dep in get_dependencies(activity) {
                let (to, from) = (activity.key.as_str(), dep.activity_key.as_str());
                graph.all_dependents.entry(from).or_default().push(to);
                if !dep.is_back_edge {
                    graph.forward_deps.entry(to).or_default().push(from);
                    graph.forward_dependents.entry(from).or_default().push(to);
                }
            }
        }
        graph
    }

    /// Every key reachable from `start` along `edges`, `start` excluded
    fn reach(edges: &HashMap<&'a str, Vec<&'a str>>, start: &'a str) -> HashSet<&'a str> {
        let mut seen = HashSet::new();
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            for &next in edges.get(node).into_iter().flatten() {
                if next != start && seen.insert(next) {
                    stack.push(next);
                }
            }
        }
        seen
    }
}

/// Whether a completed loop member, otherwise ready to run again, must wait
/// because its round is still unfolding upstream (#28).
///
/// [`has_new_input`] lets a member run when *any* dependency is new. For a
/// join of parallel branches of different lengths that is too early: the
/// short branch finishes, and the join would run on the long branch's output
/// from the previous round, then again. Requiring *every* input to be new is
/// wrong too: a branch whose condition is false this round stays `Completed`
/// from an earlier one and never becomes new, so the join would wait forever.
///
/// The rule tells "not finished this round yet" from "won't run this round"
/// by what can still happen upstream, not by what has happened. The member
/// waits while any **upstream activity of the same loop** is in flight
/// (`Pending`, `Running`, `Waiting`) or is itself ready to be scheduled now
/// (`ready_keys`): either can still deliver new input to it this round. A
/// branch whose condition is false is neither, so it never blocks.
///
/// - **Upstream:** reachable backwards through forward (non-back-edge)
///   dependencies, and not also downstream through them. The second part
///   only matters if a definition's back-edge marking left a forward cycle;
///   it keeps "is upstream of" a strict order, so two activities can never
///   wait on each other.
/// - **Same loop:** reachable from the member going forward through any
///   dependency, back-edges included (on a cycle with it). Activities of an
///   earlier, separate loop and activities outside every loop never block.
///
/// Cannot hang a workflow: a member is held back only by an activity that is
/// in flight (its completion or failure is a later event, which evaluates the
/// member again) or that is ready now. A ready blocker is either scheduled in
/// this same pass, or held back itself by one further upstream in the same
/// loop; "upstream" is a strict order on a finite set, so the chain ends at
/// an activity that is in flight or being scheduled now.
fn is_upstream_of_round_unsettled(
    activity: &ActivityDefinition,
    graph: &DependencyGraph<'_>,
    state: &WorkflowState,
    ready_keys: &HashSet<&str>,
) -> bool {
    if !activity.is_loop_activity || !is_completed(state, &activity.key) {
        return false;
    }
    let key = activity.key.as_str();
    let upstream = DependencyGraph::reach(&graph.forward_deps, key);
    if upstream.is_empty() {
        return false;
    }
    let downstream = DependencyGraph::reach(&graph.forward_dependents, key);
    let same_loop = DependencyGraph::reach(&graph.all_dependents, key);

    let blocker = upstream
        .iter()
        .filter(|k| same_loop.contains(*k) && !downstream.contains(*k))
        .find(|k| {
            ready_keys.contains(**k)
                || state.activities.get(**k).is_some_and(|s| {
                    matches!(
                        s.status,
                        WorkflowActivityStatus::Pending
                            | WorkflowActivityStatus::Running
                            | WorkflowActivityStatus::Waiting
                    )
                })
        });
    if let Some(blocker) = blocker {
        tracing::trace!(
            "Activity {} not ready: {} upstream in the same loop can still run this round",
            key,
            blocker
        );
        return true;
    }
    false
}

/// Check if an activity is ready to be scheduled.
///
/// # Methodology
///
/// This function determines readiness through a **multi-phase evaluation process**:
///
/// ## Phase 1: Status Gate Check
/// Determines if the activity can be scheduled based on its current status:
/// - `NotScheduled` → Proceed to dependency evaluation (first execution)
/// - `Completed` → Check if should loop back (re-execution), otherwise reject
/// - `Running` | `Pending` → **Reject** (already in progress)
/// - `Failed` | `Skipped` → **Reject** (terminal states)
///
/// ## Phase 2: Loop Back Eligibility
/// For `Completed` activities marked with `is_loop_activity = true`:
/// - If iteration limit exceeded → **Reject**
/// - If no dependency completed since this activity last did (no new input,
///   see [`has_new_input`]; a self back-edge counts) → **Reject** (#18)
/// - If back-edge conditions will be checked → Proceed to Phase 3
/// - Otherwise → **Reject** (loop is done)
///
/// ## Phase 3: Iteration Limit Enforcement
/// For all loop activities (regardless of status):
/// - Check `activity.iteration >= iteration_limit`
/// - Uses activity-level, settings-level, or `DEFAULT_MAX_ITERATIONS` (100)
/// - If exceeded → **Reject**
///
/// ## Phase 4: Dependency Evaluation
/// Evaluates all dependencies using **AND semantics** (all applicable dependencies must be satisfied):
///
/// ### 4a. Root Activities (No Dependencies)
/// - No `depends_on` relationships → **Accept** (always ready)
/// - An activity that has never been scheduled leaves its back-edges out
///   ([`deciding_dependencies`], #38), so a loop with no dependency outside it
///   is a root activity on its first round
///
/// ### 4b. Every Forward Dependency Terminal
/// - Any forward dependency not `Completed`, `Failed` or `Skipped` →
///   **Reject** (waiting for it), before any condition is evaluated. A
///   condition may read any dependency's result, so the order dependencies
///   complete in must not decide whether it can be evaluated.
///
/// ### 4c. For Each Dependency:
///
/// #### Back-Edge Dependencies (`is_back_edge = true`):
/// Loop back-edges that create iterative execution:
/// - **First round** (never scheduled): left out; the other dependencies
///   decide whether the loop is entered or skipped (#38)
/// - **Iteration 1+**: Evaluate loop conditions:
///   - If conditions exist → All must evaluate to `true`
///   - Dependency must be `Completed`
///   - If conditions fail → **Reject** (exit loop)
/// - Mark as applicable dependency (participates in AND gate)
///
/// #### Forward Dependencies (`is_back_edge = false`):
/// Standard sequential dependencies (all terminal, see 4b):
/// - **Implicit `completed`** (if conditions specified, #78): a dependency
///   whose prerequisite failed or was skipped is not applicable, and its
///   conditions are not evaluated, unless one of them reads the
///   prerequisite's status (`{{ prereq.status == 'failed' }}`, see
///   [`conditions_read_status`])
/// - **Condition Evaluation** (if conditions specified):
///   - Build template context with all activity outputs
///   - Evaluate each condition expression via MiniJinja
///   - **All conditions must be true** → Mark applicable, continue
///   - **Any condition false** → Skip this dependency (not applicable)
/// - **No Conditions** (unconditional dependency):
///   - Mark as applicable
///   - Dependency must be `Completed` (not just `Failed`)
///   - If `Failed` → **Reject**
///
/// ### 4d. Applicable Dependency Check
/// After evaluating all dependencies:
/// - If activity has dependencies but **none are applicable** (all conditions false) → **Reject**
/// - This prevents orphaned activities from running when all paths are conditional
///
/// ## Phase 5: Final Decision
/// If all phases pass:
/// - All applicable dependencies are satisfied (AND semantics)
/// - No iteration limit exceeded
/// - Status allows scheduling
/// - → **Accept** (activity is ready)
///
/// # Loop Behavior
///
/// **First Execution** (iteration 0):
/// - Back-edge dependencies left out: they point at a loop step that hasn't
///   run yet (#38)
/// - Root activity, or the forward dependencies applicable → Schedule
/// - No forward dependency applicable → not ready; skipped once they are all
///   terminal (see [`find_skipped_activities`])
///
/// **Subsequent Iterations** (iteration 1+):
/// - Check iteration limit
/// - Evaluate back-edge conditions
/// - If conditions pass → Loop back (re-schedule)
/// - If conditions fail or limit exceeded → Exit loop (don't schedule)
///
/// # Conditional Dependencies
///
/// **Condition Semantics**:
/// - Empty condition list → Dependency always applicable
/// - Non-empty conditions → **ALL** must evaluate to `true` (AND)
/// - Failed conditions → Dependency not applicable (doesn't block activity)
/// - Prerequisite failed or skipped → Dependency not applicable, unless a
///   condition reads the prerequisite's status (#78)
///
/// **Example**:
/// ```yaml
/// depends_on:
///   - activity_key: process_success
///     conditions: ["{{validate.passed == true}}"]  # Only if validation passed
///   - activity_key: process_failed
///     conditions: ["{{validate.passed == false}}"] # Only if validation failed
/// ```
/// If `validate.passed == true`: Only `process_success` is applicable
///
/// # Performance
///
/// - **Loop detection**: O(1) via precomputed `is_loop_activity` flag
/// - **Back-edge detection**: O(1) via precomputed `is_back_edge` flag
/// - **Dependency check**: O(D) where D = number of dependencies
/// - **Condition evaluation**: O(C) per dependency where C = number of conditions
///
/// Total: **O(D × C)** - Linear in dependency count, no graph traversal
fn is_activity_ready(
    activity: &ActivityDefinition,
    definition: &WorkflowDefinition,
    state: &WorkflowState,
) -> Result<bool> {
    let activity_state = state.activities.get(&activity.key);

    // Check current status
    if let Some(current) = activity_state {
        match current.status {
            WorkflowActivityStatus::Completed => {
                // Check if this is a loop that should continue
                if !should_loop_back(activity, current, definition, activity_state)? {
                    return Ok(false); // Already completed, don't re-execute
                }
                // Run again only on new input: a dependency that is still
                // Completed from an earlier round must not re-trigger it
                if !has_new_input(activity, current, state) {
                    tracing::trace!(
                        "Activity {} not ready: no dependency completed since it last ran",
                        activity.key
                    );
                    return Ok(false);
                }
                // Fall through to check loop conditions and iteration limits
            }
            WorkflowActivityStatus::Running
            | WorkflowActivityStatus::Pending
            | WorkflowActivityStatus::Waiting => {
                return Ok(false); // Already scheduled/running/waiting
            }
            WorkflowActivityStatus::Failed | WorkflowActivityStatus::Skipped => {
                return Ok(false); // Terminal states
            }
            WorkflowActivityStatus::NotScheduled => {
                // Continue to dependency check
            }
        }
    }

    // Check iteration limit (for loop activities)
    if let Some(activity_state) = activity_state
        && is_max_iterations_exceeded(activity, activity_state)?
    {
        tracing::debug!(
            "Activity {} not ready: max iterations exceeded (iteration={})",
            activity.key,
            activity_state.iteration
        );
        return Ok(false);
    }

    // The dependencies that decide: a loop step entering its loop for the
    // first time leaves its back-edges out (#38)
    let dependencies = deciding_dependencies(activity, activity_state);

    // If no dependencies, it's a root activity (always ready initially), or a
    // loop that starts with the workflow
    if dependencies.is_empty() {
        tracing::trace!(
            "Activity {} is a root activity (no dependencies)",
            activity.key
        );
        return Ok(true);
    }

    tracing::trace!(
        "Checking {} dependencies for activity {}: [{}]",
        dependencies.len(),
        activity.key,
        dependencies
            .iter()
            .map(|rel| rel.activity_key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    // Every forward dependency must be terminal (Completed, Failed or
    // Skipped) before any condition is evaluated: a condition may read
    // another dependency's result, which a dependency still running doesn't
    // have yet
    for dep_rel in dependencies.iter().filter(|dep| !dep.is_back_edge) {
        let dependency_state = state
            .activities
            .get(&dep_rel.activity_key)
            .ok_or_else(|| OrchestratorError::ActivityNotFound(dep_rel.activity_key.clone()))?;
        if !matches!(
            dependency_state.status,
            WorkflowActivityStatus::Completed
                | WorkflowActivityStatus::Failed
                | WorkflowActivityStatus::Skipped
        ) {
            tracing::trace!(
                "Activity {} not ready: dependency {} is in state {:?}",
                activity.key,
                dep_rel.activity_key,
                dependency_state.status
            );
            return Ok(false);
        }
    }

    // Check all dependencies are satisfied (ALL must be satisfied - AND semantics)
    // Track if we found at least one dependency that needs to be satisfied
    let mut found_applicable_dependency = false;

    for dep_rel in &dependencies {
        let dependency_state = state
            .activities
            .get(&dep_rel.activity_key)
            .ok_or_else(|| OrchestratorError::ActivityNotFound(dep_rel.activity_key.clone()))?;

        // Check if this is a back-edge (loop) - uses precomputed metadata
        if dep_rel.is_back_edge {
            tracing::trace!(
                "Activity {} has back-edge dependency on {}",
                activity.key,
                dep_rel.activity_key
            );

            // For back-edges, evaluate loop condition
            if !evaluate_loop_condition(activity, dep_rel, dependency_state, state)? {
                tracing::trace!(
                    "Activity {} not ready: back-edge condition not met for {}",
                    activity.key,
                    dep_rel.activity_key
                );
                return Ok(false); // Loop condition not met
            }

            // Back-edge condition satisfied
            found_applicable_dependency = true;
        } else {
            // Standard forward dependency check (terminal, checked above)

            // Check conditions (if any)
            if let Some(condition_list) = &dep_rel.conditions {
                // A conditional dependency also requires its prerequisite to
                // have completed, unless a condition reads the prerequisite's
                // status: that one routes on the outcome itself (#78)
                if dependency_state.status != WorkflowActivityStatus::Completed
                    && !conditions_read_status(condition_list, &dep_rel.activity_key)
                {
                    tracing::trace!(
                        "Activity {} dependency {} not applicable: it is {:?} and no condition reads its status",
                        activity.key,
                        dep_rel.activity_key,
                        dependency_state.status
                    );
                    continue;
                }

                // Build template context for condition evaluation;
                // {{ACTIVITY.*}} is the activity these conditions gate
                let mut context = build_condition_context(state);
                context.set_current_activity(activity);

                // Check if conditions are satisfied
                let mut conditions_satisfied = true;
                for condition in condition_list {
                    if !evaluate_condition(condition, &context)? {
                        conditions_satisfied = false;
                        tracing::trace!(
                            "Activity {} dependency {} skipped: condition '{}' not satisfied",
                            activity.key,
                            dep_rel.activity_key,
                            condition
                        );
                        break;
                    }
                }

                // If conditions are not satisfied, skip this dependency entirely
                if !conditions_satisfied {
                    continue;
                }

                // Conditions are satisfied, so this dependency is applicable
                found_applicable_dependency = true;
            } else {
                // No explicit conditions - this dependency is always applicable
                found_applicable_dependency = true;

                // Dependency activity must be Completed (not just Failed)
                if dependency_state.status != WorkflowActivityStatus::Completed {
                    tracing::trace!(
                        "Activity {} not ready: dependency {} is {:?} (expected Completed)",
                        activity.key,
                        dep_rel.activity_key,
                        dependency_state.status
                    );
                    return Ok(false); // Only run dependent activities on success
                }
            }
        }
    }

    // If activity has dependencies but none were applicable (all conditions false),
    // then this activity should not be scheduled
    if !dependencies.is_empty() && !found_applicable_dependency {
        tracing::trace!(
            "Activity {} not ready: has {} dependencies but none have satisfied conditions",
            activity.key,
            dependencies.len()
        );
        return Ok(false);
    }

    tracing::trace!(
        "Activity {} is ready: all applicable dependencies satisfied",
        activity.key
    );
    Ok(true)
}

/// Check if a completed activity should loop back (re-execute)
fn should_loop_back(
    activity: &ActivityDefinition,
    _activity_state: &super::workflow_state::ActivityState,
    _definition: &WorkflowDefinition,
    state: Option<&super::workflow_state::ActivityState>,
) -> Result<bool> {
    // Only loop if activity is marked as part of a loop (precomputed during validation)
    if !activity.is_loop_activity {
        return Ok(false);
    }

    // If we have a back-edge dependency that's satisfied, we should loop
    // This will be determined in the dependency check
    // For now, return true if it's a loop activity - the actual condition
    // will be evaluated in is_activity_ready

    // Check if activity state exists and is completed
    if let Some(s) = state
        && s.status == WorkflowActivityStatus::Completed
    {
        return Ok(true);
    }

    Ok(false)
}

/// Whether a completed loop activity has new input to run on: at least one of
/// its dependencies completed after it last did (#18).
///
/// A dependency still `Completed` from an earlier round is not new input, so a
/// loop member never runs twice on the same input.
///
/// - A self back-edge (`depends_on` itself) counts as new input: the
///   activity's own completion is what it loops on.
/// - Any dependency that completed after this activity counts, wherever it
///   is. A dependency that completes only once, before the loop starts (an
///   `initialize` step), never counts as new, but doesn't block either; the
///   back-edge or an in-loop dependency does. A step of an earlier loop
///   completes again each round of that loop, so it does count.
/// - `completion_seq == 0` carries no ordering (state saved without it), so
///   it counts as new input rather than stalling the activity.
fn has_new_input(
    activity: &ActivityDefinition,
    activity_state: &super::workflow_state::ActivityState,
    state: &WorkflowState,
) -> bool {
    if activity_state.completion_seq == 0 {
        return true;
    }
    get_dependencies(activity).iter().any(|dep| {
        dep.activity_key == activity.key
            || state.activities.get(&dep.activity_key).is_some_and(|d| {
                d.status == WorkflowActivityStatus::Completed
                    && d.completion_seq > activity_state.completion_seq
            })
    })
}

/// Check if max iterations has been exceeded
fn is_max_iterations_exceeded(
    activity: &ActivityDefinition,
    activity_state: &super::workflow_state::ActivityState,
) -> Result<bool> {
    // Check activity-level iteration_limit
    let iteration_limit = activity
        .iteration_limit
        .or_else(|| {
            // Check settings-level iteration_limit
            activity.settings.as_ref().and_then(|s| s.iteration_limit)
        })
        .unwrap_or(DEFAULT_MAX_ITERATIONS); // Safety bound for conditional-only loops

    Ok(activity_state.iteration >= iteration_limit)
}

/// Evaluate loop exit/continuation condition
fn evaluate_loop_condition(
    activity: &ActivityDefinition,
    dep: &ActivityRelationship,
    dep_state: &super::workflow_state::ActivityState,
    state: &WorkflowState,
) -> Result<bool> {
    // Only an activity that has run gets here: entering its loop for the
    // first time, its back-edges are left out (see `deciding_dependencies`),
    // so its other dependencies decide whether it runs (#38)

    // Check if dependency has completed at least once
    // We need the dependency to have run before we can evaluate conditions that reference its outputs
    if dep_state.status != WorkflowActivityStatus::Completed && dep_state.iteration == 0 {
        // Dependency hasn't run yet in this loop cycle, can't loop back
        tracing::trace!(
            "Back-edge dependency {} not completed yet, can't loop back",
            dep_state.key
        );
        return Ok(false);
    }

    // For subsequent iterations, evaluate loop conditions
    // Loop conditions should evaluate to true to continue looping
    // Exit conditions should evaluate to false to stop looping

    if let Some(conditions) = &dep.conditions {
        // {{ACTIVITY.*}} is the looping activity these conditions gate
        let mut context = build_condition_context(state);
        context.set_current_activity(activity);

        for condition in conditions {
            if !evaluate_condition(condition, &context)? {
                return Ok(false); // Condition not met, don't loop
            }
        }
    }

    // All conditions met: loop back only if the dependency has completed
    Ok(dep_state.status == WorkflowActivityStatus::Completed)
}

/// Whether a conditional dependency routes on its prerequisite's outcome: one
/// of its conditions reads `<prerequisite>.status` (#78). Only the
/// prerequisite's own status counts; a condition that reads another step's
/// status does not.
///
/// Decided from the condition text alone, so it is fixed with the definition.
/// A status the template reaches another way (by subscript, or through a
/// variable it sets) counts as not read, the safe side: the prerequisite must
/// then have completed. Only called for a prerequisite that failed or was
/// skipped.
fn conditions_read_status(conditions: &[String], prerequisite: &str) -> bool {
    let path = format!("{prerequisite}.status");
    conditions
        .iter()
        .any(|condition| template_reads(condition, &path))
}

/// Get list of dependencies (activities this activity depends on)
/// After normalization, only depends_on is populated, so this is a simple extraction
/// Returns references to ActivityRelationship objects that contain is_back_edge metadata
fn get_dependencies(activity: &ActivityDefinition) -> Vec<&ActivityRelationship> {
    // After normalization, only depends_on is populated
    if let Some(depends_on_list) = &activity.depends_on {
        depends_on_list.iter().collect()
    } else {
        Vec::new()
    }
}

/// The dependencies that decide whether `activity` runs or is skipped now.
///
/// A loop step entering its loop for the first time (it has never been
/// scheduled) leaves its back-edges out (#38). A back-edge points at a step of
/// the loop that hasn't run yet, for a self-loop the step itself, so it can
/// neither let the step in nor keep it waiting. The step's other dependencies
/// (those from outside the loop, for the loop's head) decide round 0, like any
/// other step's: a false condition, or an unconditional dependency on a
/// skipped step, skips it, and the skip cascades. A step with nothing but
/// back-edges has no dependency left, so its loop starts with the workflow.
///
/// Once the step has run, its back-edges decide the later rounds, through
/// [`evaluate_loop_condition`].
fn deciding_dependencies<'a>(
    activity: &'a ActivityDefinition,
    activity_state: Option<&super::workflow_state::ActivityState>,
) -> Vec<&'a ActivityRelationship> {
    let entering = activity_state.is_none_or(|s| s.status == WorkflowActivityStatus::NotScheduled);
    get_dependencies(activity)
        .into_iter()
        .filter(|dep| !(entering && dep.is_back_edge))
        .collect()
}

/// Convert WorkflowActivityStatus to snake_case string for template context
pub fn status_to_string(status: WorkflowActivityStatus) -> String {
    match status {
        WorkflowActivityStatus::NotScheduled => "not_scheduled".to_string(),
        WorkflowActivityStatus::Waiting => "waiting".to_string(),
        WorkflowActivityStatus::Pending => "pending".to_string(),
        WorkflowActivityStatus::Running => "running".to_string(),
        WorkflowActivityStatus::Completed => "completed".to_string(),
        WorkflowActivityStatus::Failed => "failed".to_string(),
        WorkflowActivityStatus::Skipped => "skipped".to_string(),
    }
}

/// Build template context from workflow state for condition evaluation
pub fn build_condition_context(state: &WorkflowState) -> TemplateContext {
    let mut context = TemplateContext::new();

    // INPUT is the workflow's submitted input, as in parameter templates.
    // state_data is merged underneath it for callers that seed state_data.
    let mut inputs: HashMap<String, Value> = HashMap::new();
    for source in [&state.state_data, &state.input] {
        if let Value::Object(obj) = source {
            inputs.extend(obj.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }
    context = context.with_inputs(inputs);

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

    context
}

/// Evaluate a condition expression using MiniJinja template engine
/// Supports full expression syntax: ==, !=, >, <, AND, OR, etc.
/// Example: "{{check_email.valid == true}}"
pub fn evaluate_condition(condition: &str, context: &TemplateContext) -> Result<bool> {
    // Resolve the condition expression as a template
    let condition_value = Value::String(condition.to_string());

    match resolve_template_value(&condition_value, context) {
        Ok(resolved) => {
            // The result should be a boolean
            match resolved {
                Value::Bool(b) => Ok(b),
                Value::String(s) => {
                    // Handle string boolean representations
                    let s_lower = s.to_lowercase();
                    if s_lower == "true" {
                        Ok(true)
                    } else if s_lower == "false" {
                        Ok(false)
                    } else {
                        // Non-empty string is truthy
                        Ok(!s.is_empty())
                    }
                }
                Value::Number(n) => {
                    // Non-zero is truthy
                    Ok(n.as_f64().map(|f| f != 0.0).unwrap_or(false))
                }
                Value::Null => Ok(false),
                _ => {
                    // Arrays/objects are truthy if non-empty
                    Ok(true)
                }
            }
        }
        Err(e) => Err(OrchestratorError::TemplateFailed(format!(
            "Failed to evaluate condition '{}': {}",
            condition, e
        ))),
    }
}

/// Check if workflow is complete (all activities in terminal state)
///
/// A workflow is complete when all activities have reached a terminal state:
/// - Completed: Successfully executed
/// - Failed: Permanently failed
/// - Skipped: Not executed due to unsatisfied conditional dependencies
pub fn is_workflow_complete(state: &WorkflowState) -> bool {
    state.activities.values().all(|activity| {
        matches!(
            activity.status,
            WorkflowActivityStatus::Completed
                | WorkflowActivityStatus::Failed
                | WorkflowActivityStatus::Skipped
        )
    })
}

/// Check if workflow has failed (any activity permanently failed)
pub fn is_workflow_failed(state: &WorkflowState) -> bool {
    state
        .activities
        .values()
        .any(|activity| matches!(activity.status, WorkflowActivityStatus::Failed))
}

/// The reason a workflow gives when it fails because an activity did
pub const ACTIVITIES_FAILED: &str = "One or more activities failed";

/// Whether the workflow's success holds as its activities stand (#83): with
/// `settings.success`, every activity `all_of` names has completed and, if
/// `any_of` names any, one of them has; without it, no activity has failed.
/// What a workflow's status is once every activity has ended.
pub fn is_success_met(definition: &WorkflowDefinition, state: &WorkflowState) -> bool {
    let Some(success) = success_settings(definition) else {
        return !is_workflow_failed(state);
    };
    let completed = |key: &String| is_completed(state, key);
    success.all_of().iter().all(completed)
        && (success.any_of().is_empty() || success.any_of().iter().any(completed))
}

/// Why the workflow's success can no longer be reached, or `None` while it
/// still can (#83). A workflow fails at that moment, and nothing more is
/// scheduled.
///
/// - **Without `settings.success`:** an activity has failed.
/// - **With it:** an activity `all_of` names, or every activity `any_of`
///   names, has failed or been skipped. Skipping is counted before it is
///   applied: an activity that the next skip pass would skip (and what that
///   in turn decides) is as good as skipped, so that nothing is scheduled in
///   the pass that would find success lost.
///
/// The reason is [`ACTIVITIES_FAILED`] when an activity failed, as it was
/// when a workflow failed only once every activity had ended. Success can
/// also be lost with nothing failed, when a named activity is on a branch
/// that was not taken; the reason then names the activities that did not
/// complete.
pub fn success_out_of_reach(
    definition: &WorkflowDefinition,
    state: &WorkflowState,
) -> Result<Option<String>> {
    let Some(success) = success_settings(definition) else {
        return Ok(is_workflow_failed(state).then(|| ACTIVITIES_FAILED.to_string()));
    };

    let state = after_skips(definition, state)?;
    let out = |key: &&String| {
        state.activities.get(*key).is_some_and(|activity| {
            matches!(
                activity.status,
                WorkflowActivityStatus::Failed | WorkflowActivityStatus::Skipped
            )
        })
    };
    let all_of: Vec<&String> = success.all_of().iter().filter(out).collect();
    let any_of: Vec<&String> = success.any_of().iter().collect();
    let lost = if !all_of.is_empty() {
        all_of
    } else if !any_of.is_empty() && any_of.iter().all(out) {
        any_of
    } else {
        return Ok(None);
    };

    if is_workflow_failed(&state) {
        return Ok(Some(ACTIVITIES_FAILED.to_string()));
    }
    let names = lost
        .iter()
        .map(|key| format!("`{key}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(format!(
        "The success condition was not met: {names} did not complete"
    )))
}

fn success_settings(definition: &WorkflowDefinition) -> Option<&crate::workflow::SuccessSettings> {
    definition.settings.as_ref()?.success.as_ref()
}

/// The state as the skip passes would leave it: every activity that can
/// never be scheduled marked `Skipped`, and whatever that decides in turn.
/// The state itself when there is nothing to skip.
fn after_skips<'s>(
    definition: &WorkflowDefinition,
    state: &'s WorkflowState,
) -> Result<std::borrow::Cow<'s, WorkflowState>> {
    let keys = |skipped: Vec<&ActivityDefinition>| -> Vec<String> {
        skipped.into_iter().map(|a| a.key.clone()).collect()
    };

    let mut skipped = keys(find_skipped_or_unresolvable_activities(definition, state)?.0);
    if skipped.is_empty() {
        return Ok(std::borrow::Cow::Borrowed(state));
    }
    let mut settled = state.clone();
    while !skipped.is_empty() {
        for key in &skipped {
            if let Some(activity) = settled.activities.get_mut(key) {
                activity.status = WorkflowActivityStatus::Skipped;
            }
        }
        skipped = keys(find_skipped_or_unresolvable_activities(definition, &settled)?.0);
    }
    Ok(std::borrow::Cow::Owned(settled))
}

/// Find activities that should be marked as Skipped
///
/// An activity should be skipped when:
/// - Status is NotScheduled (not yet processed)
/// - All dependencies are in terminal states (Completed, Failed, or Skipped);
///   a loop step's back-edges don't count, since it has never been scheduled
///   (#38, see [`deciding_dependencies`])
/// - No applicable dependencies exist (all conditional dependencies have false conditions)
/// - It is not an activity after a loop whose loop is still running: one that
///   depends on a step of a loop it isn't part of (an exit step, or the head
///   of a later loop) waits until no loop member is scheduled, running or
///   waiting (#27, #38)
pub fn find_skipped_activities<'a>(
    definition: &'a WorkflowDefinition,
    state: &WorkflowState,
) -> Result<Vec<&'a ActivityDefinition>> {
    Ok(find_skipped_or_unresolvable_activities(definition, state)?.0)
}

/// Activities to skip, and activities whose dependency conditions could not
/// be evaluated (with the error)
pub type SkippedOrUnresolvable<'a> = ReadyOrUnresolvable<'a>;

/// Like [`find_skipped_activities`], but an activity whose dependencies are
/// all terminal and whose conditions cannot be evaluated is returned
/// separately with the error, so the orchestrator can fail it (#19). A
/// condition can first be evaluated here: when its dependency was itself
/// skipped earlier in the same skip pass, such as a condition on a skipped
/// step's result. Left out, the activity stays NotScheduled with nothing to
/// wake it, and the workflow hangs.
///
/// Skipping one activity can decide others (what depends on it); the
/// orchestrator calls this again after marking them, until it finds none.
pub fn find_skipped_or_unresolvable_activities<'a>(
    definition: &'a WorkflowDefinition,
    state: &WorkflowState,
) -> Result<SkippedOrUnresolvable<'a>> {
    let mut skipped = Vec::new();
    let mut unresolvable = Vec::new();
    // Computed at most once, only when an activity after a loop would be skipped
    let mut loop_running: Option<bool> = None;
    // Built at most once, only when a loop step depends on a loop step
    let mut graph: Option<DependencyGraph<'a>> = None;

    for activity in &definition.activities {
        // Only consider NotScheduled activities
        if let Some(activity_state) = state.activities.get(&activity.key)
            && activity_state.status != WorkflowActivityStatus::NotScheduled
        {
            continue;
        }

        // Get the dependencies that decide: an activity here has never been
        // scheduled, so a loop step's back-edges are left out. They point at
        // a step of its loop that hasn't run, which would never be terminal
        // and would keep a loop behind a skipped step waiting for ever (#38)
        let dependencies = deciding_dependencies(activity, state.activities.get(&activity.key));

        // If no dependencies, it's a root activity (or a loop that starts with
        // the workflow) and should not be skipped
        if dependencies.is_empty() {
            continue;
        }

        // Check if all dependencies are in terminal states
        let mut all_dependencies_terminal = true;
        for dep_rel in &dependencies {
            if let Some(dependency_state) = state.activities.get(&dep_rel.activity_key)
                && !matches!(
                    dependency_state.status,
                    WorkflowActivityStatus::Completed
                        | WorkflowActivityStatus::Failed
                        | WorkflowActivityStatus::Skipped
                )
            {
                all_dependencies_terminal = false;
                break;
            }
        }

        if !all_dependencies_terminal {
            continue;
        }

        // Check if activity is ready (has applicable dependencies)
        // If not ready and all dependencies are terminal, it should be skipped.
        // An activity whose conditions can't be evaluated is not skippable:
        // it is returned to be failed instead
        match is_activity_ready(activity, definition, state) {
            Ok(false) => {}
            Ok(true) => continue,
            Err(OrchestratorError::TemplateFailed(error)) => {
                unresolvable.push((activity, error));
                continue;
            }
            Err(other) => return Err(other),
        }

        // An activity after a loop (it depends on a step of a loop it isn't
        // part of, like the loop's exit step, or the head of a later loop)
        // waits while the loop still runs: a later round completes that
        // dependency again and may satisfy its condition. Skipped is
        // terminal, so skipping it now would be for good (#27, #38). Once no
        // loop member is scheduled, running or waiting, the loop is over and
        // the activity is skipped as usual.
        if dependencies.iter().any(|dep| {
            is_loop_member(definition, &dep.activity_key)
                && !(activity.is_loop_activity
                    && in_same_loop(
                        graph.get_or_insert_with(|| DependencyGraph::new(definition)),
                        &activity.key,
                        &dep.activity_key,
                    ))
        }) && *loop_running.get_or_insert_with(|| is_a_loop_running(definition, state))
        {
            tracing::trace!(
                "Activity {} not skipped yet: a loop it depends on is still running",
                activity.key
            );
            continue;
        }

        skipped.push(activity);
    }

    Ok((skipped, unresolvable))
}

/// Whether loop step `key` is on a cycle with its dependency `dep`: `key` can
/// reach `dep` going forward through any dependency, back-edges included
/// (`dep` reaches `key` directly). False for a dependency in an earlier,
/// separate loop.
fn in_same_loop(graph: &DependencyGraph<'_>, key: &str, dep: &str) -> bool {
    key == dep || reach_from(graph, key).contains(dep)
}

fn reach_from<'a>(graph: &DependencyGraph<'a>, key: &str) -> HashSet<&'a str> {
    match graph.all_dependents.get_key_value(key) {
        Some((&start, _)) => DependencyGraph::reach(&graph.all_dependents, start),
        None => HashSet::new(),
    }
}

/// Whether `key` names a loop member (`is_loop_activity`, set on every
/// activity of a cycle by validation and on load)
fn is_loop_member(definition: &WorkflowDefinition, key: &str) -> bool {
    definition
        .activities
        .iter()
        .any(|a| a.key == key && a.is_loop_activity)
}

/// Whether any loop member is scheduled, running or waiting: the loop can
/// still go another round. The orchestrator schedules the next step of a
/// loop in the same pass that handles the previous step's completion, before
/// it looks for activities to skip, so a loop that goes on always has a
/// member in one of these states, and one that has ended has none.
fn is_a_loop_running(definition: &WorkflowDefinition, state: &WorkflowState) -> bool {
    definition.activities.iter().any(|a| {
        a.is_loop_activity
            && state.activities.get(&a.key).is_some_and(|s| {
                matches!(
                    s.status,
                    WorkflowActivityStatus::Pending
                        | WorkflowActivityStatus::Running
                        | WorkflowActivityStatus::Waiting
                )
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{ActivityDefinition, ActivityRelationship, StreamingConfig};
    use rust_decimal::Decimal;

    /// Helper to create a minimal ActivityState
    fn make_activity_state(
        key: &str,
        status: WorkflowActivityStatus,
    ) -> (String, super::super::workflow_state::ActivityState) {
        (
            key.to_string(),
            super::super::workflow_state::ActivityState {
                key: key.to_string(),
                status,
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
        )
    }

    /// Helper to create a WorkflowState with given activities
    fn make_workflow_state(
        activities: Vec<(String, super::super::workflow_state::ActivityState)>,
    ) -> WorkflowState {
        WorkflowState {
            workflow_id: uuid::Uuid::now_v7(),
            definition_name: "test".to_string(),
            status: crate::events::WorkflowStatus::Running,
            activities: activities.into_iter().collect(),
            state_data: serde_json::json!({}),
            input: serde_json::json!({}),
            error_message: None,
        }
    }

    /// Helper to create a minimal ActivityDefinition
    fn make_activity_def(
        key: &str,
        depends_on: Option<Vec<ActivityRelationship>>,
    ) -> ActivityDefinition {
        ActivityDefinition {
            key: key.to_string(),
            worker: "test".to_string(),
            activity_name: None,
            parameters: None,
            output_definitions: None,
            depends_on,
            dependency_of: None,
            settings: None,
            iteration_scoped: false,
            iteration_limit: None,
            is_loop_activity: false,
            streaming: StreamingConfig::default(),
        }
    }

    // ============================================================================
    // Status-Based Conditional Dependency Tests
    // Regression tests for: docs/bugs/2026-01-10-orchestrator-logic.md
    // ============================================================================

    #[test]
    fn test_status_condition_completed_activity() {
        // When activity status is 'completed', condition {{activity.status == 'completed'}} is true
        let activities = vec![make_activity_state(
            "dep_activity",
            WorkflowActivityStatus::Completed,
        )];
        let state = make_workflow_state(activities);
        let context = build_condition_context(&state);

        let result =
            evaluate_condition("{{dep_activity.status == 'completed'}}", &context).unwrap();
        assert!(result, "Condition should be true for completed activity");
    }

    #[test]
    fn test_status_condition_skipped_activity() {
        // When activity status is 'skipped', condition {{activity.status == 'completed'}} is false
        let activities = vec![make_activity_state(
            "dep_activity",
            WorkflowActivityStatus::Skipped,
        )];
        let state = make_workflow_state(activities);
        let context = build_condition_context(&state);

        let result =
            evaluate_condition("{{dep_activity.status == 'completed'}}", &context).unwrap();
        assert!(!result, "Condition should be false for skipped activity");

        let result = evaluate_condition("{{dep_activity.status == 'skipped'}}", &context).unwrap();
        assert!(result, "Condition should be true for skipped activity");
    }

    #[test]
    fn test_status_condition_failed_activity() {
        // When activity status is 'failed', condition {{activity.status == 'completed'}} is false
        let activities = vec![make_activity_state(
            "dep_activity",
            WorkflowActivityStatus::Failed,
        )];
        let state = make_workflow_state(activities);
        let context = build_condition_context(&state);

        let result =
            evaluate_condition("{{dep_activity.status == 'completed'}}", &context).unwrap();
        assert!(!result, "Condition should be false for failed activity");

        let result = evaluate_condition("{{dep_activity.status == 'failed'}}", &context).unwrap();
        assert!(result, "Condition should be true for failed activity");
    }

    #[test]
    fn test_converging_paths_one_completed() {
        // Scenario: Two mutually exclusive paths (path_a and path_b) converge on finalize
        // path_a completed, path_b skipped
        // Finalize should see path_a.status == 'completed' as true

        let activities = vec![
            make_activity_state("path_a", WorkflowActivityStatus::Completed),
            make_activity_state("path_b", WorkflowActivityStatus::Skipped),
        ];
        let state = make_workflow_state(activities);
        let context = build_condition_context(&state);

        // Condition for path_a dependency (should be true - applicable)
        let result = evaluate_condition("{{path_a.status == 'completed'}}", &context).unwrap();
        assert!(result, "path_a should be applicable");

        // Condition for path_b dependency (should be false - not applicable)
        let result = evaluate_condition("{{path_b.status == 'completed'}}", &context).unwrap();
        assert!(!result, "path_b should not be applicable");
    }

    #[test]
    fn test_converging_paths_other_completed() {
        // Scenario: path_b completed, path_a skipped

        let activities = vec![
            make_activity_state("path_a", WorkflowActivityStatus::Skipped),
            make_activity_state("path_b", WorkflowActivityStatus::Completed),
        ];
        let state = make_workflow_state(activities);
        let context = build_condition_context(&state);

        // Condition for path_a dependency (should be false - not applicable)
        let result = evaluate_condition("{{path_a.status == 'completed'}}", &context).unwrap();
        assert!(!result, "path_a should not be applicable");

        // Condition for path_b dependency (should be true - applicable)
        let result = evaluate_condition("{{path_b.status == 'completed'}}", &context).unwrap();
        assert!(result, "path_b should be applicable");
    }

    #[test]
    fn test_converging_paths_both_skipped() {
        // Scenario: Both paths skipped
        // When all paths are skipped, no dependency is applicable

        let activities = vec![
            make_activity_state("path_a", WorkflowActivityStatus::Skipped),
            make_activity_state("path_b", WorkflowActivityStatus::Skipped),
        ];
        let state = make_workflow_state(activities);
        let context = build_condition_context(&state);

        // Neither path is applicable
        let result = evaluate_condition("{{path_a.status == 'completed'}}", &context).unwrap();
        assert!(!result, "path_a should not be applicable");

        let result = evaluate_condition("{{path_b.status == 'completed'}}", &context).unwrap();
        assert!(!result, "path_b should not be applicable");
    }

    #[test]
    fn test_unconditional_dependency_on_skipped_cascades() {
        // An unconditional dependency on a skipped activity should cause the dependent to be skipped
        // This tests the semantic: depends_on: [A] where A is skipped → dependent is skipped

        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("activity_a", None),
                make_activity_def(
                    "activity_b",
                    Some(vec![ActivityRelationship {
                        activity_key: "activity_a".to_string(),
                        conditions: None, // Unconditional dependency
                        is_back_edge: false,
                    }]),
                ),
            ],
        };

        // activity_a is skipped, activity_b is NotScheduled
        let activities = vec![
            make_activity_state("activity_a", WorkflowActivityStatus::Skipped),
            make_activity_state("activity_b", WorkflowActivityStatus::NotScheduled),
        ];
        let state = make_workflow_state(activities);

        // activity_b should be found as needing to be skipped
        let skipped = find_skipped_activities(&definition, &state).unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].key, "activity_b");
    }

    #[test]
    fn test_unconditional_dependency_on_failed_cascades() {
        // An unconditional dependency on a failed activity should cause the dependent to be skipped

        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("activity_a", None),
                make_activity_def(
                    "activity_b",
                    Some(vec![ActivityRelationship {
                        activity_key: "activity_a".to_string(),
                        conditions: None, // Unconditional dependency
                        is_back_edge: false,
                    }]),
                ),
            ],
        };

        // activity_a failed, activity_b is NotScheduled
        let activities = vec![
            make_activity_state("activity_a", WorkflowActivityStatus::Failed),
            make_activity_state("activity_b", WorkflowActivityStatus::NotScheduled),
        ];
        let state = make_workflow_state(activities);

        // activity_b should be found as needing to be skipped
        let skipped = find_skipped_activities(&definition, &state).unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].key, "activity_b");
    }

    #[test]
    fn test_conditional_dependency_with_status_check() {
        // A conditional dependency with status check should work correctly
        // depends_on:
        //   - activity_key: path_a
        //     condition: "{{path_a.status == 'completed'}}"

        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("path_a", None),
                make_activity_def(
                    "finalize",
                    Some(vec![ActivityRelationship {
                        activity_key: "path_a".to_string(),
                        conditions: Some(vec!["{{path_a.status == 'completed'}}".to_string()]),
                        is_back_edge: false,
                    }]),
                ),
            ],
        };

        // path_a completed, finalize is NotScheduled
        let activities = vec![
            make_activity_state("path_a", WorkflowActivityStatus::Completed),
            make_activity_state("finalize", WorkflowActivityStatus::NotScheduled),
        ];
        let state = make_workflow_state(activities);

        // finalize should be ready (condition satisfied)
        let ready = find_ready_activities(&definition, &state).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].key, "finalize");
    }

    #[test]
    fn test_conditional_dependency_skipped_not_applicable() {
        // When dependency is skipped and condition checks status == 'completed',
        // the dependency is not applicable

        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("path_a", None),
                make_activity_def(
                    "finalize",
                    Some(vec![ActivityRelationship {
                        activity_key: "path_a".to_string(),
                        conditions: Some(vec!["{{path_a.status == 'completed'}}".to_string()]),
                        is_back_edge: false,
                    }]),
                ),
            ],
        };

        // path_a skipped, finalize is NotScheduled
        let activities = vec![
            make_activity_state("path_a", WorkflowActivityStatus::Skipped),
            make_activity_state("finalize", WorkflowActivityStatus::NotScheduled),
        ];
        let state = make_workflow_state(activities);

        // finalize should not be ready (condition not satisfied)
        let ready = find_ready_activities(&definition, &state).unwrap();
        assert!(
            ready.is_empty(),
            "finalize should not be ready when only dependency is skipped"
        );

        // finalize should be marked as skipped (no applicable dependencies)
        let skipped = find_skipped_activities(&definition, &state).unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].key, "finalize");
    }

    #[test]
    fn test_converging_conditional_dependencies_one_path() {
        // Converging paths with status conditions: one path completes
        // depends_on:
        //   - activity_key: path_a
        //     condition: "{{path_a.status == 'completed'}}"
        //   - activity_key: path_b
        //     condition: "{{path_b.status == 'completed'}}"

        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("path_a", None),
                make_activity_def("path_b", None),
                make_activity_def(
                    "finalize",
                    Some(vec![
                        ActivityRelationship {
                            activity_key: "path_a".to_string(),
                            conditions: Some(vec!["{{path_a.status == 'completed'}}".to_string()]),
                            is_back_edge: false,
                        },
                        ActivityRelationship {
                            activity_key: "path_b".to_string(),
                            conditions: Some(vec!["{{path_b.status == 'completed'}}".to_string()]),
                            is_back_edge: false,
                        },
                    ]),
                ),
            ],
        };

        // path_a completed, path_b skipped, finalize is NotScheduled
        let activities = vec![
            make_activity_state("path_a", WorkflowActivityStatus::Completed),
            make_activity_state("path_b", WorkflowActivityStatus::Skipped),
            make_activity_state("finalize", WorkflowActivityStatus::NotScheduled),
        ];
        let state = make_workflow_state(activities);

        // finalize should be ready (path_a condition satisfied)
        let ready = find_ready_activities(&definition, &state).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].key, "finalize");
    }

    #[test]
    fn test_converging_conditional_dependencies_both_skipped() {
        // Converging paths with status conditions: both paths skipped

        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("path_a", None),
                make_activity_def("path_b", None),
                make_activity_def(
                    "finalize",
                    Some(vec![
                        ActivityRelationship {
                            activity_key: "path_a".to_string(),
                            conditions: Some(vec!["{{path_a.status == 'completed'}}".to_string()]),
                            is_back_edge: false,
                        },
                        ActivityRelationship {
                            activity_key: "path_b".to_string(),
                            conditions: Some(vec!["{{path_b.status == 'completed'}}".to_string()]),
                            is_back_edge: false,
                        },
                    ]),
                ),
            ],
        };

        // Both paths skipped, finalize is NotScheduled
        let activities = vec![
            make_activity_state("path_a", WorkflowActivityStatus::Skipped),
            make_activity_state("path_b", WorkflowActivityStatus::Skipped),
            make_activity_state("finalize", WorkflowActivityStatus::NotScheduled),
        ];
        let state = make_workflow_state(activities);

        // finalize should not be ready (no conditions satisfied)
        let ready = find_ready_activities(&definition, &state).unwrap();
        assert!(
            ready.is_empty(),
            "finalize should not be ready when all paths are skipped"
        );

        // finalize should be marked as skipped (no applicable dependencies)
        let skipped = find_skipped_activities(&definition, &state).unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].key, "finalize");
    }

    #[test]
    fn test_status_to_string_all_variants() {
        // Verify status_to_string returns correct snake_case strings
        assert_eq!(
            status_to_string(WorkflowActivityStatus::NotScheduled),
            "not_scheduled"
        );
        assert_eq!(status_to_string(WorkflowActivityStatus::Waiting), "waiting");
        assert_eq!(status_to_string(WorkflowActivityStatus::Pending), "pending");
        assert_eq!(status_to_string(WorkflowActivityStatus::Running), "running");
        assert_eq!(
            status_to_string(WorkflowActivityStatus::Completed),
            "completed"
        );
        assert_eq!(status_to_string(WorkflowActivityStatus::Failed), "failed");
        assert_eq!(status_to_string(WorkflowActivityStatus::Skipped), "skipped");
    }

    #[test]
    fn test_is_workflow_complete_all_terminal() {
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Completed),
            make_activity_state("b", WorkflowActivityStatus::Failed),
            make_activity_state("c", WorkflowActivityStatus::Skipped),
        ];
        let state = make_workflow_state(activities);
        assert!(is_workflow_complete(&state));
    }

    #[test]
    fn test_is_workflow_complete_with_running() {
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Completed),
            make_activity_state("b", WorkflowActivityStatus::Running),
        ];
        let state = make_workflow_state(activities);
        assert!(!is_workflow_complete(&state));
    }

    #[test]
    fn test_is_workflow_complete_with_not_scheduled() {
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Completed),
            make_activity_state("b", WorkflowActivityStatus::NotScheduled),
        ];
        let state = make_workflow_state(activities);
        assert!(!is_workflow_complete(&state));
    }

    #[test]
    fn test_is_workflow_complete_with_pending() {
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Completed),
            make_activity_state("b", WorkflowActivityStatus::Pending),
        ];
        let state = make_workflow_state(activities);
        assert!(!is_workflow_complete(&state));
    }

    #[test]
    fn test_is_workflow_complete_with_waiting() {
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Completed),
            make_activity_state("b", WorkflowActivityStatus::Waiting),
        ];
        let state = make_workflow_state(activities);
        assert!(!is_workflow_complete(&state));
    }

    #[test]
    fn test_is_workflow_complete_empty() {
        let state = make_workflow_state(vec![]);
        assert!(is_workflow_complete(&state));
    }

    #[test]
    fn test_is_workflow_failed_with_failure() {
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Completed),
            make_activity_state("b", WorkflowActivityStatus::Failed),
        ];
        let state = make_workflow_state(activities);
        assert!(is_workflow_failed(&state));
    }

    #[test]
    fn test_is_workflow_failed_no_failure() {
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Completed),
            make_activity_state("b", WorkflowActivityStatus::Completed),
        ];
        let state = make_workflow_state(activities);
        assert!(!is_workflow_failed(&state));
    }

    #[test]
    fn test_is_workflow_failed_empty() {
        let state = make_workflow_state(vec![]);
        assert!(!is_workflow_failed(&state));
    }

    #[test]
    fn test_find_ready_root_activity() {
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![make_activity_def("root", None)],
        };
        let activities = vec![make_activity_state(
            "root",
            WorkflowActivityStatus::NotScheduled,
        )];
        let state = make_workflow_state(activities);

        let ready = find_ready_activities(&definition, &state).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].key, "root");
    }

    #[test]
    fn test_find_ready_running_not_ready() {
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![make_activity_def("a", None)],
        };
        let activities = vec![make_activity_state("a", WorkflowActivityStatus::Running)];
        let state = make_workflow_state(activities);

        let ready = find_ready_activities(&definition, &state).unwrap();
        assert!(ready.is_empty());
    }

    #[test]
    fn test_find_ready_waiting_not_ready() {
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![make_activity_def("a", None)],
        };
        let activities = vec![make_activity_state("a", WorkflowActivityStatus::Waiting)];
        let state = make_workflow_state(activities);

        let ready = find_ready_activities(&definition, &state).unwrap();
        assert!(ready.is_empty());
    }

    #[test]
    fn test_evaluate_condition_number_truthy() {
        let state = make_workflow_state(vec![]);
        let context = build_condition_context(&state);
        // Non-zero number is truthy
        assert!(evaluate_condition("{{1}}", &context).unwrap());
        // Zero is falsy
        assert!(!evaluate_condition("{{0}}", &context).unwrap());
    }

    #[test]
    fn test_evaluate_condition_null_falsy() {
        let activities = vec![make_activity_state("a", WorkflowActivityStatus::Completed)];
        let state = make_workflow_state(activities);
        let context = build_condition_context(&state);
        // Access to non-existent property returns undefined/null
        assert!(!evaluate_condition("{{a.nonexistent}}", &context).unwrap());
    }

    #[test]
    fn test_build_condition_context_with_state_data() {
        let mut state = make_workflow_state(vec![make_activity_state(
            "step1",
            WorkflowActivityStatus::Completed,
        )]);
        state.state_data = serde_json::json!({"user_input": "hello"});

        let context = build_condition_context(&state);
        // state_data is available via inputs in the context
        // Verify context is built without error
        let result = evaluate_condition("{{step1.status == 'completed'}}", &context).unwrap();
        assert!(result);
    }

    #[test]
    fn test_build_condition_context_input_is_workflow_input() {
        // Submission stores the input in `input` and leaves state_data empty;
        // conditions must see it as INPUT, as parameter templates do
        let mut state = make_workflow_state(vec![make_activity_state(
            "step1",
            WorkflowActivityStatus::Completed,
        )]);
        state.input = serde_json::json!({"num_pages": 2});

        let context = build_condition_context(&state);
        assert!(evaluate_condition("{{ INPUT.num_pages == 2 }}", &context).unwrap());
    }

    #[test]
    fn test_build_condition_context_ignores_input_that_is_not_an_object() {
        // The API accepts any JSON as a workflow's input. Only an object's
        // fields can be INPUT fields; anything else adds none, and state_data
        // is still read
        for input in [
            serde_json::json!(null),
            serde_json::json!([1, 2]),
            serde_json::json!(5),
            serde_json::json!("text"),
        ] {
            let mut state = make_workflow_state(vec![]);
            state.state_data = serde_json::json!({"mode": "fast"});
            state.input = input.clone();

            let context = build_condition_context(&state);
            assert_eq!(
                context.inputs.keys().collect::<Vec<_>>(),
                vec!["mode"],
                "input {input}"
            );
            assert!(
                evaluate_condition("{{ INPUT.mode == 'fast' }}", &context).unwrap(),
                "input {input}"
            );
        }
    }

    #[test]
    fn test_build_condition_context_exposes_activity_iteration() {
        let (key, mut activity) = make_activity_state("fetch", WorkflowActivityStatus::Completed);
        activity.iteration = 2;
        let state = make_workflow_state(vec![(key, activity)]);

        let context = build_condition_context(&state);
        assert!(evaluate_condition("{{ fetch.iteration == 2 }}", &context).unwrap());
        assert!(!evaluate_condition("{{ fetch.iteration >= 3 }}", &context).unwrap());
    }

    #[test]
    fn test_get_dependencies_with_none() {
        let activity = make_activity_def("a", None);
        let deps = get_dependencies(&activity);
        assert!(deps.is_empty());
    }

    #[test]
    fn test_get_dependencies_with_some() {
        let activity = make_activity_def(
            "a",
            Some(vec![
                ActivityRelationship {
                    activity_key: "b".to_string(),
                    conditions: None,
                    is_back_edge: false,
                },
                ActivityRelationship {
                    activity_key: "c".to_string(),
                    conditions: None,
                    is_back_edge: false,
                },
            ]),
        );
        let deps = get_dependencies(&activity);
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].activity_key, "b");
        assert_eq!(deps[1].activity_key, "c");
    }

    #[test]
    fn test_find_skipped_root_activity_not_skipped() {
        // Root activities (no dependencies) should never be skipped
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![make_activity_def("root", None)],
        };
        let activities = vec![make_activity_state(
            "root",
            WorkflowActivityStatus::NotScheduled,
        )];
        let state = make_workflow_state(activities);

        let skipped = find_skipped_activities(&definition, &state).unwrap();
        assert!(skipped.is_empty());
    }

    #[test]
    fn test_find_skipped_already_completed_not_skipped() {
        // Completed activities should not appear in skipped list
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("a", None),
                make_activity_def(
                    "b",
                    Some(vec![ActivityRelationship {
                        activity_key: "a".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                ),
            ],
        };
        let activities = vec![
            make_activity_state("a", WorkflowActivityStatus::Failed),
            make_activity_state("b", WorkflowActivityStatus::Completed),
        ];
        let state = make_workflow_state(activities);

        let skipped = find_skipped_activities(&definition, &state).unwrap();
        assert!(skipped.is_empty());
    }

    // ============================================================================
    // Loop members run again only on new input (#18)
    // ============================================================================

    fn rel(key: &str, is_back_edge: bool) -> ActivityRelationship {
        ActivityRelationship {
            activity_key: key.to_string(),
            conditions: None,
            is_back_edge,
        }
    }

    fn loop_def(key: &str, deps: Vec<ActivityRelationship>) -> ActivityDefinition {
        ActivityDefinition {
            is_loop_activity: true,
            ..make_activity_def(key, Some(deps))
        }
    }

    /// The 07a shape: start → head ⇄ tail (head holds the back-edge)
    fn two_step_loop() -> WorkflowDefinition {
        WorkflowDefinition {
            name: "loop".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("start", None),
                loop_def("head", vec![rel("start", false), rel("tail", true)]),
                loop_def("tail", vec![rel("head", false)]),
            ],
        }
    }

    /// A completed activity with a completion sequence number and iteration
    fn completed(
        key: &str,
        seq: u64,
        iteration: u32,
    ) -> (String, super::super::workflow_state::ActivityState) {
        let (key, mut state) = make_activity_state(key, WorkflowActivityStatus::Completed);
        state.completion_seq = seq;
        state.iteration = iteration;
        (key, state)
    }

    fn ready_keys(definition: &WorkflowDefinition, state: &WorkflowState) -> Vec<String> {
        let mut keys: Vec<String> = find_ready_activities(definition, state)
            .unwrap()
            .into_iter()
            .map(|a| a.key.clone())
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn test_loop_tail_waits_for_the_head_to_complete_again() {
        let definition = two_step_loop();
        // start(1) → head(2) → tail(3): the tail just completed; the head's
        // completion (2) is older than the tail's (3), so the tail has no new
        // input. The head does: the tail completed after it.
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 2, 1),
            completed("tail", 3, 1),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["head"]);
    }

    #[test]
    fn test_loop_head_waits_for_the_tail_to_complete_again() {
        let definition = two_step_loop();
        // The head just completed its second round (4); the tail's completion
        // (3) belongs to the previous round. Only the tail has new input.
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 4, 2),
            completed("tail", 3, 1),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["tail"]);
    }

    #[test]
    fn test_loop_outside_dependency_is_not_new_input() {
        // `start` completed once, before the loop: it satisfies the head's
        // forward dependency but never counts as new input on its own
        let definition = two_step_loop();
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 2, 1),
            (
                "tail".to_string(),
                make_activity_state("tail", WorkflowActivityStatus::Running).1,
            ),
        ]);
        assert!(ready_keys(&definition, &state).is_empty());
    }

    #[test]
    fn test_self_loop_is_its_own_new_input() {
        let definition = WorkflowDefinition {
            name: "self".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                iteration_limit: Some(5),
                ..loop_def("poll", vec![rel("poll", true)])
            }],
        };
        let state = make_workflow_state(vec![completed("poll", 7, 2)]);
        assert_eq!(ready_keys(&definition, &state), vec!["poll"]);
    }

    #[test]
    fn test_state_without_sequence_numbers_counts_as_new_input() {
        // All `completion_seq` 0: no ordering information, so every completed
        // loop member counts as having new input. The tail still waits while the head, upstream of it in the same
        // loop, is ready to run (#28); it runs on the head's next completion.
        let definition = two_step_loop();
        let state = make_workflow_state(vec![
            completed("start", 0, 0),
            completed("head", 0, 1),
            completed("tail", 0, 1),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["head"]);
        let mut state = state;
        let head = state.activities.get_mut("head").unwrap();
        head.completion_seq = 1;
        head.iteration = 2;
        assert_eq!(ready_keys(&definition, &state), vec!["tail"]);
    }

    #[test]
    fn test_has_new_input_needs_a_completed_dependency() {
        let definition = two_step_loop();
        let tail_def = &definition.activities[2];
        let (_, tail) = completed("tail", 3, 1);
        // The head is running again (a newer seq would come with its completion)
        let (_, mut head) = completed("head", 5, 2);
        head.status = WorkflowActivityStatus::Running;
        let state = make_workflow_state(vec![
            ("head".to_string(), head),
            ("tail".to_string(), tail.clone()),
        ]);
        assert!(!has_new_input(tail_def, &tail, &state));
    }

    // ============================================================================
    // Activities after a loop wait for the loop to end before being skipped (#27)
    // ============================================================================

    /// A condition that is false here (`check` is never skipped in these tests)
    fn rel_false(key: &str) -> ActivityRelationship {
        ActivityRelationship {
            activity_key: key.to_string(),
            conditions: Some(vec![format!("{{{{ {key}.status == 'skipped' }}}}")]),
            is_back_edge: false,
        }
    }

    /// run ⇄ check (run holds the back-edge), and `done` after the loop,
    /// conditional on `check`
    fn loop_with_exit_step() -> WorkflowDefinition {
        WorkflowDefinition {
            name: "loop_exit".to_string(),
            settings: None,
            activities: vec![
                loop_def("run", vec![rel("check", true)]),
                loop_def("check", vec![rel("run", false)]),
                make_activity_def("done", Some(vec![rel_false("check")])),
            ],
        }
    }

    fn with_status(
        key: &str,
        seq: u64,
        status: WorkflowActivityStatus,
    ) -> (String, super::super::workflow_state::ActivityState) {
        let (key, mut state) = completed(key, seq, 1);
        state.status = status;
        (key, state)
    }

    #[test]
    fn test_exit_step_is_not_skipped_while_the_loop_runs() {
        let definition = loop_with_exit_step();
        // check completed (condition false for done), run is going again
        let state = make_workflow_state(vec![
            with_status("run", 1, WorkflowActivityStatus::Pending),
            completed("check", 2, 1),
            make_activity_state("done", WorkflowActivityStatus::NotScheduled),
        ]);
        assert!(
            find_skipped_activities(&definition, &state)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_exit_step_is_skipped_once_the_loop_has_ended() {
        let definition = loop_with_exit_step();
        // Nothing in the loop is scheduled, running or waiting: it is over
        let state = make_workflow_state(vec![
            completed("run", 1, 1),
            completed("check", 2, 1),
            make_activity_state("done", WorkflowActivityStatus::NotScheduled),
        ]);
        let skipped: Vec<&str> = find_skipped_activities(&definition, &state)
            .unwrap()
            .iter()
            .map(|a| a.key.as_str())
            .collect();
        assert_eq!(skipped, vec!["done"]);
    }

    #[test]
    fn test_loop_member_is_skipped_while_its_loop_runs() {
        // Inside the loop nothing changes: a member whose condition is false is
        // skipped at once, so the steps after it in the same round can proceed.
        // `done` is on the loop here: `run` also loops back on it.
        let mut definition = loop_with_exit_step();
        definition.activities[0] = loop_def("run", vec![rel("check", true), rel("done", true)]);
        definition.activities[2] = loop_def("done", vec![rel_false("check")]);
        let state = make_workflow_state(vec![
            with_status("run", 1, WorkflowActivityStatus::Running),
            completed("check", 2, 1),
            make_activity_state("done", WorkflowActivityStatus::NotScheduled),
        ]);
        let skipped: Vec<&str> = find_skipped_activities(&definition, &state)
            .unwrap()
            .iter()
            .map(|a| a.key.as_str())
            .collect();
        assert_eq!(skipped, vec!["done"]);
    }

    #[test]
    fn test_conditional_skip_without_a_loop_is_immediate() {
        // No loop: skipped at once, even while another activity still runs
        let definition = WorkflowDefinition {
            name: "branch".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("check", None),
                make_activity_def("slow", Some(vec![rel("check", false)])),
                make_activity_def("done", Some(vec![rel_false("check")])),
            ],
        };
        let state = make_workflow_state(vec![
            completed("check", 1, 0),
            with_status("slow", 0, WorkflowActivityStatus::Running),
            make_activity_state("done", WorkflowActivityStatus::NotScheduled),
        ]);
        let skipped: Vec<&str> = find_skipped_activities(&definition, &state)
            .unwrap()
            .iter()
            .map(|a| a.key.as_str())
            .collect();
        assert_eq!(skipped, vec!["done"]);
    }

    // ============================================================================
    // A completed loop member waits for the rest of its round upstream (#28)
    // ============================================================================

    /// The issue's diamond: start → a_head → (b_long1 → c_long2 | d_short)
    /// → e_join → a_head. `d_short`'s dependency on the head takes `cond`.
    fn diamond_loop(cond: Option<&str>) -> WorkflowDefinition {
        WorkflowDefinition {
            name: "diamond".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("start", None),
                loop_def("a_head", vec![rel("start", false), rel("e_join", true)]),
                loop_def("b_long1", vec![rel("a_head", false)]),
                loop_def("c_long2", vec![rel("b_long1", false)]),
                loop_def(
                    "d_short",
                    vec![ActivityRelationship {
                        conditions: cond.map(|c| vec![c.to_string()]),
                        ..rel("a_head", false)
                    }],
                ),
                loop_def("e_join", vec![rel("c_long2", false), rel("d_short", false)]),
            ],
        }
    }

    fn with_round_status(
        (key, mut state): (String, super::super::workflow_state::ActivityState),
        status: WorkflowActivityStatus,
    ) -> (String, super::super::workflow_state::ActivityState) {
        state.status = status;
        (key, state)
    }

    #[test]
    fn test_loop_join_waits_while_a_branch_is_running() {
        // Round 2: the head completed (6), the short branch too (7); the long
        // branch is still running, so the join (5) must not run on c_long2's
        // round-1 output (4)
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("a_head", 6, 2),
            with_round_status(completed("b_long1", 2, 1), WorkflowActivityStatus::Running),
            completed("c_long2", 4, 1),
            completed("d_short", 7, 2),
            completed("e_join", 5, 1),
        ]);
        assert!(ready_keys(&diamond_loop(None), &state).is_empty());
    }

    #[test]
    fn test_loop_join_waits_for_a_branch_step_about_to_run() {
        // b_long1 just completed round 2 (8): c_long2 (4) is about to run on
        // it, so the join still waits; only c_long2 is ready
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("a_head", 6, 2),
            completed("b_long1", 8, 2),
            completed("c_long2", 4, 1),
            completed("d_short", 7, 2),
            completed("e_join", 5, 1),
        ]);
        assert_eq!(ready_keys(&diamond_loop(None), &state), vec!["c_long2"]);
    }

    #[test]
    fn test_loop_join_runs_once_the_round_is_done() {
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("a_head", 6, 2),
            completed("b_long1", 8, 2),
            completed("c_long2", 9, 2),
            completed("d_short", 7, 2),
            completed("e_join", 5, 1),
        ]);
        assert_eq!(ready_keys(&diamond_loop(None), &state), vec!["e_join"]);
    }

    #[test]
    fn test_loop_join_does_not_wait_for_a_branch_whose_condition_is_false() {
        // d_short ran in round 1 (3) but its condition is false now: it stays
        // Completed from round 1 and won't run, so it doesn't hold the join
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("a_head", 6, 2),
            completed("b_long1", 7, 2),
            completed("c_long2", 8, 2),
            completed("d_short", 3, 1),
            completed("e_join", 5, 1),
        ]);
        let definition = diamond_loop(Some("{{ a_head.status == 'skipped' }}"));
        assert_eq!(ready_keys(&definition, &state), vec!["e_join"]);
    }

    #[test]
    fn test_activities_of_another_loop_never_hold_a_member_back() {
        // Loop 1 (a_head ⇄ b_tail) is upstream of loop 2 (c_head ⇄ d_tail),
        // but not in it: loop 1's head running must not hold loop 2's head
        let definition = WorkflowDefinition {
            name: "sequential".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("start", None),
                loop_def("a_head", vec![rel("start", false), rel("b_tail", true)]),
                loop_def("b_tail", vec![rel("a_head", false)]),
                loop_def("c_head", vec![rel("b_tail", false), rel("d_tail", true)]),
                loop_def("d_tail", vec![rel("c_head", false)]),
            ],
        };
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            with_round_status(completed("a_head", 2, 2), WorkflowActivityStatus::Pending),
            completed("b_tail", 4, 2),
            completed("c_head", 3, 1),
            completed("d_tail", 5, 1),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["c_head"]);
    }

    #[test]
    fn test_members_on_a_forward_cycle_never_hold_each_other_back() {
        // A definition whose back-edge marking left a forward cycle (x ⇄ y,
        // neither marked): each is upstream of the other, so neither may hold
        // the other back, or both would wait forever
        let definition = WorkflowDefinition {
            name: "forward_cycle".to_string(),
            settings: None,
            activities: vec![
                loop_def("x", vec![rel("y", false), rel("x", true)]),
                loop_def("y", vec![rel("x", false), rel("y", true)]),
            ],
        };
        let state = make_workflow_state(vec![completed("x", 1, 1), completed("y", 2, 1)]);
        assert_eq!(ready_keys(&definition, &state), vec!["x", "y"]);
    }

    // ============================================================================
    // A loop whose way in is closed is skipped (#38)
    // ============================================================================

    fn rel_if(key: &str, condition: &str) -> ActivityRelationship {
        ActivityRelationship {
            activity_key: key.to_string(),
            conditions: Some(vec![condition.to_string()]),
            is_back_edge: false,
        }
    }

    /// gate → porter (conditional, a self-loop) → lobby
    fn gated_self_loop() -> WorkflowDefinition {
        WorkflowDefinition {
            name: "gated".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("gate", None),
                loop_def(
                    "porter",
                    vec![
                        rel_if("gate", "{{ gate.status == 'skipped' }}"),
                        rel("porter", true),
                    ],
                ),
                make_activity_def("lobby", Some(vec![rel("porter", false)])),
            ],
        }
    }

    fn skipped_keys(definition: &WorkflowDefinition, state: &WorkflowState) -> Vec<String> {
        let mut keys: Vec<String> = find_skipped_activities(definition, state)
            .unwrap()
            .into_iter()
            .map(|a| a.key.clone())
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn test_back_edge_does_not_let_a_loop_in_on_its_first_round() {
        // gate completed, so the condition on it is false
        let definition = gated_self_loop();
        let state = make_workflow_state(vec![
            completed("gate", 1, 0),
            make_activity_state("porter", WorkflowActivityStatus::NotScheduled),
            make_activity_state("lobby", WorkflowActivityStatus::NotScheduled),
        ]);
        assert!(ready_keys(&definition, &state).is_empty());
        assert_eq!(skipped_keys(&definition, &state), vec!["porter"]);
    }

    #[test]
    fn test_back_edge_does_not_keep_a_loop_behind_a_skipped_step_waiting() {
        // porter depends on gate without a condition, and gate was skipped
        let mut definition = gated_self_loop();
        definition.activities[1] =
            loop_def("porter", vec![rel("gate", false), rel("porter", true)]);
        let state = make_workflow_state(vec![
            make_activity_state("gate", WorkflowActivityStatus::Skipped),
            make_activity_state("porter", WorkflowActivityStatus::NotScheduled),
            make_activity_state("lobby", WorkflowActivityStatus::NotScheduled),
        ]);
        assert!(ready_keys(&definition, &state).is_empty());
        assert_eq!(skipped_keys(&definition, &state), vec!["porter"]);
    }

    #[test]
    fn test_loop_with_an_open_entry_runs_its_first_round() {
        let mut definition = gated_self_loop();
        definition.activities[1] = loop_def(
            "porter",
            vec![
                rel_if("gate", "{{ gate.status == 'completed' }}"),
                rel("porter", true),
            ],
        );
        let state = make_workflow_state(vec![
            completed("gate", 1, 0),
            make_activity_state("porter", WorkflowActivityStatus::NotScheduled),
            make_activity_state("lobby", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["porter"]);
    }

    #[test]
    fn test_loop_with_only_back_edges_starts_with_the_workflow() {
        // head ⇄ tail and nothing outside: the head is ready at once, the
        // tail waits for it, and neither is skipped
        let definition = WorkflowDefinition {
            name: "from_start".to_string(),
            settings: None,
            activities: vec![
                loop_def("head", vec![rel("tail", true)]),
                loop_def("tail", vec![rel("head", false)]),
            ],
        };
        let state = make_workflow_state(vec![
            make_activity_state("head", WorkflowActivityStatus::NotScheduled),
            make_activity_state("tail", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["head"]);
        assert!(skipped_keys(&definition, &state).is_empty());
    }

    #[test]
    fn test_skipped_loop_head_cascades_to_its_tail() {
        // The head was skipped on its way in: the tail, depending on the head
        // inside the same loop, is skipped at once
        let definition = WorkflowDefinition {
            name: "cascade".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("gate", None),
                loop_def("head", vec![rel("gate", false), rel("tail", true)]),
                loop_def("tail", vec![rel("head", false)]),
            ],
        };
        let state = make_workflow_state(vec![
            make_activity_state("gate", WorkflowActivityStatus::Skipped),
            make_activity_state("head", WorkflowActivityStatus::Skipped),
            make_activity_state("tail", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(skipped_keys(&definition, &state), vec!["tail"]);
    }

    #[test]
    fn test_loop_head_after_another_loop_waits_for_it_before_being_skipped() {
        // counter is a self-loop going round again; spender's entry condition
        // on it is false for now, but a later round may make it true
        let definition = WorkflowDefinition {
            name: "loop_after_loop".to_string(),
            settings: None,
            activities: vec![
                loop_def("counter", vec![rel("counter", true)]),
                loop_def(
                    "spender",
                    vec![
                        rel_if("counter", "{{ counter.status == 'skipped' }}"),
                        rel("spender", true),
                    ],
                ),
            ],
        };
        let running = make_workflow_state(vec![
            with_status("counter", 1, WorkflowActivityStatus::Pending),
            make_activity_state("spender", WorkflowActivityStatus::NotScheduled),
        ]);
        assert!(skipped_keys(&definition, &running).is_empty());

        let ended = make_workflow_state(vec![
            completed("counter", 3, 3),
            make_activity_state("spender", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(skipped_keys(&definition, &ended), vec!["spender"]);
    }

    #[test]
    fn test_later_rounds_still_follow_the_back_edge() {
        // porter has run a round: its back-edge decides, whatever its entry
        // condition says now
        let definition = gated_self_loop();
        let state = make_workflow_state(vec![
            completed("gate", 1, 0),
            completed("porter", 2, 1),
            make_activity_state("lobby", WorkflowActivityStatus::NotScheduled),
        ]);
        let ready = ready_keys(&definition, &state);
        assert!(ready.contains(&"porter".to_string()), "{ready:?}");
    }

    // ============================================================================
    // An activity after a loop waits for the loop to end (#40)
    // ============================================================================

    /// start → head ⇄ tail (head holds the back-edge, limit 3), and `after`,
    /// which depends on the tail with no condition
    fn loop_with_step_after() -> WorkflowDefinition {
        let mut definition = two_step_loop();
        definition.activities[1].iteration_limit = Some(3);
        definition
            .activities
            .push(make_activity_def("after", Some(vec![rel("tail", false)])));
        definition
    }

    #[test]
    fn test_step_after_a_loop_waits_while_the_loop_goes_another_round() {
        let definition = loop_with_step_after();
        // Round 1 is done: the head is about to go again, so `after` waits
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 2, 1),
            completed("tail", 3, 1),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["head"]);
    }

    #[test]
    fn test_step_after_a_loop_waits_while_a_loop_step_is_in_flight() {
        let definition = loop_with_step_after();
        for status in [
            WorkflowActivityStatus::Pending,
            WorkflowActivityStatus::Running,
            WorkflowActivityStatus::Waiting,
        ] {
            let state = make_workflow_state(vec![
                completed("start", 1, 0),
                with_status("head", 4, status),
                completed("tail", 3, 1),
                make_activity_state("after", WorkflowActivityStatus::NotScheduled),
            ]);
            assert!(
                ready_keys(&definition, &state).is_empty(),
                "head {status:?}"
            );
        }
    }

    #[test]
    fn test_step_after_a_loop_runs_once_the_loop_has_ended() {
        let definition = loop_with_step_after();
        // The head has used its iteration_limit: the loop is over
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 6, 3),
            completed("tail", 7, 3),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["after"]);
    }

    #[test]
    fn test_step_after_a_self_loop_waits_for_its_last_round() {
        let definition = WorkflowDefinition {
            name: "self_loop".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    iteration_limit: Some(2),
                    ..loop_def("spinner", vec![rel("spinner", true)])
                },
                make_activity_def("after", Some(vec![rel("spinner", false)])),
            ],
        };
        let going = make_workflow_state(vec![
            completed("spinner", 1, 1),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &going), vec!["spinner"]);

        let ended = make_workflow_state(vec![
            completed("spinner", 2, 2),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &ended), vec!["after"]);
    }

    #[test]
    fn test_another_loop_never_holds_a_step_after_a_loop_back() {
        // `poller` is a separate self-loop, still running: `after` follows
        // the head ⇄ tail loop only, which has ended
        let mut definition = loop_with_step_after();
        definition
            .activities
            .push(loop_def("poller", vec![rel("poller", true)]));
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 6, 3),
            completed("tail", 7, 3),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
            with_status("poller", 8, WorkflowActivityStatus::Running),
        ]);
        assert_eq!(ready_keys(&definition, &state), vec!["after"]);
    }

    #[test]
    fn test_loop_head_after_a_loop_waits_for_it_to_end() {
        // A later loop's head that depends on this loop's tail with no
        // condition starts once this loop has ended, not after its first round
        let mut definition = loop_with_step_after();
        definition.activities[3] =
            loop_def("after", vec![rel("tail", false), rel("after_tail", true)]);
        definition
            .activities
            .push(loop_def("after_tail", vec![rel("after", false)]));
        let going = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 2, 1),
            completed("tail", 3, 1),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
            make_activity_state("after_tail", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &going), vec!["head"]);

        let ended = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 6, 3),
            completed("tail", 7, 3),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
            make_activity_state("after_tail", WorkflowActivityStatus::NotScheduled),
        ]);
        assert_eq!(ready_keys(&definition, &ended), vec!["after"]);
    }

    #[test]
    fn test_held_step_after_a_loop_is_not_skipped() {
        // Held back while the loop runs, `after` is ready, not skippable
        let definition = loop_with_step_after();
        let state = make_workflow_state(vec![
            completed("start", 1, 0),
            completed("head", 2, 1),
            completed("tail", 3, 1),
            make_activity_state("after", WorkflowActivityStatus::NotScheduled),
        ]);
        assert!(
            find_skipped_activities(&definition, &state)
                .unwrap()
                .is_empty()
        );
    }

    // ============================================================================
    // A conditional dependency requires its prerequisite to have completed,
    // unless a condition reads the prerequisite's status (#78)
    // ============================================================================

    fn conditional(key: &str, condition: &str) -> ActivityRelationship {
        ActivityRelationship {
            activity_key: key.to_string(),
            conditions: Some(vec![condition.to_string()]),
            is_back_edge: false,
        }
    }

    /// `render`, then `publish` on `render` with the given conditional
    /// dependencies; `render` in `render_status`
    fn publish_after_render(
        depends_on: Vec<ActivityRelationship>,
        render_status: WorkflowActivityStatus,
    ) -> (WorkflowDefinition, WorkflowState) {
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("render", None),
                make_activity_def("other", None),
                make_activity_def("publish", Some(depends_on)),
            ],
        };
        let mut state = make_workflow_state(vec![
            make_activity_state("render", render_status),
            make_activity_state("other", WorkflowActivityStatus::Failed),
            make_activity_state("publish", WorkflowActivityStatus::NotScheduled),
        ]);
        state.input = serde_json::json!({"publish": true});
        (definition, state)
    }

    fn keys(activities: &[&ActivityDefinition]) -> Vec<String> {
        activities.iter().map(|a| a.key.clone()).collect()
    }

    #[test]
    fn test_condition_without_status_requires_completed_prerequisite() {
        for render in [
            WorkflowActivityStatus::Failed,
            WorkflowActivityStatus::Skipped,
        ] {
            let (definition, state) =
                publish_after_render(vec![conditional("render", "{{ INPUT.publish }}")], render);
            assert!(
                find_ready_activities(&definition, &state)
                    .unwrap()
                    .is_empty(),
                "publish ran after render was {render:?}"
            );
            assert_eq!(
                keys(&find_skipped_activities(&definition, &state).unwrap()),
                ["publish"]
            );
        }
    }

    #[test]
    fn test_condition_without_status_runs_after_completed_prerequisite() {
        let (definition, state) = publish_after_render(
            vec![conditional("render", "{{ INPUT.publish }}")],
            WorkflowActivityStatus::Completed,
        );
        assert_eq!(
            keys(&find_ready_activities(&definition, &state).unwrap()),
            ["publish"]
        );
    }

    #[test]
    fn test_condition_reading_prerequisite_status_runs_after_failure_or_skip() {
        for (render, condition) in [
            (
                WorkflowActivityStatus::Failed,
                "{{ render.status == 'failed' }}",
            ),
            (
                WorkflowActivityStatus::Skipped,
                "{{ render.status == 'skipped' }}",
            ),
            (
                WorkflowActivityStatus::Failed,
                "{{ render.status | upper == 'FAILED' }}",
            ),
            (
                WorkflowActivityStatus::Failed,
                "{% if render.status != 'completed' %}true{% endif %}",
            ),
        ] {
            let (definition, state) =
                publish_after_render(vec![conditional("render", condition)], render);
            assert_eq!(
                keys(&find_ready_activities(&definition, &state).unwrap()),
                ["publish"],
                "{condition}"
            );
        }
    }

    #[test]
    fn test_condition_reading_another_steps_status_does_not_opt_out() {
        let (definition, state) = publish_after_render(
            vec![conditional("render", "{{ other.status == 'failed' }}")],
            WorkflowActivityStatus::Failed,
        );
        assert!(
            find_ready_activities(&definition, &state)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            keys(&find_skipped_activities(&definition, &state).unwrap()),
            ["publish"]
        );
    }

    #[test]
    fn test_condition_on_failed_prerequisite_result_skips_without_template_error() {
        for render in [
            WorkflowActivityStatus::Failed,
            WorkflowActivityStatus::Skipped,
        ] {
            let (definition, state) = publish_after_render(
                vec![conditional("render", "{{ render.result.ok == true }}")],
                render,
            );
            let (skipped, unresolvable) =
                find_skipped_or_unresolvable_activities(&definition, &state).unwrap();
            assert_eq!(keys(&skipped), ["publish"]);
            assert!(unresolvable.is_empty(), "{render:?}");
        }
    }

    #[test]
    fn test_another_applicable_dependency_runs_the_step_after_a_failure() {
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                make_activity_def("render", None),
                make_activity_def("fallback", None),
                make_activity_def(
                    "publish",
                    Some(vec![
                        conditional("render", "{{ INPUT.publish }}"),
                        conditional("fallback", "{{ INPUT.publish }}"),
                    ]),
                ),
            ],
        };
        let mut state = make_workflow_state(vec![
            make_activity_state("render", WorkflowActivityStatus::Failed),
            make_activity_state("fallback", WorkflowActivityStatus::Completed),
            make_activity_state("publish", WorkflowActivityStatus::NotScheduled),
        ]);
        state.input = serde_json::json!({"publish": true});
        assert_eq!(
            keys(&find_ready_activities(&definition, &state).unwrap()),
            ["publish"]
        );
    }

    // ============================================================================
    // What a workflow's success is, and when it can no longer be reached (#83)
    // ============================================================================

    use WorkflowActivityStatus::{Completed, Failed, NotScheduled, Pending, Skipped};

    /// `draft`, then `deliver` on it; `extra` on its own; `note` on `extra`
    /// if `INPUT.note`. With `success` as its `settings.success`, if given.
    fn workflow_with_success(
        success: Option<(&[&str], &[&str])>,
        statuses: [WorkflowActivityStatus; 4],
    ) -> (WorkflowDefinition, WorkflowState) {
        let names = |keys: &[&str]| {
            (!keys.is_empty()).then(|| keys.iter().map(|k| k.to_string()).collect())
        };
        let definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: success.map(|(all_of, any_of)| crate::workflow::WorkflowSettings {
                success: Some(crate::workflow::SuccessSettings {
                    all_of: names(all_of),
                    any_of: names(any_of),
                }),
                ..Default::default()
            }),
            activities: vec![
                make_activity_def("draft", None),
                make_activity_def(
                    "deliver",
                    Some(vec![ActivityRelationship {
                        activity_key: "draft".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                ),
                make_activity_def("extra", None),
                make_activity_def("note", Some(vec![conditional("extra", "{{ INPUT.note }}")])),
            ],
        };
        let [draft, deliver, extra, note] = statuses;
        let mut state = make_workflow_state(vec![
            make_activity_state("draft", draft),
            make_activity_state("deliver", deliver),
            make_activity_state("extra", extra),
            make_activity_state("note", note),
        ]);
        state.input = serde_json::json!({"note": false});
        (definition, state)
    }

    fn out_of_reach(
        success: Option<(&[&str], &[&str])>,
        statuses: [WorkflowActivityStatus; 4],
    ) -> Option<String> {
        let (definition, state) = workflow_with_success(success, statuses);
        success_out_of_reach(&definition, &state).unwrap()
    }

    fn met(success: Option<(&[&str], &[&str])>, statuses: [WorkflowActivityStatus; 4]) -> bool {
        let (definition, state) = workflow_with_success(success, statuses);
        is_success_met(&definition, &state)
    }

    #[test]
    fn test_without_success_any_failure_puts_it_out_of_reach() {
        assert_eq!(
            out_of_reach(None, [Completed, Pending, Pending, NotScheduled]),
            None
        );
        // A skip is not a failure
        assert_eq!(
            out_of_reach(None, [Completed, Completed, Completed, Skipped]),
            None
        );
        assert_eq!(
            out_of_reach(None, [Completed, Pending, Failed, NotScheduled]),
            Some(ACTIVITIES_FAILED.to_string())
        );
    }

    #[test]
    fn test_without_success_it_is_met_when_nothing_failed() {
        assert!(met(None, [Completed, Completed, Completed, Skipped]));
        assert!(!met(None, [Completed, Completed, Failed, Skipped]));
    }

    #[test]
    fn test_all_of_is_out_of_reach_when_a_named_activity_failed_or_was_skipped() {
        let success = Some((&["deliver"][..], &[][..]));
        // An activity it does not name failed: still in reach
        assert_eq!(
            out_of_reach(success, [Completed, Pending, Failed, NotScheduled]),
            None
        );
        assert_eq!(
            out_of_reach(success, [Completed, Failed, Pending, NotScheduled]),
            Some(ACTIVITIES_FAILED.to_string())
        );
        assert_eq!(
            out_of_reach(success, [Completed, Skipped, Pending, NotScheduled]),
            Some("The success condition was not met: `deliver` did not complete".to_string())
        );
    }

    /// `draft` failed, so `deliver` will be skipped by the next skip pass:
    /// that counts before it is applied
    #[test]
    fn test_all_of_counts_the_skips_a_failure_will_cause() {
        let success = Some((&["deliver"][..], &[][..]));
        let (definition, state) =
            workflow_with_success(success, [Failed, NotScheduled, Pending, NotScheduled]);

        assert_eq!(
            success_out_of_reach(&definition, &state).unwrap(),
            Some(ACTIVITIES_FAILED.to_string())
        );
        // The state itself is not changed
        assert_eq!(state.activities["deliver"].status, NotScheduled);
    }

    /// A named activity on a branch not taken: nothing failed, and the
    /// reason names it
    #[test]
    fn test_all_of_counts_a_skip_with_nothing_failed() {
        let success = Some((&["deliver", "note"][..], &[][..]));
        assert_eq!(
            out_of_reach(success, [Completed, Completed, Completed, NotScheduled]),
            Some("The success condition was not met: `note` did not complete".to_string())
        );
    }

    #[test]
    fn test_any_of_is_out_of_reach_only_when_every_named_activity_is() {
        let success = Some((&[][..], &["deliver", "extra"][..]));
        assert_eq!(
            out_of_reach(success, [Completed, Failed, Pending, NotScheduled]),
            None
        );
        assert_eq!(
            out_of_reach(success, [Completed, Failed, Failed, NotScheduled]),
            Some(ACTIVITIES_FAILED.to_string())
        );
        assert_eq!(
            out_of_reach(success, [Completed, Skipped, Skipped, Skipped]),
            Some(
                "The success condition was not met: `deliver`, `extra` did not complete"
                    .to_string()
            )
        );
    }

    #[test]
    fn test_success_is_met_by_what_it_names() {
        let all_of = Some((&["deliver"][..], &[][..]));
        assert!(met(all_of, [Completed, Completed, Failed, Skipped]));
        assert!(!met(all_of, [Completed, Skipped, Completed, Skipped]));
        assert!(!met(all_of, [Completed, Pending, Completed, Skipped]));

        let any_of = Some((&[][..], &["deliver", "extra"][..]));
        assert!(met(any_of, [Completed, Failed, Completed, Skipped]));
        assert!(!met(any_of, [Failed, Skipped, Failed, Skipped]));

        // Both given: both must hold
        let both = Some((&["draft"][..], &["deliver", "extra"][..]));
        assert!(met(both, [Completed, Failed, Completed, Skipped]));
        assert!(!met(both, [Failed, Skipped, Completed, Skipped]));
        assert!(!met(both, [Completed, Failed, Failed, Skipped]));
    }
}
