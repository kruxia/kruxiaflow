# Kruxia Flow Loops Guide

**Version**: MVP (US-3.4)
**Last Updated**: 2025-11-21

This guide covers iterative workflows (loops) in Kruxia Flow, including patterns, best practices, and common pitfalls.

---

## Table of Contents

1. [Overview](#overview)
2. [Loop Patterns](#loop-patterns)
3. [Iteration-Scoped Storage](#iteration-scoped-storage)
4. [Template Syntax](#template-syntax)
5. [Budget Management](#budget-management)
6. [Best Practices](#best-practices)
7. [Common Pitfalls](#common-pitfalls)
8. [Examples](#examples)

---

## Overview

Loops in Kruxia Flow are created by adding a back-edge in the workflow dependency graph: a `depends_on` relationship from a later activity back to an earlier activity. This allows activities to re-execute until a condition is met or an iteration limit is reached.

### Key Concepts

- **Back-Edge**: A dependency from a later activity to an earlier activity creates a loop
- **Iteration-Scoped**: Activities that store results as arrays with a value for each iteration
- **Iteration Counter**: Track how many times a looping activity has executed
- **Budget Accumulation**: Costs accumulate across all iterations (not per-iteration)
- **Exit Mechanisms**: Loops must have at least one way to exit (condition or iteration limit)

### Loop Detection

Loops are detected during workflow validation (at registration time):

1. Workflow definition is submitted via `POST /api/v1/workflow_definitions`
2. Validator walks the activities **in the order they are written** to identify back-edges (see [Which Dependency Is the Back-Edge](#which-dependency-is-the-back-edge))
3. Metadata (`is_loop_activity`, `is_back_edge`) computed and cached in database. Every activity on the cycle is a loop activity, not only the two ends of the back-edge, so loops of three or more steps run every step each round
4. Orchestrator uses O(1) lookups (no runtime graph traversal needed)

### Which Dependency Is the Back-Edge

The back-edge is chosen by the **order the activities are written**, never by their keys. The validator starts from the first activity in the list and follows each activity to the activities that depend on it. A dependency that leads back to an activity already on that path is the back-edge. So a loop starts at its first written step (or where an earlier step leads into it), and the back-edge is that step's dependency on the loop's last step.

**Write a loop's steps in the order they run.** In this repair loop, `run` is written first, so its dependency on `fix` is the back-edge and `run` starts the first round:

```yaml
activities:
  - key: run                  # written first: starts each round
    iteration_limit: 5
    depends_on:
      - activity_key: fix     # the back-edge
        conditions: ["{{ fix.status == 'completed' }}"]
  - key: check
    depends_on: [run]
  - key: fix
    depends_on:
      - activity_key: check
        conditions: ["{{ check.result == 'fail' }}"]
```

- **`dependency_of`**: the same rule applies when the loop is written with `dependency_of` (for example `fix` with `dependency_of: [run]`). Conditions written there are the loop's exit condition.
- **Two-step loops**: if only one of the two dependencies has conditions, that one is the back-edge, whatever the order.
- **Renaming is safe**: renaming a step does not change which dependency is the back-edge.

Before this was fixed (#26), the search started from the alphabetically first key. A rename could move the back-edge, so a loop could start at the wrong step, or a valid loop with two branches could fail validation. Definitions already deployed keep the back-edge they were stored with, and runs in flight are not affected. Redeploying such a definition stores a new version with the back-edge chosen by written order.

### How a Round Runs

Each step in a loop runs **once per round, and only on new input**. A completed loop activity is scheduled again only when one of its dependencies has completed since it last did:

- **The step after the loop head** waits for the head to complete again. It does not re-run on the head's previous output.
- **The loop head** re-runs when the step its back-edge points to has completed again, and the back-edge's conditions hold.
- **A self-loop** (an activity whose back-edge is on itself) counts its own completion as new input.
- **A dependency that completes only once** (for example an `initialize` step that ran before the loop) still has to be satisfied, but never triggers another round. A dependency that completes again, such as a step of an earlier loop, counts as new input each time it does.

**Entering the loop.** The first time a loop is reached, its back-edge points at a step that hasn't run yet (for a self-loop, the step itself), so it neither lets the loop in nor keeps it waiting. The loop head's dependencies from outside the loop decide whether round 0 runs, exactly as for any other step:

```yaml
activities:
  - key: gate
    activity_name: echo
    parameters: { open: false }
  - key: porter              # a self-loop behind a condition
    activity_name: echo
    iteration_limit: 3
    depends_on:
      - activity_key: gate
        conditions: ["{{ gate.echo.open }}"]
      - porter               # the back-edge
  - key: lobby
    activity_name: echo
    depends_on: [porter]
```

- **The condition is true:** `porter` runs its first round, and from then on its back-edge decides, as described above.
- **The condition is false,** or `gate` was itself skipped and `porter` depends on it without a condition: `porter` is skipped, and so is everything that depends on it unconditionally (`lobby`; in a longer loop, the rest of the loop). The workflow completes. A step with `{{ porter.status == 'skipped' }}` runs then.
- **Several dependencies outside the loop** combine like any step's: the loop runs when at least one applies, and all unconditional ones must have completed.
- **No dependency outside the loop:** the loop starts with the workflow, as a step with no dependencies does. The back-edge's conditions are first checked when the first round has completed.

Before this was fixed, the back-edge counted the first time too: a loop behind a false condition ran anyway, and a loop behind a skipped step stayed `not_scheduled` while the workflow stayed `running` forever (#38).

Before this was fixed, the step after the head re-ran after each of its own completions, on stale input, until the default cap of 100 iterations (#18).

**Upgrading:**

- **No redeploy needed.** Definitions deployed before this fix marked only the two ends of a back-edge as loop activities. The orchestrator completes the marking each time it loads a definition, from the back-edges stored with it, so existing definitions and runs already in flight get every step of a longer loop running each round.
- **Middle steps now count iterations.** They are loop activities now, so `{{ACTIVITY.iteration}}` and `{{step.iteration}}` count up for them, and `iteration_scoped: true` stores their per-round outputs. Before, they stayed at 0.

**Parallel branches inside a loop.** When a loop splits into branches of different lengths that join again (`head → a → b → join` alongside `head → c → join`), the join runs once per round, after every branch has finished that round. A step waits while anything upstream of it in the same loop is still running, or is about to run on this round's input. A branch whose condition is false this round doesn't hold the join back: it won't run, so the join runs on that branch's output from the last round it ran. Inside a loop, a step waits only for steps of its own loop; the head of a later loop waits for an earlier loop to end (see [Steps After a Loop](#steps-after-a-loop)). Before this was fixed, the join ran as soon as the short branch finished, on the long branch's output from the previous round, and then again (#28).

### Steps After a Loop

A step that depends on a loop step, without being part of the loop, is how a loop hands off its result. The usual shape is a repair loop: run, check, fix while the check fails, and finish when it passes.

```yaml
activities:
  - key: a_run
    activity_name: echo
    iteration_limit: 5
    depends_on:
      - activity_key: c_fix
        conditions: ["{{ c_fix.status == 'completed' }}"]
  - key: b_check
    activity_name: echo
    depends_on: [a_run]
  - key: c_fix
    activity_name: echo
    depends_on:
      - activity_key: b_check
        conditions: ["{{ b_check.result == 'fail' }}"]
  - key: d_done            # runs once, after the check that passes
    activity_name: echo
    depends_on:
      - activity_key: b_check
        conditions: ["{{ b_check.result == 'pass' }}"]
```

- **While the loop runs**, `d_done` waits. A failed check doesn't skip it, because a later round runs `b_check` again and may pass.
- **When the loop exits through its condition**, `d_done` runs if its own condition holds.
- **When the loop ends without passing** (here, after 5 rounds), `d_done` is skipped, and so is everything that depends on it unconditionally. A step with a condition such as `{{ d_done.status == 'skipped' }}` runs then, which suits a "give up" step. The workflow completes.

**A step after a loop with no condition** runs once, after the loop's last round, on that round's output. In the repair loop above, a report on the checks:

```yaml
  - key: report            # runs once, after the last check, pass or not
    activity_name: echo
    parameters:
      last_check: "{{ b_check.result }}"
    depends_on: [b_check]
```

`report` runs after the check that passes or, if none does, once the loop has ended after its fifth round. It never runs after an earlier check, so `{{ b_check.result }}` is always the last one. This is also how to follow a loop with fixed iterations (Pattern 1), which has no condition to wait on.

**When a step after a loop is decided:**

- **It runs** once no step of the loop it depends on is pending, running or waiting for a signal, or about to start another round. Its conditions are evaluated then, on the last round's output: a condition that held after an earlier round but not after the last doesn't run it. Only that loop counts; another loop running elsewhere in the workflow doesn't hold it back. Before this was fixed, a step after a loop ran as soon as its loop step first completed with its conditions true: with no condition, after the first round, on that round's output, and never again (#40).
- **It's skipped** once no loop step in the workflow is pending, running or waiting for a signal. Before this was fixed, `d_done` was skipped as soon as the first check failed, and the workflow completed without it (#27).
- **A loop that starts after another loop** is a step after that loop too: the head of the second loop, which depends on a step of the first, starts or is skipped once the first loop has ended, on its last round (#38, #40). The two loops run one after the other. Before #40, a second loop whose way in had no condition, or a condition true in an earlier round, started then, and ran alongside the first.

**Known limitation:** another loop running elsewhere in the workflow holds back the *skip* of a step after a loop, not its run. It is skipped when that loop ends too, which only delays it.

---

## Loop Patterns

Kruxia Flow supports three loop patterns, each with different exit strategies:

### Pattern 1: Fixed Iterations Only

**Use When**: You know exactly how many times to loop (e.g., 12-issue newsletter subscription)

**Configuration**:
- Set `iteration_limit` on the activity
- No condition on the back-edge dependency

**Example**:
```yaml
activities:
  - key: send_monthly_issue
    iteration_scoped: true
    iteration_limit: 12          # Exactly 12 issues
    parameters:
      issue_number: "{{ACTIVITY.iteration + 1}}"
      content: "{{generate_content.text}}"
    # TODO: Schedule the activity so it repeats monthly. 
    depends_on:
      - generate_content
      - activity_key: send_monthly_issue  # Loop back unconditionally
```

**Pros**: Simple, predictable, deterministic
**Cons**: Cannot exit early based on runtime conditions

---

### Pattern 2: Conditional Only

**Use When**: Loop should continue indefinitely until a condition is met (e.g., polling, ongoing subscription)

**Configuration**:
- Set condition on the back-edge dependency
- No explicit `iteration_limit` (uses default: 100)

**Example**:
```yaml
activities:
  - key: poll_service
    iteration_scoped: false  # Only need latest status
    # No iteration_limit → uses DEFAULT_MAX_ITERATIONS (100)
    parameters:
      service_url: "{{INPUT.url}}"
    depends_on:
      - check_status
      - activity_key: check_status
        conditions:
          - "{{check_status.ready == false}}"  # Continue while not ready

  - key: check_status
    parameters:
      service_url: "{{INPUT.url}}"
    depends_on:
      - poll_service
```

**Pros**: Flexible, responds to runtime conditions
**Cons**: Risk of long-running loops (mitigated by default limit)

**Safety**: Default limit of 100 iterations prevents infinite loops. To increase:
```yaml
iteration_limit: 1000  # Custom limit for long-running workflows
```

---

### Pattern 3: Bounded Conditional (Recommended for Production)

**Use When**: You want condition-based exit with a safety bound (most production use cases)

**Configuration**:
- Set condition on the back-edge dependency
- Set explicit `iteration_limit` as safety bound

**Example**:
```yaml
activities:
  - key: perform_search
    iteration_scoped: true
    iteration_limit: 5           # Safety bound: max 5 iterations
    parameters:
      query: "{{INPUT.topic}}"
      context: "{{perform_search.results}}"
    depends_on:
      - initialize
      - activity_key: evaluate_results
        conditions:
          - "{{evaluate_results.sufficient | last == false}}"

  - key: evaluate_results
    iteration_scoped: true
    parameters:
      findings: "{{perform_search.results}}"
    outputs:
      - name: sufficient
    depends_on:
      - perform_search
```

**Pros**: Safe (bounded), flexible (condition-based), production-ready
**Cons**: Requires careful condition design

**Recommendation**: Always use Pattern 3 for production workflows to prevent runaway loops.

---

## Iteration-Scoped Storage

### What is Iteration-Scoped?

Activities marked with `iteration_scoped: true` store their outputs as arrays, with one entry per iteration. This allows downstream activities to access the entire history of results.

Over the REST API, `GET /api/v1/workflows/{id}/activities/{key}/output?iterations=all` returns every finished round with its number, while the loop runs as well as afterwards (see the [API Reference](api-reference.md#get-activity-output)).

### Storage Format

Outputs are grouped by name as arrays:

```json
{
  "output_name": [value0, value1, value2, ...]
}
```

This format directly matches template access patterns (no transformation needed).

A round that doesn't return an output adds no entry for it, so in a template an output's list can be shorter than the number of rounds. The REST API's `iterations` keeps each value with the round it came from.

### When to Use Iteration-Scoped

**Use `iteration_scoped: true` when**:
- You need access to results from all iterations
- Downstream activities need to analyze trends across iterations
- You're building context (e.g., research findings from multiple searches)

**Use `iteration_scoped: false` (default) when**:
- You only need the latest result
- Storage efficiency is important (large outputs * many iterations)
- The loop is checking a simple condition (e.g., polling for readiness)

### Example: With vs Without

**With Iteration-Scoped** (stores all results):
```yaml
- key: research
  iteration_scoped: true
  iteration_limit: 5
  parameters:
    query: "{{INPUT.topic}}"
    previous_findings: "{{research.results}}"  # Array of all iterations
```

Template access:
- `{{research.results}}` → `[result0, result1, result2]`
- `{{research.results | last}}` → `result2` (latest)
- `{{research.results | length}}` → `3` (iteration count)

**Without Iteration-Scoped** (stores only latest):
```yaml
- key: poll
  iteration_scoped: false  # Default
  iteration_limit: 100
  parameters:
    url: "{{INPUT.service_url}}"
```

Template access:
- `{{poll.status}}` → `"ready"` (latest only)
- No array operations available
- Iteration counter still tracked: `{{ACTIVITY.iteration}}`

---

## Template Syntax

### Accessing Iteration Results

**All Iterations** (iteration-scoped activities only):
```yaml
"{{activity.output_name}}"  # Returns array: [val0, val1, val2, ...]
```

**Latest Iteration** (using MiniJinja `| last` filter):
```yaml
"{{activity.output_name | last}}"  # Returns: val2
```

**First Iteration**:
```yaml
"{{activity.output_name | first}}"  # Returns: val0
```

**Iteration Count**:
```yaml
"{{activity.output_name | length}}"  # Returns: 3
```

### Special Context Variables

`ACTIVITY` is the activity whose templates are being resolved: in its
`parameters`, `delay` and `scheduled_for`, and in the conditions on its own
`depends_on`. In a condition it is the activity the condition gates, not the
activity the condition names (use `{{<key>.iteration}}` for that one).

| Variable                            | Type           | Value                                                                                            |
|-------------------------------------|----------------|--------------------------------------------------------------------------------------------------|
| `{{ACTIVITY.iteration}}`            | integer        | The round being scheduled: 0, 1, 2, ... (the same as `{{<its key>.iteration}}`)                  |
| `{{ACTIVITY.accumulated_cost_usd}}` | number         | USD this activity has spent in earlier rounds and failed attempts                                |
| `{{ACTIVITY.remaining_budget_usd}}` | number or null | Its own `settings.budget.limit` minus `accumulated_cost_usd`, never below 0; null with no budget |
| `{{ACTIVITY.status}}`               | string         | Its status, as in `{{<key>.status}}`                                                             |

**Current Iteration Number** (0-based):
```yaml
"{{ACTIVITY.iteration}}"  # 0, 1, 2, ...
```

**Accumulated Cost** (earlier rounds and attempts of this activity):
```yaml
"{{ACTIVITY.accumulated_cost_usd}}"  # 7.5
```

**Remaining Budget** (this activity's `settings.budget.limit` minus its cost so far):
```yaml
"{{ACTIVITY.remaining_budget_usd}}"                    # 2.5, or null with no budget
"{{ACTIVITY.remaining_budget_usd | coalesce('n/a')}}"  # "n/a" with no budget
```

Costs are numbers, so they compare and add as numbers
(`{{ACTIVITY.accumulated_cost_usd < 5}}`). Embedded in text they print as
numbers do: `7.5`, and `0.0` before anything is spent. A null
`remaining_budget_usd` compares below every number, so
`{{ACTIVITY.remaining_budget_usd < 1}}` is true for an activity without a
budget: give the activity a budget, or `coalesce` the value, before using it
in a condition. The workflow-level budget is not included.

### Conditions in Loops

**Continue While Condition is True**:
```yaml
depends_on:
  - activity_key: check
    conditions:
      - "{{check.done | last == false}}"  # Continue if not done
```

**Exit When Condition is Met**:
```yaml
depends_on:
  - activity_key: evaluate
    conditions:
      - "{{evaluate.sufficient | last == true}}"  # Exit if sufficient
```

**Multiple Conditions** (all must be true):
```yaml
- key: poll                                     # ACTIVITY is poll here
  depends_on:
    - activity_key: check
      conditions:
        - "{{check.ready | last == false}}"      # Not ready yet
        - "{{ACTIVITY.iteration < 10}}"           # poll has run fewer than 10 rounds
        - "{{ACTIVITY.accumulated_cost_usd < 5}}" # poll has spent under $5
```

---

## Budget Management

### How Budget Works with Loops

Budget limits apply to the **total accumulated cost across all iterations**, not per-iteration:

```yaml
- key: expensive_loop
  iteration_scoped: true
  iteration_limit: 10
  settings:
    budget:
      limit: 5.00    # $5 total across all iterations
      action: abort
```

- **Iteration 0**: Cost $1.50, Accumulated: $1.50 ✅️ (passes)
- **Iteration 1**: Cost $1.50, Accumulated: $3.00 ✅️ (passes)
- **Iteration 2**: Cost $1.50, Accumulated: $4.50 ✅️ (passes)
- **Iteration 3**: Cost $1.50, Accumulated: $6.00 ❌ (exceeds $5 limit → fails)

### Budget Actions

**`action: abort`** (recommended):
- Activity fails when budget exceeded
- Loop terminates
- Orchestrator marks workflow as failed

**`action: continue`**:
- The activity is not stopped before it runs
- An LLM activity's worker still skips any model whose estimated cost would
  exceed the limit, and the activity fails if no model is left
- Use when a condition, not the budget, should end the loop

### Budget-Aware Loop Design

**Strategy 1: Budget as Safety Bound**
```yaml
- key: research_loop
  iteration_limit: 10          # Max 10 iterations
  settings:
    budget:
      limit: 10.00             # OR max $10 spent
      action: abort
```
Loop stops at whichever limit is reached first.

**Strategy 2: Budget in Exit Condition**
```yaml
- key: research_loop
  settings:
    budget:
      limit: 10.00
      action: continue         # Don't stop it before it runs
  depends_on:
    - activity_key: evaluate
      conditions:
        # Loop again only while not sufficient AND at least $1 of
        # research_loop's budget is left
        - "{{ evaluate.sufficient | last == false and ACTIVITY.remaining_budget_usd >= 1 }}"
```

---

## Best Practices

### 1. Always Provide an Exit Mechanism

❌ **Bad** (no exit mechanism):
```yaml
- key: loop_forever
  depends_on:
    - activity_key: loop_forever  # Infinite loop!
```

✅️ **Good** (Pattern 3 - condition + limit):
```yaml
- key: safe_loop
  iteration_limit: 10  # Safety bound
  depends_on:
    - activity_key: check
      conditions:
        - "{{check.done | last == false}}"  # Condition
```

### 2. Use Descriptive Iteration Counters

✅️ **Good** (user-friendly numbering):
```yaml
parameters:
  issue_number: "{{ACTIVITY.iteration + 1}}"  # 1, 2, 3 (not 0, 1, 2)
  status: "Processing iteration {{ACTIVITY.iteration + 1}} of 10"  # iteration_limit: 10
```

### 3. Set Appropriate Iteration Limits

- **Research loops**: 5-10 iterations (LLM-based research typically converges quickly)
- **Polling loops**: 100-1000 iterations (may need to wait for external services)
- **Fixed iterations**: Exact count (e.g., 12 for monthly newsletter)

### 4. Monitor Accumulated Costs

```yaml
parameters:
  prompt: |
    Current iteration: {{ACTIVITY.iteration}}
    Budget spent: ${{ACTIVITY.accumulated_cost_usd}}
    Budget remaining: ${{ACTIVITY.remaining_budget_usd}}

    (Include budget info to help LLM make cost-aware decisions)
```

### 5. Use Latest Values in Conditions

❌ **Bad** (checking entire array):
```yaml
conditions:
  - "{{check.done == false}}"  # May not work - comparing array to bool
```

✅️ **Good** (using `| last` filter):
```yaml
conditions:
  - "{{check.done | last == false}}"  # Compare latest value to bool
```

### 6. Log Iteration Progress

```yaml
parameters:
  prompt: |
    Iteration {{ACTIVITY.iteration + 1}}
    Previous findings: {{research.results | length}} iterations completed

    (Provides context for debugging and monitoring)
```

---

## Common Pitfalls

### Pitfall 1: Forgetting `| last` in Conditions

**Problem**: Iteration-scoped outputs are arrays, not single values

❌ **Wrong**:
```yaml
conditions:
  - "{{evaluate.sufficient == true}}"  # Comparing array to bool
```

✅️ **Correct**:
```yaml
conditions:
  - "{{evaluate.sufficient | last == true}}"  # Compare latest value
```

### Pitfall 2: Expecting Per-Iteration Budget Resets

**Problem**: Budget accumulates across all iterations

❌ **Wrong assumption**:
```yaml
# Each iteration costs $2, budget is $5
iteration_limit: 10  # Expecting 10 iterations? NO!
settings:
  budget:
    limit: 5.00  # Will only complete 2 iterations ($2 + $2 = $4 ≤ $5)
```

✅️ **Correct understanding**:
```yaml
# Each iteration costs $2, need 10 iterations
iteration_limit: 10
settings:
  budget:
    limit: 20.00  # $2 × 10 iterations = $20 total
```

### Pitfall 3: Mixing Iteration-Scoped and Non-Scoped Activities

**Problem**: Inconsistent array vs single-value access

```yaml
- key: search
  iteration_scoped: true  # Stores arrays

- key: evaluate
  iteration_scoped: false  # Stores single value
  depends_on:
    - activity_key: search

- key: report
  parameters:
    all_searches: "{{search.results}}"      # ✅️ Array
    latest_eval: "{{evaluate.decision}}"    # ✅️ Single value
    # NOT: "{{evaluate.decision | last}}"   # ❌ Not an array!
```

### Pitfall 4: No Safety Bound (Pattern 2 Only)

**Problem**: Relying solely on condition without iteration limit

❌ **Risky** (condition-only with default limit):
```yaml
- key: long_running_loop
  # No iteration_limit → uses DEFAULT_MAX_ITERATIONS (100)
  depends_on:
    - activity_key: check
      conditions:
        - "{{check.active | last == true}}"
  # What if check.active stays true for 200 iterations?
  # Loop stops at 100, potentially incomplete!
```

✅️ **Safer** (explicit limit):
```yaml
- key: long_running_loop
  iteration_limit: 1000  # Explicit high limit for expected behavior
  depends_on:
    - activity_key: check
      conditions:
        - "{{check.active | last == true}}"
```

### Pitfall 5: Circular Dependencies Without Back-Edge

**Problem**: Two activities depend on each other without proper loop structure

❌ **Wrong** (circular dependency):
```yaml
- key: A
  depends_on: [B]  # Needs B first

- key: B
  depends_on: [A]  # But also needs A first - DEADLOCK!
```

✅️ **Correct** (explicit back-edge):
```yaml
- key: A
  depends_on:
    - activity_key: B
      conditions: ["{{B.done | last == false}}"]
      # This is a back-edge (marked during validation)

- key: B
  depends_on: [A]  # Forward edge
```

---

## Examples

### Example 1: Agentic Research (Pattern 3)

Full example showing all loop features:

```yaml
name: agentic_research
activities:
  - key: initialize
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-haiku-4-20250415
      prompt: "Create a research plan for: {{INPUT.topic}}"
    outputs:
      - result

  - key: perform_search
    iteration_scoped: true       # Store all search results
    iteration_limit: 5           # Max 5 iterations (safety bound)
    parameters:
      model: anthropic/claude-sonnet-4-5-20250929
      prompt: |
        Research topic: {{INPUT.topic}}
        Research plan: {{initialize.result.content}}
        Previous findings ({{perform_search.results | length}} iterations):
        {{perform_search.results | json}}

        Current iteration: {{ACTIVITY.iteration}}
        Budget remaining: ${{ACTIVITY.remaining_budget_usd}}

        Conduct research building on previous findings.
    outputs:
      - result
    settings:
      budget:
        limit: 0.05              # $0.05 total across all iterations
        action: abort
    depends_on:
      - initialize
      - activity_key: evaluate
        conditions:
          - "{{evaluate.result.content | contains(substring='CONTINUE')}}"

  - key: evaluate
    iteration_scoped: true
    parameters:
      model: anthropic/claude-haiku-4-20250415
      prompt: |
        All findings ({{perform_search.results | length}} iterations):
        {{perform_search.results | json}}

        Evaluate if sufficient. Respond with ONLY:
        - CONTINUE (if more research needed)
        - SUFFICIENT (if ready for report)
    outputs:
      - result
    depends_on:
      - perform_search

  - key: compile_report
    parameters:
      model: anthropic/claude-sonnet-4-5-20250929
      prompt: |
        All findings from {{perform_search.results | length}} iterations:
        {{perform_search.results | json}}

        Compile comprehensive research report.
    outputs:
      - result
    depends_on:
      - activity_key: evaluate
        conditions:
          - "{{evaluate.result.content | contains(substring='SUFFICIENT')}}"
```

### Example 2: Fixed Newsletter (Pattern 1)

```yaml
name: newsletter_subscription
activities:
  - key: send_monthly_issue
    iteration_scoped: true
    iteration_limit: 12          # Exactly 12 monthly issues
    parameters:
      issue_number: "{{ACTIVITY.iteration + 1}}"
      subscriber_id: "{{INPUT.subscriber_id}}"
      content: "{{generate_content.text}}"
    depends_on:
      - generate_content
      - activity_key: send_monthly_issue  # Loop back unconditionally

  - key: generate_content
    parameters:
      month: "{{ACTIVITY.iteration + 1}}"
    depends_on:
      - send_monthly_issue
```

### Example 3: Service Polling (Pattern 2)

```yaml
name: poll_service
activities:
  - key: poll
    iteration_scoped: false      # Only need latest status
    iteration_limit: 1000        # Custom high limit
    parameters:
      url: "{{INPUT.service_url}}"
    depends_on:
      - check_status
      - activity_key: check_status
        conditions:
          - "{{check_status.ready == false}}"  # Continue while not ready

  - key: check_status
    parameters:
      url: "{{INPUT.service_url}}"
    depends_on:
      - poll

  - key: process_result
    parameters:
      data: "{{poll.data}}"      # Latest result only
    depends_on:
      - activity_key: check_status
        conditions:
          - "{{check_status.ready == true}}"  # Only when ready
```

---

## Performance Considerations

### Validation Overhead: O(1) Lookups

Kruxia Flow uses precomputed metadata for loop detection:

**Validation Time** (once, at workflow registration):
- Topological sort to detect back-edges: O(V+E)
- Mark `is_loop_activity` and `is_back_edge`: O(V+E)
- Store metadata in database with workflow definition

**Execution Time** (every activity completion):
- Check if activity is in loop: O(1) (cached metadata lookup)
- Check if dependency is back-edge: O(1) (cached metadata lookup)
- Assign the completion's sequence number: O(V), a scan for the highest `completion_seq` among the workflow's activities (V is small, and this is in memory)
- Check a completed loop activity for new input: O(D), its dependencies' `completion_seq`
- Check a completed loop activity, otherwise ready, for unfinished work upstream in its loop: O(V + E), three walks of the definition's dependencies. Only done while such an activity is otherwise ready to run again, not on every evaluation
- Check an activity after a loop, never scheduled and otherwise ready, for a step of that loop still running: O(V × (V + E)) at worst per loop dependency, a walk from the dependency plus one per loop member to test that it shares the loop. Only done while such an activity is otherwise ready
- Decide whether a never-scheduled loop activity that depends on a loop step may be skipped yet: O(V + E) per such dependency, a walk to test whether the two share a loop. Only done for activities whose dependencies are all terminal and that would otherwise be skipped
- **No graph traversal in orchestrator hot path** otherwise

### Storage Efficiency

**Iteration-scoped activities** store all outputs:
- 100 iterations × 10KB per output = 1MB total
- Acceptable for most use cases
- Consider `iteration_scoped: false` if outputs are large and history not needed

**Non-iteration-scoped activities** store only latest:
- 100 iterations × 10KB per output = 10KB total (latest only)
- Use when storage efficiency matters

### Orchestrator Performance

Loops do not degrade orchestrator performance:
- Loop metadata checked via O(1) lookups (not graph traversal)
- 50+ iteration loops have negligible overhead
- Performance benchmarks validate <1ms latency per iteration check

### Running Performance Benchmarks

Kruxia Flow includes a benchmark suite to validate loop performance characteristics:

```bash
# Run the loop performance benchmark
cargo bench --bench loop_performance

# Results will show:
# - is_loop_activity: O(1) cached metadata lookup (~1.8ns)
# - is_back_edge: O(1) cached metadata lookup (~1.8ns)
# - is_loop_activity_traversal: O(V+E) graph traversal (OLD way - 11x-105x slower)
# - iteration_loop_overhead: Per-iteration overhead (~1.5ns per iteration)
```

**What the benchmark validates**:
- Cached metadata lookups remain constant time regardless of workflow size
- Graph traversal time grows linearly with workflow complexity
- Multiple iterations have negligible overhead (constant per-iteration cost)
- Performance improvement: 11x for 5 activities → 105x for 100 activities

**Detailed results**: See [docs/performance/reports/2025-11-21-LOOP-PERFORMANCE-BENCHMARK.md](../performance/reports/2025-11-21-LOOP-PERFORMANCE-BENCHMARK.md)

---

## Debugging Loops

### Enable Detailed Logging

```bash
RUST_LOG=kruxiaflow_core::orchestrator=debug,kruxiaflow_core::workflow=debug
```

### Check Iteration State

Read an `iteration_scoped` activity's finished rounds over the REST API, whether it's still looping, failed or done:

```bash
curl -H "Authorization: Bearer $TOKEN" \
  "http://localhost:8080/api/v1/workflows/<workflow-id>/activities/<activity-key>/output?iterations=all"
```

Or query the workflow state for every activity's progress:

```sql
SELECT
  a.key,
  a.value->>'status' AS status,
  a.value->>'iteration' AS iteration,
  a.value->>'accumulated_cost_usd' AS accumulated_cost_usd,
  a.value->'iteration_outputs' AS iteration_outputs
FROM workflows w, jsonb_each(w.activities) AS a
WHERE w.id = '<workflow-id>';
```

### Common Debug Scenarios

**Loop Not Starting**:
- Check if initial activity dependencies are met
- Verify `is_loop_activity` metadata set during validation

**Loop Not Exiting**:
- Check condition evaluation (use `| last` filter?)
- Verify iteration limit not reached
- Check budget not exceeded

**Unexpected Loop Behavior**:
- Review condition logic (AND vs OR)
- Check if iteration-scoped outputs are arrays
- Verify budget accumulation vs per-iteration cost

---

## Future Enhancements (Post-MVP)

- **Nested loops**: Loop within a loop
- **Dynamic loop targets**: Loop back to different activities based on runtime conditions
- **Parallel iterations**: Multiple iterations executing simultaneously
- **Output field extraction**: Simplified JSON field access in conditions
- **Loop replay/debugging**: Step through iterations in dashboard
- **Visual loop representation**: Show loops in workflow diagram

---

## See Also

- [Architecture Documentation](./architecture.md)
- [US-3.4 Implementation Plan](./implementation/US-3.4-iterative-workflows.md)
- [Example 6: Agentic Research](../examples/06-agentic-research.yaml)
- [YAML Syntax Reference](./yaml-syntax.md)
