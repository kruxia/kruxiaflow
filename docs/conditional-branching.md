# Conditional Branching

KruxiaFlow runs an activity only when its dependencies are *applicable*.
By default, "applicable" means "completed." Adding `conditions:` to a
dependency edge gates that edge on a runtime expression — and
understanding how multiple dependencies interact with conditions is the
key to writing branching workflows correctly.

This guide is a sibling to [Workflow Loops](loops-guide.md), which
covers the looping case (back-edges with conditions). Here we cover
forward-edge conditional execution: "run activity X only when condition
Y is true."

## The model

An activity waits until every one of its prerequisites is **terminal**:
`completed`, `failed` or `skipped`. Until then it is "not ready", and no
condition is evaluated. Once they all are, each dependency edge is in one
of two states:

- **Applicable**: the prerequisite has completed AND every condition on
  that edge evaluates to `true`.
- **Not applicable**: the prerequisite has completed AND at least one
  condition evaluates to `false`; or the prerequisite **failed or was
  skipped**, in which case the conditions are not evaluated at all.

The exception is a condition that **reads its prerequisite's status**:
that edge routes on the outcome itself, so it is evaluated whatever the
prerequisite ended as. See
[Routing on a failure or a skip](#routing-on-a-failure-or-a-skip).

Decision rule:

> An activity is scheduled when **at least one** of its dependency
> edges is applicable. Edges with failed conditions are simply
> ignored — they do not block scheduling.

In other words, multiple `depends_on` edges form an **OR** at the
edge level. Multiple conditions on a single edge form an **AND**
within that edge.

## Worked example: A → B (conditional) → C

```yaml
activities:
  - key: classify_email
    activity_name: llm_prompt
    # ... outputs result with should_archive: true|false ...

  - key: archive_message
    activity_name: graph_archive
    depends_on:
      - activity_key: classify_email
        conditions:
          - "{{classify_email.result.should_archive == true}}"
```

`archive_message` schedules only when `classify_email` completes AND
its output has `should_archive == true`. If `should_archive` is false,
the edge is not applicable, and since it's `archive_message`'s only
edge, the activity is skipped entirely.

## The non-obvious part: mixing conditional and unconditional dependencies

Here's the pattern that bites people:

```yaml
- key: archive_message
  activity_name: graph_archive
  depends_on:
    - log_action                          # unconditional
    - activity_key: classify_email
      conditions:
        - "{{classify_email.result.should_archive == true}}"
```

This **does not gate** `archive_message` on the condition. The
`log_action` edge is unconditional — it's always applicable once
`log_action` completes. Per the OR-of-edges rule, that single
applicable edge schedules the activity, regardless of what the
conditional edge says. The condition is effectively ignored.

The fix is to put the condition on the edge that actually gates the
activity, and rely on transitive ordering for the other dependency:

```yaml
- key: archive_message
  activity_name: graph_archive
  depends_on:
    - activity_key: log_action
      conditions:
        - "{{classify_email.result.should_archive == true}}"
```

`log_action` already (transitively) depends on `classify_email`, so
its outputs are available in the condition. With only one edge —
conditional — the activity is properly gated.

If you genuinely need *all* of multiple distinct dependencies to be
satisfied AND the same condition to hold, repeat the condition on each
edge:

```yaml
depends_on:
  - activity_key: dep_a
    conditions: ["{{ classify.result.should_archive == true }}"]
  - activity_key: dep_b
    conditions: ["{{ classify.result.should_archive == true }}"]
```

## Branching: archive vs. draft (mutually exclusive)

Forward-edge conditions are how you implement classic if/else fanout:

```yaml
- key: archive_message
  depends_on:
    - activity_key: classify_email
      conditions:
        - "{{classify_email.result.should_archive == true}}"

- key: draft_reply
  depends_on:
    - activity_key: classify_email
      conditions:
        - "{{classify_email.result.should_archive == false}}"
        - "{{classify_email.result.should_draft_reply == true}}"
```

Both activities depend on `classify_email`. The first runs when
`should_archive` is true; the second runs when both `should_archive`
is false AND `should_draft_reply` is true. Multiple conditions on a
single edge are AND'd.

## Routing on a failure or a skip

A conditional edge carries an implicit condition,
`<prerequisite>.status == 'completed'`, **unless one of its own
conditions reads that prerequisite's `status`**. It is the rule GitHub
Actions applies to `if:`.

```yaml
# render must have completed: the condition does not read render.status
- key: publish
  depends_on:
    - activity_key: render
      conditions: ["{{ INPUT.publish }}"]

# runs after render failed: the condition reads render.status
- key: render_plain
  depends_on:
    - activity_key: render
      conditions: ["{{ render.status == 'failed' }}"]
```

**A step that runs after a failure is a way for the workflow still to
succeed.** A workflow fails at the moment its success can no longer be
reached, and nothing is scheduled after that. So `render_plain` above runs
only in a workflow that says what its success is, and whose success does
not need `render`:

```yaml
settings:
  success:
    any_of: [render, render_plain]
```

- **Without `settings.success`,** the first activity to fail fails the
  workflow, so a condition that holds only when its prerequisite failed
  could never apply. A definition that has one is refused at deployment.
- **With it,** such a condition is refused only when the failure always
  loses the workflow's success: its prerequisite is named in `all_of`, say.
- **It is not a failure handler.** Nothing runs because a workflow failed.
  A step that records or announces a failure runs only if the definition
  names it as (part of) its success; otherwise the caller reads the
  workflow's status.
- Routing on a skip (`{{ step.status == 'skipped' }}`) is not affected: a
  skip is not a failure.

See [How a Workflow Ends](architecture.md#how-a-workflow-ends) for the rules.

- **Only the edge's own prerequisite counts.** A condition on the edge
  from `render` that reads `other.status` does not opt out: `render` must
  still have completed.
- **Failed and skipped are both "not completed".** Route on a skip with
  `{{ step.status == 'skipped' }}`, as the loops guide's "give up" step
  does.
- **An edge that doesn't apply this way behaves like any edge whose
  condition is false.** The activity runs if another of its edges is
  applicable, and is skipped if none is; what depends on it is then
  skipped the usual way.
- **Its conditions are not evaluated.** A condition that reads
  `render.result` doesn't fail its activity with `TEMPLATE_ERROR` when
  `render` failed or was skipped: the edge just doesn't apply.
- **How "reads the status" is decided.** From the condition's text: a
  reference to `render.status` anywhere in it counts, in an expression,
  through a filter or inside `{% if %}`. A status reached another way, by
  subscript (`render['status']`) or through a variable the template sets,
  is not seen, and the edge then requires `render` to have completed.
- **A result of another step still needs a guard.** The rule covers
  only the edge's own prerequisite. A condition that reads the result of
  a different step, which may have been skipped or have failed, fails its
  activity with `TEMPLATE_ERROR` when that step has no `result`. Check its
  status first; `and` stops at the first false operand, so the result is
  read only when there is one:

  ```yaml
  conditions: ["{{ classify.status == 'completed' and classify.result.score > 0.5 }}"]
  ```

  The same applies to `{% if %}` blocks in parameters, which this rule
  doesn't cover: use `{% if step.status == 'completed' %}` around
  `{{ step.result... }}`.
- **The guard written out by hand**,
  `{{ render.status == 'completed' and INPUT.publish }}`, keeps its
  meaning.

Unconditional edges and loop back-edges already require a completed
prerequisite; this rule doesn't change them.

## Common pitfalls

| Pattern                                                                  | What you might think                    | What actually happens                                                                                                                                                                                  |
| ------------------------------------------------------------------------ | --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Conditional edge + unconditional sibling edge                            | Activity gated on condition             | Always runs (unconditional sibling is applicable)                                                                                                                                                      |
| `condition:` (singular) at activity level                                | Activity-level gate                     | Silently ignored — no such field. Use `conditions:` under `depends_on:`                                                                                                                                |
| `conditions: ["{{x == true}}", "{{y == true}}"]` on one edge             | Either condition gates                  | Both must be true (AND within edge)                                                                                                                                                                    |
| Multiple `depends_on` edges, each with conditions                        | Both conditions must hold               | Either condition is enough (OR across edges)                                                                                                                                                           |
| `{% if step is defined %}` around `{{ step.result... }}`                 | Guards a step that hasn't run           | Always true: every activity is in the context. Use `{% if step.status == 'completed' %}`; an unguarded reference to a step other than the edge's prerequisite fails the activity with `TEMPLATE_ERROR` |
| A condition that reads only `INPUT` on an edge whose prerequisite failed | Runs when the input says so             | Skipped: the edge requires its prerequisite to have completed, unless a condition reads the prerequisite's `status`                                                                                    |
| `{{ other.result.x }}` in a condition on the edge from `step`            | Not applicable when `other` was skipped | Fails the activity with `TEMPLATE_ERROR`: `other` isn't the edge's prerequisite, and a skipped step has no `result`. Check `other.status == 'completed' and` first                                     |
| A failure branch written as `{{ step['status'] == 'failed' }}`           | Runs after `step` failed                | Never runs after a failure: the subscript isn't seen as reading the status. Write `step.status`                                                                                                        |
| `{{ step.status == 'failed' }}` with no `settings.success`               | Runs after `step` failed                | Refused at deployment: the workflow fails when `step` does, and nothing more is scheduled. Name what success is in `settings.success`                                                                  |
| A step on a failure branch that reports the failure                      | Runs when the workflow fails            | Runs only while the workflow can still succeed. Nothing runs because a workflow failed: read its status from outside                                                                                   |

## See also

- [Workflow Loops](loops-guide.md) — back-edges with conditions
  (looping use case)
- [API Reference](api-reference.md#workflow-definition) — full
  workflow YAML schema
