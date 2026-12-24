use super::outputs::ActivityOutputDefinition;
use chrono::{DateTime, NaiveDateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Workflow definition (user-provided, without version)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    /// Workflow name (unique per version)
    pub name: String,

    /// Activities in the workflow
    pub activities: Vec<ActivityDefinition>,

    /// Workflow-level settings (timeout, retries, budget)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<WorkflowSettings>,
}

impl WorkflowDefinition {
    /// Parse workflow definition from YAML string
    ///
    /// A key that a definition does not have is refused, wherever it is
    /// written outside an activity's `parameters` (see `unknown_keys`).
    pub fn from_yaml(yaml: &str) -> Result<Self, ValidationError> {
        let parse_error = |e| ValidationError::SingleError(format!("Failed to parse YAML: {}", e));
        let definition: WorkflowDefinition = serde_yaml::from_str(yaml).map_err(parse_error)?;
        let source: serde_json::Value = serde_yaml::from_str(yaml).map_err(parse_error)?;

        definition.checked(unknown_keys(&source))
    }

    /// Parse workflow definition from JSON string
    ///
    /// A key that a definition does not have is refused, wherever it is
    /// written outside an activity's `parameters` (see `unknown_keys`).
    pub fn from_json(json: &str) -> Result<Self, ValidationError> {
        let parse_error = |e| ValidationError::SingleError(format!("Failed to parse JSON: {}", e));
        let definition: WorkflowDefinition = serde_json::from_str(json).map_err(parse_error)?;
        let source: serde_json::Value = serde_json::from_str(json).map_err(parse_error)?;

        definition.checked(unknown_keys(&source))
    }

    /// Validate and normalize a definition just parsed. `errors` are those
    /// already found in its source; they are reported with validation's own.
    fn checked(mut self, mut errors: ValidationErrors) -> Result<Self, ValidationError> {
        match self.validate() {
            Ok(()) => {}
            Err(ValidationError::MultipleErrors(found)) => errors.merge(found),
            Err(single) => return Err(single),
        }
        if !errors.is_empty() {
            return Err(ValidationError::MultipleErrors(errors));
        }
        self.normalize();
        Ok(self)
    }

    /// The retry policy an activity is queued with: its own `settings.retry`
    /// or, when it has none, the workflow's `settings.max_retries` with the
    /// default backoff. `None` when the definition gives neither: the queue's
    /// default applies (`KRUXIAFLOW_QUEUE_DEFAULT_MAX_RETRIES`).
    pub fn retry_policy_for(&self, activity: &ActivityDefinition) -> Option<RetryPolicy> {
        let own = activity.settings.as_ref().and_then(|s| s.retry.clone());
        own.or_else(|| {
            let max_retries = self.settings.as_ref()?.max_retries?;
            Some(RetryPolicy {
                // `max_retries` counts the tries after the first,
                // `max_attempts` all of them
                max_attempts: max_retries.saturating_add(1),
                ..RetryPolicy::default()
            })
        })
    }

    /// Serialize workflow definition to YAML string
    pub fn to_yaml(&self) -> Result<String, ValidationError> {
        serde_yaml::to_string(self).map_err(|e| {
            ValidationError::SingleError(format!("Failed to serialize to YAML: {}", e))
        })
    }

    /// Serialize workflow definition to JSON string
    pub fn to_json(&self) -> Result<String, ValidationError> {
        serde_json::to_string_pretty(self).map_err(|e| {
            ValidationError::SingleError(format!("Failed to serialize to JSON: {}", e))
        })
    }

    /// Compute a SHA-256 hash of the normalized definition content.
    /// Used for idempotent deployment comparison.
    ///
    /// The hash is computed from a normalized JSON representation that:
    /// - Excludes version and created_at metadata (these vary per deployment)
    /// - Uses sorted keys for deterministic serialization
    /// - Includes name and activities
    ///
    /// Returns raw 32-byte hash (stored as BYTEA in PostgreSQL).
    /// Two definitions with the same content_hash are considered identical.
    pub fn content_hash(&self) -> Vec<u8> {
        use sha2::{Digest, Sha256};

        // Create normalized representation (excludes version, created_at)
        // Note: serde_json serializes keys in their struct definition order,
        // and we use BTreeMap-like ordering for the JSON object
        let mut normalized = serde_json::json!({
            "activities": &self.activities,
            "name": &self.name,
        });

        // Include settings only when present so definitions without settings
        // keep their pre-existing content hashes (idempotent redeploys)
        if let Some(settings) = &self.settings {
            normalized["settings"] = serde_json::json!(settings);
        }

        // Serialize deterministically (serde_json sorts object keys)
        let canonical =
            serde_json::to_string(&normalized).expect("WorkflowDefinition should always serialize");

        // Compute SHA-256 hash
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        hasher.finalize().to_vec()
    }

    /// Validate workflow definition structure and compute metadata
    pub fn validate(&mut self) -> Result<(), ValidationError> {
        let mut errors = ValidationErrors::new();

        // Validate workflow name
        if self.name.is_empty() {
            errors.add("name", "Workflow name cannot be empty");
        }
        if !is_valid_identifier(&self.name) {
            errors.add(
                "name",
                "Workflow name must be a valid identifier (alphanumeric, hyphens, underscores)",
            );
        }

        // Validate activities
        if self.activities.is_empty() {
            errors.add("activities", "Workflow must have at least one activity");
        }

        // Check for duplicate activity keys
        let mut activity_keys = HashSet::new();
        for (idx, activity) in self.activities.iter().enumerate() {
            if !activity_keys.insert(&activity.key) {
                errors.add(
                    &format!("activities[{}].key", idx),
                    &format!("Duplicate activity key: {}", activity.key),
                );
            }

            // Validate activity structure
            if let Err(e) = self.validate_activity(activity, idx) {
                errors.merge(e);
            }
        }

        // Validate graph structure (references, then check for loops vs cycles)
        if let Err(e) = self.validate_graph(&activity_keys) {
            errors.merge(e);
        }

        errors.merge(self.validate_success(&activity_keys));

        // Detect loops (back-edges) and mark activities/dependencies
        // This happens after basic validation passes
        if errors.is_empty() {
            match self.detect_and_validate_loops() {
                Ok(_) => {}
                Err(e) => errors.merge(e),
            }
        }

        // A dependency that can apply only after a failure that fails the
        // workflow can never apply (#83). Read from the definition as the
        // orchestrator sees it: every dependency in a `depends_on`
        if errors.is_empty() {
            let mut normalized = self.clone();
            normalized.normalize();
            errors.merge(super::success::failure_conditions_that_cannot_apply(
                &normalized,
            ));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(ValidationError::MultipleErrors(errors))
        }
    }

    /// Validate `settings.success` (#83): it names at least one activity, a
    /// list that is given is not empty, and every name is an activity's key.
    fn validate_success(&self, activity_keys: &HashSet<&String>) -> ValidationErrors {
        let mut errors = ValidationErrors::new();
        let Some(success) = self.settings.as_ref().and_then(|s| s.success.as_ref()) else {
            return errors;
        };

        if success.all_of.is_none() && success.any_of.is_none() {
            errors.add(
                "settings.success",
                "`success` names the activities whose completion makes the workflow a success: \
                 give `all_of`, `any_of` or both",
            );
        }
        for (list, names) in [("all_of", &success.all_of), ("any_of", &success.any_of)] {
            let Some(names) = names else { continue };
            let field = format!("settings.success.{list}");
            if names.is_empty() {
                errors.add(
                    &field,
                    &format!("`{list}` must name at least one activity; leave it out otherwise"),
                );
            }
            for name in names {
                if !activity_keys.contains(name) {
                    errors.add(
                        &field,
                        &format!("`{name}` is not an activity of this workflow"),
                    );
                }
            }
        }

        errors
    }

    /// Validate individual activity
    fn validate_activity(
        &self,
        activity: &ActivityDefinition,
        idx: usize,
    ) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();

        // Validate activity key
        if activity.key.is_empty() {
            errors.add(
                &format!("activities[{}].key", idx),
                "Activity key cannot be empty",
            );
        }
        if !is_valid_identifier(&activity.key) {
            errors.add(
                &format!("activities[{}].key", idx),
                "Activity key must be a valid identifier",
            );
        }

        // Validate worker
        if activity.worker.is_empty() {
            errors.add(
                &format!("activities[{}].worker", idx),
                "Activity worker cannot be empty",
            );
        }

        // Validate scheduling settings
        if let Some(settings) = &activity.settings
            && let Err(e) = validate_activity_settings(settings, &activity.key)
        {
            errors.merge(e);
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Validate directed graph structure
    fn validate_graph(&self, activity_keys: &HashSet<&String>) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();

        // Build adjacency list for cycle detection
        let mut graph: HashMap<&str, Vec<&str>> = HashMap::new();
        for activity in &self.activities {
            graph.entry(activity.key.as_str()).or_default();
        }

        // Validate all activity references
        // Note: Validation happens before normalization, so we check both fields
        for activity in &self.activities {
            // Validate depends_on references
            if let Some(depends_on) = &activity.depends_on {
                for rel in depends_on {
                    if !activity_keys.contains(&rel.activity_key) {
                        errors.add(
                            &format!("activity.{}.depends_on", activity.key),
                            &format!("Referenced activity not found: {}", rel.activity_key),
                        );
                    } else {
                        // Add edge: dependency -> current
                        graph
                            .get_mut(rel.activity_key.as_str())
                            .unwrap()
                            .push(activity.key.as_str());
                    }
                }
            }

            // Validate dependency_of references (before normalization clears them)
            if let Some(dependency_of) = &activity.dependency_of {
                for rel in dependency_of {
                    if !activity_keys.contains(&rel.activity_key) {
                        errors.add(
                            &format!("activity.{}.dependency_of", activity.key),
                            &format!("Referenced activity not found: {}", rel.activity_key),
                        );
                    } else {
                        // Add edge: current -> dependent
                        graph
                            .get_mut(activity.key.as_str())
                            .unwrap()
                            .push(rel.activity_key.as_str());
                    }
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Detect loops (back-edges) in the workflow graph and validate them
    /// Also marks is_loop_activity and is_back_edge metadata for orchestrator performance
    fn detect_and_validate_loops(&mut self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();

        // Loop metadata is computed here, never taken from the input (an
        // exported definition carries its stored markings) (#26)
        for activity in &mut self.activities {
            activity.is_loop_activity = false;
            for dep in activity
                .depends_on
                .iter_mut()
                .chain(activity.dependency_of.iter_mut())
                .flatten()
            {
                dep.is_back_edge = false;
            }
        }

        // Perform topological sort to identify back-edges
        // Back-edges are edges from later to earlier in topological order
        let loops = match self.detect_loops() {
            Ok(loops) => loops,
            Err(e) => {
                errors.add("activities", &e);
                return Err(errors);
            }
        };

        // Every activity on a cycle is a loop member, not only the back-edge's
        // two endpoints: in a loop of three or more steps the middle steps must
        // also run again each round (#18). A member is reachable going forward
        // from the back-edge's target and can reach its source.
        let members = loop_members(&self.activities, &loops);
        for activity in &mut self.activities {
            if members.contains(activity.key.as_str()) {
                activity.is_loop_activity = true;
            }
        }

        // Mark activities and dependencies that participate in loops (cache for orchestrator hot path)
        for loop_edge in &loops {
            // Mark both activities in the loop
            for activity in &mut self.activities {
                if activity.key == loop_edge.from || activity.key == loop_edge.to {
                    activity.is_loop_activity = true;
                }

                // Mark the specific dependency that is the back-edge
                // LoopEdge represents the graph edge from -> to
                // In dependency notation: edge A->B means "B depends_on A",
                // written either as `to.depends_on: [from]` or as
                // `from.dependency_of: [to]` (before normalization)
                if activity.key == loop_edge.to
                    && let Some(depends_on) = &mut activity.depends_on
                {
                    for dep in depends_on {
                        if dep.activity_key == loop_edge.from {
                            dep.is_back_edge = true;
                        }
                    }
                }
                if activity.key == loop_edge.from
                    && let Some(dependency_of) = &mut activity.dependency_of
                {
                    for dep in dependency_of {
                        if dep.activity_key == loop_edge.to {
                            dep.is_back_edge = true;
                        }
                    }
                }
            }
        }

        // Validate that loops have proper configuration
        for loop_edge in loops {
            if let Err(e) = self.validate_loop_edge(&loop_edge) {
                errors.merge(e);
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Detect back-edges (loops) in the workflow graph via topological sort
    fn detect_loops(&self) -> Result<Vec<LoopEdge>, String> {
        // Build adjacency list
        let mut graph: HashMap<&str, Vec<&str>> = HashMap::new();
        for activity in &self.activities {
            graph.entry(activity.key.as_str()).or_default();
        }

        // Add edges from dependencies (both depends_on and dependency_of, before normalization)
        for activity in &self.activities {
            if let Some(depends_on) = &activity.depends_on {
                for dep in depends_on {
                    graph
                        .get_mut(dep.activity_key.as_str())
                        .unwrap()
                        .push(activity.key.as_str());
                }
            }
            if let Some(dependency_of) = &activity.dependency_of {
                for dep in dependency_of {
                    graph
                        .get_mut(activity.key.as_str())
                        .unwrap()
                        .push(dep.activity_key.as_str());
                }
            }
        }

        // Visit dependents in the order they are written, whether the
        // dependency was written as `depends_on` or `dependency_of`, so the
        // back-edges found are the same before and after normalization (#26)
        let position: HashMap<&str, usize> = self
            .activities
            .iter()
            .enumerate()
            .map(|(idx, activity)| (activity.key.as_str(), idx))
            .collect();
        for dependents in graph.values_mut() {
            dependents.sort_by_key(|key| position.get(key).copied().unwrap_or(usize::MAX));
        }

        // Perform topological sort using Kahn's algorithm
        let sorted = match topological_sort_kahn(&graph) {
            Ok(sorted) => sorted,
            Err(_cycle) => {
                // There's a cycle - but we need to check if it's a valid loop
                // For now, if there's a cycle with no exit mechanism, it will be caught
                // during loop validation. We'll continue and try to identify back-edges.
                // If we can't do topological sort, fall back to DFS-based detection
                return self.detect_loops_via_dfs(&graph);
            }
        };

        let mut loops = Vec::new();

        // Build position map for quick lookup
        let position_map: HashMap<&str, usize> = sorted
            .iter()
            .enumerate()
            .map(|(idx, key)| (key.as_str(), idx))
            .collect();

        // Any edge from later to earlier in topo order is a back-edge
        // If activity depends_on dep, the dependency edge is dep → activity
        // A back-edge occurs when dep comes AFTER activity in topo order (creating a cycle)
        for activity in &self.activities {
            if let Some(depends_on) = &activity.depends_on {
                for dep in depends_on {
                    let from_pos = position_map.get(activity.key.as_str());
                    let to_pos = position_map.get(dep.activity_key.as_str());

                    if let (Some(&from_idx), Some(&to_idx)) = (from_pos, to_pos) {
                        // Back-edge: dependency comes AFTER the dependent activity in topo order
                        if to_idx > from_idx {
                            // Back-edge found (dependency points backward in topo order)
                            // The edge in the graph is dep → activity, so from should be dep
                            loops.push(LoopEdge {
                                from: dep.activity_key.clone(),
                                to: activity.key.clone(),
                                condition: dep.conditions.clone(),
                            });
                        }
                    }
                }
            }
        }

        Ok(loops)
    }

    /// Fallback loop detection using DFS when topological sort fails
    fn detect_loops_via_dfs(
        &self,
        graph: &HashMap<&str, Vec<&str>>,
    ) -> Result<Vec<LoopEdge>, String> {
        let mut loops = Vec::new();
        let mut visited = HashSet::new();
        let mut rec_stack = HashSet::new();

        // Find all back-edges using DFS, starting from the activities in the
        // order they are written. A loop is entered at its first written step
        // (or where an earlier step leads into it), so the back-edge is the
        // dependency that leads back there, whatever the keys are called (#26).
        for node in self.activities.iter().map(|activity| activity.key.as_str()) {
            if !visited.contains(node) {
                self.dfs_find_loops(node, graph, &mut visited, &mut rec_stack, &mut loops);
            }
        }

        if loops.is_empty() {
            // No loops found, but there was a cycle - this is an invalid cycle
            if let Some(cycle) = detect_cycle(graph) {
                return Err(format!(
                    "Workflow contains an invalid cycle (not a valid loop): {}",
                    cycle.join(" -> ")
                ));
            }
        }

        Ok(loops)
    }

    /// DFS helper to find back-edges (loops)
    fn dfs_find_loops<'a>(
        &'a self,
        node: &'a str,
        graph: &HashMap<&'a str, Vec<&'a str>>,
        visited: &mut HashSet<&'a str>,
        rec_stack: &mut HashSet<&'a str>,
        loops: &mut Vec<LoopEdge>,
    ) {
        visited.insert(node);
        rec_stack.insert(node);

        if let Some(neighbors) = graph.get(node) {
            for &neighbor in neighbors {
                if !visited.contains(neighbor) {
                    self.dfs_find_loops(neighbor, graph, visited, rec_stack, loops);
                } else if rec_stack.contains(neighbor) {
                    // Found a back-edge (loop): the DFS edge node -> neighbor,
                    // "neighbor depends_on node", leads back to a step already
                    // on the path, which was entered first in written order
                    let condition_forward = self.dependency_conditions(neighbor, node);

                    // In a two-step loop the reverse dependency, "node
                    // depends_on neighbor", closes the loop too. If only it has
                    // a condition, it is the back-edge (the loop's exit)
                    let condition_reverse = self.dependency_conditions(node, neighbor);

                    let (from, to, condition) =
                        if condition_forward.is_none() && condition_reverse.is_some() {
                            // back-edge: neighbor -> node
                            (neighbor.to_string(), node.to_string(), condition_reverse)
                        } else {
                            // back-edge: node -> neighbor, the DFS edge
                            (node.to_string(), neighbor.to_string(), condition_forward)
                        };

                    loops.push(LoopEdge {
                        from,
                        to,
                        condition,
                    });
                }
            }
        }

        rec_stack.remove(node);
    }

    /// Conditions on "`activity` depends on `dependency`", written either as
    /// `activity.depends_on` or as `dependency.dependency_of` (before
    /// normalization). None if there are none, or no such dependency.
    fn dependency_conditions(&self, activity: &str, dependency: &str) -> Option<Vec<String>> {
        let depends_on = self
            .activities
            .iter()
            .filter(|a| a.key == activity)
            .flat_map(|a| a.depends_on.iter().flatten())
            .filter(|dep| dep.activity_key == dependency);
        let dependency_of = self
            .activities
            .iter()
            .filter(|a| a.key == dependency)
            .flat_map(|a| a.dependency_of.iter().flatten())
            .filter(|dep| dep.activity_key == activity);
        depends_on
            .chain(dependency_of)
            .find_map(|dep| dep.conditions.clone())
    }

    /// Validate that a loop edge has proper configuration (exit mechanism)
    fn validate_loop_edge(&self, loop_edge: &LoopEdge) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();

        let from_activity = self.activities.iter().find(|a| a.key == loop_edge.from);
        let to_activity = self.activities.iter().find(|a| a.key == loop_edge.to);

        let from_activity = match from_activity {
            Some(a) => a,
            None => return Ok(()), // Activity not found, already caught by earlier validation
        };
        let to_activity = match to_activity {
            Some(a) => a,
            None => return Ok(()),
        };

        // Check if loop has exit condition
        let has_condition = loop_edge
            .condition
            .as_ref()
            .map(|c| !c.is_empty())
            .unwrap_or(false);

        // Check if loop has iteration limit (check both activity-level and settings-level)
        let has_iteration_limit = from_activity.iteration_limit.is_some()
            || to_activity.iteration_limit.is_some()
            || from_activity
                .settings
                .as_ref()
                .and_then(|s| s.iteration_limit)
                .is_some()
            || to_activity
                .settings
                .as_ref()
                .and_then(|s| s.iteration_limit)
                .is_some();

        // Loop MUST have at least one exit mechanism: condition OR iteration_limit OR both
        if !has_condition && !has_iteration_limit {
            errors.add(
                "activities",
                &format!(
                    "Workflow contains a cycle from '{}' to '{}' that must have at least one exit mechanism:\n\
                    - Exit condition: conditions: [\"{{{{evaluate.done == true}}}}\"]\n\
                    - Iteration limit: iteration_limit: 10\n\
                    - Or both (recommended for production)\n\n\
                    Examples:\n\
                    1) Fixed iterations: iteration_limit: 12\n\
                    2) Conditional: conditions: [\"{{{{status.canceled == false}}}}\"]\n\
                    3) Bounded conditional: iteration_limit: 10 AND conditions",
                    loop_edge.from, loop_edge.to
                ),
            );
        }

        // Recommend iteration_scoped for loop activities (warning only, not error)
        if !from_activity.iteration_scoped && !to_activity.iteration_scoped {
            tracing::warn!(
                "Loop from '{}' to '{}' does not use iteration_scoped. \
                Iteration limits will still be enforced, but only the latest outputs will be available. \
                Consider setting iteration_scoped: true to track results per iteration.",
                loop_edge.from,
                loop_edge.to
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Normalize the workflow definition by converting all dependency_of
    /// relationships into depends_on relationships.
    ///
    /// After normalization:
    /// - All activities have only depends_on populated (if they have dependencies)
    /// - All dependency_of fields are cleared
    /// - The dependency graph is represented in a single canonical form
    pub fn normalize(&mut self) {
        use std::collections::HashMap;

        // Build a map of activity_key -> dependencies to add
        let mut dependencies_to_add: HashMap<String, Vec<ActivityRelationship>> = HashMap::new();

        // Pass 1: For each activity with dependency_of,
        // record that those targets should depend on this activity
        for activity in &self.activities {
            if let Some(dependency_of_list) = &activity.dependency_of {
                for relationship in dependency_of_list {
                    // The target activity should depend on this activity
                    dependencies_to_add
                        .entry(relationship.activity_key.clone())
                        .or_default()
                        .push(ActivityRelationship {
                            activity_key: activity.key.clone(),
                            conditions: relationship.conditions.clone(),
                            // Computed during validation, which runs first
                            is_back_edge: relationship.is_back_edge,
                        });
                }
            }
        }

        // Pass 2: Add the computed dependencies to each activity's depends_on
        for activity in &mut self.activities {
            if let Some(new_deps) = dependencies_to_add.remove(&activity.key) {
                let depends_on = activity.depends_on.get_or_insert_with(Vec::new);
                depends_on.extend(new_deps);

                // Deduplicate (same activity might be referenced from both directions)
                depends_on.sort_by(|a, b| {
                    a.activity_key.cmp(&b.activity_key).then_with(|| {
                        format!("{:?}", a.conditions).cmp(&format!("{:?}", b.conditions))
                    })
                });
                depends_on.dedup_by(|a, b| {
                    a.activity_key == b.activity_key && a.conditions == b.conditions
                });
            }
        }

        // Pass 3: Clear all dependency_of fields (no longer needed)
        for activity in &mut self.activities {
            activity.dependency_of = None;
        }
    }
}

/// Helper for serde skip_serializing_if
fn is_false(b: &bool) -> bool {
    !b
}

/// Activity definition within a workflow
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityDefinition {
    /// Unique key for this activity within the workflow
    pub key: String,

    /// Activity worker type (e.g., "std", "custom-python")
    #[serde(default = "default_worker")]
    pub worker: String,

    /// Activity name within worker (e.g., "http_request", "postgres_query")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_name: Option<String>,

    /// Activity parameters (can include template expressions)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<HashMap<String, serde_json::Value>>,

    /// Activity output definitions (name and type)
    #[serde(rename = "outputs")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_definitions: Option<Vec<ActivityOutputDefinition>>,

    /// Activities that must complete before this one
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<ActivityRelationship>>,

    /// Activities that depend on this one (input only, cleared after normalization)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependency_of: Option<Vec<ActivityRelationship>>,

    /// Activity-level settings (timeout, retry, etc.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<ActivitySettings>,

    /// Whether to store separate outputs for each iteration
    #[serde(default)]
    pub iteration_scoped: bool,

    /// Maximum number of iterations (prevents infinite loops)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iteration_limit: Option<u32>,

    /// Cached metadata: whether this activity is part of a loop (has back-edge)
    /// Computed during validation, stored in database
    /// NOT specified in YAML (ignored if present)
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_loop_activity: bool,

    /// Token streaming configuration for LLM activities
    /// Supports shorthand `streaming: true` or detailed `streaming: { enabled: true }`
    #[serde(default, skip_serializing_if = "StreamingConfig::is_disabled")]
    pub streaming: StreamingConfig,
}

/// Relationship between activities (edge in the directed graph)
#[derive(Debug, Clone, Serialize)]
pub struct ActivityRelationship {
    /// Key of the related activity
    pub activity_key: String,

    /// Optional conditions that must be satisfied for this edge to activate
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<String>>,

    /// Cached metadata: whether this dependency is a back-edge (loop)
    /// Computed during validation, stored in database
    /// NOT specified in YAML (ignored if present)
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_back_edge: bool,
}

impl<'de> Deserialize<'de> for ActivityRelationship {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum ActivityRelationshipHelper {
            // Simple string: "activity_key"
            Simple(String),
            // Full object: {activity_key: "key", conditions: [...], is_back_edge: bool}
            // is_back_edge is computed during validation and stored in the database.
            // Its keys are also listed in RELATIONSHIP_KEYS: a key added here
            // and not there is refused in a definition's source
            Full {
                activity_key: String,
                #[serde(alias = "condition")]
                conditions: Option<ConditionOrConditions>,
                #[serde(default)]
                is_back_edge: bool,
            },
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum ConditionOrConditions {
            Single(String),
            Multiple(Vec<String>),
        }

        match ActivityRelationshipHelper::deserialize(deserializer)? {
            ActivityRelationshipHelper::Simple(activity_key) => Ok(ActivityRelationship {
                activity_key,
                conditions: None,
                is_back_edge: false, // Defaults to false for simple string syntax
            }),
            ActivityRelationshipHelper::Full {
                activity_key,
                conditions,
                is_back_edge,
            } => {
                let conditions = conditions.map(|c| match c {
                    ConditionOrConditions::Single(s) => vec![s],
                    ConditionOrConditions::Multiple(v) => v,
                });
                Ok(ActivityRelationship {
                    activity_key,
                    conditions,
                    is_back_edge, // Use the deserialized value (computed during validation)
                })
            }
        }
    }
}

/// Workflow-level settings
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkflowSettings {
    /// Maximum workflow execution time in seconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,

    /// How many times an activity that has no `retry` of its own is tried
    /// again after it fails retryably: 0 is one try and no more. The delay
    /// between tries is the default one (exponential, 2 s doubling, at most
    /// 300 s). Without it the queue's default applies
    /// (`KRUXIAFLOW_QUEUE_DEFAULT_MAX_RETRIES`, 3). See
    /// [`WorkflowDefinition::retry_policy_for`]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,

    /// Workflow-level budget limit
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSettings>,

    /// What success means for the workflow. Without it, the workflow has
    /// succeeded when no activity failed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success: Option<SuccessSettings>,
}

/// The activities whose completion makes a workflow a success (#83).
///
/// A workflow fails at the moment its success can no longer be reached, and
/// from then on nothing is scheduled:
///
/// - **Without this setting,** success is that no activity failed, so the
///   first activity to fail for good fails the workflow.
/// - **With it,** the failure of an activity the setting does not need is not
///   the workflow's failure. The workflow carries on, and a step conditioned
///   on that failure (`{{ step.status == 'failed' }}`) is a way for it still
///   to succeed. The workflow fails when an activity `all_of` names, or every
///   activity `any_of` names, has failed or been skipped.
///
/// The workflow ends `completed` when every activity has ended and the
/// setting holds: an activity it does not name may have failed.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SuccessSettings {
    /// Every one of these activities must complete
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_of: Option<Vec<String>>,

    /// At least one of these activities must complete
    #[serde(skip_serializing_if = "Option::is_none")]
    pub any_of: Option<Vec<String>>,
}

impl SuccessSettings {
    /// The activities `all_of` names
    pub fn all_of(&self) -> &[String] {
        self.all_of.as_deref().unwrap_or_default()
    }

    /// The activities `any_of` names
    pub fn any_of(&self) -> &[String] {
        self.any_of.as_deref().unwrap_or_default()
    }
}

/// Keys of a dependency written as a map. `ActivityRelationship` reads them
/// through a helper of its own, so they are listed here: keep the two in step.
const RELATIONSHIP_KEYS: &[&str] = &["activity_key", "conditions", "condition", "is_back_edge"];

/// Keys of an output written as a map (see `ActivityOutputDefinition`, which
/// also reads them through a helper of its own).
const OUTPUT_KEYS: &[&str] = &["name", "type"];

/// Keys the server works out for itself. A source may carry them, as an
/// exported definition does, and they are computed again; they are not
/// offered as keys to write.
const COMPUTED_KEYS: &[&str] = &["is_loop_activity", "is_back_edge"];

/// An error for every key in a definition's source that a definition does
/// not have.
///
/// Reading a definition into its structs drops every key they don't have, so
/// a definition that asks for something Kruxia Flow will not do
/// (`max_retries` on an activity, `timeout` for `timeout_seconds`, a
/// misspelt `depends_on`) would be accepted in silence (#87). The source is
/// read a second time, as plain JSON, only to find those keys, and
/// [`WorkflowDefinition::from_yaml`] and [`WorkflowDefinition::from_json`]
/// refuse a definition that has any. An activity's `parameters` are its
/// activity's business and are not looked at.
///
/// `streaming` under an activity's settings is refused with them: the
/// orchestrator fills that field in from the activity's own `streaming`, so
/// one written there would do nothing.
///
/// This is done when a definition is parsed from its source and not with
/// `deny_unknown_fields`, which would also apply to stored definitions and
/// queued activities: those must stay readable by a version that has a
/// key fewer.
fn unknown_keys(source: &serde_json::Value) -> ValidationErrors {
    let mut errors = ValidationErrors::new();

    let activity_keys = field_names::<ActivityDefinition>();
    let activity_settings_keys: Vec<&str> = field_names::<ActivitySettings>()
        .iter()
        .copied()
        .filter(|key| *key != "streaming")
        .collect();

    let no_hint = |_: &str| None;
    let in_definition = |key: &str| match key {
        "version" | "created_at" => Some(
            "The server gives a definition its version and creation time when it is \
             deployed: leave them out"
                .to_string(),
        ),
        "description" => Some(
            "A definition has no description, and one written here was never kept: \
             make it a comment"
                .to_string(),
        ),
        _ => None,
    };
    let in_activity = |key: &str| {
        (key == "max_retries" || activity_settings_keys.contains(&key)).then(|| {
            if key == "max_retries" {
                MAX_RETRIES_HINT.to_string()
            } else {
                format!("`{}` belongs under the activity's `settings`", key)
            }
        })
    };
    let in_activity_settings = |key: &str| {
        if key == "max_retries" {
            Some(MAX_RETRIES_HINT.to_string())
        } else if activity_keys.contains(&key) {
            Some(format!(
                "`{}` is set on the activity itself, beside `settings`",
                key
            ))
        } else {
            None
        }
    };

    refuse_unknown_keys(
        &mut errors,
        "definition",
        "a workflow definition",
        Some(source),
        field_names::<WorkflowDefinition>(),
        &in_definition,
    );
    let settings = source.get("settings");
    refuse_unknown_keys(
        &mut errors,
        "settings",
        "a workflow's settings",
        settings,
        field_names::<WorkflowSettings>(),
        &no_hint,
    );
    refuse_unknown_keys(
        &mut errors,
        "settings.budget",
        "`budget`",
        settings.and_then(|s| s.get("budget")),
        field_names::<BudgetSettings>(),
        &no_hint,
    );
    refuse_unknown_keys(
        &mut errors,
        "settings.success",
        "`success`",
        settings.and_then(|s| s.get("success")),
        field_names::<SuccessSettings>(),
        &no_hint,
    );

    let entries = |of: &serde_json::Value, list: &str| -> Vec<serde_json::Value> {
        of.get(list)
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    for activity in entries(source, "activities") {
        let key = activity
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        let field = format!("activity.{}", key);

        refuse_unknown_keys(
            &mut errors,
            &field,
            "an activity",
            Some(&activity),
            activity_keys,
            &in_activity,
        );
        refuse_unknown_keys(
            &mut errors,
            &format!("{}.streaming", field),
            "`streaming`",
            activity.get("streaming"),
            field_names::<StreamingOptions>(),
            &no_hint,
        );
        for list in ["depends_on", "dependency_of"] {
            for relationship in entries(&activity, list) {
                refuse_unknown_keys(
                    &mut errors,
                    &format!("{}.{}", field, list),
                    &format!("an entry of `{}`", list),
                    Some(&relationship),
                    RELATIONSHIP_KEYS,
                    &no_hint,
                );
            }
        }
        for output in entries(&activity, "outputs") {
            refuse_unknown_keys(
                &mut errors,
                &format!("{}.outputs", field),
                "an output",
                Some(&output),
                OUTPUT_KEYS,
                &no_hint,
            );
        }

        let settings = activity.get("settings");
        refuse_unknown_keys(
            &mut errors,
            &format!("{}.settings", field),
            "an activity's settings",
            settings,
            &activity_settings_keys,
            &in_activity_settings,
        );
        for (name, known) in [
            ("retry", field_names::<RetryPolicy>()),
            ("budget", field_names::<BudgetSettings>()),
            ("wait_for_signal", field_names::<WaitForSignalSettings>()),
        ] {
            refuse_unknown_keys(
                &mut errors,
                &format!("{}.settings.{}", field, name),
                &format!("`{}`", name),
                settings.and_then(|s| s.get(name)),
                known,
                &no_hint,
            );
        }
    }

    errors
}

/// Said where `max_retries` is written on an activity: it is a setting of
/// the workflow, and the likeliest key to be put in the wrong place
const MAX_RETRIES_HINT: &str = "An activity's tries are set with \
    `settings: {retry: {max_attempts: N}}`, and `max_retries` in the workflow's \
    settings is the default for activities without `retry`";

/// Add an error to `errors`, under `field`, for each key of the map `written`
/// that is not one of `known`. `what` says what the map is, and `hint` may
/// add where a key that is known elsewhere belongs. Nothing is added when
/// `written` is absent or not a map: a shorthand (`streaming: true`, a
/// dependency given as a key) has no keys.
fn refuse_unknown_keys(
    errors: &mut ValidationErrors,
    field: &str,
    what: &str,
    written: Option<&serde_json::Value>,
    known: &[&str],
    hint: &dyn Fn(&str) -> Option<String>,
) {
    let Some(written) = written.and_then(serde_json::Value::as_object) else {
        return;
    };
    for key in written.keys().filter(|key| !known.contains(&key.as_str())) {
        let offered: Vec<&str> = known
            .iter()
            .copied()
            .filter(|key| !COMPUTED_KEYS.contains(key))
            .collect();
        let mut message = format!(
            "Unknown key '{}' in {}. The keys it can have are: {}",
            key,
            what,
            offered.join(", ")
        );
        if let Some(hint) = hint(key) {
            message.push_str(". ");
            message.push_str(&hint);
        }
        errors.add(field, &message);
    }
}

/// The keys serde reads into the struct `T`: its fields as a definition
/// writes them, taken from the `Deserialize` implementation itself so that a
/// list of them cannot fall behind the struct. Empty if `T` is not read as a
/// struct.
fn field_names<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    use serde::de::{Error as _, Visitor, value::Error};

    /// A deserializer with nothing in it, which notes the fields a struct
    /// asks for
    struct Fields<'a>(&'a mut &'static [&'static str]);

    impl<'de> serde::Deserializer<'de> for Fields<'_> {
        type Error = Error;

        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Error> {
            Err(Error::custom("not a struct"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Error> {
            *self.0 = fields;
            Err(Error::custom("fields noted"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str
            string bytes byte_buf option unit unit_struct newtype_struct seq
            tuple tuple_struct map enum identifier ignored_any
        }
    }

    let mut fields: &'static [&'static str] = &[];
    let _ = T::deserialize(Fields(&mut fields));
    fields
}

/// Activity-level settings
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ActivitySettings {
    /// Timeout in seconds for activity execution
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,

    /// Retry policy
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,

    /// Budget limits
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSettings>,

    /// Enable result caching
    #[serde(default)]
    pub cache: bool,

    /// Cache TTL in seconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<u64>,

    /// Per-activity iteration limit (can override activity-level iteration_limit)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration_limit: Option<u32>,

    /// Relative delay: "500ms", "5s", "30m", "30mi", "2h", "7d", "1w", "2mo", "1y"
    /// Template-aware: "{{INPUT.delay_amount}}m"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<String>,

    /// Absolute ISO 8601 timestamp for scheduling (template-aware)
    /// Example: "2025-12-01T09:00:00-08:00" or "{{INPUT.report_deadline}}"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for: Option<String>,

    /// Wait for an external signal before running the activity
    /// When set, the activity enters 'waiting' state until signaled or timeout
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for_signal: Option<WaitForSignalSettings>,

    /// Token streaming configuration, copied from ActivityDefinition at
    /// scheduling time. Not a setting a definition can give: one written
    /// here would be overwritten, so a definition's source that has it is
    /// refused (see `unknown_keys`), and `streaming` is set on the activity
    #[serde(default, skip_serializing_if = "StreamingConfig::is_disabled")]
    pub streaming: StreamingConfig,
}

/// Settings for activities that wait for external signals
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    try_from = "wait_for_signal_fields::WaitForSignalSettings",
    into = "wait_for_signal_fields::WaitForSignalSettings"
)]
pub struct WaitForSignalSettings {
    /// The event name to wait for (matched against signal requests)
    pub event_name: String,

    /// Timeout in seconds before taking the on_timeout action. `None` is a
    /// wait with no timeout: it ends only when its signal arrives (#70)
    pub timeout_seconds: Option<u64>,

    /// Action to take when timeout occurs (default: fail). Never taken by a
    /// wait with no timeout, which a definition cannot give one
    pub on_timeout: OnTimeout,

    /// Hold a signal that arrives while this activity is not waiting, and
    /// deliver it (oldest first) when the activity next waits, instead of
    /// refusing it (default: false)
    pub hold_early: bool,
}

/// [`WaitForSignalSettings`] as a definition writes it.
mod wait_for_signal_fields {
    use super::OnTimeout;
    use serde::{Deserialize, Serialize};

    /// `on_timeout` is optional here so that giving it without
    /// `timeout_seconds` can be told from leaving it out, and refused: it
    /// would describe a timeout the wait doesn't have. It is written back
    /// only for a wait with a timeout, so a wait with none reads as it was
    /// deployed.
    ///
    /// Named as the settings are, in a module of its own, because serde's
    /// errors name the struct they expected ("expected struct
    /// WaitForSignalSettings").
    #[derive(Serialize, Deserialize)]
    pub(super) struct WaitForSignalSettings {
        pub(super) event_name: String,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(super) timeout_seconds: Option<u64>,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(super) on_timeout: Option<OnTimeout>,

        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub(super) hold_early: bool,
    }
}
use wait_for_signal_fields::WaitForSignalSettings as WaitForSignalFields;

impl TryFrom<WaitForSignalFields> for WaitForSignalSettings {
    type Error = String;

    fn try_from(fields: WaitForSignalFields) -> Result<Self, Self::Error> {
        if fields.timeout_seconds.is_none() && fields.on_timeout.is_some() {
            return Err(format!(
                "wait_for_signal for event '{}' sets `on_timeout` without `timeout_seconds`: \
                 a wait with no timeout never times out, so remove `on_timeout` or add `timeout_seconds`",
                fields.event_name
            ));
        }
        Ok(Self {
            event_name: fields.event_name,
            timeout_seconds: fields.timeout_seconds,
            on_timeout: fields.on_timeout.unwrap_or_default(),
            hold_early: fields.hold_early,
        })
    }
}

impl From<WaitForSignalSettings> for WaitForSignalFields {
    fn from(settings: WaitForSignalSettings) -> Self {
        Self {
            event_name: settings.event_name,
            on_timeout: settings.timeout_seconds.map(|_| settings.on_timeout),
            timeout_seconds: settings.timeout_seconds,
            hold_early: settings.hold_early,
        }
    }
}

/// Action to take when a signal wait times out
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OnTimeout {
    /// Continue with the activity (run with null signal data)
    Continue,
    /// Skip the activity
    Skip,
    /// Fail the activity (default)
    #[default]
    Fail,
}

impl ActivitySettings {
    /// Calculate backoff delay for retry attempt
    pub fn calculate_backoff(&self, attempt: u32) -> Option<u64> {
        let retry = self.retry.as_ref()?;

        if attempt >= retry.max_attempts {
            return None; // Max attempts reached
        }

        Some(retry.backoff_seconds(attempt))
    }

    /// Check if activity should be retried
    pub fn should_retry(&self, attempt: u32) -> bool {
        if let Some(retry) = &self.retry {
            attempt < retry.max_attempts
        } else {
            false
        }
    }

    /// Get timeout duration
    pub fn timeout_duration(&self) -> Option<std::time::Duration> {
        self.timeout_seconds.map(std::time::Duration::from_secs)
    }
}

/// Retry policy configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Maximum retry attempts (default: 1 = no retries)
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,

    /// Backoff strategy: exponential or fixed
    #[serde(default)]
    pub strategy: BackoffStrategy,

    /// Base delay in seconds between retries
    #[serde(default = "default_base_seconds")]
    pub base_seconds: u64,

    /// Exponential multiplier (for exponential strategy)
    #[serde(default = "default_factor")]
    pub factor: f64,

    /// Maximum backoff delay cap in seconds
    #[serde(default = "default_max_seconds")]
    pub max_seconds: u64,
}

fn default_worker() -> String {
    "std".to_string()
}

fn default_max_attempts() -> u32 {
    1
}

fn default_base_seconds() -> u64 {
    2
}

fn default_factor() -> f64 {
    2.0
}

fn default_max_seconds() -> u64 {
    300
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            strategy: BackoffStrategy::default(),
            base_seconds: default_base_seconds(),
            factor: default_factor(),
            max_seconds: default_max_seconds(),
        }
    }
}

impl RetryPolicy {
    /// Backoff delay in seconds before the retry that follows the given
    /// 1-indexed failed attempt. Pure formula — callers gate on `max_attempts`.
    pub fn backoff_seconds(&self, attempt: u32) -> u64 {
        let delay = match self.strategy {
            BackoffStrategy::Fixed => self.base_seconds,
            BackoffStrategy::Exponential => {
                let exponential =
                    self.base_seconds as f64 * self.factor.powi(attempt.saturating_sub(1) as i32);
                exponential.min(self.max_seconds as f64) as u64
            }
        };

        delay.min(self.max_seconds)
    }
}

/// Backoff strategy for retries
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum BackoffStrategy {
    /// Exponential backoff (delay doubles each retry)
    #[default]
    Exponential,
    /// Fixed delay between retries
    Fixed,
}

/// Budget configuration, for a workflow or for one activity.
///
/// A workflow's budget alone stops the activities that may spend: the
/// built-in LLM activities and every activity run by a worker other than
/// `std`. They are *budgeted* and are not scheduled once a budget is spent.
/// The `std` worker's other activities cost nothing and are never refused for
/// budget.
///
/// On an activity, `settings.budget` changes that for the one activity. It
/// need not have a limit of its own: on a `std` activity, `budget: {}` or
/// `budget: {action: abort}` makes it budgeted, spending from the workflow's
/// budget; on another worker's activity that spends nothing,
/// `budget: {action: continue}` exempts it.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(from = "budget_fields::BudgetSettings")]
pub struct BudgetSettings {
    /// Budget limit in USD. `None` on an activity: no limit of its own, only
    /// the workflow's. `None` on a workflow: the limit comes with the
    /// submission, if at all
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<Decimal>,

    /// Action when the budget is reached. A budget with a limit always has
    /// one (`abort` unless the definition says otherwise). One without a
    /// limit has one only if the definition states it; otherwise the
    /// workflow's action applies (see [`BudgetSettings::action_or`])
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<BudgetAction>,
}

impl BudgetSettings {
    /// This budget's action, or `inherited` if it states none
    pub fn action_or(&self, inherited: BudgetAction) -> BudgetAction {
        self.action.clone().unwrap_or(inherited)
    }
}

/// [`BudgetSettings`] as a definition writes it.
mod budget_fields {
    use super::BudgetAction;
    use rust_decimal::Decimal;
    use serde::Deserialize;

    /// Named as the settings are, in a module of its own, because serde's
    /// errors name the struct they expected.
    #[derive(Deserialize)]
    pub(super) struct BudgetSettings {
        #[serde(default)]
        pub(super) limit: Option<Decimal>,

        #[serde(default)]
        pub(super) action: Option<BudgetAction>,
    }
}

impl From<budget_fields::BudgetSettings> for BudgetSettings {
    fn from(fields: budget_fields::BudgetSettings) -> Self {
        Self {
            // A budget with a limit defaults to `abort`, and is stored with
            // it, as it always has been. One without a limit keeps "not
            // stated", so that it follows the workflow's action.
            action: fields
                .action
                .or_else(|| fields.limit.map(|_| BudgetAction::Abort)),
            limit: fields.limit,
        }
    }
}

/// Action to take when budget is exceeded
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum BudgetAction {
    /// Abort workflow execution
    #[default]
    Abort,

    /// Continue with warning
    Continue,
}

/// Token streaming configuration for LLM activities
/// Supports both shorthand `streaming: true` and detailed `streaming: { enabled: true }`
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
#[derive(Default)]
pub enum StreamingConfig {
    /// Streaming disabled (default)
    #[default]
    Disabled,
    /// Shorthand: `streaming: true` or `streaming: false`
    Simple(bool),
    /// Detailed: `streaming: { enabled: true }`
    Detailed(StreamingOptions),
}

impl<'de> Deserialize<'de> for StreamingConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;

        let value = serde_json::Value::deserialize(deserializer)?;

        match value {
            serde_json::Value::Bool(b) => Ok(StreamingConfig::Simple(b)),
            serde_json::Value::Object(_) => {
                let options: StreamingOptions =
                    serde_json::from_value(value).map_err(D::Error::custom)?;
                Ok(StreamingConfig::Detailed(options))
            }
            serde_json::Value::Null => Ok(StreamingConfig::Disabled),
            _ => Err(D::Error::custom(
                "streaming must be a boolean or object with 'enabled' field",
            )),
        }
    }
}

impl StreamingConfig {
    /// Check if streaming is enabled
    pub fn is_enabled(&self) -> bool {
        match self {
            StreamingConfig::Disabled => false,
            StreamingConfig::Simple(enabled) => *enabled,
            StreamingConfig::Detailed(options) => options.enabled,
        }
    }

    /// Check if streaming is disabled (for serde skip_serializing_if)
    pub fn is_disabled(&self) -> bool {
        !self.is_enabled()
    }
}

/// Detailed streaming options
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamingOptions {
    /// Whether streaming is enabled
    #[serde(default)]
    pub enabled: bool,
}

// Legacy type aliases for backward compatibility
pub type RetrySettings = RetryPolicy;

/// Loop edge structure for loop detection
#[derive(Debug, Clone)]
struct LoopEdge {
    from: String,
    to: String,
    condition: Option<Vec<String>>,
}

impl WorkflowDefinition {
    /// Mark every activity on a loop as a loop activity, from the back-edges
    /// already marked in the definition (`is_back_edge`, set by `validate`).
    ///
    /// A stored definition may mark only the two ends of each back-edge; this
    /// marks every step on the cycle. The orchestrator calls this on every
    /// definition it loads, so stored definitions behave like freshly
    /// validated ones without a redeploy.
    /// Idempotent; O(activities + dependencies).
    pub fn mark_loop_members(&mut self) {
        let loops: Vec<LoopEdge> = self
            .activities
            .iter()
            .flat_map(|activity| {
                activity
                    .depends_on
                    .iter()
                    .flatten()
                    .filter(|dep| dep.is_back_edge)
                    .map(|dep| LoopEdge {
                        from: dep.activity_key.clone(),
                        to: activity.key.clone(),
                        condition: None,
                    })
            })
            .collect();
        if loops.is_empty() {
            return;
        }
        let members = loop_members(&self.activities, &loops);
        for activity in &mut self.activities {
            if members.contains(activity.key.as_str()) {
                activity.is_loop_activity = true;
            }
        }
    }
}

/// Keys of every activity that lies on a loop: for each back-edge
/// `from → to` (`to` depends on `from`), the activities reachable going
/// forward from `to` that can also reach `from`. Uses both `depends_on` and
/// `dependency_of` (called before normalization).
fn loop_members(activities: &[ActivityDefinition], loops: &[LoopEdge]) -> HashSet<String> {
    let mut forward: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut backward: HashMap<&str, Vec<&str>> = HashMap::new();
    for activity in activities {
        for dep in activity.depends_on.iter().flatten() {
            forward
                .entry(dep.activity_key.as_str())
                .or_default()
                .push(activity.key.as_str());
            backward
                .entry(activity.key.as_str())
                .or_default()
                .push(dep.activity_key.as_str());
        }
        for dep in activity.dependency_of.iter().flatten() {
            forward
                .entry(activity.key.as_str())
                .or_default()
                .push(dep.activity_key.as_str());
            backward
                .entry(dep.activity_key.as_str())
                .or_default()
                .push(activity.key.as_str());
        }
    }
    fn reach<'a>(graph: &HashMap<&'a str, Vec<&'a str>>, start: &'a str) -> HashSet<&'a str> {
        let mut seen = HashSet::from([start]);
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            for &next in graph.get(node).into_iter().flatten() {
                if seen.insert(next) {
                    stack.push(next);
                }
            }
        }
        seen
    }
    let mut members = HashSet::new();
    for edge in loops {
        let down = reach(&forward, edge.to.as_str());
        let up = reach(&backward, edge.from.as_str());
        members.extend(down.intersection(&up).map(|key| key.to_string()));
    }
    members
}

/// Check if string is valid identifier (alphanumeric, hyphens, underscores)
fn is_valid_identifier(s: &str) -> bool {
    let re = regex::Regex::new(r"^[a-zA-Z0-9_-]+$").unwrap();
    re.is_match(s)
}

/// Validate activity settings (scheduling constraints)
fn validate_activity_settings(
    settings: &ActivitySettings,
    activity_key: &str,
) -> Result<(), ValidationErrors> {
    let mut errors = ValidationErrors::new();

    // Mutually exclusive check: cannot specify both delay and scheduled_for
    if settings.delay.is_some() && settings.scheduled_for.is_some() {
        errors.add(
            &format!("activity.{}.settings", activity_key),
            "Cannot specify both 'delay' and 'scheduled_for' - these fields are mutually exclusive",
        );
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Parse duration string and add to a given DateTime
///
/// Supports units: ms, s, m, mi, h, d, w, mo, y
/// Examples: "500ms", "5s", "30m", "30mi", "2h", "7d", "1w", "2mo", "1y"
pub fn apply_duration(
    base_time: DateTime<Utc>,
    duration_str: &str,
) -> Result<DateTime<Utc>, String> {
    use chrono::{Duration, Months};
    use regex::Regex;

    let re = Regex::new(r"^(\d+)(ms|s|m|mi|h|d|w|mo|y)$").unwrap();

    let caps = re.captures(duration_str).ok_or_else(|| {
        format!(
            "Invalid duration format: '{}'. Expected format: <number><unit> (e.g., 500ms, 5s, 30m, 2h, 7d, 2mo)",
            duration_str
        )
    })?;

    let amount: i64 = caps[1]
        .parse()
        .map_err(|e| format!("Invalid number: {}", e))?;
    let unit = &caps[2];

    let result = match unit {
        "ms" => base_time + Duration::milliseconds(amount),
        "s" => base_time + Duration::seconds(amount),
        "m" | "mi" => base_time + Duration::minutes(amount),
        "h" => base_time + Duration::hours(amount),
        "d" => base_time + Duration::days(amount),
        "w" => base_time + Duration::weeks(amount),
        "mo" => {
            let months = Months::new(amount as u32);
            base_time
                .checked_add_months(months)
                .ok_or_else(|| format!("Month addition overflow: {}", duration_str))?
        }
        "y" => {
            let months = Months::new((amount * 12) as u32);
            base_time
                .checked_add_months(months)
                .ok_or_else(|| format!("Year addition overflow: {}", duration_str))?
        }
        _ => return Err(format!("Unknown unit: {}", unit)),
    };

    Ok(result)
}

/// Parse ISO 8601 timestamp string to DateTime<Utc>
///
/// Example: "2025-12-01T09:00:00-08:00"
pub fn parse_scheduled_for(timestamp_str: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(timestamp_str)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| format!("Invalid ISO 8601 timestamp: {}", e))
}

/// Topological sort using Kahn's algorithm
/// Returns Ok(sorted_keys) if successful, Err(()) if cycle detected
fn topological_sort_kahn<'a>(graph: &HashMap<&'a str, Vec<&'a str>>) -> Result<Vec<String>, ()> {
    // Calculate in-degrees
    let mut in_degree: HashMap<&str, usize> = HashMap::new();
    for &node in graph.keys() {
        in_degree.entry(node).or_insert(0);
    }
    for neighbors in graph.values() {
        for &neighbor in neighbors {
            *in_degree.entry(neighbor).or_insert(0) += 1;
        }
    }

    // Queue of nodes with in-degree 0
    let mut queue: Vec<&str> = in_degree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(&node, _)| node)
        .collect();

    let mut sorted = Vec::new();

    while let Some(node) = queue.pop() {
        sorted.push(node.to_string());

        if let Some(neighbors) = graph.get(node) {
            for &neighbor in neighbors {
                if let Some(deg) = in_degree.get_mut(neighbor) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push(neighbor);
                    }
                }
            }
        }
    }

    // If sorted doesn't contain all nodes, there's a cycle
    if sorted.len() != graph.len() {
        Err(())
    } else {
        Ok(sorted)
    }
}

/// Detect cycles in directed graph using DFS
fn detect_cycle<'a>(graph: &HashMap<&'a str, Vec<&'a str>>) -> Option<Vec<String>> {
    let mut visited = HashSet::new();
    let mut rec_stack = HashSet::new();
    let mut path = Vec::new();

    for node in graph.keys() {
        if !visited.contains(node)
            && let Some(cycle) = dfs_cycle(node, graph, &mut visited, &mut rec_stack, &mut path)
        {
            return Some(cycle);
        }
    }

    None
}

/// DFS helper for cycle detection
fn dfs_cycle<'a>(
    node: &'a str,
    graph: &HashMap<&'a str, Vec<&'a str>>,
    visited: &mut HashSet<&'a str>,
    rec_stack: &mut HashSet<&'a str>,
    path: &mut Vec<String>,
) -> Option<Vec<String>> {
    visited.insert(node);
    rec_stack.insert(node);
    path.push(node.to_string());

    if let Some(neighbors) = graph.get(node) {
        for &neighbor in neighbors {
            if !visited.contains(neighbor) {
                if let Some(cycle) = dfs_cycle(neighbor, graph, visited, rec_stack, path) {
                    return Some(cycle);
                }
            } else if rec_stack.contains(neighbor) {
                // Found cycle - return path from neighbor to current node
                let cycle_start = path.iter().position(|n| n == neighbor).unwrap();
                return Some(path[cycle_start..].to_vec());
            }
        }
    }

    rec_stack.remove(node);
    path.pop();
    None
}

/// Validation errors
#[derive(Debug, Clone)]
pub struct ValidationErrors {
    errors: HashMap<String, Vec<String>>,
}

impl Default for ValidationErrors {
    fn default() -> Self {
        Self::new()
    }
}

impl ValidationErrors {
    pub fn new() -> Self {
        Self {
            errors: HashMap::new(),
        }
    }

    pub fn add(&mut self, field: &str, message: &str) {
        self.errors
            .entry(field.to_string())
            .or_default()
            .push(message.to_string());
    }

    pub fn merge(&mut self, other: ValidationErrors) {
        for (field, messages) in other.errors {
            self.errors.entry(field).or_default().extend(messages);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "field_errors": self.errors
        })
    }

    pub fn errors(&self) -> &HashMap<String, Vec<String>> {
        &self.errors
    }
}

/// Validation error
#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    #[error("Validation failed: {0}")]
    SingleError(String),

    #[error("Multiple validation errors")]
    MultipleErrors(ValidationErrors),
}

/// Format a timestamp as a compact version string
///
/// Format: YYYYmmdd.HHMMSS.uuuuuu
/// Example: "20250105.143022.123456"
///
/// This format is:
/// - Human-scannable (visual separation with dots)
/// - Lexicographically sortable
/// - Compact for URLs and logs
/// - Microsecond precision (prevents collisions)
/// - UTC timezone implicit
pub fn format_version(timestamp: &DateTime<Utc>) -> String {
    let micros = timestamp.timestamp_subsec_micros();
    format!("{}.{:06}", timestamp.format("%Y%m%d.%H%M%S"), micros)
}

/// Parse a compact version string back to a timestamp
///
/// Format: YYYYmmdd.HHMMSS.uuuuuu
/// Example: "20250105.143022.123456"
///
/// Returns error if the format is invalid.
pub fn parse_version(version: &str) -> Result<DateTime<Utc>, String> {
    // Expected format: YYYYmmdd.HHMMSS.uuuuuu
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "Invalid version format '{}': expected YYYYmmdd.HHMMSS.uuuuuu",
            version
        ));
    }

    let date_part = parts[0];
    let time_part = parts[1];
    let micro_part = parts[2];

    // Validate lengths
    if date_part.len() != 8 || time_part.len() != 6 || micro_part.len() != 6 {
        return Err(format!(
            "Invalid version format '{}': expected YYYYmmdd.HHMMSS.uuuuuu",
            version
        ));
    }

    // Parse components
    let year = date_part[0..4]
        .parse::<i32>()
        .map_err(|_| format!("Invalid year in version '{}'", version))?;
    let month = date_part[4..6]
        .parse::<u32>()
        .map_err(|_| format!("Invalid month in version '{}'", version))?;
    let day = date_part[6..8]
        .parse::<u32>()
        .map_err(|_| format!("Invalid day in version '{}'", version))?;

    let hour = time_part[0..2]
        .parse::<u32>()
        .map_err(|_| format!("Invalid hour in version '{}'", version))?;
    let minute = time_part[2..4]
        .parse::<u32>()
        .map_err(|_| format!("Invalid minute in version '{}'", version))?;
    let second = time_part[4..6]
        .parse::<u32>()
        .map_err(|_| format!("Invalid second in version '{}'", version))?;

    let micros = micro_part
        .parse::<u32>()
        .map_err(|_| format!("Invalid microseconds in version '{}'", version))?;

    // Construct NaiveDateTime
    let naive_date = chrono::NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| format!("Invalid date in version '{}'", version))?;

    let naive_time = chrono::NaiveTime::from_hms_micro_opt(hour, minute, second, micros)
        .ok_or_else(|| format!("Invalid time in version '{}'", version))?;

    let naive_datetime = NaiveDateTime::new(naive_date, naive_time);

    Ok(DateTime::<Utc>::from_naive_utc_and_offset(
        naive_datetime,
        Utc,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};

    #[test]
    fn test_validate_valid_workflow() {
        let mut definition = WorkflowDefinition {
            name: "payment_processing".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "validate".to_string(),
                    worker: "payments".to_string(),
                    activity_name: Some("validate_card".to_string()),
                    parameters: None,
                    depends_on: None,
                    dependency_of: Some(vec![ActivityRelationship {
                        activity_key: "authorize".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "authorize".to_string(),
                    worker: "payments".to_string(),
                    activity_name: Some("authorize_card".to_string()),
                    parameters: None,
                    depends_on: None,
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        assert!(definition.validate().is_ok());
    }

    #[test]
    fn test_validate_duplicate_activity_keys() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "step1".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "step1".to_string(), // Duplicate!
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        let result = definition.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json = errors.to_json();
                let json_str = json.to_string();
                assert!(json_str.contains("Duplicate activity key"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    #[test]
    fn test_validate_invalid_activity_reference() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "test".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: Some(vec![ActivityRelationship {
                    activity_key: "step2".to_string(), // Doesn't exist!
                    conditions: None,
                    is_back_edge: false,
                }]),
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let result = definition.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json = errors.to_json();
                let json_str = json.to_string();
                assert!(json_str.contains("not found"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    #[test]
    fn test_validate_cycle_detection() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "step1".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: Some(vec![ActivityRelationship {
                        activity_key: "step2".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "step2".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: Some(vec![ActivityRelationship {
                        activity_key: "step1".to_string(), // Cycle without exit mechanism!
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        let result = definition.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json = errors.to_json();
                let json_str = json.to_string();
                // Should fail because loop has no exit mechanism
                assert!(json_str.contains("exit mechanism") || json_str.contains("cycle"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    #[test]
    fn test_format_version() {
        let timestamp = DateTime::from_naive_utc_and_offset(
            NaiveDateTime::new(
                chrono::NaiveDate::from_ymd_opt(2025, 1, 5).unwrap(),
                chrono::NaiveTime::from_hms_micro_opt(14, 30, 22, 123456).unwrap(),
            ),
            Utc,
        );

        let version = format_version(&timestamp);
        assert_eq!(version, "20250105.143022.123456");
    }

    #[test]
    fn test_parse_version() {
        let version = "20250105.143022.123456";
        let timestamp = parse_version(version).unwrap();

        assert_eq!(timestamp.year(), 2025);
        assert_eq!(timestamp.month(), 1);
        assert_eq!(timestamp.day(), 5);
        assert_eq!(timestamp.hour(), 14);
        assert_eq!(timestamp.minute(), 30);
        assert_eq!(timestamp.second(), 22);
        assert_eq!(timestamp.timestamp_subsec_micros(), 123456);
    }

    #[test]
    fn test_format_parse_roundtrip() {
        let original = Utc::now();
        let version = format_version(&original);
        let parsed = parse_version(&version).unwrap();

        // Should be equal at microsecond precision
        assert_eq!(original.timestamp(), parsed.timestamp());
        assert_eq!(
            original.timestamp_subsec_micros(),
            parsed.timestamp_subsec_micros()
        );
    }

    #[test]
    fn test_parse_version_invalid_format() {
        assert!(parse_version("invalid").is_err());
        assert!(parse_version("20250105").is_err());
        assert!(parse_version("20250105.143022").is_err());
        assert!(parse_version("2025-01-05.14:30:22.123456").is_err());
    }

    #[test]
    fn test_version_lexicographic_ordering() {
        let v1 = "20250105.143022.123456";
        let v2 = "20250105.143022.123457";
        let v3 = "20250106.120000.000000";

        assert!(v1 < v2);
        assert!(v2 < v3);
        assert!(v1 < v3);
    }

    #[test]
    fn test_empty_workflow_name() {
        let mut definition = WorkflowDefinition {
            name: "".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "test".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let result = definition.validate();
        assert!(result.is_err());
    }

    #[test]
    fn test_no_activities() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![],
        };

        let result = definition.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json = errors.to_json();
                let json_str = json.to_string();
                assert!(json_str.contains("at least one activity"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    // Loop validation tests

    #[test]
    fn test_loop_with_iteration_limit_only() {
        // Pattern 1: iteration_limit only
        let mut definition = WorkflowDefinition {
            name: "test_loop".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "search".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("search".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "evaluate".to_string(),
                        conditions: None, // No condition
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: Some(10), // Has iteration_limit
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "evaluate".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("evaluate".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "search".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        // Should pass - has iteration_limit
        let result = definition.validate();
        assert!(
            result.is_ok(),
            "Pattern 1 (iteration_limit only) should pass: {:?}",
            result
        );

        // Check that metadata was set
        let search = definition
            .activities
            .iter()
            .find(|a| a.key == "search")
            .unwrap();
        assert!(
            search.is_loop_activity,
            "search should be marked as loop activity"
        );
    }

    #[test]
    fn test_loop_with_condition_only() {
        // Pattern 2: condition only
        let mut definition = WorkflowDefinition {
            name: "test_loop".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "search".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("search".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "evaluate".to_string(),
                        conditions: Some(vec!["{{evaluate.done == false}}".to_string()]), // Has condition
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: None, // No iteration_limit
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "evaluate".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("evaluate".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "search".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        // Should pass - has condition
        let result = definition.validate();
        assert!(
            result.is_ok(),
            "Pattern 2 (condition only) should pass: {:?}",
            result
        );
    }

    #[test]
    fn test_loop_with_both() {
        // Pattern 3: both condition and iteration_limit
        let mut definition = WorkflowDefinition {
            name: "test_loop".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "search".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("search".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "evaluate".to_string(),
                        conditions: Some(vec!["{{evaluate.done == false}}".to_string()]), // Has condition
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: Some(10), // Has iteration_limit
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "evaluate".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("evaluate".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "search".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        // Should pass - has both
        let result = definition.validate();
        assert!(result.is_ok(), "Pattern 3 (both) should pass: {:?}", result);
    }

    #[test]
    fn test_loop_requires_exit_mechanism() {
        // Loop with neither condition nor iteration_limit
        let mut definition = WorkflowDefinition {
            name: "test_loop".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "search".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("search".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "evaluate".to_string(),
                        conditions: None, // No condition
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: None, // No iteration_limit
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "evaluate".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("evaluate".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "search".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        // Should fail - no exit mechanism
        let result = definition.validate();
        assert!(result.is_err(), "Loop without exit mechanism should fail");
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json = errors.to_json();
                let json_str = json.to_string();
                assert!(
                    json_str.contains("exit mechanism"),
                    "Error should mention exit mechanism"
                );
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    // Activity scheduling tests (US-3.7 Phase 1)

    #[test]
    fn test_parse_delay_milliseconds() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "500ms"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with milliseconds");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("500ms".to_string()));
    }

    #[test]
    fn test_parse_delay_seconds() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "5s"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with seconds");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("5s".to_string()));
    }

    #[test]
    fn test_parse_delay_minutes_m() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "30m"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with minutes (m)");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("30m".to_string()));
    }

    #[test]
    fn test_parse_delay_minutes_mi() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "30mi"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with minutes (mi)");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("30mi".to_string()));
    }

    #[test]
    fn test_parse_delay_hours() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "2h"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with hours");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("2h".to_string()));
    }

    #[test]
    fn test_parse_delay_days() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "7d"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with days");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("7d".to_string()));
    }

    #[test]
    fn test_parse_delay_weeks() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "1w"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with weeks");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("1w".to_string()));
    }

    #[test]
    fn test_parse_delay_months() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "2mo"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with months");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("2mo".to_string()));
    }

    #[test]
    fn test_parse_delay_years() {
        let yaml = r#"
name: test_delay
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "1y"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with years");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("1y".to_string()));
    }

    #[test]
    fn test_parse_scheduled_for() {
        let yaml = r#"
name: test_scheduled
activities:
  - key: task1
    worker: builtin
    settings:
      scheduled_for: "2025-12-01T09:00:00Z"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse scheduled_for with ISO 8601");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(
            settings.scheduled_for,
            Some("2025-12-01T09:00:00Z".to_string())
        );
    }

    #[test]
    fn test_reject_both_scheduling_fields() {
        let yaml = r#"
name: test_both
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "5s"
      scheduled_for: "2025-12-01T09:00:00Z"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(
            result.is_err(),
            "Should reject workflow with both delay and scheduled_for"
        );
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json = errors.to_json();
                let json_str = json.to_string();
                assert!(
                    json_str.contains("mutually exclusive"),
                    "Error should mention mutually exclusive fields"
                );
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    #[test]
    fn test_parse_scheduled_for_with_template() {
        let yaml = r#"
name: test_template
activities:
  - key: task1
    worker: builtin
    settings:
      scheduled_for: "{{INPUT.deadline}}"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse scheduled_for with template");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(
            settings.scheduled_for,
            Some("{{INPUT.deadline}}".to_string())
        );
    }

    #[test]
    fn test_parse_delay_with_template() {
        let yaml = r#"
name: test_template
activities:
  - key: task1
    worker: builtin
    settings:
      delay: "{{INPUT.delay_minutes}}m"
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok(), "Should parse delay with template");
        let workflow = result.unwrap();
        let settings = workflow.activities[0].settings.as_ref().unwrap();
        assert_eq!(settings.delay, Some("{{INPUT.delay_minutes}}m".to_string()));
    }

    // Duration parsing function tests

    #[test]
    fn test_apply_duration_milliseconds() {
        let base = Utc::now();
        let result = apply_duration(base, "500ms");
        assert!(result.is_ok());
        let expected = base + chrono::Duration::milliseconds(500);
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn test_apply_duration_seconds() {
        let base = Utc::now();
        let result = apply_duration(base, "5s");
        assert!(result.is_ok());
        let expected = base + chrono::Duration::seconds(5);
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn test_apply_duration_minutes_m() {
        let base = Utc::now();
        let result = apply_duration(base, "30m");
        assert!(result.is_ok());
        let expected = base + chrono::Duration::minutes(30);
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn test_apply_duration_minutes_mi() {
        let base = Utc::now();
        let result = apply_duration(base, "30mi");
        assert!(result.is_ok());
        let expected = base + chrono::Duration::minutes(30);
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn test_apply_duration_hours() {
        let base = Utc::now();
        let result = apply_duration(base, "2h");
        assert!(result.is_ok());
        let expected = base + chrono::Duration::hours(2);
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn test_apply_duration_days() {
        let base = Utc::now();
        let result = apply_duration(base, "7d");
        assert!(result.is_ok());
        let expected = base + chrono::Duration::days(7);
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn test_apply_duration_weeks() {
        let base = Utc::now();
        let result = apply_duration(base, "1w");
        assert!(result.is_ok());
        let expected = base + chrono::Duration::weeks(1);
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn test_apply_duration_months() {
        use chrono::{Months, NaiveDate};
        // Test month-aware addition: Jan 31 + 1 month = Feb 28/29
        let base = DateTime::<Utc>::from_naive_utc_and_offset(
            chrono::NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2025, 1, 31).unwrap(),
                chrono::NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
            ),
            Utc,
        );
        let result = apply_duration(base, "1mo");
        assert!(result.is_ok());
        let dt = result.unwrap();
        let expected = base
            .checked_add_months(Months::new(1))
            .expect("month addition");
        assert_eq!(dt, expected);
        // Jan 31 + 1 month should be Feb 28 (2025 is not a leap year)
        assert_eq!(dt.day(), 28);
        assert_eq!(dt.month(), 2);
    }

    #[test]
    fn test_apply_duration_years() {
        use chrono::{Months, NaiveDate};
        let base = DateTime::<Utc>::from_naive_utc_and_offset(
            chrono::NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2024, 2, 29).unwrap(), // Leap year
                chrono::NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
            ),
            Utc,
        );
        let result = apply_duration(base, "1y");
        assert!(result.is_ok());
        let dt = result.unwrap();
        let expected = base
            .checked_add_months(Months::new(12))
            .expect("year addition");
        assert_eq!(dt, expected);
        // Feb 29, 2024 + 1 year = Feb 28, 2025 (not a leap year)
        assert_eq!(dt.day(), 28);
        assert_eq!(dt.month(), 2);
        assert_eq!(dt.year(), 2025);
    }

    #[test]
    fn test_reject_invalid_duration_format() {
        let base = Utc::now();
        let result = apply_duration(base, "5x");
        assert!(result.is_err(), "Should reject invalid unit");
        let result = apply_duration(base, "abc");
        assert!(result.is_err(), "Should reject invalid format");
        let result = apply_duration(base, "5");
        assert!(result.is_err(), "Should reject missing unit");
    }

    // ISO 8601 parsing tests

    #[test]
    fn test_parse_scheduled_for_valid() {
        let result = parse_scheduled_for("2025-12-01T09:00:00Z");
        assert!(result.is_ok(), "Should parse valid ISO 8601 timestamp");
        let dt = result.unwrap();
        assert_eq!(dt.year(), 2025);
        assert_eq!(dt.month(), 12);
        assert_eq!(dt.day(), 1);
        assert_eq!(dt.hour(), 9);
        assert_eq!(dt.minute(), 0);
    }

    #[test]
    fn test_parse_scheduled_for_with_timezone() {
        let result = parse_scheduled_for("2025-12-01T09:00:00-08:00");
        assert!(
            result.is_ok(),
            "Should parse ISO 8601 timestamp with timezone"
        );
        let dt = result.unwrap();
        // Should be converted to UTC (9 AM PST = 5 PM UTC)
        assert_eq!(dt.hour(), 17); // 9 AM + 8 hours = 5 PM UTC
    }

    #[test]
    fn test_reject_invalid_iso8601() {
        let result = parse_scheduled_for("2025-12-01");
        assert!(result.is_err(), "Should reject date without time");
        let result = parse_scheduled_for("invalid");
        assert!(result.is_err(), "Should reject invalid format");
        let result = parse_scheduled_for("2025-13-01T09:00:00Z");
        assert!(result.is_err(), "Should reject invalid month");
    }

    #[test]
    fn test_metadata_cached_in_validation() {
        // Test that is_loop_activity and is_back_edge are set correctly
        // Create a proper loop: init -> search -> evaluate -> search (back-edge)
        let mut definition = WorkflowDefinition {
            name: "test_loop".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "init".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("init".to_string()),
                    parameters: None,
                    depends_on: None,
                    dependency_of: Some(vec![ActivityRelationship {
                        activity_key: "search".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "search".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("search".to_string()),
                    parameters: None,
                    depends_on: Some(vec![
                        ActivityRelationship {
                            activity_key: "init".to_string(),
                            conditions: None,
                            is_back_edge: false,
                        },
                        ActivityRelationship {
                            activity_key: "evaluate".to_string(),
                            conditions: Some(vec!["{{evaluate.done == false}}".to_string()]),
                            is_back_edge: false,
                        },
                    ]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: Some(10),
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "evaluate".to_string(),
                    worker: "test".to_string(),
                    activity_name: Some("evaluate".to_string()),
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "search".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: true,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        let result = definition.validate();
        assert!(result.is_ok(), "Validation should succeed: {:?}", result);

        // Check that both loop activities are marked (not init)
        let search = definition
            .activities
            .iter()
            .find(|a| a.key == "search")
            .unwrap();
        let evaluate = definition
            .activities
            .iter()
            .find(|a| a.key == "evaluate")
            .unwrap();
        let init = definition
            .activities
            .iter()
            .find(|a| a.key == "init")
            .unwrap();

        assert!(
            search.is_loop_activity,
            "search should be marked as loop activity"
        );
        assert!(
            evaluate.is_loop_activity,
            "evaluate should be marked as loop activity"
        );
        assert!(
            !init.is_loop_activity,
            "init should NOT be marked as loop activity"
        );

        // Check that the back-edge is marked
        // The graph is: init -> search -> evaluate -> search (back-edge)
        // The back-edge is evaluate -> search, which is represented as search depends_on evaluate
        let search_depends_on = search.depends_on.as_ref().unwrap();
        let back_edge = search_depends_on
            .iter()
            .find(|d| d.activity_key == "evaluate")
            .unwrap();
        assert!(
            back_edge.is_back_edge,
            "Edge from evaluate to search (search depends_on evaluate) should be marked as back-edge"
        );

        // The forward edges (init->search and search->evaluate) should NOT be back-edges
        let search_depends_on = search.depends_on.as_ref().unwrap();
        let forward_edge_init = search_depends_on
            .iter()
            .find(|d| d.activity_key == "init")
            .unwrap();
        assert!(
            !forward_edge_init.is_back_edge,
            "Edge from init to search should NOT be marked as back-edge"
        );

        let evaluate_depends_on = evaluate.depends_on.as_ref().unwrap();
        let forward_edge_search = evaluate_depends_on
            .iter()
            .find(|d| d.activity_key == "search")
            .unwrap();
        assert!(
            !forward_edge_search.is_back_edge,
            "Edge from search to evaluate (evaluate depends_on search) should NOT be marked as back-edge"
        );
    }

    // ========================================================================
    // is_valid_identifier Tests
    // ========================================================================

    #[test]
    fn test_is_valid_identifier_valid() {
        assert!(is_valid_identifier("step1"));
        assert!(is_valid_identifier("my-step"));
        assert!(is_valid_identifier("my_step"));
        assert!(is_valid_identifier("UPPER"));
        assert!(is_valid_identifier("a"));
        assert!(is_valid_identifier("step-1_two"));
        assert!(is_valid_identifier("123"));
    }

    #[test]
    fn test_is_valid_identifier_invalid() {
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier("has space"));
        assert!(!is_valid_identifier("has.dot"));
        assert!(!is_valid_identifier("has/slash"));
        assert!(!is_valid_identifier("has@at"));
        assert!(!is_valid_identifier("has:colon"));
        assert!(!is_valid_identifier("日本語")); // unicode
        assert!(!is_valid_identifier("step!"));
        assert!(!is_valid_identifier("step#1"));
    }

    // ========================================================================
    // ValidationErrors Tests
    // ========================================================================

    #[test]
    fn test_validation_errors_new_is_empty() {
        let errors = ValidationErrors::new();
        assert!(errors.is_empty());
        assert!(errors.errors().is_empty());
    }

    #[test]
    fn test_validation_errors_default() {
        let errors = ValidationErrors::default();
        assert!(errors.is_empty());
    }

    #[test]
    fn test_validation_errors_add_and_check() {
        let mut errors = ValidationErrors::new();
        errors.add("field1", "error message 1");
        errors.add("field1", "error message 2");
        errors.add("field2", "error message 3");

        assert!(!errors.is_empty());
        assert_eq!(errors.errors().len(), 2); // 2 fields
        assert_eq!(errors.errors().get("field1").unwrap().len(), 2);
        assert_eq!(errors.errors().get("field2").unwrap().len(), 1);
    }

    #[test]
    fn test_validation_errors_merge() {
        let mut errors1 = ValidationErrors::new();
        errors1.add("field1", "error1");

        let mut errors2 = ValidationErrors::new();
        errors2.add("field1", "error2");
        errors2.add("field2", "error3");

        errors1.merge(errors2);
        assert_eq!(errors1.errors().get("field1").unwrap().len(), 2);
        assert_eq!(errors1.errors().get("field2").unwrap().len(), 1);
    }

    #[test]
    fn test_validation_errors_to_json() {
        let mut errors = ValidationErrors::new();
        errors.add("name", "cannot be empty");

        let json = errors.to_json();
        let field_errors = json.get("field_errors").unwrap();
        let name_errors = field_errors.get("name").unwrap().as_array().unwrap();
        assert_eq!(name_errors[0], "cannot be empty");
    }

    // ========================================================================
    // ValidationError Display Tests
    // ========================================================================

    #[test]
    fn test_validation_error_single_display() {
        let err = ValidationError::SingleError("parse failed".to_string());
        assert_eq!(err.to_string(), "Validation failed: parse failed");
    }

    #[test]
    fn test_validation_error_multiple_display() {
        let errors = ValidationErrors::new();
        let err = ValidationError::MultipleErrors(errors);
        assert_eq!(err.to_string(), "Multiple validation errors");
    }

    // ========================================================================
    // from_yaml / from_json Tests
    // ========================================================================

    #[test]
    fn test_from_yaml_invalid_yaml() {
        let result = WorkflowDefinition::from_yaml("not: [valid: yaml:");
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::SingleError(msg) => {
                assert!(msg.contains("Failed to parse YAML"));
            }
            _ => panic!("Expected SingleError"),
        }
    }

    #[test]
    fn test_from_json_invalid_json() {
        let result = WorkflowDefinition::from_json("{invalid}");
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::SingleError(msg) => {
                assert!(msg.contains("Failed to parse JSON"));
            }
            _ => panic!("Expected SingleError"),
        }
    }

    #[test]
    fn test_from_yaml_valid_simple() {
        let yaml = r#"
name: test_workflow
activities:
  - key: step1
    worker: builtin
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_ok());
        let def = result.unwrap();
        assert_eq!(def.name, "test_workflow");
        assert_eq!(def.activities.len(), 1);
        assert_eq!(def.activities[0].key, "step1");
    }

    #[test]
    fn test_from_json_valid_simple() {
        let json = r#"{"name":"test_workflow","activities":[{"key":"step1","worker":"builtin"}]}"#;
        let result = WorkflowDefinition::from_json(json);
        assert!(result.is_ok());
        let def = result.unwrap();
        assert_eq!(def.name, "test_workflow");
    }

    #[test]
    fn test_from_yaml_validation_failure() {
        // Valid YAML but invalid workflow (empty name)
        let yaml = r#"
name: ""
activities:
  - key: step1
    worker: builtin
"#;
        let result = WorkflowDefinition::from_yaml(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn test_to_yaml_and_to_json() {
        let def = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "builtin".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let yaml = def.to_yaml().unwrap();
        assert!(yaml.contains("test"));
        assert!(yaml.contains("step1"));

        let json = def.to_json().unwrap();
        assert!(json.contains("test"));
        assert!(json.contains("step1"));
    }

    // ========================================================================
    // ActivityRelationship Serde Tests
    // ========================================================================

    #[test]
    fn test_activity_relationship_simple_string() {
        let json = "\"step1\"";
        let rel: ActivityRelationship = serde_json::from_str(json).unwrap();
        assert_eq!(rel.activity_key, "step1");
        assert!(rel.conditions.is_none());
        assert!(!rel.is_back_edge);
    }

    #[test]
    fn test_activity_relationship_full_object() {
        let json = r#"{"activity_key":"step1","conditions":["{{x == true}}"]}"#;
        let rel: ActivityRelationship = serde_json::from_str(json).unwrap();
        assert_eq!(rel.activity_key, "step1");
        assert_eq!(rel.conditions.unwrap(), vec!["{{x == true}}"]);
        assert!(!rel.is_back_edge);
    }

    #[test]
    fn test_activity_relationship_single_condition() {
        // "condition" alias (single string)
        let json = r#"{"activity_key":"step1","condition":"{{x == true}}"}"#;
        let rel: ActivityRelationship = serde_json::from_str(json).unwrap();
        assert_eq!(rel.conditions.unwrap(), vec!["{{x == true}}"]);
    }

    #[test]
    fn test_activity_relationship_with_back_edge() {
        let json = r#"{"activity_key":"step1","is_back_edge":true}"#;
        let rel: ActivityRelationship = serde_json::from_str(json).unwrap();
        assert!(rel.is_back_edge);
    }

    #[test]
    fn test_activity_relationship_serialization() {
        let rel = ActivityRelationship {
            activity_key: "step1".to_string(),
            conditions: Some(vec!["{{x}}".to_string()]),
            is_back_edge: false,
        };
        let json = serde_json::to_string(&rel).unwrap();
        assert!(json.contains("step1"));
        assert!(json.contains("conditions"));
        // is_back_edge=false should be skipped
        assert!(!json.contains("is_back_edge"));
    }

    #[test]
    fn test_activity_relationship_back_edge_serialized() {
        let rel = ActivityRelationship {
            activity_key: "step1".to_string(),
            conditions: None,
            is_back_edge: true,
        };
        let json = serde_json::to_string(&rel).unwrap();
        assert!(json.contains("is_back_edge"));
    }

    // ========================================================================
    // StreamingConfig Tests
    // ========================================================================

    #[test]
    fn test_streaming_config_default() {
        let config = StreamingConfig::default();
        assert!(!config.is_enabled());
        assert!(config.is_disabled());
    }

    #[test]
    fn test_streaming_config_simple_true() {
        let config: StreamingConfig = serde_json::from_str("true").unwrap();
        assert!(config.is_enabled());
        assert!(!config.is_disabled());
    }

    #[test]
    fn test_streaming_config_simple_false() {
        let config: StreamingConfig = serde_json::from_str("false").unwrap();
        assert!(!config.is_enabled());
    }

    #[test]
    fn test_streaming_config_detailed() {
        let config: StreamingConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(config.is_enabled());
    }

    #[test]
    fn test_streaming_config_detailed_disabled() {
        let config: StreamingConfig = serde_json::from_str(r#"{"enabled": false}"#).unwrap();
        assert!(!config.is_enabled());
    }

    #[test]
    fn test_streaming_config_null() {
        let config: StreamingConfig = serde_json::from_str("null").unwrap();
        assert!(!config.is_enabled());
    }

    #[test]
    fn test_streaming_config_invalid_type() {
        let result: Result<StreamingConfig, _> = serde_json::from_str("42");
        assert!(result.is_err());
    }

    #[test]
    fn test_streaming_config_invalid_string() {
        let result: Result<StreamingConfig, _> = serde_json::from_str("\"yes\"");
        assert!(result.is_err());
    }

    // ========================================================================
    // Normalization Tests
    // ========================================================================

    #[test]
    fn test_normalize_dependency_of_to_depends_on() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "step1".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: Some(vec![ActivityRelationship {
                        activity_key: "step2".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "step2".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        definition.normalize();

        // step1 should have dependency_of cleared
        assert!(definition.activities[0].dependency_of.is_none());

        // step2 should now depend on step1
        let step2_deps = definition.activities[1].depends_on.as_ref().unwrap();
        assert_eq!(step2_deps.len(), 1);
        assert_eq!(step2_deps[0].activity_key, "step1");
    }

    #[test]
    fn test_normalize_preserves_existing_depends_on() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![
                ActivityDefinition {
                    key: "step1".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: Some(vec![ActivityRelationship {
                        activity_key: "step3".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "step2".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: None,
                    dependency_of: Some(vec![ActivityRelationship {
                        activity_key: "step3".to_string(),
                        conditions: None,
                        is_back_edge: false,
                    }]),
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
                ActivityDefinition {
                    key: "step3".to_string(),
                    worker: "test".to_string(),
                    activity_name: None,
                    parameters: None,
                    depends_on: Some(vec![ActivityRelationship {
                        activity_key: "step1".to_string(),
                        conditions: Some(vec!["{{step1.status == 'completed'}}".to_string()]),
                        is_back_edge: false,
                    }]),
                    dependency_of: None,
                    settings: None,
                    output_definitions: None,
                    iteration_scoped: false,
                    iteration_limit: None,
                    is_loop_activity: false,
                    streaming: Default::default(),
                },
            ],
        };

        definition.normalize();

        // step3 should have depends_on for both step1 (existing) and step2 (from normalization)
        let step3_deps = definition.activities[2].depends_on.as_ref().unwrap();
        assert!(step3_deps.len() >= 2);
        assert!(step3_deps.iter().any(|d| d.activity_key == "step1"));
        assert!(step3_deps.iter().any(|d| d.activity_key == "step2"));
    }

    // ========================================================================
    // Validation Edge Cases
    // ========================================================================

    #[test]
    fn test_validate_empty_worker() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "".to_string(), // Empty worker
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let result = definition.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json_str = errors.to_json().to_string();
                assert!(json_str.contains("worker"));
                assert!(json_str.contains("cannot be empty"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    #[test]
    fn test_validate_empty_activity_key() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "".to_string(), // Empty key
                worker: "test".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let result = definition.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json_str = errors.to_json().to_string();
                assert!(json_str.contains("cannot be empty"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    #[test]
    fn test_validate_invalid_activity_key_chars() {
        let mut definition = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step.invalid".to_string(), // dots not allowed
                worker: "test".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let result = definition.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json_str = errors.to_json().to_string();
                assert!(json_str.contains("valid identifier"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    // ========================================================================
    // YAML Parsing with Dependencies
    // ========================================================================

    #[test]
    fn test_from_yaml_with_depends_on() {
        let yaml = r#"
name: test_deps
activities:
  - key: step1
    worker: builtin
  - key: step2
    worker: builtin
    depends_on:
      - step1
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(def.activities.len(), 2);
        let step2 = &def.activities[1];
        let deps = step2.depends_on.as_ref().unwrap();
        assert_eq!(deps[0].activity_key, "step1");
    }

    #[test]
    fn test_from_yaml_with_dependency_of() {
        let yaml = r#"
name: test_dep_of
activities:
  - key: step1
    worker: builtin
    dependency_of:
      - step2
  - key: step2
    worker: builtin
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        // After normalization, step2 should depend_on step1
        let step2 = def.activities.iter().find(|a| a.key == "step2").unwrap();
        let deps = step2.depends_on.as_ref().unwrap();
        assert_eq!(deps[0].activity_key, "step1");
        // dependency_of should be cleared
        let step1 = def.activities.iter().find(|a| a.key == "step1").unwrap();
        assert!(step1.dependency_of.is_none());
    }

    #[test]
    fn test_from_yaml_with_conditions() {
        let yaml = r#"
name: test_conditions
activities:
  - key: step1
    worker: builtin
  - key: step2
    worker: builtin
    depends_on:
      - activity_key: step1
        condition: "{{step1.status == 'completed'}}"
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        let step2 = &def.activities[1];
        let deps = step2.depends_on.as_ref().unwrap();
        assert_eq!(deps[0].activity_key, "step1");
        let conditions = deps[0].conditions.as_ref().unwrap();
        assert_eq!(conditions[0], "{{step1.status == 'completed'}}");
    }

    // ========================================================================
    // apply_duration Edge Cases
    // ========================================================================

    #[test]
    fn test_apply_duration_zero() {
        let base = Utc::now();
        let result = apply_duration(base, "0s").unwrap();
        assert_eq!(result, base);
    }

    #[test]
    fn test_apply_duration_large_value() {
        let base = Utc::now();
        let result = apply_duration(base, "1000000s");
        assert!(result.is_ok());
    }

    #[test]
    fn test_apply_duration_empty_string() {
        let base = Utc::now();
        let result = apply_duration(base, "");
        assert!(result.is_err());
    }

    #[test]
    fn test_apply_duration_no_number() {
        let base = Utc::now();
        let result = apply_duration(base, "ms");
        assert!(result.is_err());
    }

    #[test]
    fn test_apply_duration_months_boundary() {
        use chrono::NaiveDate;
        // March 31 + 1 month = April 30 (April has 30 days)
        let base = DateTime::<Utc>::from_naive_utc_and_offset(
            chrono::NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2025, 3, 31).unwrap(),
                chrono::NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
            ),
            Utc,
        );
        let result = apply_duration(base, "1mo").unwrap();
        assert_eq!(result.month(), 4);
        assert_eq!(result.day(), 30);
    }

    // ========================================================================
    // ActivitySettings Tests
    // ========================================================================

    #[test]
    fn test_activity_settings_default() {
        let settings = ActivitySettings::default();
        assert!(settings.timeout_seconds.is_none());
        assert!(settings.retry.is_none());
        assert!(settings.delay.is_none());
        assert!(settings.scheduled_for.is_none());
    }

    #[test]
    fn test_retry_policy_default() {
        let retry = RetryPolicy::default();
        assert_eq!(retry.max_attempts, 1);
        assert_eq!(retry.base_seconds, 2);
        assert_eq!(retry.factor, 2.0);
        assert_eq!(retry.max_seconds, 300);
        assert!(matches!(retry.strategy, BackoffStrategy::Exponential));
    }

    #[test]
    fn test_backoff_strategy_serde() {
        let exp: BackoffStrategy = serde_json::from_str("\"exponential\"").unwrap();
        assert_eq!(exp, BackoffStrategy::Exponential);

        let fixed: BackoffStrategy = serde_json::from_str("\"fixed\"").unwrap();
        assert_eq!(fixed, BackoffStrategy::Fixed);
    }

    #[test]
    fn test_budget_action_default() {
        let action = BudgetAction::default();
        assert_eq!(action, BudgetAction::Abort);
    }

    #[test]
    fn test_budget_settings_serde() {
        let json = r#"{"limit":"10.00","action":"continue"}"#;
        let settings: BudgetSettings = serde_json::from_str(json).unwrap();
        assert_eq!(settings.limit, Some(Decimal::new(1000, 2)));
        assert_eq!(settings.action, Some(BudgetAction::Continue));
    }

    // ========================================================================
    // is_false Helper Tests
    // ========================================================================

    #[test]
    fn test_is_false_helper() {
        assert!(is_false(&false));
        assert!(!is_false(&true));
    }

    // ========================================================================
    // Long Dependency Chain Tests
    // ========================================================================

    #[test]
    fn test_validate_long_dependency_chain() {
        // Build a chain: step0 -> step1 -> step2 -> ... -> step9
        let mut activities: Vec<ActivityDefinition> = Vec::new();
        for i in 0..10 {
            let depends_on = if i == 0 {
                None
            } else {
                Some(vec![ActivityRelationship {
                    activity_key: format!("step{}", i - 1),
                    conditions: None,
                    is_back_edge: false,
                }])
            };
            activities.push(ActivityDefinition {
                key: format!("step{}", i),
                worker: "test".to_string(),
                activity_name: None,
                parameters: None,
                depends_on,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            });
        }

        let mut definition = WorkflowDefinition {
            name: "long_chain".to_string(),
            settings: None,
            activities,
        };

        let result = definition.validate();
        assert!(result.is_ok());
    }

    // ========================================================================
    // Fan-in / Fan-out Tests
    // ========================================================================

    #[test]
    fn test_validate_fan_out_fan_in() {
        // step1 -> step2, step3 (fan-out)
        // step2, step3 -> step4 (fan-in)
        let yaml = r#"
name: fan_test
activities:
  - key: step1
    worker: builtin
    dependency_of:
      - step2
      - step3
  - key: step2
    worker: builtin
    dependency_of:
      - step4
  - key: step3
    worker: builtin
    dependency_of:
      - step4
  - key: step4
    worker: builtin
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(def.activities.len(), 4);
        let step4 = def.activities.iter().find(|a| a.key == "step4").unwrap();
        let deps = step4.depends_on.as_ref().unwrap();
        assert_eq!(deps.len(), 2);
    }

    // ========================================================================
    // default_worker Tests
    // ========================================================================

    #[test]
    fn test_default_worker_from_yaml() {
        let yaml = r#"
name: test_default_worker
activities:
  - key: step1
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(def.activities[0].worker, "std");
    }

    // ========================================================================
    // ActivityDefinition Serde Edge Cases
    // ========================================================================

    #[test]
    fn test_activity_definition_with_streaming() {
        let yaml = r#"
name: test_streaming
activities:
  - key: llm_step
    worker: std
    streaming: true
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert!(def.activities[0].streaming.is_enabled());
    }

    #[test]
    fn test_activity_definition_with_iteration_limit() {
        let yaml = r#"
name: test_iter
activities:
  - key: step1
    worker: std
    iteration_limit: 5
    iteration_scoped: true
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(def.activities[0].iteration_limit, Some(5));
        assert!(def.activities[0].iteration_scoped);
    }

    #[test]
    fn test_activity_definition_with_output_definitions() {
        let yaml = r#"
name: test_outputs
activities:
  - key: step1
    worker: std
    outputs:
      - name: result
        type: value
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        let outputs = def.activities[0].output_definitions.as_ref().unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].name, "result");
    }

    // ========================================================================
    // content_hash Tests
    // ========================================================================

    #[test]
    fn test_content_hash_deterministic() {
        let def = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "std".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let hash1 = def.content_hash();
        let hash2 = def.content_hash();
        assert_eq!(hash1, hash2);
        assert_eq!(hash1.len(), 32); // SHA-256 = 32 bytes
    }

    #[test]
    fn test_content_hash_differs_for_different_definitions() {
        let def1 = WorkflowDefinition {
            name: "workflow_a".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "std".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let def2 = WorkflowDefinition {
            name: "workflow_b".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "std".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        assert_ne!(def1.content_hash(), def2.content_hash());
    }

    #[test]
    fn test_content_hash_differs_for_different_activities() {
        let def1 = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "std".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let def2 = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step2".to_string(),
                worker: "std".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: None,
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        assert_ne!(def1.content_hash(), def2.content_hash());
    }

    // ========================================================================
    // validate_activity_settings Tests
    // ========================================================================

    #[test]
    fn test_validate_activity_settings_delay_and_scheduled_for_mutually_exclusive() {
        let mut def = WorkflowDefinition {
            name: "test".to_string(),
            settings: None,
            activities: vec![ActivityDefinition {
                key: "step1".to_string(),
                worker: "std".to_string(),
                activity_name: None,
                parameters: None,
                depends_on: None,
                dependency_of: None,
                settings: Some(ActivitySettings {
                    delay: Some("5s".to_string()),
                    scheduled_for: Some("2025-12-01T09:00:00Z".to_string()),
                    timeout_seconds: None,
                    retry: None,
                    budget: None,
                    cache: false,
                    cache_ttl: None,
                    iteration_limit: None,
                    wait_for_signal: None,
                    ..Default::default()
                }),
                output_definitions: None,
                iteration_scoped: false,
                iteration_limit: None,
                is_loop_activity: false,
                streaming: Default::default(),
            }],
        };

        let result = def.validate();
        assert!(result.is_err());
        match result.unwrap_err() {
            ValidationError::MultipleErrors(errors) => {
                let json_str = errors.to_json().to_string();
                assert!(json_str.contains("mutually exclusive"));
            }
            _ => panic!("Expected MultipleErrors"),
        }
    }

    #[test]
    fn test_validate_activity_settings_delay_only_is_valid() {
        let yaml = r#"
name: test_delay
activities:
  - key: step1
    worker: std
    settings:
      delay: "5s"
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(
            def.activities[0].settings.as_ref().unwrap().delay,
            Some("5s".to_string())
        );
    }

    #[test]
    fn test_validate_activity_settings_scheduled_for_only_is_valid() {
        let yaml = r#"
name: test_scheduled
activities:
  - key: step1
    worker: std
    settings:
      scheduled_for: "2025-12-01T09:00:00Z"
"#;
        let def = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(
            def.activities[0].settings.as_ref().unwrap().scheduled_for,
            Some("2025-12-01T09:00:00Z".to_string())
        );
    }

    // ========================================================================
    // parse_scheduled_for Edge Cases
    // ========================================================================

    #[test]
    fn test_parse_scheduled_for_invalid_format() {
        let result = parse_scheduled_for("not-a-timestamp");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid ISO 8601"));
    }

    #[test]
    fn test_parse_scheduled_for_epoch() {
        let result = parse_scheduled_for("1970-01-01T00:00:00Z");
        assert!(result.is_ok());
        assert_eq!(result.unwrap().timestamp(), 0);
    }

    // =========================================================================
    // ActivitySettings streaming field tests
    // =========================================================================

    #[test]
    fn test_activity_settings_default_streaming_is_disabled() {
        let settings = ActivitySettings::default();
        assert!(settings.streaming.is_disabled());
        assert!(!settings.streaming.is_enabled());
    }

    #[test]
    fn test_activity_settings_with_streaming_enabled() {
        let settings = ActivitySettings {
            streaming: StreamingConfig::Simple(true),
            ..Default::default()
        };
        assert!(settings.streaming.is_enabled());
    }

    #[test]
    fn test_activity_settings_streaming_serialization_skips_disabled() {
        let settings = ActivitySettings::default();
        let json = serde_json::to_value(&settings).unwrap();
        // Disabled streaming should be skipped via skip_serializing_if
        assert!(json.get("streaming").is_none());
    }

    #[test]
    fn test_activity_settings_streaming_serialization_includes_enabled() {
        let settings = ActivitySettings {
            streaming: StreamingConfig::Simple(true),
            ..Default::default()
        };
        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json.get("streaming"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn test_activity_settings_streaming_deserialization_missing() {
        // Missing streaming field should default to Disabled
        let json = serde_json::json!({"cache": false});
        let settings: ActivitySettings = serde_json::from_value(json).unwrap();
        assert!(settings.streaming.is_disabled());
    }

    #[test]
    fn test_activity_settings_streaming_deserialization_true() {
        let json = serde_json::json!({"streaming": true});
        let settings: ActivitySettings = serde_json::from_value(json).unwrap();
        assert!(settings.streaming.is_enabled());
    }

    #[test]
    fn test_activity_settings_streaming_deserialization_false() {
        let json = serde_json::json!({"streaming": false});
        let settings: ActivitySettings = serde_json::from_value(json).unwrap();
        assert!(!settings.streaming.is_enabled());
    }

    #[test]
    fn test_activity_settings_streaming_deserialization_detailed() {
        let json = serde_json::json!({"streaming": {"enabled": true}});
        let settings: ActivitySettings = serde_json::from_value(json).unwrap();
        assert!(settings.streaming.is_enabled());
    }

    #[test]
    fn test_activity_settings_streaming_roundtrip() {
        let original = ActivitySettings {
            timeout_seconds: Some(30),
            streaming: StreamingConfig::Simple(true),
            ..Default::default()
        };
        let json = serde_json::to_value(&original).unwrap();
        let deserialized: ActivitySettings = serde_json::from_value(json).unwrap();
        assert!(deserialized.streaming.is_enabled());
        assert_eq!(deserialized.timeout_seconds, Some(30));
    }

    /// #18: every activity on a cycle is a loop member, not just the
    /// back-edge's endpoints; activities before and after the loop are not
    #[test]
    fn test_all_steps_of_a_longer_loop_are_loop_members() {
        let definition = WorkflowDefinition::from_yaml(
            r#"
name: three_step
activities:
  - key: start
    activity_name: echo
  - key: head
    activity_name: echo
    iteration_limit: 3
    depends_on:
      - start
      - activity_key: tail
        conditions: ["{{ tail.status == 'completed' }}"]
  - key: middle
    activity_name: echo
    depends_on: [head]
  - key: tail
    activity_name: echo
    depends_on: [middle]
  - key: done
    activity_name: echo
    depends_on: [tail]
"#,
        )
        .unwrap();
        let is_loop = |key: &str| {
            definition
                .activities
                .iter()
                .find(|a| a.key == key)
                .unwrap()
                .is_loop_activity
        };
        assert!(is_loop("head") && is_loop("middle") && is_loop("tail"));
        assert!(!is_loop("start"));
        assert!(!is_loop("done"));
    }

    /// The back-edges of a definition, as (activity, the dependency marked
    /// `is_back_edge`), in written order
    fn back_edges(definition: &WorkflowDefinition) -> Vec<(String, String)> {
        definition
            .activities
            .iter()
            .flat_map(|activity| {
                activity
                    .depends_on
                    .iter()
                    .flatten()
                    .filter(|dep| dep.is_back_edge)
                    .map(|dep| (activity.key.clone(), dep.activity_key.clone()))
            })
            .collect()
    }

    fn pair(activity: &str, dependency: &str) -> (String, String) {
        (activity.to_string(), dependency.to_string())
    }

    /// The repair loop from #26 (`run → check → fix → run`)
    const REPAIR_LOOP: &str = r#"
name: repair
activities:
  - key: run
    activity_name: echo
    iteration_limit: 5
    depends_on:
      - activity_key: fix
        conditions: ["{{ fix.status == 'completed' }}"]
  - key: check
    activity_name: echo
    depends_on: [run]
  - key: fix
    activity_name: echo
    depends_on:
      - activity_key: check
        conditions: ["{{ check.result == 'fail' }}"]
  - key: done
    activity_name: echo
    depends_on:
      - activity_key: check
        conditions: ["{{ check.result == 'pass' }}"]
"#;

    /// #26 [loop-backedge-by-name]: the back-edge is the dependency that leads
    /// back to the loop's first written step, whatever the keys are called
    #[test]
    fn test_back_edge_follows_written_order_not_key_names() {
        let definition = WorkflowDefinition::from_yaml(REPAIR_LOOP).unwrap();
        assert_eq!(back_edges(&definition), vec![pair("run", "fix")]);

        // Renaming the steps must not move the back-edge
        let renamed = REPAIR_LOOP
            .replace("run", "z_run")
            .replace("check", "y_check")
            .replace("fix", "x_fix");
        let renamed = WorkflowDefinition::from_yaml(&renamed).unwrap();
        assert_eq!(back_edges(&renamed), vec![pair("z_run", "x_fix")]);
    }

    /// #26: a loop with two branches (`head → a → a2 → join`, `head → b →
    /// join`, `join → head`) has exactly one back-edge, so it validates
    #[test]
    fn test_diamond_loop_has_one_back_edge_to_its_first_step() {
        let definition = WorkflowDefinition::from_yaml(
            r#"
name: diamond
activities:
  - key: head
    activity_name: echo
    iteration_limit: 3
    depends_on:
      - activity_key: join
        conditions: ["{{ join.status == 'completed' }}"]
  - key: a
    activity_name: echo
    depends_on: [head]
  - key: a2
    activity_name: echo
    depends_on: [a]
  - key: b
    activity_name: echo
    depends_on: [head]
  - key: join
    activity_name: echo
    depends_on: [a2, b]
"#,
        )
        .expect("a loop with an exit mechanism is valid");
        assert_eq!(back_edges(&definition), vec![pair("head", "join")]);
    }

    /// #26: a loop written with `dependency_of` gets the same back-edge, both
    /// when parsed and when validated again after normalization (as the
    /// repository does before storing). The condition on the `dependency_of`
    /// entry is the loop's exit mechanism
    #[test]
    fn test_back_edge_written_with_dependency_of() {
        let mut definition = WorkflowDefinition::from_yaml(
            r#"
name: repair
activities:
  - key: run
    activity_name: echo
  - key: check
    activity_name: echo
    depends_on: [run]
  - key: fix
    activity_name: echo
    depends_on:
      - activity_key: check
        conditions: ["{{ check.result == 'fail' }}"]
    dependency_of:
      - activity_key: run
        conditions: ["{{ fix.status == 'completed' }}"]
"#,
        )
        .expect("the condition on the back-edge is an exit mechanism");
        assert_eq!(back_edges(&definition), vec![pair("run", "fix")]);

        definition.validate().unwrap();
        assert_eq!(back_edges(&definition), vec![pair("run", "fix")]);
    }

    /// #26: back-edge and loop markings present in the input (as in an
    /// exported definition) are recomputed, not kept alongside the computed
    /// ones
    #[test]
    fn test_back_edge_markings_in_the_input_are_recomputed() {
        let exported = REPAIR_LOOP.replace(
            "    depends_on: [run]\n",
            "    is_loop_activity: true\n    depends_on:\n      - activity_key: run\n        is_back_edge: true\n",
        );
        let exported = format!(
            "{exported}  - key: after\n    activity_name: echo\n    is_loop_activity: true\n    depends_on: [done]\n"
        );
        let definition = WorkflowDefinition::from_yaml(&exported).unwrap();
        assert_eq!(back_edges(&definition), vec![pair("run", "fix")]);
        let after = definition
            .activities
            .iter()
            .find(|a| a.key == "after")
            .unwrap();
        assert!(!after.is_loop_activity);
    }

    /// #26: in a two-step loop where both dependencies have conditions, the
    /// back-edge is the one leading back to the step written first
    #[test]
    fn test_two_step_loop_with_conditions_both_ways_follows_written_order() {
        let definition = WorkflowDefinition::from_yaml(
            r#"
name: two_step
activities:
  - key: draft
    activity_name: echo
    iteration_limit: 3
    depends_on:
      - activity_key: review
        conditions: ["{{ review.approved == false }}"]
  - key: review
    activity_name: echo
    depends_on:
      - activity_key: draft
        conditions: ["{{ draft.status == 'completed' }}"]
"#,
        )
        .unwrap();
        assert_eq!(back_edges(&definition), vec![pair("draft", "review")]);
    }

    // #87: keys a definition does not have, and the workflow's `max_retries`

    /// What a definition is refused with, by field. One that cannot be read
    /// at all is reported under `definition`, which is where the API puts it.
    fn refusals(
        parsed: Result<WorkflowDefinition, ValidationError>,
    ) -> HashMap<String, Vec<String>> {
        match parsed.expect_err("the definition should be refused") {
            ValidationError::MultipleErrors(errors) => errors.errors().clone(),
            ValidationError::SingleError(message) => {
                HashMap::from([("definition".to_string(), vec![message])])
            }
        }
    }

    /// Everything said under `field`, or nothing
    fn said(errors: &HashMap<String, Vec<String>>, field: &str) -> String {
        errors
            .get(field)
            .map(|messages| messages.join("\n"))
            .unwrap_or_default()
    }

    fn fields(errors: &HashMap<String, Vec<String>>) -> Vec<&str> {
        let mut fields: Vec<&str> = errors.keys().map(String::as_str).collect();
        fields.sort_unstable();
        fields
    }

    /// The definition of #87: both settings were accepted and did nothing
    #[test]
    fn test_settings_that_do_not_exist_are_refused() {
        let errors = refusals(WorkflowDefinition::from_yaml(
            r#"
name: ignored_settings
activities:
  - key: step
    activity_name: echo
    settings:
      timeout: 30
      max_retries: 0
"#,
        ));

        assert_eq!(fields(&errors), ["activity.step.settings"]);
        let messages = &errors["activity.step.settings"];
        assert_eq!(messages.len(), 2, "{messages:?}");

        let timeout = messages
            .iter()
            .find(|m| m.contains("'timeout'"))
            .expect("an error that names `timeout`");
        assert!(
            timeout.starts_with(
                "Unknown key 'timeout' in an activity's settings. The keys it can have are: "
            ),
            "{timeout}"
        );
        assert!(timeout.contains("timeout_seconds"), "{timeout}");

        // `max_retries` is a setting of the workflow: the error says what to
        // write on an activity
        let max_retries = messages
            .iter()
            .find(|m| m.contains("'max_retries'"))
            .expect("an error that names `max_retries`");
        assert!(max_retries.ends_with(MAX_RETRIES_HINT), "{max_retries}");
    }

    /// One wrong key at each place a definition has fixed keys: every one is
    /// reported, under the field it was written in
    #[test]
    fn test_unknown_key_is_refused_wherever_it_is_written() {
        let errors = refusals(WorkflowDefinition::from_yaml(
            r#"
name: every_level
summary: Never kept
settings:
  retries: 2
  budget:
    limit: 1.00
    limit_usd: 1.00
activities:
  - key: first
    activity_name: echo
    priority: 5
    streaming:
      enabled: true
      enable: true
    outputs:
      - name: result
        output_type: value
    settings:
      timeout_secs: 30
      retry:
        max_attempts: 2
        attempts: 2
      budget:
        limit: 0.50
        on_exceeded: abort
      wait_for_signal:
        event_name: approved
        event: approved
  - key: second
    activity_name: echo
    depend_on: [first]
    depends_on:
      - activity_key: first
        when: "{{ first.status == 'completed' }}"
    dependency_of:
      - activity_key: third
        unless: "{{ first.status == 'failed' }}"
  - key: third
    activity_name: echo
"#,
        ));

        let expected = [
            ("activity.first", "priority", "an activity"),
            ("activity.first.outputs", "output_type", "an output"),
            (
                "activity.first.settings",
                "timeout_secs",
                "an activity's settings",
            ),
            ("activity.first.settings.budget", "on_exceeded", "`budget`"),
            ("activity.first.settings.retry", "attempts", "`retry`"),
            (
                "activity.first.settings.wait_for_signal",
                "event",
                "`wait_for_signal`",
            ),
            ("activity.first.streaming", "enable", "`streaming`"),
            ("activity.second", "depend_on", "an activity"),
            (
                "activity.second.dependency_of",
                "unless",
                "an entry of `dependency_of`",
            ),
            (
                "activity.second.depends_on",
                "when",
                "an entry of `depends_on`",
            ),
            ("definition", "summary", "a workflow definition"),
            ("settings", "retries", "a workflow's settings"),
            ("settings.budget", "limit_usd", "`budget`"),
        ];
        assert_eq!(
            fields(&errors),
            expected.map(|(field, _, _)| field),
            "{errors:#?}"
        );
        for (field, key, what) in expected {
            let message = said(&errors, field);
            assert!(
                message.starts_with(&format!(
                    "Unknown key '{key}' in {what}. The keys it can have are: "
                )),
                "{field}: {message}"
            );
        }
    }

    /// A key that exists somewhere else, or that the server sets, gets a
    /// sentence that says where it goes
    #[test]
    fn test_unknown_key_that_belongs_elsewhere_says_where() {
        let said_for = |top: &str, on_activity: &str, in_settings: &str| {
            let yaml = format!(
                "name: misplaced\n{top}activities:\n  - key: step\n    activity_name: echo\n\
                 {on_activity}    settings:\n      timeout_seconds: 30\n{in_settings}"
            );
            let errors = refusals(WorkflowDefinition::from_yaml(&yaml));
            assert_eq!(errors.len(), 1, "{errors:#?}");
            errors
                .into_values()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n")
        };

        // At the top: what an exported definition carries, and `description`
        for key in ["version", "created_at"] {
            let message = said_for(&format!("{key}: \"1\"\n"), "", "");
            assert!(message.ends_with("leave them out"), "{message}");
        }
        let message = said_for("description: What it does\n", "", "");
        assert!(message.ends_with("make it a comment"), "{message}");

        // A setting written on the activity
        let message = said_for("", "    timeout_seconds: 30\n", "");
        assert!(
            message.ends_with("`timeout_seconds` belongs under the activity's `settings`"),
            "{message}"
        );
        let message = said_for("", "    max_retries: 2\n", "");
        assert!(message.ends_with(MAX_RETRIES_HINT), "{message}");

        // An activity's own key written under its settings. `streaming` is a
        // field of the settings a worker receives, and is refused all the same
        for key in ["iteration_scoped", "streaming"] {
            let message = said_for("", "", &format!("      {key}: true\n"));
            assert!(
                message.starts_with(&format!("Unknown key '{key}' in an activity's settings.")),
                "{message}"
            );
            assert!(
                message.ends_with(&format!(
                    "`{key}` is set on the activity itself, beside `settings`"
                )),
                "{message}"
            );
            assert!(
                !message.contains(&format!(" {key},")),
                "`{key}` is offered as a setting: {message}"
            );
        }

        // A key that exists nowhere gets the list and no more
        let message = said_for("", "", "      bogus: true\n");
        assert!(
            !message.contains("beside") && !message.contains("max_attempts"),
            "{message}"
        );
    }

    /// The keys the server computes are accepted, since an exported
    /// definition has them, but they are not offered as keys to write
    #[test]
    fn test_computed_keys_are_accepted_and_not_offered() {
        let source = |extra: &str| {
            format!(
                r#"
name: computed
activities:
  - key: draft
    activity_name: echo
    is_loop_activity: true
    iteration_limit: 3
{extra}    depends_on:
      - activity_key: draft
        conditions: ["{{{{ draft.done == false }}}}"]
        is_back_edge: true
"#
            )
        };
        WorkflowDefinition::from_yaml(&source("")).expect("computed keys are accepted");

        let errors = refusals(WorkflowDefinition::from_yaml(&source(
            "    looping: true\n",
        )));
        let message = said(&errors, "activity.draft");
        assert!(message.contains("iteration_limit"), "{message}");
        assert!(!message.contains("is_loop_activity"), "{message}");

        let errors = refusals(WorkflowDefinition::from_yaml(
            &source("").replace("is_back_edge: true", "back_edge: true"),
        ));
        let message = said(&errors, "activity.draft.depends_on");
        assert!(message.contains("activity_key, conditions"), "{message}");
        assert!(!message.contains("is_back_edge"), "{message}");
    }

    /// Every key a definition has, in its short and long forms, with
    /// parameters that look like settings
    const EVERY_KEY: &str = r#"
name: every_key
settings:
  timeout: 3600
  max_retries: 2
  budget:
    limit: 5.00
    action: abort
activities:
  - key: first
    worker: std
    activity_name: echo
    parameters:
      timeout: 30
      max_retries: 9
      settings: {anything: [1, {goes: here}]}
    outputs:
      - result
      - name: report
        type: file
    iteration_scoped: true
    streaming: true
    settings:
      timeout_seconds: 30
      retry:
        max_attempts: 3
        strategy: fixed
        base_seconds: 1
        factor: 2.0
        max_seconds: 10
      budget:
        limit: 1.00
        action: continue
      cache: true
      cache_ttl: 60
      delay: 1s
    dependency_of:
      - second
  - key: second
    activity_name: echo
    iteration_limit: 3
    streaming:
      enabled: true
    depends_on:
      - activity_key: second
        conditions: ["{{ second.done == false }}"]
    settings:
      iteration_limit: 3
      scheduled_for: "2030-01-01T00:00:00Z"
      wait_for_signal:
        event_name: approved
        timeout_seconds: 60
        on_timeout: continue
        hold_early: true
  - key: third
    activity_name: echo
    depends_on:
      - activity_key: second
        condition: "{{ second.status == 'completed' }}"
"#;

    #[test]
    fn test_definition_with_every_key_is_accepted() {
        let definition = WorkflowDefinition::from_yaml(EVERY_KEY).expect("every key exists");

        // Nothing written was dropped on the way in
        let activity = |key: &str| {
            definition
                .activities
                .iter()
                .find(|activity| activity.key == key)
                .unwrap()
        };
        let first = activity("first");
        let parameters = first.parameters.as_ref().unwrap();
        assert_eq!(parameters["max_retries"], serde_json::json!(9));
        assert_eq!(first.settings.as_ref().unwrap().cache_ttl, Some(60));
        assert!(first.streaming.is_enabled());
        let second = activity("second");
        assert!(second.streaming.is_enabled());
        assert!(second.is_loop_activity);
    }

    /// What the server writes it also reads: a definition serialized from
    /// its structs has no key that is refused
    #[test]
    fn test_serialized_definition_is_accepted() {
        let definition = WorkflowDefinition::from_yaml(EVERY_KEY).unwrap();

        let json = definition.to_json().unwrap();
        WorkflowDefinition::from_json(&json).expect("its own JSON is accepted");
        let yaml = definition.to_yaml().unwrap();
        WorkflowDefinition::from_yaml(&yaml).expect("its own YAML is accepted");
    }

    #[test]
    fn test_unknown_key_is_refused_in_json() {
        let errors = refusals(WorkflowDefinition::from_json(
            r#"{
                "name": "from_json",
                "activities": [
                    {"key": "step", "activity_name": "echo", "settings": {"timeout": 30}}
                ]
            }"#,
        ));
        assert!(
            said(&errors, "activity.step.settings").contains("Unknown key 'timeout'"),
            "{errors:#?}"
        );
    }

    /// Unknown keys are reported with what validation finds, not before it
    #[test]
    fn test_unknown_keys_are_reported_with_validation_errors() {
        let errors = refusals(WorkflowDefinition::from_yaml(
            r#"
name: two_problems
activities:
  - key: step
    activity_name: echo
    retries: 2
    depends_on: [missing]
"#,
        ));
        assert_eq!(
            fields(&errors),
            ["activity.step", "activity.step.depends_on"],
            "{errors:#?}"
        );
        assert!(said(&errors, "activity.step").contains("Unknown key 'retries'"));
        assert!(said(&errors, "activity.step.depends_on").contains("missing"));
    }

    /// A known key with a value of the wrong kind is a parse error, as it
    /// was: the check for unknown keys does not come into it
    #[test]
    fn test_wrong_type_is_a_parse_error() {
        let errors = refusals(WorkflowDefinition::from_yaml(
            r#"
name: wrong_type
activities:
  - key: step
    activity_name: echo
    settings:
      cache: {enabled: true}
"#,
        ));
        let message = said(&errors, "definition");
        assert!(message.starts_with("Failed to parse YAML"), "{message}");
        assert!(message.contains("settings.cache"), "{message}");
    }

    #[test]
    fn test_field_names_are_the_keys_serde_reads() {
        // Under the names a definition writes them with, not the fields'
        assert!(field_names::<ActivityDefinition>().contains(&"outputs"));
        assert!(!field_names::<ActivityDefinition>().contains(&"output_definitions"));
        assert_eq!(
            field_names::<WorkflowDefinition>(),
            ["name", "activities", "settings"]
        );
        assert_eq!(field_names::<StreamingOptions>(), ["enabled"]);

        // Something that is not read as a struct has none
        assert!(field_names::<String>().is_empty());
        assert!(field_names::<Vec<ActivityDefinition>>().is_empty());
    }

    /// The retry policy an activity is queued with
    #[test]
    fn test_workflow_max_retries_is_the_default_for_activities_without_retry() {
        let policy = |workflow_settings: &str, activity_settings: &str| {
            let definition = WorkflowDefinition::from_yaml(&format!(
                "name: retries\n{workflow_settings}activities:\n  - key: step\n    \
                 activity_name: echo\n{activity_settings}"
            ))
            .unwrap();
            definition.retry_policy_for(&definition.activities[0])
        };
        let max_retries = |n: &str| format!("settings:\n  max_retries: {n}\n");
        const OWN_RETRY: &str =
            "    settings:\n      retry:\n        max_attempts: 5\n        strategy: fixed\n";

        // The definition gives neither: the queue's default applies
        assert!(policy("", "").is_none());
        assert!(policy("settings:\n  timeout: 60\n", "").is_none());
        assert!(policy("", "    settings:\n      timeout_seconds: 30\n").is_none());

        // `max_retries` counts the tries after the first; the backoff is the
        // default one
        let inherited = policy(&max_retries("2"), "").expect("a policy");
        assert_eq!(inherited.max_attempts, 3);
        let default = RetryPolicy::default();
        assert_eq!(inherited.strategy, default.strategy);
        assert_eq!(inherited.base_seconds, default.base_seconds);
        assert_eq!(inherited.factor, default.factor);
        assert_eq!(inherited.max_seconds, default.max_seconds);

        // No retries is one try
        assert_eq!(policy(&max_retries("0"), "").unwrap().max_attempts, 1);

        // Settings without `retry` still take the workflow's
        let with_timeout = policy(
            &max_retries("1"),
            "    settings:\n      timeout_seconds: 30\n",
        );
        assert_eq!(with_timeout.unwrap().max_attempts, 2);

        // An activity's own `retry` is used whole
        let own = policy(&max_retries("0"), OWN_RETRY).unwrap();
        assert_eq!(own.max_attempts, 5);
        assert_eq!(own.strategy, BackoffStrategy::Fixed);

        // The largest `max_retries` does not wrap around to no tries
        let most = policy(&max_retries("4294967295"), "").unwrap();
        assert_eq!(most.max_attempts, u32::MAX);
    }
}
