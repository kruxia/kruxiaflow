//! What a definition's conditions can do under the rule that a workflow fails
//! at the moment its success can no longer be reached (#83).
//!
//! A step conditioned on a prerequisite's failure is a way for the workflow
//! still to succeed, never something that runs because it failed. So a
//! dependency that applies only when its prerequisite failed is of use only
//! if the workflow is still running then: if that failure puts success out of
//! reach, the workflow fails with it, nothing more is scheduled, and the
//! dependency can never apply. A definition that has one is refused.

use super::definition::{ActivityDefinition, ValidationErrors, WorkflowDefinition};
use super::template::{TemplateContext, template_reads, template_variables};
use crate::orchestrator::dependency_evaluator::evaluate_condition;
use std::collections::{HashMap, HashSet};

/// An error for each dependency that applies only when its prerequisite
/// failed, where that failure always fails the workflow.
///
/// `definition` is normalized: every dependency is in a `depends_on`, and
/// back-edges are marked.
///
/// The check sees what can be decided from the definition alone:
///
/// - **Applies only on failure:** one of the dependency's conditions reads
///   nothing but the prerequisite's status, and is false when that is
///   `completed` and when it is `skipped` (`{{ step.status == 'failed' }}`).
///   A condition that also reads something else (`INPUT`, a result) cannot be
///   decided here, and is not refused.
/// - **The failure always fails the workflow:** there is no
///   `settings.success`, so any failure does; or with the prerequisite failed
///   an activity that `all_of` names, or every activity that `any_of` names,
///   cannot complete (see [`cannot_complete_after`]).
pub(super) fn failure_conditions_that_cannot_apply(
    definition: &WorkflowDefinition,
) -> ValidationErrors {
    let mut errors = ValidationErrors::new();
    let success = definition
        .settings
        .as_ref()
        .and_then(|s| s.success.as_ref());

    for (idx, activity) in definition.activities.iter().enumerate() {
        for dependency in forward_dependencies(activity) {
            let prerequisite = &dependency.activity_key;
            let Some(conditions) = dependency.conditions.as_deref() else {
                continue;
            };
            if !applies_only_on_failure(conditions, prerequisite) {
                continue;
            }

            let why = match success {
                None => Some(format!(
                    "without `settings.success`, the workflow fails as soon as an activity \
                     fails, and nothing more is scheduled. To carry on after `{prerequisite}` \
                     fails, name in `settings.success` the activities whose completion makes \
                     the workflow a success"
                )),
                Some(success) => {
                    let lost = cannot_complete_after(definition, prerequisite);
                    let named = |names: &Option<Vec<String>>| names.clone().unwrap_or_default();
                    let all_of: Vec<String> = named(&success.all_of)
                        .into_iter()
                        .filter(|key| lost.contains(key.as_str()))
                        .collect();
                    let any_of = named(&success.any_of);
                    if !all_of.is_empty() {
                        Some(format!(
                            "when `{prerequisite}` fails, {} cannot complete, which \
                             `settings.success.all_of` requires, so the workflow fails and \
                             nothing more is scheduled",
                            quoted(&all_of)
                        ))
                    } else if !any_of.is_empty()
                        && any_of.iter().all(|key| lost.contains(key.as_str()))
                    {
                        Some(format!(
                            "when `{prerequisite}` fails, none of {} can complete, one of \
                             which `settings.success.any_of` requires, so the workflow fails \
                             and nothing more is scheduled",
                            quoted(&any_of)
                        ))
                    } else {
                        None
                    }
                }
            };

            if let Some(why) = why {
                errors.add(
                    &format!("activities[{idx}].depends_on"),
                    &format!(
                        "`{}` depends on `{prerequisite}` with a condition that holds only \
                         when `{prerequisite}` failed, and that dependency can never apply: \
                         {why}.",
                        activity.key
                    ),
                );
            }
        }
    }

    errors
}

/// A list of activity keys for a message: `` `a`, `b` ``
fn quoted(keys: &[String]) -> String {
    keys.iter()
        .map(|key| format!("`{key}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// An activity's dependencies other than loop back-edges. A back-edge
/// requires its prerequisite to have completed, whatever its conditions say.
fn forward_dependencies(
    activity: &ActivityDefinition,
) -> impl Iterator<Item = &super::definition::ActivityRelationship> {
    activity
        .depends_on
        .iter()
        .flatten()
        .filter(|dependency| !dependency.is_back_edge)
}

/// Whether a dependency with these conditions can apply only when its
/// prerequisite failed.
///
/// All of a dependency's conditions must hold, so one that is false is
/// enough to rule a status out. Only a condition that reads the
/// prerequisite's status and nothing else is evaluated: its outcome is then
/// known from the status alone.
fn applies_only_on_failure(conditions: &[String], prerequisite: &str) -> bool {
    let status_path = format!("{prerequisite}.status");
    let decided_by_status: Vec<&String> = conditions
        .iter()
        .filter(|condition| {
            template_reads(condition, &status_path)
                && template_variables(condition)
                    .is_some_and(|read| read.iter().all(|variable| variable == &status_path))
        })
        .collect();
    if decided_by_status.is_empty() {
        return false;
    }

    let ruled_out = |status: &str| {
        let mut context = TemplateContext::new();
        context.add_activity_state(
            prerequisite.to_string(),
            Vec::new(),
            None,
            0,
            rust_decimal::Decimal::ZERO,
            status.to_string(),
        );
        decided_by_status
            .iter()
            .any(|condition| matches!(evaluate_condition(condition, &context), Ok(false)))
    };

    ruled_out("completed") && ruled_out("skipped") && !ruled_out("failed")
}

/// The activities that cannot complete once `failed` has failed, as far as
/// the definition alone shows: `failed` itself, and every activity all of
/// whose ways to run are closed by that.
///
/// An activity is in the set when it has an unconditional dependency on a
/// member (it is skipped), or when every dependency it has is a conditional
/// one on a member whose conditions do not read that member's status (none
/// can apply: a conditional dependency requires a completed prerequisite
/// unless a condition reads its status, #78). A dependency whose conditions
/// do read the status may apply, so it keeps its activity out of the set.
fn cannot_complete_after<'a>(
    definition: &'a WorkflowDefinition,
    failed: &'a str,
) -> HashSet<&'a str> {
    let dependencies: HashMap<&str, Vec<_>> = definition
        .activities
        .iter()
        .map(|activity| {
            (
                activity.key.as_str(),
                forward_dependencies(activity).collect(),
            )
        })
        .collect();

    let mut lost: HashSet<&str> = HashSet::from([failed]);
    loop {
        let mut grew = false;
        for activity in &definition.activities {
            let key = activity.key.as_str();
            if lost.contains(key) {
                continue;
            }
            let deps = &dependencies[key];
            if deps.is_empty() {
                continue;
            }
            let closed = |dependency: &&super::definition::ActivityRelationship| {
                let on = dependency.activity_key.as_str();
                lost.contains(on)
                    && match dependency.conditions.as_deref() {
                        None | Some([]) => true,
                        Some(conditions) => {
                            let status_path = format!("{on}.status");
                            !conditions
                                .iter()
                                .any(|condition| template_reads(condition, &status_path))
                        }
                    }
            };
            let unconditional_on_lost = deps.iter().any(|dependency| {
                matches!(dependency.conditions.as_deref(), None | Some([]))
                    && lost.contains(dependency.activity_key.as_str())
            });
            if unconditional_on_lost || deps.iter().all(closed) {
                lost.insert(key);
                grew = true;
            }
        }
        if !grew {
            return lost;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::ValidationError;

    /// The errors a definition is refused with, as `field: message` lines;
    /// empty if it is accepted
    fn refused(yaml: &str) -> Vec<String> {
        match WorkflowDefinition::from_yaml(yaml) {
            Ok(_) => Vec::new(),
            Err(ValidationError::MultipleErrors(errors)) => {
                let mut lines: Vec<String> = errors
                    .errors()
                    .iter()
                    .flat_map(|(field, messages)| {
                        messages.iter().map(move |m| format!("{field}: {m}"))
                    })
                    .collect();
                lines.sort();
                lines
            }
            Err(other) => vec![other.to_string()],
        }
    }

    /// `a`, then `b` on `a` with `condition`, under `settings`
    fn a_then_b(settings: &str, condition: &str) -> String {
        format!(
            r#"
name: test
{settings}
activities:
  - key: a
    worker: w
    activity_name: run
  - key: b
    worker: w
    activity_name: run
    depends_on:
      - activity_key: a
        conditions: ["{condition}"]
"#
        )
    }

    const SUCCESS_IS_B: &str = "settings:\n  success:\n    all_of: [b]";

    // ------------------------------------------------------------------
    // `settings.success` itself
    // ------------------------------------------------------------------

    #[test]
    fn success_is_read_from_a_definition() {
        let definition = WorkflowDefinition::from_yaml(&a_then_b(
            "settings:\n  success:\n    all_of: [b]\n    any_of: [a, b]",
            "{{ a.status == 'failed' }}",
        ))
        .expect("definition");
        let success = definition.settings.unwrap().success.unwrap();
        assert_eq!(success.all_of(), ["b"]);
        assert_eq!(success.any_of(), ["a", "b"]);

        // And written back
        let yaml = serde_yaml::to_string(&success).unwrap();
        assert_eq!(
            serde_yaml::from_str::<crate::workflow::SuccessSettings>(&yaml).unwrap(),
            success
        );
    }

    #[test]
    fn a_list_that_is_left_out_names_nothing() {
        let success = crate::workflow::SuccessSettings {
            all_of: Some(vec!["a".to_string()]),
            any_of: None,
        };
        assert!(success.any_of().is_empty());
        assert_eq!(
            serde_json::to_value(&success).unwrap(),
            serde_json::json!({ "all_of": ["a"] })
        );
    }

    #[test]
    fn success_must_name_activities_of_the_workflow() {
        let errors = refused(&a_then_b(
            "settings:\n  success:\n    all_of: [b, deliver]\n    any_of: [publish]",
            "{{ a.status == 'completed' }}",
        ));
        assert_eq!(
            errors,
            [
                "settings.success.all_of: `deliver` is not an activity of this workflow",
                "settings.success.any_of: `publish` is not an activity of this workflow",
            ]
        );
    }

    #[test]
    fn a_list_that_is_given_must_not_be_empty() {
        for list in ["all_of", "any_of"] {
            let errors = refused(&a_then_b(
                &format!("settings:\n  success:\n    {list}: []"),
                "{{ a.status == 'completed' }}",
            ));
            assert_eq!(
                errors,
                [format!(
                    "settings.success.{list}: `{list}` must name at least one activity; leave it out otherwise"
                )]
            );
        }
    }

    #[test]
    fn success_must_give_a_list() {
        let errors = refused(&a_then_b(
            "settings:\n  success: {}",
            "{{ a.status == 'completed' }}",
        ));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("settings.success: "), "{errors:?}");
        assert!(
            errors[0].contains("give `all_of`, `any_of` or both"),
            "{errors:?}"
        );
    }

    #[test]
    fn a_key_success_does_not_have_is_refused() {
        let errors = refused(&a_then_b(
            "settings:\n  success:\n    all_of: [b]\n    one_of: [a]",
            "{{ a.status == 'completed' }}",
        ));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("one_of"), "{errors:?}");
    }

    // ------------------------------------------------------------------
    // A dependency that applies only after a failure, and never can
    // ------------------------------------------------------------------

    #[test]
    fn without_success_a_failure_condition_is_refused() {
        let errors = refused(&a_then_b("", "{{ a.status == 'failed' }}"));
        assert_eq!(errors.len(), 1, "{errors:?}");
        let error = &errors[0];
        assert!(
            error.starts_with("activities[1].depends_on: `b` depends on `a`"),
            "{error}"
        );
        assert!(error.contains("holds only when `a` failed"), "{error}");
        assert!(error.contains("without `settings.success`"), "{error}");
        assert!(error.contains("name in `settings.success`"), "{error}");
    }

    #[test]
    fn a_failure_condition_is_seen_however_it_is_written() {
        for condition in [
            "{{a.status=='failed'}}",
            "{{ a.status | upper == 'FAILED' }}",
            "{{ a.status not in ['completed', 'skipped'] }}",
            "{% if a.status == 'failed' %}{{ true }}{% else %}{{ false }}{% endif %}",
        ] {
            assert_eq!(refused(&a_then_b("", condition)).len(), 1, "{condition}");
        }
    }

    #[test]
    fn a_failure_condition_written_as_dependency_of_is_refused() {
        let errors = refused(
            r#"
name: test
activities:
  - key: a
    worker: w
    activity_name: run
    dependency_of:
      - activity_key: b
        conditions: ["{{ a.status == 'failed' }}"]
  - key: b
    worker: w
    activity_name: run
"#,
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("`b` depends on `a`"), "{errors:?}");
    }

    #[test]
    fn one_condition_of_several_that_needs_the_failure_is_enough() {
        let yaml = a_then_b("", "{{ INPUT.notify }}\", \"{{ a.status == 'failed' }}");
        assert_eq!(refused(&yaml).len(), 1);
    }

    /// Conditions that can hold without a failure are left alone, with or
    /// without `settings.success`
    #[test]
    fn a_condition_that_can_hold_without_a_failure_is_accepted() {
        for condition in [
            "{{ a.status == 'completed' }}",
            "{{ a.status == 'skipped' }}",
            "{{ a.status != 'completed' }}",
            "{{ a.status in ['failed', 'skipped'] }}",
            "{{ INPUT.publish }}",
            "{{ a.result.ok == true }}",
        ] {
            assert_eq!(
                refused(&a_then_b("", condition)),
                Vec::<String>::new(),
                "{condition}"
            );
        }
    }

    /// What cannot be decided from the status alone is not refused: the
    /// check must never refuse a definition that could work
    #[test]
    fn a_condition_that_reads_more_than_the_status_is_not_decided() {
        for condition in [
            "{{ a.status == 'failed' and INPUT.notify }}",
            "{{ a.status == 'failed' or INPUT.force }}",
            "{{ a['status'] == 'failed' }}",
            "{{ a.status == 'failed' and b_other.status == 'completed' }}",
        ] {
            assert_eq!(
                refused(&a_then_b("", condition)),
                Vec::<String>::new(),
                "{condition}"
            );
        }
    }

    #[test]
    fn with_success_a_failure_condition_on_an_activity_it_needs_is_refused() {
        let errors = refused(&a_then_b(
            "settings:\n  success:\n    all_of: [a]",
            "{{ a.status == 'failed' }}",
        ));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains(
                "when `a` fails, `a` cannot complete, which `settings.success.all_of` requires"
            ),
            "{errors:?}"
        );
    }

    #[test]
    fn with_success_a_failure_condition_that_leads_to_success_is_accepted() {
        assert_eq!(
            refused(&a_then_b(SUCCESS_IS_B, "{{ a.status == 'failed' }}")),
            Vec::<String>::new()
        );
    }

    /// `report` runs when `draft` fails, but success needs `deliver`, which
    /// needs `draft`: the workflow has failed before `report` could run
    #[test]
    fn with_success_a_failure_condition_is_refused_when_the_failure_loses_success_downstream() {
        let definition = |deliver_depends_on: &str| {
            format!(
                r#"
name: test
settings:
  success:
    all_of: [deliver]
activities:
  - key: draft
    worker: w
    activity_name: run
  - key: review
    worker: w
    activity_name: run
    depends_on: [draft]
  - key: deliver
    worker: w
    activity_name: run
    depends_on:
{deliver_depends_on}
  - key: report
    worker: w
    activity_name: run
    depends_on:
      - activity_key: draft
        conditions: ["{{{{ draft.status == 'failed' }}}}"]
"#
            )
        };

        // Through an unconditional chain
        let errors = refused(&definition("      - review"));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("`report` depends on `draft`"),
            "{errors:?}"
        );
        assert!(
            errors[0].contains("`deliver` cannot complete"),
            "{errors:?}"
        );

        // Through a conditional dependency that needs a completed prerequisite
        let errors = refused(&definition(
            "      - activity_key: review\n        conditions: [\"{{ INPUT.go }}\"]",
        ));
        assert_eq!(errors.len(), 1, "{errors:?}");

        // `deliver` has another way to run: accepted
        let errors = refused(&definition(
            "      - activity_key: review\n        conditions: [\"{{ review.status == 'completed' }}\"]\n      - activity_key: report\n        conditions: [\"{{ report.status == 'completed' }}\"]",
        ));
        assert_eq!(errors, Vec::<String>::new());

        // `deliver` reads the status of what was lost, so it may still run
        let errors = refused(&definition(
            "      - activity_key: review\n        conditions: [\"{{ review.status != 'failed' }}\"]",
        ));
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn with_any_of_a_failure_condition_is_refused_only_when_every_named_activity_is_lost() {
        let definition = |any_of: &str| {
            format!(
                r#"
name: test
settings:
  success:
    any_of: [{any_of}]
activities:
  - key: web
    worker: w
    activity_name: run
  - key: email
    worker: w
    activity_name: run
  - key: note
    worker: w
    activity_name: run
    depends_on:
      - activity_key: web
        conditions: ["{{{{ web.status == 'failed' }}}}"]
"#
            )
        };

        assert_eq!(refused(&definition("web, email")), Vec::<String>::new());

        let errors = refused(&definition("web"));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains(
                "none of `web` can complete, one of which `settings.success.any_of` requires"
            ),
            "{errors:?}"
        );
    }

    /// A loop's back-edge requires a completed prerequisite whatever its
    /// conditions say, so it is not a failure condition
    #[test]
    fn a_back_edge_is_not_a_failure_condition() {
        let errors = refused(
            r#"
name: test
activities:
  - key: work
    worker: w
    activity_name: run
    settings:
      iteration_limit: 3
    depends_on:
      - activity_key: check
        conditions: ["{{ check.status == 'failed' }}"]
  - key: check
    worker: w
    activity_name: run
    depends_on: [work]
"#,
        );
        assert!(
            !errors.iter().any(|e| e.contains("holds only when")),
            "{errors:?}"
        );
    }

    #[test]
    fn what_cannot_complete_after_a_failure() {
        let definition = WorkflowDefinition::from_yaml(
            r#"
name: test
settings:
  success:
    all_of: [root]
activities:
  - key: root
    worker: w
    activity_name: run
  - key: unconditional
    worker: w
    activity_name: run
    depends_on: [root]
  - key: chained
    worker: w
    activity_name: run
    depends_on: [unconditional]
  - key: conditional
    worker: w
    activity_name: run
    depends_on:
      - activity_key: root
        conditions: ["{{ INPUT.go }}"]
  - key: routed
    worker: w
    activity_name: run
    depends_on:
      - activity_key: root
        conditions: ["{{ root.status != 'completed' }}"]
  - key: either
    worker: w
    activity_name: run
    depends_on:
      - activity_key: unconditional
        conditions: ["{{ INPUT.go }}"]
      - activity_key: other
        conditions: ["{{ INPUT.go }}"]
  - key: other
    worker: w
    activity_name: run
"#,
        )
        .expect("definition");

        let mut lost: Vec<&str> = cannot_complete_after(&definition, "root")
            .into_iter()
            .collect();
        lost.sort_unstable();
        assert_eq!(lost, ["chained", "conditional", "root", "unconditional"]);
    }
}
