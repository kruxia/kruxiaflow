# Budget Configuration Guide

This guide explains how to configure budget limits and cost tracking for Kruxia Flow workflows whose activities spend money: the built-in LLM activities, and activities run by your own workers that report what they spent.

## Overview

Kruxia Flow provides first-class budget enforcement for workflows that use usage-based activities like LLM API calls. A budget applies to every activity, whichever worker runs it. Budget tracking operates at two levels:

1. **Activity-level budgets**: Per-activity spending limits with retry budgets
2. **Workflow-level budgets**: Total spending limits across all activities

Budget enforcement is handled by the orchestrator using real-time cost tracking and database-backed pricing data.

## Budget Configuration

### Workflow-Level Budget

Set a total budget limit for the entire workflow in the workflow definition:

```yaml
name: content_moderation_pipeline
description: Multi-step content analysis with budget control

settings:
  budget:
    limit: 5.00
    action: abort  # or "continue"

activities:
  # ... activities
```

**Budget Settings**:

| Field    | Type   | Required | Description                                                  |
|----------|--------|----------|--------------------------------------------------------------|
| `limit`  | number | Yes      | Maximum spend in USD for the workflow                        |
| `action` | string | No       | Action when budget exceeded: `abort` (default) or `continue` |

**Actions**:
- `abort`: Stop the workflow once its recorded cost reaches the limit (see
  [Budget Enforcement Behavior](#budget-enforcement-behavior))
- `continue`: Keep running; the cost rows show that the budget was reached
  (for monitoring)

A limit given when the workflow is submitted (`budget_limit_usd` on the MCP
server's `submit_workflow` tool) replaces the definition's limit for that run.
If the definition has no `settings.budget`, the action is `abort`.

### Activity-Level Budget

Control spending for individual activities (useful with retries):

```yaml
activities:
  - key: analyze_content
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-sonnet-20241022
      prompt: "Analyze this content: {{INPUT.content}}"
      max_tokens: 1000
    settings:
      retry:
        max_attempts: 3
        strategy: exponential
        base_seconds: 2
      budget:
        limit: 0.50
        action: abort
```

**Use case**: Prevent runaway costs from repeated retries or expensive LLM calls.

---

## Budget Enforcement Behavior

The engine enforces a budget on **recorded cost**: what activities have
already reported. A limit is **reached** when the recorded cost equals or
passes it. This holds for every activity, whichever worker runs it. Before
this was so, only `llm_prompt` and `embedding` were checked, and a workflow of
external activities ran to completion however far over its budget it was
([#62](https://github.com/kruxia/kruxiaflow/issues/62)).

```mermaid
flowchart TB
    Done["An activity completes or fails<br/>and reports its cost"]
    Record["Cost rows recorded<br/>budget_exceeded set if a limit is reached"]
    Ready{"Is another activity<br/>ready to run?"}
    Gate{"Budget reached<br/>and action is abort?"}
    Refuse["Activity fails without running<br/>Budget exceeded before execution"]
    Queue["Activity is queued"]
    Left{"Workflow budget reached<br/>and work still outstanding?"}
    Stop["Workflow fails with BUDGET_EXCEEDED<br/>• unclaimed queued work withdrawn<br/>• open signal waits closed"]
    Go["Workflow carries on,<br/>or completes if this was its last step"]

    Done --> Record --> Ready
    Ready -->|yes| Gate
    Gate -->|yes| Refuse
    Gate -->|no| Queue
    Ready -->|no| Left
    Refuse --> Left
    Queue --> Left
    Left -->|yes| Stop
    Left -->|no| Go
```

### Before an Activity Is Scheduled

Before the orchestrator queues an activity, and before a retry of it runs, it
compares the cost recorded so far with the limits:

1. the workflow's cost with the workflow's limit;
2. the activity's own cost, over all its attempts and loop rounds, with its
   `settings.budget.limit`.

If either limit is reached:

- `abort`: the activity is not queued. It fails with
  `Budget exceeded before execution: ...`, and its dependents are skipped
  unless a condition picks the failure
  (`"{{step.status == 'failed'}}"`). A retry that was already requeued is
  withdrawn.
- `continue`: the activity runs.

The action is the activity's own `settings.budget.action` if it has a budget,
otherwise the workflow's.

`llm_prompt` and `embedding` are checked on an estimate as well: they are
refused if the cheapest model in their chain would take the cost past a limit
(an estimate of 1,000 input tokens plus `max_tokens` of output). An external
activity has no such estimate, so the engine can only refuse it once a limit
has been reached.

### When Cost Is Recorded

When a completion or a failure reports cost and the workflow's recorded cost
reaches its limit with `action: abort`:

- Every activity that becomes ready is refused, as above.
- If other work is still outstanding (activities queued, running or waiting
  for a signal, or steps behind them), the workflow fails at once, with
  `Budget exceeded: workflow cost $... has reached the workflow budget of $...`
  as its `error_message`. Queued activities that no worker has claimed are
  withdrawn, and open signal waits are closed.
- If that completion was the workflow's last step, the workflow completes: no
  work is left to stop.

### What a Budget Cannot Stop

An activity that is already running is not interrupted. The engine learns what
it spent only when it reports, so a single activity can take a workflow past
its limit, and so can several running at once. To bound one long activity,
give it its own limit and let its worker count as it goes; the engine then
stops the work that would follow.

### Post-Execution Tracking

After activity completion:

1. Worker returns token usage counts (prompt_tokens, completion_tokens, cached_tokens)
2. Orchestrator queries model pricing from database
3. Orchestrator calculates cost in USD
4. Cost is recorded in `activity_costs` table
5. Database trigger updates `workflows.total_cost_usd`

Cost rows are written before the orchestrator schedules dependent activities,
so the next budget check always sees the spend. Each row's `budget_exceeded`
says whether a budget had been reached once its cost was added, under either
action.

### External Activity Usage Reporting

Custom (non-built-in) activities that call LLMs themselves report their spend
on completion or failure via the worker API:

- **Per-call usage entries** (`usage` list on
  `POST /api/v1/activities/{id}/complete` and `/fail`): one entry per LLM call
  with `provider`, `model`, token counts, and an optional explicit `cost_usd`.
  Entries without an explicit cost are priced server-side from the `llm_models`
  catalog, exactly like built-in `llm_prompt` activities. An unknown
  provider/model records the entry at cost 0 and returns a warning — a
  completion is never rejected because of usage metadata.
- **Lump-sum reporting** (top-level `cost_usd` only): recorded as a single cost
  row without provider/model. When `usage` entries are present, the top-level
  `cost_usd` means cost *not covered by the entries* (e.g., a paid non-LLM
  API) — never repeat entry costs there.
- **Failed attempts**: report `usage`/`cost_usd` on `/fail` too. The spend is
  recorded under the failing attempt before any retry is scheduled, so the
  retry's budget check already counts it.

All reported spend counts against activity and workflow budgets and appears in
the cost endpoints alongside built-in LLM costs, and the budgets are enforced
on it as described above: once the spend your worker has reported reaches a
limit, no further activity is scheduled. See the
[API Reference](api-reference.md) for the request format.

For example, with a worker for `custom` whose `spend` activity reports
`cost_usd: 1.00`:

```yaml
name: over_budget
settings:
  budget:
    limit: 0.01
    action: abort
activities:
  - key: first
    worker: custom
    activity_name: spend
  - key: second
    worker: custom
    activity_name: spend
    depends_on: [first]
  - key: third
    worker: custom
    activity_name: spend
    depends_on: [second]
```

`first` runs and reports $1.00. `second` fails with
`Budget exceeded before execution: workflow cost $1.00 has reached the workflow budget of $0.01`
without being queued, `third` is skipped, and the workflow fails with $1.00
recorded. Its cost rows are `first` ($1.00, `budget_exceeded: true`) and a
zero-cost row for `second` with `budget_event: abort`.

### Model catalog must be seeded for budget enforcement to bite

Pre- and post-execution cost calculations both query the `llm_models`
table. **If the model your workflow references is not in that table,
budget enforcement is silently skipped** — the orchestrator logs `Cost
tracking failed: Model not found: <provider>/<name>` and the activity
runs unconstrained. This is a fail-open behavior so a missing-pricing
row doesn't break legitimate workflows, but it means a budget cap on
an unseeded model gives no protection.

Seeding the catalog:

```bash
# At server startup, pass --seed-llm pointing at a YAML file:
kruxiaflow serve --seed-llm /config/llm_models.yaml
```

The file format is documented in the example
[`config/llm_models.yaml`](https://github.com/kruxia/kruxiaflow/blob/main/config/llm_models.yaml).
Models can also be inserted/updated directly into `llm_models` and
`llm_providers` tables; the orchestrator reads them on every cost
calculation, so changes apply immediately without a restart.

When using model aliases like `claude-sonnet-4-5` (Anthropic's
unversioned alias that points to the latest dated release), seed
**both** the alias and the dated form — kruxiaflow looks up the exact
string the workflow specifies, with no alias resolution.

### Cost Calculation

**Formula**:
```
cost_usd = (prompt_tokens × prompt_price_per_million / 1,000,000)
         + (completion_tokens × completion_price_per_million / 1,000,000)
         + (cached_tokens × cached_price_per_million / 1,000,000)
```

For external `usage` entries reporting `cache_creation_tokens`, those tokens
are billed at the model's `cache_write_price_per_million` (1.25× input for
Anthropic models in the shipped catalog), falling back to the input-token
price for models without a cache-write price.

Google's explicit Gemini caching bills cache **storage** per token-hour rather
than a write premium. External `usage` entries report it via the optional
`cache_storage_token_hours` field (tokens held × hours held, fractional),
billed at the model's `cache_storage_price_per_million_token_hours` (seeded
for Gemini models: $1.00/1M token-hours for Flash tiers, $4.50 for Pro).
A model without a storage price records that component at 0 with a warning —
there is no fallback price for a time-based dimension. Reporting the spend
via a per-entry explicit `cost_usd` or the completion's lump `cost_usd`
remains fully supported.

**Pricing source**: PostgreSQL `llm_models` table, loaded via `kruxiaflow seed-llm` command.

---

## Configuration Examples

### Example 1: Simple Budget Limit

Workflow with $1 total budget, abort on exceed:

```yaml
name: simple_analysis
description: Single LLM analysis with budget

settings:
  budget:
    limit: 1.00
    action: abort

activities:
  - key: analyze
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-haiku-20241022
      prompt: "Summarize: {{INPUT.text}}"
      max_tokens: 200
```

**Expected behavior**:
- The activity is refused before it runs if its estimated cost is over $1
- Otherwise it runs, and the workflow completes: it was the last step, so
  there is nothing left to stop, even if it spent more than estimated

---

### Example 2: Retry with Activity Budget

Activity with retries and per-activity budget:

```yaml
name: retry_with_budget
description: Retry expensive operation with budget control

activities:
  - key: extract_entities
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-sonnet-20241022
      prompt: "Extract entities from: {{INPUT.document}}"
      max_tokens: 2000
    settings:
      retry:
        max_attempts: 5
        strategy: exponential
        base_seconds: 1
      budget:
        limit: 0.25  # Max $0.25 for all retry attempts
        action: abort
```

**Expected behavior**:
- First attempt costs ~$0.08
- If fails, retry with exponential backoff
- If total cost across retries exceeds $0.25, stop retrying

---

### Example 3: Multi-Activity Pipeline with Global Budget

Multiple activities with workflow-level budget:

```yaml
name: content_pipeline
description: Multi-step content processing with global budget

settings:
  budget:
    limit: 2.00
    action: abort

activities:
  - key: classify
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-haiku-20241022
      prompt: "Classify: {{INPUT.content}}"
      max_tokens: 50

  - key: extract_keywords
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-haiku-20241022
      prompt: "Extract keywords: {{INPUT.content}}"
      max_tokens: 100
    depends_on:
      - classify

  - key: generate_summary
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-sonnet-20241022
      prompt: "Summarize: {{INPUT.content}}"
      max_tokens: 500
    depends_on:
      - extract_keywords
```

**Expected behavior**:
- Three activities run sequentially
- Running total tracked in `workflows.total_cost_usd`
- Once the cumulative cost reaches $2.00, the next activity is refused and
  the workflow fails

---

### Example 4: Alert-Only Monitoring

Track costs without enforcement (monitoring):

```yaml
name: monitored_pipeline
description: Track costs but don't enforce limits

settings:
  budget:
    limit: 10.00
    action: continue  # Log warning, don't abort

activities:
  - key: analyze
    worker: std
    activity_name: llm_prompt
    parameters:
      model: anthropic/claude-3-5-opus-20241022
      prompt: "Deep analysis: {{INPUT.document}}"
      max_tokens: 4000
```

**Expected behavior**:
- Activity executes normally
- If cost > $10, log warning but continue
- Useful for establishing cost baselines

---

### Example 5: Multi-Provider Fallback with Budget

Cost-conscious fallback chain (cheap to expensive):

```yaml
name: fallback_with_budget
description: Try cheap models first, fallback to expensive

settings:
  budget:
    limit: 1.00
    action: abort

activities:
  - key: analyze
    worker: std
    activity_name: llm_prompt
    parameters:
      # Try Ollama (free), then Haiku (cheap), then Sonnet (expensive)
      model:
        - ollama/llama3.2
        - anthropic/claude-3-5-haiku-20241022
        - anthropic/claude-3-5-sonnet-20241022
      prompt: "Analyze sentiment: {{INPUT.review}}"
      max_tokens: 100
    settings:
      retry:
        max_attempts: 3
```

**Expected behavior**:
- First attempt uses Ollama (no cost)
- If Ollama unavailable, try Haiku (~$0.002)
- If Haiku fails, try Sonnet (~$0.01)
- Abort if total cost across retries exceeds $1.00

---

## Budget Status Monitoring

### Query Workflow Budget Status

Use the Cost Dashboard API to check budget status:

**Endpoint**: `GET /api/v1/workflows/:workflow_id/cost`

**Response**:
```json
{
  "workflow_id": "wf_123456",
  "total_cost_usd": "0.4523",
  "budget_limit_usd": "1.00",
  "budget_remaining_usd": "0.5477",
  "budget_used_percentage": 45.23,
  "activity_count": 5,
  "created_at": "2025-11-18T10:00:00Z",
  "updated_at": "2025-11-18T10:05:23Z"
}
```

### Query Cost History

**Endpoint**: `GET /api/v1/workflows/:workflow_id/cost/history`

**Response**:
```json
{
  "workflow_id": "wf_123456",
  "total_cost_usd": "0.4523",
  "activities": [
    {
      "activity_id": "act_001",
      "activity_key": "classify",
      "provider": "anthropic",
      "model": "claude-3-5-haiku-20241022",
      "prompt_tokens": 150,
      "completion_tokens": 25,
      "cached_tokens": 0,
      "cost_usd": "0.0012",
      "created_at": "2025-11-18T10:01:00Z"
    },
    {
      "activity_id": "act_002",
      "activity_key": "analyze",
      "provider": "anthropic",
      "model": "claude-3-5-sonnet-20241022",
      "prompt_tokens": 2500,
      "completion_tokens": 800,
      "cached_tokens": 1200,
      "cost_usd": "0.4511",
      "created_at": "2025-11-18T10:05:23Z"
    }
  ]
}
```

---

## Budget Best Practices

### 1. Set Conservative Limits

Start with conservative budgets and increase based on observed costs:

```yaml
settings:
  budget:
    limit: 0.10  # Start low, increase after testing
    action: abort
```

### 2. Use Activity Budgets for Retries

Prevent retry loops from consuming budget:

```yaml
settings:
  retry:
    max_attempts: 10
  budget:
    limit: 0.25  # Cap total retry cost
    action: abort
```

### 3. Monitor Before Enforcing

Use `continue` mode to establish baselines:

```yaml
# Development/staging
settings:
  budget:
    limit: 5.00
    action: continue  # Monitor, don't abort

# Production
settings:
  budget:
    limit: 5.00
    action: abort  # Enforce limits
```

### 4. Use Cheap Models for Development

Test with Ollama (free) or Haiku (cheap) before production:

```yaml
# Development
parameters:
  model: ollama/llama3.2

# Production
parameters:
  model: anthropic/claude-3-5-sonnet-20241022
```

### 5. Combine with max_tokens

Limit both tokens and budget:

```yaml
parameters:
  model: anthropic/claude-3-5-sonnet-20241022
  max_tokens: 1000  # Limit output tokens
settings:
  budget:
    limit: 0.50  # Limit total cost
```

---

## Cost Estimation

Estimate costs before running workflows using the model catalog:

**Endpoint**: `POST /api/v1/llm/models/search`

**Request**:
```json
{
  "models": [
    {
      "provider": "anthropic",
      "model_name": "claude-3-5-sonnet-20241022"
    }
  ]
}
```

**Response**:
```json
{
  "models": [
    {
      "provider": "anthropic",
      "model_name": "claude-3-5-sonnet-20241022",
      "context_window": 200000,
      "max_output_tokens": 8192,
      "prompt_price_per_million": 3.00,
      "completion_price_per_million": 15.00,
      "cached_price_per_million": 0.30
    }
  ]
}
```

**Manual calculation**:
```
# For 1000 prompt tokens, 500 completion tokens:
cost = (1000 × 3.00 / 1,000,000) + (500 × 15.00 / 1,000,000)
     = 0.003 + 0.0075
     = $0.0105
```

---

## Troubleshooting

### Budget Exceeded Immediately

**Symptom**: Workflow fails with `BudgetExceeded` on first activity

**Causes**:
1. Budget limit too low for the model
2. Previous workflow runs already consumed budget (if reusing workflow)
3. Large prompt with expensive model

**Solutions**:
- Increase `budget.limit`
- Use cheaper model (Haiku instead of Sonnet)
- Reduce `max_tokens`
- Check cost estimate before running

### Costs Higher Than Expected

**Symptom**: Activities cost more than estimated

**Causes**:
1. Cached tokens not used (first run)
2. Prompt larger than expected
3. Model generated more tokens than `max_tokens`
4. Using expensive model in fallback chain

**Solutions**:
- Check actual token counts in cost history API
- Verify prompt size
- Use cheaper models in fallback chain
- Enable prompt caching (Anthropic)

### Budget Not Enforced

**Symptom**: Workflow continues after exceeding budget

**Causes**:
1. `action: continue` instead of `abort`, on the workflow's budget or on the
   activity's own (an activity's own action takes precedence for that activity)
2. The cost that passed the limit came from an activity that was already
   running: it is recorded when the activity reports, and the budget stops
   what would follow
3. An external worker reports no cost (`cost_usd` or `usage`), so there is
   nothing to compare with the limit
4. The model is missing from the catalog, so its usage is recorded at cost 0

**Solutions**:
- Set `action: abort` for enforcement
- Report cost from your worker on `/complete` and `/fail`
- Leave room below the limit for the activity that reaches it

---

## Related Documentation

- [Ollama Deployment](./ollama-deployment.md) - Self-hosted LLM for zero API costs
- [Cost Dashboard API](./cost-dashboard-api.md) - Monitoring and analytics
- [LLM Activities](./llm-activities.md) - Using LLM activities in workflows
- [Multi-Provider Fallback](./multi-provider-fallback.md) - Cost-optimized fallback chains
