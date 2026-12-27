# Kruxia Flow Architecture

**Version**: 0.3 MVP
**Last Updated**: 2025-11-27

---

## Table of Contents

1. [System Overview](#system-overview)
2. [Core Components](#core-components)
3. [Data Architecture](#data-architecture)
4. [Execution Model](#execution-model)
5. [Service Interfaces](#service-interfaces)
6. [Deployment Architecture](#deployment-architecture)
7. [Technology Stack](#technology-stack)
8. [Performance Targets](#performance-targets)

---

## System Overview

Kruxia Flow is a lightweight, high-performance workflow orchestration platform designed for edge-to-cloud deployment. The system is built as a single binary that includes three independently launchable services: API server, workflow orchestrator, and built-in activity worker.

### Core Value Proposition

- **Single Binary**: Complete orchestration stack in one 13 MB executable
- **PostgreSQL-First**: All persistence (queues, events, state) using PostgreSQL 17+
- **High Performance**: 87 wf/sec benchmarked at 100-way concurrency, 103 wf/sec via the Python std worker (July 2026; target >100 wf/sec with query optimization)
- **Edge-Ready**: Lightweight footprint (370 MB peak under load)
- **AI-Native**: Built-in cost tracking, streaming, and non-deterministic activity handling

### System Boundaries

```mermaid
flowchart TB
    subgraph Binary["Kruxia Flow Binary (Single 13 MB Executable)"]
        API[API Server<br/>HTTP/WS]
        Orch[Orchestrator<br/>Event-Driven]
        Worker[Built-in Worker]

        subgraph Interfaces["Service Interfaces (Pluggable)"]
            AuthSvc[AuthenticationService]
            QueueSvc[ActivityQueue]
            EventSvc[EventSource]
            StorageSvc[WorkflowStorage]
        end
    end

    subgraph Infra["Supporting Infrastructure"]
        PG[(PostgreSQL<br/>Required<br/>MVP: All Services)]
        Auth[Auth Provider<br/>Post-MVP<br/>Auth0/Okta]
        Redis[(Redis<br/>Optional<br/>Caching)]
    end

    API -.-> Interfaces
    Orch -.-> Interfaces
    Worker -.-> Interfaces

    AuthSvc -->|MVP: Postgres Auth| PG
    AuthSvc -.->|Post-MVP| Auth
    QueueSvc --> PG
    EventSvc --> PG
    StorageSvc --> PG

    API -.-> Redis
    Worker -.-> Redis

    classDef binary fill:#e1f5ff,stroke:#333,stroke-width:2px
    classDef infra fill:#fff4e1,stroke:#333,stroke-width:2px
    classDef interface fill:#f0f0f0,stroke:#666,stroke-dasharray: 5 5

    class Binary binary
    class Infra infra
    class Interfaces interface
```

**Architecture Notes**:
- **MVP**: PostgreSQL is the ONLY required dependency (handles Queue, Events, Storage, and Auth)
- **Optional**: Workflow file content can be stored in S3-compatible object storage (`KRUXIAFLOW_STORAGE_PROVIDER=s3`); metadata stays in PostgreSQL
- **Post-MVP**: Auth can be swapped to external provider (Auth0/Okta)
- Redis is optional for all deployments (result caching only)

---

## Core Components

### 1. API Server (Axum)

**Responsibilities**:
- Accept HTTP requests to start workflows
- Authenticate requests via JWT Bearer tokens
- Publish workflow created/updated events
- Expose workflow status queries
- Provide WebSocket endpoints for streaming

**Technology**: Async Rust with Axum framework

**Endpoints**:

*Authentication*:
- `POST /api/v1/oauth/token` - Obtain access token (client credentials or password grant)

*Workflow Management*:
- `POST /api/v1/workflows` - Start new workflow
- `GET /api/v1/workflows/{id}` - Query workflow status

*Output Retrieval*:
- `GET /api/v1/workflows/{workflow_id}/output` - Get workflow output (all activity outputs for completed workflow)
- `GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/output` - Get activity output (for completed activity)
- `GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}` - Download activity file

*Activity Worker Endpoints*:
- `POST /api/v1/workers/poll` - Poll for pending activities
- `POST /api/v1/activities/{id}/complete` - Report activity completion
- `POST /api/v1/activities/{id}/fail` - Report activity failure
- `POST /api/v1/activities/{id}/heartbeat` - Long-running activity heartbeat
- `GET /api/v1/activities/{id}/ws` - WebSocket token streaming for LLM activities (by ID)
- `GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/ws` - WebSocket token streaming (by key)
- `GET /api/v1/workflow_events/ws` - WebSocket streaming for workflow execution events

*File Management*:
- `GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/output` - Get activity output with file list
- `GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}` - Download activity file
- `POST /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}` - Upload activity file
- `DELETE /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}` - Delete activity file
- `DELETE /api/v1/workflows/{workflow_id}/files` - Delete all of a workflow's files

**WebSocket Token Streaming**:

LLM activities with `streaming: true` support real-time token delivery via WebSocket:

```
GET /api/v1/activities/{activity_id}/ws?token=<jwt>
GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/ws?token=<jwt>
```

The by-key endpoint is preferred for frontends that know `workflow_id` + `activity_key` but not the internal `activity_id`.

**Client Connection Flow**:
1. Submit workflow via `POST /api/v1/workflows`
2. Get activity_id from workflow status (`GET /api/v1/workflows/{id}`)
3. Connect to WebSocket before activity starts executing
4. Receive StreamMessage events as tokens are generated

**StreamMessage Types**:
```json
// Token event (sent for each generated token)
{"type": "token", "text": "Hello", "index": 0, "timestamp": "2025-01-15T10:30:00Z"}

// Complete event (sent when generation finishes)
{"type": "complete", "activity_id": "...", "result": {...}}

// Error event (sent on failure)
{"type": "error", "activity_id": "...", "error": "Rate limit exceeded"}
```

**Two-Level Opt-In**:
1. Activity must declare `streaming: true` in workflow definition
2. Client must connect to WebSocket before activity executes

If no WebSocket subscribers are connected, the activity falls back to efficient non-streaming mode (single API call, returns complete response).

**Workflow Event Streaming**:

Real-time workflow execution events (WorkflowCreated, ActivityCompleted, WorkflowFailed, etc.)
are streamed to clients via WebSocket with optional filtering and reconnection replay:

```
GET /api/v1/workflow_events/ws?token=<jwt>&workflow_id=<csv>&event_type=<csv>&from_event_id=<uuid>
```

A shared poller task polls the EventSource (woken by commit notifications) and
broadcasts events to all registered subscriptions via in-memory filtering. Each API server instance tracks its own consumer
position independently, ensuring multi-instance deployments deliver all events to all
local subscribers. See [US-1A.9b](../kruxiaflow-internal/docs/implementation/US-1A.9b-websocket-workflow-events.md) for implementation details.

**Streaming Protocol: WebSocket vs Server-Sent Events (SSE)**:

Both streaming endpoints currently use WebSocket. SSE was evaluated as an alternative.

| Dimension             | WebSocket                                   | SSE                                            |
|-----------------------|---------------------------------------------|------------------------------------------------|
| Direction             | Bidirectional                               | Server → Client only                           |
| Wire overhead         | ~4 bytes/frame                              | ~48 bytes/frame (text framing + event ID)      |
| Memory per subscriber | ~30–40KB (3 tokio tasks: send + recv + ping) | ~12–16KB (1 tokio task, no recv/ping needed)  |
| CPU per subscriber    | Higher (3 tasks, scheduler overhead)        | ~30% less (1 task)                             |
| Latency               | ~5–8μs server-side                          | ~5–8μs server-side (same)                      |
| Throughput             | Same (DB poll is the bottleneck)            | Same                                           |
| Reconnection          | Manual (client tracks event ID)             | Built-in (`EventSource` API sends `Last-Event-ID`) |
| Auth                  | Query param only (browser WS API can't set headers) | Standard `Authorization` header        |
| Proxy/CDN compat      | Requires WebSocket support                  | Plain HTTP, works everywhere                   |
| Future bidirectional   | Native                                     | Separate REST calls                            |

**Decision**: Start with WebSocket for MVP. Both endpoints use the same protocol, simplifying
client libraries and sharing infrastructure (connection ID generation, auth pattern).

**Rationale for future revisit**: SSE is the better fit for the workflow events use case
(unidirectional, long-lived, reconnection replay is critical, ~60% less memory per subscriber).
For activity token streaming, the protocol choice is closer to neutral (short-lived connections,
no replay needed, low subscriber count per stream). Post-MVP, we may:
- Add SSE as an alternative transport for workflow events (`GET /api/v1/workflow_events/sse`)
- Make the protocol configurable (compile-time feature flag and/or runtime configuration)
- Evaluate whether activity token streaming benefits from SSE's simpler lifecycle

**Authentication Flow**:

The API provides public auth endpoints for token acquisition:

1. **Client Credentials Flow** (for workers and services):
   ```http
   POST /api/v1/oauth/token
   Content-Type: application/json

   {
     "grant_type": "client_credentials",
     "client_id": "worker_payments",
     "client_secret": "secret_xyz"
   }
   ```

2. **Password Grant Flow** (for human users/testing):
   ```http
   POST /api/v1/oauth/token
   Content-Type: application/json

   {
     "grant_type": "password",
     "username": "admin@example.com",
     "password": "..."
   }
   ```

The API validates credentials via the configured Authentication service interface (Auth0, Okta, or custom) and returns a signed JWT access token.

**Token Validation**:
- All non-auth API requests require valid signed JWT Bearer token
- Token must be included in Authorization header: `Authorization: Bearer {token}`
- Token validation handled by Authentication service interface
- Expired tokens return 401, requiring token refresh

### 2. Workflow Orchestrator (Event-Driven)

**Responsibilities**:
- Subscribe to workflow state events (Created, Updated)
- Evaluate workflow state to determine ready activities
- Schedule activities to queue when dependencies satisfied
- Publish workflow state events after each transition
- Handle workflow completion detection

**Execution Model**:
```mermaid
flowchart TD
    Start([Event Published]) --> Consume[Orchestrator Consumes Event]
    Consume --> Lock[Acquire Advisory Lock<br/>for Workflow]
    Lock --> LoadDef[Load Workflow Definition]
    LoadDef --> LoadState[Load Materialized State<br/>from workflows.state_data<br/>O1 operation]
    LoadState --> Apply[Apply Event to State<br/>Incremental Update]
    Apply --> Find[Find Ready Activities<br/>Evaluate Dependencies]
    Find --> Schedule[Schedule to Queue<br/>Idempotent]
    Schedule --> PublishEvent[Publish ActivityScheduled<br/>Events]
    PublishEvent --> SaveState[Save Updated State<br/>to workflows.state_data]
    SaveState --> Commit[Commit Transaction<br/>Release Lock]
    Commit --> End([Complete])
```

**Performance Target**: <1ms evaluation latency (achievable via O(1) state access)

**State Management**:
- Materialized state in `workflows.state_data` JSONB column
- Events stored in `workflow_events` for audit trail
- State updated incrementally on event consumption (not reconstructed from all events)

**Concurrency**:

The orchestrator handles events of different workflows concurrently and events
of one workflow one at a time, in commit order.

```mermaid
flowchart LR
    Stream[(workflow_events)]
    Poller["Poller<br/>• fetch cursor in memory<br/>• pacing and wake"]
    Window["In-flight window<br/>• cursor order<br/>• resolved or not"]
    P0["Partition 0<br/>one handler, FIFO"]
    P1["Partition 1<br/>one handler, FIFO"]
    PN["Partition N-1<br/>one handler, FIFO"]
    Cursor[(durable cursor)]

    Stream -->|events after the fetch cursor| Poller
    Poller -->|record as in flight| Window
    Poller -->|hash of workflow id| P0
    Poller --> P1
    Poller --> PN
    P0 -->|resolved| Window
    P1 -->|resolved| Window
    PN -->|resolved| Window
    Window -->|end of resolved prefix| Cursor
    P0 -.->|handler finished: poll now| Poller
```

- **Partitions keep per-workflow order.** One poller reads events in cursor
  order and hands each to partition `hash(workflow_id) mod N`. A partition
  handles its events one at a time in the order received, so all events of a
  workflow are applied serially in commit order. `N` is
  `KRUXIAFLOW_ORCHESTRATOR_PARTITIONS` (default 8; 1 handles every event
  serially). A handler holds one connection for its transaction and takes a
  second for work outside it, so the pool must hold `2N + 2`; the
  `orchestrator` command rejects a smaller pool and `serve` runs fewer
  partitions with a warning.
- **The durable cursor follows the resolved prefix.** The poller reads ahead
  of the durable cursor: it keeps the cursor of the last event fetched in
  memory, and a window of the events fetched but not yet acknowledged. An
  event resolves when its handler succeeds or declares it poison. The durable
  cursor is written only through the contiguous resolved prefix of the
  window, so it never passes an unresolved event. The window is bounded by
  `KRUXIAFLOW_ORCHESTRATOR_MAX_IN_FLIGHT` (default 256), which bounds memory
  and how many events a crash replays; when it is full the poller waits.
- **Failures stay in their partition.** A failing event is retried by its
  handler, spaced by the minimum poll interval, and after 5 failures is
  replaced by a failure event. Later events of that partition wait behind it
  (none of the same workflow may overtake it); other partitions keep working.
  The unresolved event pins the durable cursor. A failure that is the
  database being unreachable is not counted: the handler retries on a backoff
  (250 ms to 5 s) for as long as the outage lasts.
- **A database outage is waited out.** The poller retries a fetch or cursor
  write that failed on a connection error (I/O, TLS, protocol, pool timeout,
  SQLSTATE `08xxx` or `57P01`-`57P03`) on the same backoff, keeping its window
  and fetch cursor, so a restarted or recreated PostgreSQL costs only the
  outage. Any other error ends the orchestrator, and `serve` and
  `orchestrator` then shut down and exit non-zero for their supervisor to
  restart them: the process never runs on with nothing consuming events.
- **A handler finishing wakes the poller.** Delivery is bounded by the oldest
  writing transaction on the instance, and a handler's own transaction holds
  back events that committed after it began writing. Its end notifies nobody,
  so the handler tells the poller, which fetches at once.
- **Delivery is at-least-once.** After a crash the orchestrator resumes from
  the durable cursor and handles again whatever was handled but not
  acknowledged, so every handler is replay-idempotent.
- **Advisory locks** on the workflow still serialize a handler against the
  timeout checker and against a second orchestrator process. Two processes
  sharing the consumer both handle every event (safe, because handlers are
  idempotent, but not a way to scale); dividing the work between processes is
  post-MVP (`docs/post-mvp.md`).

### 3. Activity Worker (Built-in)

**Responsibilities**:
- Authenticate with API to obtain access token
- Poll activity queue for pending activities
- Execute activity implementations
- Report progress via heartbeats (long-running activities)
- Post completion status to API
- Handle retry logic and timeout detection

**Worker Types**:
- **Built-in worker**: Executes activities compiled into the binary
- **External workers**: Custom implementations that connect to API via HTTP/WS

**Cost reporting**: Both worker types report spend through the completion API,
and the orchestrator is the single writer of `activity_costs` rows — recorded
while processing `ActivityCompleted`/`ActivityFailed` events, before dependents
are scheduled, so the next budget check sees the spend. Built-in LLM activities
report usage inside `outputs.result.usage`; external activities report
per-LLM-call `usage` entries (server-priced from the `llm_models` catalog
unless an explicit per-entry `cost_usd` is given) and/or a lump-sum `cost_usd`
on both `/complete` and `/fail`. Workflow-level budgets
(`settings.budget.limit` in the definition) are persisted to
`workflows.budget_limit_usd` at submission and enforced by the same
scheduling-time budget check as activity-level budgets.

**Budget enforcement** applies to **budgeted activities**, the ones that may
spend (`is_budgeted`, #62): `llm_prompt` and `embedding`, every activity run
by a worker other than `std`, and any activity whose definition has
`settings.budget`. A workflow's budget alone therefore stops an external
worker's activities: such a worker can report a cost for anything it runs,
and the engine cannot tell in advance whether it will. The `std` worker's
other activities cost nothing, are not budgeted and are never refused for
budget. `settings.budget` adjusts this per activity and needs no limit of its
own: `budget: {}` makes a `std` activity budgeted, spending from the
workflow's budget, and `budget: {action: continue}` exempts an external
activity that spends nothing. Enforcement compares cost already recorded with
the limits, so it needs no estimate of what an activity will spend:

- **Before a budgeted activity is scheduled**, and before a retry of it runs
  (`budget_refusal`): if the workflow's recorded cost has reached the
  workflow's limit, or the activity's own recorded cost (all attempts and
  loop rounds) has reached its `settings.budget.limit`, and the action is
  `abort`, the activity is not queued. It fails with
  `Budget exceeded before execution: ...`, a zero-cost `activity_costs` row
  with `budget_event = 'abort'` records the refusal, and a retry the queue
  had already requeued is withdrawn with `ActivityQueue::cancel_pending`.
  An activity refused before it is scheduled fails through a terminal
  `ActivityFailed` event (`error_code: BUDGET_EXCEEDED`), as a worker's
  failure does (`fail_unscheduled_activity`): the orchestrator does not set
  it failed in place, because only an event starts the evaluation that
  follows a failure.
  The check comes before the activity takes a held signal or opens a signal
  wait, and again when its wait ends. `llm_prompt` and `embedding` are
  checked on an estimate of their own cost as well, as before.
- **A refused activity is a failed activity,** and what follows is what
  follows any failure (see [How a Workflow Ends](#how-a-workflow-ends)).
  Without `settings.success` the workflow fails with it: nothing more is
  scheduled, and queued work is withdrawn. With `settings.success`, if what
  it names can still complete, the workflow carries on: a step whose
  condition picks the failure runs (it has to be exempt from the budget, or
  it is refused too), and the refused activity's other dependents are
  skipped. Spending a budget does not by itself fail a workflow: only the
  refusal of an activity does.
- **The action** is the one the activity's own budget states, else the
  workflow's, else `abort`, so a limit given only at submission is enforced.
  A budget with a limit always states one: `BudgetSettings` is deserialized
  through `budget_fields::BudgetSettings`, which fills in `abort` when a
  limit is given without an action, as it was always stored. A budget
  without a limit keeps "not stated", so a bare marker follows the
  workflow's action.
- **When cost is recorded** from a completion or a failure, each
  `activity_costs` row's `budget_exceeded` says whether a budget was reached
  once its cost was added, under either action.
- **A limit is reached** when the recorded cost equals or passes it. An
  activity that is already queued or running is not stopped: the check is
  made at scheduling, and the engine learns what an activity spent when it
  reports, so activities scheduled together can take a workflow past its
  limit.

The workflow's limit and recorded cost (`workflows.budget_limit_usd` and
`total_cost_usd`, which a trigger keeps equal to the sum of the workflow's
`activity_costs`) are read with the workflow's state in one query
(`load_materialized_state_and_budget`), and the orchestrator adds what it
records during a pass. The check therefore costs nothing for an activity that
is not budgeted, and a query only for one with a limit of its own.

**Why**: the only budget check ran for `llm_prompt` and `embedding`, because
it was built on a price estimate. An external worker's cost was recorded and
counted in the workflow's total, but nothing compared it with a limit: a
workflow of external activities ran to completion however far over budget it
was, and its cost rows said `budget_exceeded = false` as a constant. A first
version of the fix refused every activity once the workflow's budget was
spent, and failed the workflow outright if work was outstanding. That stopped
steps that spend nothing (posting a result, recording a decision, cleaning
up), and steps on branches that had nothing to do with the spending. A budget
is about the activities that spend it, so only they are refused, and the
dependency graph decides what follows. Which activities spend is decided by
worker, not by a marker on each activity: a second version refused only
activities that declared `settings.budget`, which left a workflow budget
unable to stop an external worker's activities by itself, the case #62 was
filed for. The `std` worker's activities are the only ones the engine knows
to be free, so every other worker's are treated as spending unless the
definition exempts them.

**Architecture Decision: Built-in Worker Uses API Server**

The built-in worker is implemented as an HTTP client to the API server rather than directly accessing service interfaces (ActivityQueue, EventSource, etc.). This design choice was made after evaluating two approaches:

**Approach 1: Built-in Worker → API Server → Service Interfaces** (CHOSEN)
- Built-in worker authenticates via JWT
- Polls via `/api/v1/workers/poll` endpoint
- Is woken via the `/api/v1/workers/wake` stream (no in-process shortcut)
- Reports results via `/api/v1/activities/{id}/complete` endpoint
- Identical code path to external workers

**Approach 2: Built-in Worker → Service Interfaces Directly** (REJECTED)
- Built-in worker calls `ActivityQueue::claim_next()` directly
- Bypasses HTTP layer and authentication
- Separate code path from external workers

**Why Approach 1 (API Server) Was Chosen**:

✅ **Benefits**:
- **Code path consistency**: Built-in and external workers execute identical logic, eliminating risk of behavior divergence
- **Testing leverage**: Built-in worker usage automatically validates API endpoints under real production load
- **Single authentication model**: One auth flow to document, secure, audit, and maintain
- **Future-proof**: Easy to separate built-in worker into standalone service later without breaking changes
- **Dogfooding**: Forces API design to be robust enough for internal use, improving external worker experience
- **No security bypass**: Built-in worker goes through same authentication/authorization as external workers

❌ **Trade-offs**:
- **HTTP overhead**: ~1-2ms serialization and localhost network latency per activity operation
- **Startup dependencies**: API server must be running before built-in worker can start (managed by `kruxiaflow serve` startup order)
- **Extra HTTP client**: Worker needs reqwest/http client dependency (~200KB binary size increase)
- **Token management**: Built-in worker must manage JWT refresh and retry logic

**Performance Impact Analysis**:

The 1-2ms HTTP overhead per activity is **negligible** because:
- Typical activity execution time: seconds to minutes (HTTP overhead is <0.1% of total)
- Current event polling latency: ~10ms (HTTP overhead is <20% of this, not on critical path)
- MVP target >100 workflows/sec: easily achievable with this overhead
- Most activities are I/O bound (LLM calls, database queries, HTTP requests), not CPU bound

**Why Direct Service Access Was Rejected**:

The rejected approach would have saved 1-2ms per activity but created significant risks:
- ❌ **Code divergence risk**: Two worker implementations to maintain and keep in sync
- ❌ **Testing burden**: Must test both internal path AND API path separately
- ❌ **Inconsistent behavior**: Built-in worker could behave differently than external workers, confusing users
- ❌ **Security bypass**: Built-in worker skips authentication layer, creating a backdoor
- ❌ **Refactoring risk**: Tight coupling to service internals harder to change later

**Post-MVP Optimization Path**:

If HTTP overhead becomes a measurable bottleneck (unlikely given analysis above), optimization options include:
1. **Internal fast path**: Add compile-time flag for built-in worker to use service interfaces directly while external workers continue using API
2. **Unix domain sockets**: Replace TCP with UDS for localhost communication (saves ~0.5ms)
3. **Batch operations**: Claim multiple activities in one API call

Both paths would still go through service interfaces (preserving architectural boundaries), and external workers would continue using HTTP API (no breaking changes).

**Authentication**: Both built-in and external workers use the same authentication flow:

```mermaid
sequenceDiagram
    participant W as Worker
    participant A as API Server
    participant Auth as Auth Provider

    Note over W,A: Step 1: Obtain Access Token
    W->>A: POST /api/v1/oauth/token<br/>{grant_type: "client_credentials",<br/>client_id, client_secret}
    A->>Auth: Validate credentials
    Auth-->>A: Valid
    A-->>W: {access_token: "eyJhbGc...",<br/>token_type: "Bearer",<br/>expires_in: 3600}

    Note over W,A: Step 2: Use Token for API Requests
    W->>A: POST /workers/poll<br/>Authorization: Bearer eyJhbGc...
    A->>A: Validate JWT
    A-->>W: Activity details
```

Detailed flow:

1. **Worker obtains access token** via API auth endpoint:
   ```http
   POST /api/v1/oauth/token
   Content-Type: application/json

   {
     "grant_type": "client_credentials",
     "client_id": "worker_xyz",
     "client_secret": "..."
   }
   ```

2. **API validates credentials** and returns JWT:
   ```json
   {
     "access_token": "eyJhbGc...",
     "token_type": "Bearer",
     "expires_in": 3600
   }
   ```

3. **Worker uses token** for all subsequent API requests:
   ```http
   POST /api/v1/workers/poll
   Authorization: Bearer eyJhbGc...
   Content-Type: application/json

   {"worker": "std", "name": "http_request"}
   ```

**Polling Strategy** (via authenticated API endpoint):
```http
POST /api/v1/workers/poll
Authorization: Bearer {token}
Content-Type: application/json

{"worker": "{worker}", "name": "{name}"}
```

The API executes:
```sql
SELECT id, workflow_id, parameters, settings
FROM activity_queue
WHERE status = 'pending'
  AND scheduled_for <= NOW()
  AND worker = $1
  AND name = $2
ORDER BY scheduled_for ASC
LIMIT 1
FOR UPDATE SKIP LOCKED;
```

**Official worker SDKs**: the poll/heartbeat/complete/fail loop below ships
as supported SDKs — [`kruxiaflow-worker` on crates.io](https://crates.io/crates/kruxiaflow-worker)
for Rust (the built-in std worker runs on the same crate, so the SDK code
path is exercised by every deployment) and the
[Python SDK](https://github.com/kruxia/kruxiaflow-python) (`kruxiaflow.worker`).
Both support reporting per-LLM-call usage on completion and failure, so
external activities count against workflow budgets with full fidelity.

**External Worker Implementation Example**:

Any language can implement an external worker by following this pattern:

```python
# Python external worker example
import requests
import time

class StreamFlowWorker:
    def __init__(self, api_url, client_id, client_secret, worker, name):
        self.api_url = api_url
        self.client_id = client_id
        self.client_secret = client_secret
        self.worker = worker
        self.name = name
        self.access_token = None
        self.token_expires_at = 0

    def authenticate(self):
        """Obtain access token from API"""
        response = requests.post(
            f"{self.api_url}/auth/token",
            json={
                "grant_type": "client_credentials",
                "client_id": self.client_id,
                "client_secret": self.client_secret
            }
        )
        data = response.json()
        self.access_token = data["access_token"]
        self.token_expires_at = time.time() + data["expires_in"]

    def poll_activity(self):
        """Poll for next pending activity"""
        if time.time() >= self.token_expires_at:
            self.authenticate()

        response = requests.get(
            f"{self.api_url}/activities/poll",
            params={"worker": self.worker, "name": self.name},
            headers={"Authorization": f"Bearer {self.access_token}"}
        )
        if response.status_code == 200:
            return response.json()
        return None

    def complete_activity(self, activity_id, result):
        """Report activity completion"""
        requests.post(
            f"{self.api_url}/activities/{activity_id}/complete",
            json={"result": result},
            headers={"Authorization": f"Bearer {self.access_token}"}
        )

    def run(self):
        """Main worker loop"""
        self.authenticate()
        while True:
            activity = self.poll_activity()
            if activity:
                # Execute activity logic
                result = self.execute(activity["parameters"])
                self.complete_activity(activity["id"], result)
            else:
                time.sleep(1)

    def execute(self, parameters):
        """Implement your activity logic here"""
        raise NotImplementedError()
```

### 4. Built-in Activities

Kruxia Flow includes several built-in activities that cover common workflow patterns. All built-in activities are executed by the built-in worker with `worker: std`.

#### http_request

HTTP requests with full control over method, headers, query parameters, body, and timeout.

```yaml
- key: call_api
  worker: std
  activity_name: http_request
  parameters:
    method: POST
    url: "{{INPUT.api_url}}"
    headers:
      Authorization: "Bearer {{SECRET.api_key}}"
      Content-Type: "application/json"
    query:
      page: "1"
    body:
      data: "{{INPUT.payload}}"
    timeout_seconds: 30
  outputs:
    - response
  settings:
    retry:
      max_attempts: 3
      strategy: exponential
```

**Features**:
- All HTTP methods (GET, POST, PUT, DELETE, PATCH)
- Custom headers and query parameters
- JSON body serialization
- File upload via multipart/form-data
- File download with `type: file` output declaration
- Configurable timeout

#### postgres_query

Single PostgreSQL query with parameterized values.

```yaml
- key: fetch_user
  worker: std
  activity_name: postgres_query
  parameters:
    query: "SELECT * FROM users WHERE id = $1"
    params:
      - "{{INPUT.user_id}}"
  outputs:
    - result
```

**Features**:
- Parameterized queries (prevents SQL injection)
- RETURNING clause support
- JSON result serialization

#### postgres_transaction

Atomic multi-statement transactions with automatic rollback on failure.

```yaml
- key: record_order
  worker: std
  activity_name: postgres_transaction
  parameters:
    db_url: "{{SECRET.db_url}}"
    statements:
      - query: |
          INSERT INTO orders (customer_id, amount)
          VALUES ($1, $2) RETURNING id
        params:
          - "{{INPUT.customer_id}}"
          - "{{INPUT.amount}}"
      - query: |
          UPDATE inventory SET quantity = quantity - $1
          WHERE product_id = $2
        params:
          - "{{INPUT.quantity}}"
          - "{{INPUT.product_id}}"
  outputs:
    - result
```

**Features**:
- Multiple statements in single transaction
- Automatic rollback on any statement failure
- RETURNING clause support with result access via `result.results[0].rows[0].column_name`
- Connection pooling

#### llm_prompt

LLM completions with multi-model fallback, budget awareness, and optional streaming.

```yaml
- key: generate_response
  worker: std
  activity_name: llm_prompt
  streaming: true  # Enable WebSocket token streaming
  parameters:
    model:
      - anthropic/claude-sonnet-4-5-20250929   # Primary
      - openai/gpt-4o                           # Fallback 1
      - google/gemini-1.5-pro                   # Fallback 2
    prompt: "{{INPUT.question}}"
    system_prompt: "You are a helpful assistant."
    max_tokens: 1000
    temperature: 0.7
  outputs:
    - result
  settings:
    budget:
      limit: 0.50
      action: abort
    retry:
      max_attempts: 3
      strategy: exponential
```

**Features**:
- Multi-model fallback chains (tries each model in order until success)
- Budget-aware model selection (skips expensive models when cost exceeds budget)
- Token streaming via WebSocket (by ID or by `workflow_id`/`activity_key`)
- Cost tracking per request (`result.cost_usd`, `result.usage.total_tokens`)
- Provider metadata (`result.provider`, `result.model`)
- Supported providers: Anthropic, OpenAI, Google

**Output Structure**:
```json
{
  "content": "The LLM response text",
  "provider": "anthropic",
  "model": "claude-sonnet-4-5-20250929",
  "cost_usd": 0.0153,
  "usage": {
    "prompt_tokens": 100,
    "output_tokens": 500,
    "total_tokens": 600
  }
}
```

#### email_send

HTML/text email via SMTP.

```yaml
- key: send_notification
  worker: std
  activity_name: email_send
  parameters:
    smtp_url: "{{SECRET.smtp_url}}"
    from: "noreply@example.com"
    to:
      - "{{INPUT.recipient_email}}"
    subject: "Order Confirmation"
    html_body: |
      <h1>Thank you for your order!</h1>
      <p>Order ID: {{record_order.result.results[0].rows[0].order_id}}</p>
    text_body: |
      Thank you for your order!
      Order ID: {{record_order.result.results[0].rows[0].order_id}}
  outputs:
    - result
```

**Features**:
- HTML and plain text body support
- Multiple recipients (to, cc, bcc)
- SMTP URL configuration (supports authentication)
- Template variable substitution in body

---

## Data Architecture

### PostgreSQL Schema

Kruxia Flow uses PostgreSQL 17+ as the single source of truth for all state.

#### UUIDv7 for Primary Keys

All tables use UUIDv7 for primary keys, providing:
- **Time-ordered**: Monotonically increasing based on timestamp (good for B-tree indexes)
- **Non-guessable**: 74 bits of randomness prevents enumeration attacks
- **Distributed-safe**: No coordination required between nodes

PostgreSQL 18+ provides native `uuidv7()`. For PostgreSQL 17, a custom implementation is provided via migration that uses connection-local session state to guarantee strict monotonicity.

**Performance comparison**:

| Platform                    | PostgreSQL | Time per UUID | Max Throughput |
|-----------------------------|------------|---------------|----------------|
| Apple M4 Pro                | 18 native  | ~2 μs         | ~500k/sec      |
| Apple M4 Pro                | 17 custom  | ~7 μs         | ~143k/sec      |
| Raspberry Pi Zero W (ARMv6) | 17 custom  | ~1.4 ms       | ~720/sec       |

The custom implementation is ~3.5x slower than native on the same hardware due to PL/pgSQL interpretation. On resource-constrained devices like Pi Zero W, expect ~200x slower than M3, but ~720 UUIDs/second still provides sufficient headroom for edge deployments.

#### Core Tables

**1. Workflows**
```sql
CREATE TABLE workflows (
    id UUID PRIMARY KEY,
    workflow_type TEXT NOT NULL,
    status TEXT NOT NULL,
    state_data JSONB NOT NULL,  -- Materialized workflow state (O(1) access)
    timeout_at TIMESTAMPTZ,     -- created_at + settings.timeout; NULL = no timeout
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

-- The timeout checker reads only running workflows that have a deadline
CREATE INDEX idx_workflows_running_timeout_at ON workflows(timeout_at)
WHERE status = 'running' AND timeout_at IS NOT NULL;
```

**Note**: The `state_data` JSONB column contains the complete current workflow state, including all activity statuses, outputs, and custom workflow data. This enables O(1) state access during orchestration, meeting the <1ms evaluation latency target for workflows of any size.

**2. Activity Queue**
```sql
CREATE TABLE activity_queue (
    id UUID PRIMARY KEY,
    workflow_id UUID NOT NULL,
    activity_key TEXT NOT NULL,
    worker TEXT NOT NULL,
    name TEXT NOT NULL,
    parameters JSONB NOT NULL,
    settings JSONB,
    status TEXT NOT NULL DEFAULT 'pending',
    scheduled_for TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    claimed_by UUID,
    claimed_at TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL,
    UNIQUE(workflow_id, activity_key)
);

CREATE INDEX idx_queue_pending
ON activity_queue(worker, name, scheduled_for)
WHERE status = 'pending' AND scheduled_for <= NOW();
```

**3. Workflow Events (Event Sourcing)**
```sql
CREATE TABLE workflow_events (
    id UUID PRIMARY KEY,
    workflow_id UUID NOT NULL,
    event_type TEXT NOT NULL,
    activity_key TEXT,
    payload JSONB NOT NULL,
    timestamp TIMESTAMPTZ NOT NULL
) PARTITION BY RANGE (timestamp);

CREATE INDEX idx_events_workflow_time
ON workflow_events(workflow_id, timestamp DESC);
```

**4. Workflow Definitions**
```sql
CREATE TABLE workflow_definitions (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    definition JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    UNIQUE(name, version)
);
```

**5. Workflow Artifacts**
```sql
CREATE TABLE workflow_artifacts (
    id UUID PRIMARY KEY,
    workflow_id UUID NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
    artifact_key TEXT NOT NULL,
    storage_path TEXT NOT NULL,
    content_type TEXT,
    size_bytes BIGINT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    expires_at TIMESTAMPTZ,
    UNIQUE(workflow_id, artifact_key)
);

CREATE INDEX idx_artifacts_workflow
ON workflow_artifacts(workflow_id);

CREATE INDEX idx_artifacts_expires
ON workflow_artifacts(expires_at)
WHERE expires_at IS NOT NULL;
```

#### Event Sourcing Pattern

**Event Storage**: Every workflow state transition publishes an event to the `workflow_events` table:

```json
{
  "event_type": "ActivityCompleted",
  "workflow_id": "wf_123",
  "activity_key": "authorize_card",
  "payload": {
    "outputs": {"authorization_id": "auth_456"}
  },
  "timestamp": "2025-10-28T10:30:00Z"
}
```

**State Management**: Current workflow state is stored in `workflows.state_data` JSONB column (materialized state):

```json
{
  "workflow_id": "wf_123",
  "workflow_type": "payment_processing",
  "status": "Running",
  "activities": {
    "validate_payment": {"status": "Completed", "outputs": {"valid": true}},
    "authorize_card": {"status": "Completed", "outputs": {"authorization_id": "auth_456"}},
    "capture_payment": {"status": "NotScheduled", "outputs": null}
  },
  "state_data": {}
}
```

**Orchestrator Flow**:
1. Consume event from `workflow_events`
2. Load materialized state from `workflows.state_data` (O(1))
3. Apply event to update state incrementally
4. Evaluate dependencies and schedule ready activities
5. Save updated state back to `workflows.state_data`

This enables:
- **O(1) state access** - Constant time regardless of workflow length
- **Complete audit trail** - All events preserved in `workflow_events` table
- **State verification** - Can reconstruct from events to verify correctness
- **Time-travel debugging** - Full event history available

#### Artifact Storage Pattern

Each workflow has its own artifact storage for handling large files and data that shouldn't be stored in the workflow state JSON:

**Use Cases**:
- Large CSV/JSON files in ETL pipelines
- Generated reports and documents
- ML model files
- Images, videos, or binary data
- Intermediate results too large for JSONB

**Storage Strategy**:

Artifacts are stored via the WorkflowStorage interface. File metadata is always a row in the PostgreSQL `workflow_files` table; the row records where the content lives, which depends on the provider that wrote it:

```
PostgreSQL Large Objects (default):
  workflow_files.oid = 16385
  Actual storage: PostgreSQL large object with OID 16385

S3-compatible:
  workflow_files.storage_key = "{prefix}/{workflow_id}/{activity_key}/{upload_id}/input_data.csv"
  Actual storage: object at that key in the configured bucket

Filesystem (Post-MVP):
  storage_path: "fs:/var/lib/kruxiaflow/artifacts/wf_123abc/input_data.csv"
  Actual storage: File on local filesystem
```

Example artifact organization per workflow:
```
Workflow ID: wf_123abc
├── raw_data.csv
├── transformed_data.csv
└── final_report.pdf
```

**Artifact References in Workflow State**:

Activities store artifact references (not the data itself) in their outputs:

```json
{
  "activity_key": "transform_data",
  "outputs": {
    "artifact_ref": "transformed_data.csv",
    "row_count": 10000,
    "size_bytes": 1048576
  }
}
```

Downstream activities reference artifacts using special template syntax:

```yaml
- key: load_data
  worker: storage
  parameters:
    # Reference artifact by key, not inline data
    input_file: "{{ARTIFACT.transform_data.artifact_ref}}"
    destination: "s3://output/result.csv"
```

**File Lifecycle** (activity-level storage):

1. **Creation**: Activity stores output files when completing
   ```http
   POST /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}
   Content-Type: application/octet-stream
   Authorization: Bearer {token}

   {binary file content}
   ```

2. **Reference**: Activity outputs include file references via template expressions
   ```yaml
   parameters:
     input_file: "{{FILE.previous_activity.output.csv}}"
   ```

3. **Access**: Downstream activities retrieve files from prior activities
   ```http
   GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}
   Authorization: Bearer {token}
   ```

4. **Removal**: Files are kept until a client deletes them
   ```http
   DELETE /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}
   DELETE /api/v1/workflows/{workflow_id}/files
   Authorization: Bearer {token}
   ```
   - Kruxia Flow never removes a file itself: not when the workflow ends, and not after any period. A client that wants a retention period keeps it, and deletes the files when it is over
   - The first request removes one file (204, or 404 if there is none); the second removes every file of the workflow and answers with how many there were
   - The workflow, its events and its outputs are kept. An output that names a deleted file still names it, and a download of it answers 404
   - Any valid token may delete any workflow's files, as it may read or replace them: tokens carry no scopes and a workflow has no owner
   - Retention by the engine is postponed: see [post-mvp.md](post-mvp.md#retention-of-workflow-files)

See [File Management](#file-management-external-workers) for complete API documentation.

**Storage Backend Configuration** (`serve`, `api`, and `worker`; each also accepts the matching `--storage-*` flag):

```bash
# PostgreSQL Large Objects (default)
KRUXIAFLOW_STORAGE_PROVIDER=postgresql

# S3-compatible storage (AWS S3, MinIO, Cloudflare R2, Ceph RGW, ...)
KRUXIAFLOW_STORAGE_PROVIDER=s3
KRUXIAFLOW_STORAGE_S3_BUCKET=kruxiaflow-artifacts   # required
KRUXIAFLOW_STORAGE_S3_REGION=us-east-1              # default: AWS_REGION / AWS_DEFAULT_REGION, then us-east-1
KRUXIAFLOW_STORAGE_S3_ENDPOINT=http://minio:9000    # omit for AWS; http:// endpoints are allowed
KRUXIAFLOW_STORAGE_S3_PREFIX=kruxiaflow/artifacts   # optional key prefix
# Credentials use the standard AWS chain: AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY /
# AWS_SESSION_TOKEN, web identity (IRSA), ECS task role, or EC2 instance metadata.

# Post-MVP: Local filesystem
KRUXIAFLOW_STORAGE_PROVIDER=filesystem
KRUXIAFLOW_STORAGE_FILESYSTEM_PATH=/var/lib/kruxiaflow/artifacts
```

**Storage Backend Comparison**:

| Provider       | Status         | Use Case                            | Pros                                       | Cons                             |
|----------------|----------------|-------------------------------------|--------------------------------------------|----------------------------------|
| **PostgreSQL** | ✅ Default     | Single-database simplicity          | No extra dependencies, transactional       | Size limits (~2GB per object)    |
| **S3**         | ✅ Implemented | Production scale, large files       | ~78 GiB per file, durable, offloads the DB | External dependency, cost        |
| **Filesystem** | ❌ Post-MVP    | Edge deployments, air-gapped        | Simple, no network latency                 | No replication, single node only |

**S3 provider behavior**:
- **Uploads stream**: files under 8 MiB are written with one PUT; larger files use multipart upload (8 MiB parts, 2 in flight), so memory per upload stays around 24 MiB regardless of file size. A failed upload stream aborts its multipart upload.
- **Each upload writes a new object** (keyed by a fresh UUIDv7 `upload_id`), then the metadata row is switched to it and the replaced object is deleted. A row therefore always describes exactly the object it names, and a download that races an overwrite gets either the whole old file or the whole new one.
- **Key segments are percent-encoded**, so an activity key or filename containing `/` cannot collide with another file.
- **Deletes remove the object first, then the row.** If the object store refuses, the row stays and the delete can be asked for again; the other order would leave an object that no row names and no request can remove. If removing the row fails after the object is gone, the row names a missing object (a download of it fails) until the delete is asked for again, which then succeeds: a missing object counts as deleted. No transaction is open while the object store is called, since it can retry for minutes. Replacing a file keeps the other order (new object, row switched, old object deleted), so a failed delete there leaves an unreferenced object, logged as a warning.
- **Switching providers strands nothing**: the s3 provider reads and deletes Large Object rows written by the postgresql provider, and overwriting such a file moves it to S3 and unlinks the Large Object. Going back, the postgresql provider reports files stored in S3 as `WrongProvider` errors rather than corrupting them.
- **Recommended bucket lifecycle rule**: abort incomplete multipart uploads after a day, so a process that dies mid-upload leaves nothing behind.
- **IAM permissions needed**: `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`, `s3:AbortMultipartUpload` on the bucket (or prefix).

**PostgreSQL Large Objects Details**:

PostgreSQL provides a Large Objects API specifically for binary data:
- Stores data outside regular tables (no row size limits)
- Transactional (ACID guarantees)
- Efficient streaming (read/write in chunks)
- Up to 2GB per object (sufficient for most workflows)
- Removed with `lo_unlink()`, in the transaction that deletes or replaces the file's row

Schema stores reference to large object:
```sql
CREATE TABLE workflow_artifacts (
    id UUID PRIMARY KEY,
    workflow_id UUID NOT NULL,
    artifact_key TEXT NOT NULL,
    storage_path TEXT NOT NULL,  -- Format: "lo:{oid}" for PostgreSQL
    content_type TEXT,
    size_bytes BIGINT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    expires_at TIMESTAMPTZ,
    UNIQUE(workflow_id, artifact_key)
);

-- Example row:
-- storage_path = "lo:16385"  (PostgreSQL Large Object OID)
-- storage_key  = "wf_123/transform/{upload_id}/data.csv"  (S3 provider; oid is NULL)
```

**Complete ETL Example Using Artifacts**:

```yaml
name: data_pipeline
# ETL pipeline with large file handling via artifacts

activities:
  # Step 1: Extract - Download large CSV from external source
  - key: extract_data
    worker: data
    activity_name: download_file
    parameters:
      source_url: "{{ARG.source_url}}"
      artifact_key: "raw_data.csv"
    outputs:
      - artifact_ref      # Reference to uploaded artifact
      - size_bytes
      - row_count
    dependency_of:
      - activity_key: transform_data

  # Step 2: Transform - Process the data
  - key: transform_data
    worker: data
    activity_name: transform_csv
    parameters:
      # Use artifact reference, not inline data
      input_file: "{{ARTIFACT.extract_data.artifact_ref}}"
      transformations: "{{ARG.transformations}}"
      output_artifact_key: "transformed_data.csv"
    outputs:
      - artifact_ref
      - row_count
      - dropped_rows
    dependency_of:
      - activity_key: validate_data

  # Step 3: Validate - Check data quality
  - key: validate_data
    worker: data
    activity_name: validate_csv
    parameters:
      input_file: "{{ARTIFACT.transform_data.artifact_ref}}"
      validation_rules: "{{ARG.validation_rules}}"
    outputs:
      - valid
      - error_count
      - errors        # Small array of errors, stored in state
    dependency_of:
      - activity_key: load_data
        conditions:
          - "{{validate_data.valid}} == true"

  # Step 4: Load - Upload to destination
  - key: load_data
    worker: data
    activity_name: upload_file
    parameters:
      input_file: "{{ARTIFACT.transform_data.artifact_ref}}"
      destination: "{{ARG.destination_url}}"
    outputs:
      - uploaded_url
      - upload_size_bytes
```

In this example:
- Large CSV files are stored as artifacts (not in workflow state JSON)
- Activities reference artifacts using `{{ARTIFACT.activity_key.artifact_ref}}`
- Small metadata (row counts, status) stored in activity outputs
- Artifacts automatically cleaned up after workflow completes

### File Management (Example 3 Implementation)

Kruxia Flow provides comprehensive file management capabilities for handling large files and binary data in workflows. Files are stored separately from JSON state using the WorkflowStorage interface.

**File Output Declaration**:
```yaml
activities:
  - key: fetch_document
    worker: std
    activity_name: http_request
    parameters:
      method: GET
      url: "{{INPUT.document_url}}"
    outputs:
      - name: document
        type: file  # Declares this output is a file
```

**File Reference in Downstream Activities**:
```yaml
  - key: process_document
    worker: std
    activity_name: http_request
    parameters:
      method: POST
      url: "{{INPUT.processing_url}}"
      files:
        input_doc: "{{FILE.fetch_document.document}}"  # Reference file from previous activity
    outputs:
      - name: result
        type: file
    depends_on:
      - fetch_document
```

**File Handling Features**:
- ✅ **Type Declaration**: Activities declare file outputs with `type: file`
- ✅ **Template References**: Files referenced via `{{FILE.activity_key.output_name}}`
- ✅ **Storage Backend**: Files stored in WorkflowStorage (PostgreSQL Large Objects by default, or S3-compatible object storage)
- ✅ **HTTP Integration**: HTTP activities support file download (GET) and upload (POST multipart/form-data)
- ✅ **Streaming**: Large files handled via streaming (no full memory load)
- ✅ **Removal on request**: A file, or all of a workflow's files, is deleted with `DELETE`; nothing is deleted automatically

**Parallel File Processing** (Example 3):
```yaml
activities:
  # Fan-out: Multiple parallel downloads
  - key: fetch_doc1
    worker: std
    activity_name: http_request
    parameters:
      method: GET
      url: "{{INPUT.doc1_url}}"
    outputs:
      - name: document
        type: file

  - key: fetch_doc2
    worker: std
    activity_name: http_request
    parameters:
      method: GET
      url: "{{INPUT.doc2_url}}"
    outputs:
      - name: document
        type: file

  # Parallel processing
  - key: process_doc1
    worker: std
    activity_name: http_request
    parameters:
      method: POST
      url: "{{INPUT.processing_url}}"
      files:
        input_doc: "{{FILE.fetch_doc1.document}}"
    outputs:
      - name: result
        type: file
    depends_on:
      - fetch_doc1

  - key: process_doc2
    worker: std
    activity_name: http_request
    parameters:
      method: POST
      url: "{{INPUT.processing_url}}"
      files:
        input_doc: "{{FILE.fetch_doc2.document}}"
    outputs:
      - name: result
        type: file
    depends_on:
      - fetch_doc2

  # Fan-in: Wait for all processing to complete
  - key: aggregate_results
    worker: std
    activity_name: http_request
    parameters:
      method: POST
      url: "{{INPUT.aggregator_url}}"
      files:
        doc1_result: "{{FILE.process_doc1.result}}"
        doc2_result: "{{FILE.process_doc2.result}}"
    outputs:
      - name: summary
        type: file
    depends_on:
      - process_doc1
      - process_doc2
```

See `examples/03-document-processing.yaml` for complete example demonstrating parallel execution with file management.

### External Worker File Access

External worker activities access workflow file storage through HTTP API endpoints. This enables workers in any language to download files from previous activities and upload file outputs.

#### File Reference Format

Files stored in workflow storage are referenced using a URI format:

```
{provider}://{workflow_id}/{activity_key}/{filename}
```

**Examples**:
```
postgres://019353a1-b0c1-7000-8000-000000000001/extract_content/passages.jsonl
s3://019353a1-b0c1-7000-8000-000000000001/transform_data/output.csv
```

#### How File References Reach Activities

Activities receive file references through **parameters** in the poll response. Workflow definitions use template expressions to pass file references between activities:

```yaml
activities:
  - key: extract_content
    worker: external
    activity_name: document_parser
    parameters:
      input_url: "{{INPUT.document_url}}"
    outputs:
      - name: passages_file
        type: file  # Stored in workflow storage

  - key: process_data
    worker: external
    activity_name: data_processor
    depends_on:
      - extract_content
    parameters:
      # File reference passed via template expression
      input_file: "{{FILE.extract_content.passages_file}}"
      config: "{{INPUT.processing_config}}"
```

When the worker polls via `POST /api/v1/workers/poll`, it receives:

```json
{
  "activity_id": "550e8400-e29b-41d4-a716-446655440000",
  "workflow_id": "019353a1-b0c1-7000-8000-000000000001",
  "activity_key": "process_data",
  "parameters": {
    "input_file": "postgres://019353a1-.../extract_content/passages.jsonl",
    "config": {"threshold": 0.8}
  }
}
```

#### File Download API

External workers download files using the authenticated HTTP endpoint:

```http
GET /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}
Authorization: Bearer {jwt_token}
```

**Response**:
- `Content-Type`: File's content type (e.g., `application/json`)
- `Content-Disposition`: `attachment; filename="{filename}"`
- Body: Binary file content (streamed in 8KB chunks)

**Example Worker Code** (Python):
```python
def download_file(self, file_reference: str) -> bytes:
    """Download file from workflow storage using file reference."""
    # Parse reference: postgres://workflow_id/activity_key/filename
    parts = file_reference.replace("postgres://", "").split("/")
    workflow_id, activity_key, filename = parts[0], parts[1], "/".join(parts[2:])

    response = requests.get(
        f"{self.api_url}/workflows/{workflow_id}/activities/{activity_key}/files/{filename}",
        headers={"Authorization": f"Bearer {self.access_token}"},
        stream=True
    )
    response.raise_for_status()
    return response.content
```

#### File Upload API

External workers upload files when completing activities that declare file outputs:

```http
POST /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}
Authorization: Bearer {jwt_token}
Content-Type: application/octet-stream

{binary file content}
```

**Response** (200 OK):
```json
{
  "filename": "result.jsonl",
  "size": 102400,
  "content_type": "application/x-ndjson",
  "created_at": "2025-11-27T10:30:00Z"
}
```

**Example Worker Code** (Python):
```python
def upload_file(self, workflow_id: str, activity_key: str,
                filename: str, content: bytes, content_type: str) -> dict:
    """Upload file to workflow storage."""
    response = requests.post(
        f"{self.api_url}/workflows/{workflow_id}/activities/{activity_key}/files/{filename}",
        headers={
            "Authorization": f"Bearer {self.access_token}",
            "Content-Type": content_type
        },
        data=content
    )
    response.raise_for_status()
    return response.json()
```

#### Complete External Worker Flow with Files

```mermaid
sequenceDiagram
    participant W as External Worker
    participant A as API Server
    participant S as Workflow Storage

    Note over W,A: 1) Poll for activity
    W->>A: POST /api/v1/workers/poll
    A-->>W: Activity with file reference in parameters

    Note over W,S: 2) Download input file
    W->>A: GET /workflows/{wf}/activities/{act}/files/{name}
    A->>S: Stream file from storage
    S-->>A: File chunks (8KB)
    A-->>W: File content

    Note over W: 3) Process file locally
    W->>W: Execute activity logic

    Note over W,S: 4) Upload output file
    W->>A: POST /workflows/{wf}/activities/{act}/files/{name}
    A->>S: Stream file to storage
    S-->>A: File stored
    A-->>W: File metadata

    Note over W,A: 5) Complete activity
    W->>A: POST /activities/{id}/complete
    A-->>W: Acknowledged
```

#### File Access Summary

| Operation     | Endpoint                                                                  | Use Case                       |
|---------------|---------------------------------------------------------------------------|--------------------------------|
| **Download**  | `GET /api/v1/workflows/{wf}/activities/{act}/files/{filename}`            | Get input files from prior activities |
| **Upload**    | `POST /api/v1/workflows/{wf}/activities/{act}/files/{filename}`           | Store output files             |
| **List**      | `GET /api/v1/workflows/{wf}/activities/{act}/output`                      | List files with download URLs  |
| **Metadata**  | Response from upload or list endpoints                                    | Get file size, type, timestamps |

**Key Points**:
- All file operations require JWT authentication (Bearer token)
- Files are streamed in 8KB chunks to avoid memory bloat
- Large files (multi-GB) are supported via streaming
- Both built-in and external workers use identical HTTP API endpoints
- File references are opaque URIs that workers parse to construct API calls

### Query Optimization

**Stored Procedures**: Most queries are implemented as stored procedures managed by sqlx:
- Activity queue operations
- Workflow state updates
- Event publishing
- State queries

**Connection Pooling**: Sqlx provides compile-time query validation and connection pooling:
```rust
let pool = PgPoolOptions::new()
    .min_connections(2)
    .max_connections(20)
    .connect(&database_url)
    .await?;
```

**Aggressive Vacuuming**: Completed activities are removed from queue and aggressively vacuumed to maintain performance.

---

## Execution Model

### Workflow Lifecycle

```mermaid
sequenceDiagram
    participant C as Client
    participant A as API Server
    participant E as Event Stream
    participant O as Orchestrator
    participant Q as Activity Queue
    participant W as Worker

    C->>A: 1) POST /api/v1/workflows
    A->>E: 2) Publish "Workflow Created" event
    E->>O: 3) Orchestrator consumes event
    O->>O: 4) Evaluate initial state
    O->>Q: 5) Schedule ready activities to queue

    W->>A: 6) POST /auth/token (authenticate)
    A-->>W: JWT access token
    W->>A: 7) GET /activities/poll (with Bearer token)
    A->>Q: Claim activity (FOR UPDATE SKIP LOCKED)
    Q-->>A: Activity details
    A-->>W: Activity to execute

    W->>W: 8) Execute activity
    W->>A: 9) POST /activities/{id}/complete (with Bearer token)
    A->>E: 10) Publish "Workflow Updated" event

    E->>O: 11) Orchestrator re-evaluates
    O->>Q: Schedule next activities

    Note over C,W: 12) Repeat steps 7-11 until workflow complete
```

### Activity Scheduling (Idempotent)

Activities are only scheduled when:
1. All dependencies (`depends_on` activities) have completed
2. All conditions on those relationships are satisfied
3. Activity not already queued or completed

Idempotency ensured via:
```sql
INSERT INTO activity_queue (...)
ON CONFLICT (workflow_id, activity_key) DO NOTHING;
```

### Directed Graph Structure

Workflows are defined as **Directed Graphs** where:
- **Nodes**: Activities to be executed
- **Directed edges**: Relationships between activities defined by `depends_on` and `dependency_of` declarations
- **Conditions**: Optional predicates that must be satisfied for edges to activate

The orchestrator evaluates this graph to determine when activities become ready for execution.

#### Internal Normalization

For simplicity and performance, workflows are normalized to use only `depends_on` internally:
- **User-facing YAML/JSON**: Supports both `depends_on` and `dependency_of`
- **Validation**: Checks both fields before normalization
- **Normalization**: Converts `dependency_of` relationships to `depends_on` on target activities
- **Orchestration**: Uses only the normalized `depends_on` representation

This eliminates the need for expensive reverse lookups during orchestration (O(n) instead of O(n*m)).

### Sequential Execution

Sequential execution is guaranteed because activities only enter the queue when their dependencies are satisfied. Workers cannot execute activities that aren't queued yet.

```yaml
# Example: Sequential workflow
activities:
  - key: step1
    dependency_of:
      - activity_key: step2
  - key: step2
    dependency_of:
      - activity_key: step3
  - key: step3
```

Execution timeline:
- t=0: step1 scheduled (no dependencies)
- t=1: step1 completes → step2 scheduled
- t=2: step2 completes → step3 scheduled
- t=3: step3 completes → workflow done

### Parallel Execution

Parallel execution happens naturally when multiple activities become ready simultaneously. The orchestrator evaluates dependencies and schedules all ready activities in a single batch.

#### Fan-Out and Fan-In Patterns

```yaml
# Example: Parallel workflow (fan-out and fan-in)
activities:
  - key: fetch_data
    dependency_of:
      - activity_key: analyze_security
      - activity_key: analyze_performance
      - activity_key: analyze_quality

  - key: analyze_security
    # No depends_on/dependency_of = terminal or joins elsewhere

  - key: analyze_performance
    # No depends_on/dependency_of = terminal or joins elsewhere

  - key: analyze_quality
    # No depends_on/dependency_of = terminal or joins elsewhere

  - key: aggregate_results
    depends_on:
      - activity_key: analyze_security
      - activity_key: analyze_performance
      - activity_key: analyze_quality
```

**Execution timeline**:
- t=0: fetch_data scheduled
- t=1: fetch_data completes → all 3 analyze_* scheduled simultaneously
- t=2-4: Workers execute analyze_* in parallel (any order)
- t=5: Last analysis completes → aggregate_results scheduled

**Fan-Out**: One activity (`fetch_data`) has multiple downstream dependents → multiple activities become ready simultaneously

**Fan-In**: One activity (`aggregate_results`) depends on multiple activities → waits for ALL dependencies to complete before becoming ready

#### Implementation Details

**Dependency Evaluation** (`core/src/orchestrator/dependency_evaluator.rs`):
```rust
// Returns Vec of ALL ready activities (not just one)
pub fn find_ready_activities<'a>(
    &self,
    definition: &'a WorkflowDefinition,
    state: &WorkflowState,
) -> Vec<&'a ActivityDefinition> {
    definition
        .activities
        .iter()
        .filter(|activity| {
            self.is_activity_ready(activity, state).unwrap_or(false)
        })
        .collect()  // All ready activities returned together
}
```

**Batch Scheduling** (`core/src/orchestrator/orchestrator.rs`):
```rust
// 1: Find all ready activities
let ready_activities = dependency_evaluator.find_ready_activities(definition, &state);

// 2: Build activities_to_schedule Vec with resolved parameters
let mut activities_to_schedule = Vec::new();
for activity_def in ready_activities {
    let resolved_params = template_resolver.resolve_activity_parameters(...)?;
    activities_to_schedule.push(QueueActivity { ... });
}

// 3: Schedule ALL ready activities in single database call
activity_queue.schedule(event.workflow_id, activities_to_schedule).await?;
```

**Concurrent Worker Claims** (`core/src/queue/postgres_queue.rs`):
```sql
-- FOR UPDATE SKIP LOCKED enables lock-free concurrent claims
SELECT workflow_id, activity_key, ...
FROM activity_queue
WHERE status = 'pending' OR (status = 'running' AND stale)
ORDER BY scheduled_for ASC
LIMIT $1
FOR UPDATE SKIP LOCKED;  -- Workers don't block each other
```

**Race Condition Prevention** (`core/src/orchestrator/orchestrator.rs`):
```rust
// Workflow-level advisory lock ensures only one orchestrator
// processes a workflow at a time (prevents concurrent state updates)
sqlx::query!(
    "SELECT pg_advisory_xact_lock(hashtext($1::text))",
    event.workflow_id.to_string()
)
.execute(&mut *tx)
.await?;

// Lock is transaction-scoped - released on commit
// Different workflows are handled in parallel by the orchestrator's partitions
```

**Key Design Principles**:
- **Parallel across workflows, serial within one**: the orchestrator's partitions handle different workflows concurrently and each workflow's events in commit order
- **Workflow-level locking**: Advisory locks prevent race conditions on individual workflows
- **Lock-free queue**: `FOR UPDATE SKIP LOCKED` allows concurrent worker claims
- **Batch scheduling**: All ready activities scheduled in single transaction (idempotent via UNIQUE constraint)
- **AND semantics**: Fan-in activities require ALL unconditional dependencies to be satisfied (not just some)

### How a Workflow Ends

> **Decided 2026-12-23 ([#83](https://github.com/kruxia/kruxiaflow/issues/83), [#78](https://github.com/kruxia/kruxiaflow/issues/78), [#80](https://github.com/kruxia/kruxiaflow/issues/80), [#81](https://github.com/kruxia/kruxiaflow/issues/81)).** These rules are settled. A change that contradicts one of them is not a bug fix or a feature: the rule has to be changed here first, by decision, and only then the code. A proposal that needs an exception to one of them is refused on that ground.

**The rules**

1. **A workflow fails at the moment its success can no longer be reached.** It does not run on to see what else happens.
2. **A failed workflow is done.** From that moment nothing is scheduled. Nothing runs *because* a workflow failed: there is no failure handler, no cleanup step and no step after the end. What follows a failure belongs to the caller, which reads the workflow's status or lists the workflows that failed.
3. **What success is, is the definition's to say.**
   - Without `settings.success`, a workflow has succeeded when no activity failed. So the first activity to fail for good (its retries spent, or refused before it ran) fails the workflow.
   - With `settings.success`, it has succeeded when every activity `all_of` names completed and, if `any_of` names any, at least one of them did. The failure of an activity the setting does not need is then not the workflow's failure.
4. **A step conditioned on a failure is a way to still succeed, never a reaction to the workflow's failure.** `{{ step.status == 'failed' }}` runs a fallback while success is in reach. It cannot be used to run something after the workflow has failed, because by then nothing is scheduled.
5. **A definition with a dependency that can never apply is refused.** A dependency that holds only when its prerequisite failed, where that failure always fails the workflow, is a step that can never run: without `settings.success` every such dependency, and with it one whose prerequisite the setting needs.
6. **A workflow ends `completed` only when every activity has ended.** It does not end as soon as what its success names has completed.
7. **The first terminal status stands.** A workflow that failed is not later completed or cancelled, and the other way round.

**What these rule out.** Each of these has been proposed and is not to be built without changing the rules above:

| Proposal                                                              | Why not                                                                                          |
|-----------------------------------------------------------------------|--------------------------------------------------------------------------------------------------|
| A handler or step that runs when a workflow fails (`on_failure`, #80) | Rule 2: it is work after the end, with exemptions from the budget, the sweep and the retry rules |
| A `finally` or cleanup step that runs whatever happened               | Rule 2                                                                                           |
| Carrying on after a failure and reporting `failed` at the end         | Rule 1: this was the behaviour through 0.14.0, and left a failed workflow doing work             |
| A failure branch whose job is to record or announce the failure       | Rules 4 and 5, unless the definition names that step as its success                              |
| `fail_fast` as a setting                                              | Rule 1 is not optional; `settings.success` is how a definition carries on after a failure        |
| Telling an activity it is on its last attempt (#81)                   | It exists to act on the coming failure from inside the workflow: the caller's job (rule 2)       |

**When an activity fails for good**

```mermaid
flowchart TB
    F["An activity fails for good<br/>(retries spent, or refused before it ran)"]
    S{"Is settings.success set?"}
    N{"Can what it names<br/>still complete?"}
    WF["Workflow fails now<br/>• WorkflowFailed is published<br/>• nothing more is scheduled"]
    RUN["Workflow is still running<br/>• a step conditioned on the failure runs<br/>• other dependents are skipped"]
    END{"Has every activity ended?"}
    DONE["Workflow ends completed<br/>(the failed activity stays failed)"]

    F --> S
    S -->|no| WF
    S -->|yes| N
    N -->|no| WF
    N -->|yes| RUN
    RUN --> END
    END -->|"yes, and success holds"| DONE
    END -->|no| RUN
```

**How it is carried out**

- **The check** (`success_out_of_reach`, `core/src/orchestrator/dependency_evaluator.rs`) runs before each scheduling pass of `process_workflow_event`, so nothing is scheduled in the pass that finds success lost.
  - Without `settings.success`: an activity is `failed`.
  - With it: an activity `all_of` names, or every activity `any_of` names, is `failed` or `skipped`. A skip counts before it is applied: an activity the next skip pass would skip, and whatever that decides in turn, is as good as skipped.
- **Success can be lost with nothing failed.** An activity the setting names can be on a branch that was not taken, and so skipped. The workflow fails then too, and its reason names the activities that did not complete; otherwise the reason is `One or more activities failed`, and the API reports the failed activity's error.
- **Ending.** The orchestrator publishes `WorkflowFailed` and sets the status. The pass that processes that event withdraws the queue rows no worker has claimed, closes open signal waits, discards held signals, and marks as `skipped` every activity that had not started (not scheduled, waiting for a signal, or queued and now withdrawn). A workflow failed from outside its activities, by its timeout, ends the same way, as a cancelled one does.
- **An activity a worker is already running is not interrupted.** It was scheduled while the workflow could still succeed. It finishes, its outputs and cost are recorded, and nothing follows it. A retry the queue had requeued is withdrawn (`retry_in_ended_workflow`).
- **Deployment** refuses a definition that breaks rule 5 (`core/src/workflow/success.rs`), with a message that says which dependency and why. It decides from the definition alone, and only what it can be sure of: a condition that reads nothing but the prerequisite's status, and is false for `completed` and for `skipped`. A condition that also reads an input or a result is not decided, and at run time simply never applies.
- **`settings.success` is validated at deployment:** every name is an activity of the workflow, a list that is given is not empty, and at least one of the two lists is given.

**Examples**

```yaml
# A fallback: `best` may fail without failing the workflow
name: answer_with_fallback
settings:
  success:
    all_of: [deliver]
activities:
  - key: best
    activity_name: llm_prompt
    outputs: [result]
  - key: fallback
    activity_name: llm_prompt
    outputs: [result]
    depends_on:
      - activity_key: best
        conditions: ["{{best.status == 'failed'}}"]
  - key: deliver
    worker: w
    activity_name: deliver
    depends_on:
      - activity_key: best
        conditions: ["{{best.status == 'completed'}}"]
      - activity_key: fallback
        conditions: ["{{fallback.status == 'completed'}}"]
```

- `best` fails: `fallback` runs, `deliver` delivers its answer, and the workflow ends `completed` with `best` still `failed`.
- `best` and `fallback` both fail: `deliver` can no longer complete, so the workflow fails when `fallback` does.
- The same activities with no `settings.success` are refused at deployment: the workflow would fail when `best` does, and `fallback` could never run.

### Conditional Dependencies

Dependencies can have conditions that determine whether they apply. Understanding the semantics is crucial for building correct workflows.

#### Unconditional vs Conditional Dependencies

```yaml
# Unconditional dependency - activity B requires activity A to complete
- key: activity_b
  depends_on:
    - activity_key: activity_a

# Conditional dependency - dependency only applies if condition is true
- key: activity_b
  depends_on:
    - activity_key: activity_a
      condition: "{{activity_a.result.success == true}}"
```

#### Core Semantic: Condition False = "Not Applicable"

**This is the key insight**: When a condition evaluates to `false`, it means **"this dependency does not apply"**, NOT "this activity cannot run."

| Condition Result | Meaning                                           |
|------------------|---------------------------------------------------|
| `true`           | Dependency applies and must be satisfied          |
| `false`          | Dependency **does not apply** (as if it doesn't exist) |

#### AND vs OR Semantics

**Unconditional dependencies use AND semantics** - ALL must be satisfied:

```yaml
- key: aggregate
  depends_on:
    - activity_key: task_a  # Must complete
    - activity_key: task_b  # Must complete
    - activity_key: task_c  # Must complete
# aggregate runs only when ALL three complete
```

**Conditional dependencies use OR semantics** - ANY satisfied dependency triggers execution:

```yaml
- key: finalize
  depends_on:
    - activity_key: path_a
      condition: "{{path_a.status == 'completed'}}"
    - activity_key: path_b
      condition: "{{path_b.status == 'completed'}}"
# finalize runs when ANY condition is true (either path completes)
```

#### Dependency Evaluation Truth Table

| Dependency Status | Has Condition              | Condition Value | Result                     |
|-------------------|----------------------------|-----------------|----------------------------|
| Completed         | No                         | N/A             | **Satisfied**              |
| Completed         | Yes                        | `true`          | **Satisfied**              |
| Completed         | Yes                        | `false`         | Not applicable (ignored)   |
| Skipped           | No                         | N/A             | Cascades skip to dependent |
| Skipped           | Yes, one reads its status  | `true`          | **Satisfied** (explicit)   |
| Skipped           | Yes, one reads its status  | `false`         | Not applicable (ignored)   |
| Skipped           | Yes, none reads its status | not evaluated   | Not applicable (ignored)   |
| Failed            | No                         | N/A             | Cascades skip to dependent |
| Failed            | Yes, one reads its status  | `true`          | **Satisfied** (explicit)   |
| Failed            | Yes, one reads its status  | `false`         | Not applicable (ignored)   |
| Failed            | Yes, none reads its status | not evaluated   | Not applicable (ignored)   |
| Pending/Running   | any                        | any             | Not yet evaluable (wait)   |

A conditional dependency whose prerequisite failed or was skipped applies only if one of its conditions reads that prerequisite's `status` (`{{ step.status == 'failed' }}`); otherwise its conditions are not evaluated (#78). See [Conditional Branching](conditional-branching.md#routing-on-a-failure-or-a-skip).

The `Failed` rows are reached only in a workflow with `settings.success` whose success is still in reach: otherwise the failure has failed the workflow, and no dependency is evaluated again (see [How a Workflow Ends](#how-a-workflow-ends)).

#### Converging Exclusive Paths

A common pattern is mutually exclusive branches that converge:

```yaml
activities:
  - key: check_condition
    # Returns {path: "A"} or {path: "B"}

  - key: path_a
    depends_on:
      - activity_key: check_condition
        condition: "{{check_condition.result.path == 'A'}}"

  - key: path_b
    depends_on:
      - activity_key: check_condition
        condition: "{{check_condition.result.path == 'B'}}"

  # WRONG: Unconditional deps will hang (one path is always skipped)
  - key: finalize_wrong
    depends_on:
      - activity_key: path_a
      - activity_key: path_b

  # CORRECT: Use status conditions - runs after whichever path completes
  - key: finalize_correct
    depends_on:
      - activity_key: path_a
        condition: "{{path_a.status == 'completed'}}"
      - activity_key: path_b
        condition: "{{path_b.status == 'completed'}}"
```

**Why `finalize_wrong` fails**: Unconditional dependencies require Completed status. When `path_a` runs, `path_b` is skipped. The unconditional dependency on `path_b` will never be satisfied → workflow hangs.

**Why `finalize_correct` works**:
- If `path_a` completed: first condition is `true` → dependency satisfied → `finalize` runs
- If `path_b` completed: second condition is `true` → dependency satisfied → `finalize` runs
- If both skipped: both conditions are `false` → no applicable dependencies → `finalize` is skipped

#### Status-First Pattern for Result Access

When conditions reference activity results, always check status first to avoid template errors:

```yaml
# BAD: Template error if find_data was skipped (result is undefined)
condition: "{{find_data.result.rows | length > 0}}"

# GOOD: Short-circuits - result never accessed if status != completed
condition: "{{find_data.status == 'completed' and find_data.result.rows | length > 0}}"

# SIMPLEST: Just check status if you don't need to inspect results
condition: "{{find_data.status == 'completed'}}"
```

**How it works**: MiniJinja's `and` operator short-circuits. If the left side (`status == 'completed'`) is `false`, the right side is never evaluated, so the undefined `result` is never accessed.

Use the same guard in **parameters** that reference a step which may not have run, for example `{% if fix.status == 'completed' %}{{ fix.result.message }}{% endif %}`. Every activity is in the template context with a `status`, so `{% if fix is defined %}` is always true and guards nothing.

#### When a Template Cannot Be Resolved

Templates use strict undefined: referring to a value that does not exist is an error, not an empty string. When an activity's parameters, `delay`, `scheduled_for`, or the `conditions` on its dependencies cannot be resolved as it is about to be scheduled, **that activity fails**:

- Its error starts with `TEMPLATE_ERROR:` and names the activity (or the condition) and the reason. It is not retried, because the template would fail the same way.
- It fails through a terminal `ActivityFailed` event, like a worker failure. It was never queued, so no `ActivityScheduled` is recorded for it.
- What follows is what follows any failure (see [How a Workflow Ends](#how-a-workflow-ends)): the workflow fails with it, unless `settings.success` says it can still succeed, in which case a dependent whose condition picks the failure runs and the other dependents are skipped, all the way down.
- The upstream activity whose completion triggered the scheduling is unaffected.
- Conditions are evaluated only once every forward dependency of the activity is terminal, so a condition may read any of them, whatever order they complete in.
- An LLM activity's retry resolves its parameters again for the budget check. If they no longer resolve, the queued retry is cancelled and the activity fails the same way. If a worker has already claimed the retry and its completion is processed before that failure, the activity completes with the retry's outputs instead.
- The same applies when a skip makes a condition evaluable for the first time. For example, a condition on `classify.result` cannot be resolved once `classify` has been skipped, so the activity that carries it fails rather than waiting forever. To branch on a step that may be skipped, guard the reference: `{% if classify.status == 'completed' %}…{% endif %}`, or test `classify.status` itself.

Before this was fixed (#19), the error was retried as an event-processing failure until the upstream activity's completion event was dropped as poison. That marked the upstream activity failed and left the workflow `running` indefinitely.

#### Activity Status Values

The `{{activity.status}}` variable returns one of:

| Status           | Meaning                                        |
|------------------|------------------------------------------------|
| `not_scheduled`  | Activity has not yet been scheduled            |
| `pending`        | Scheduled but not yet picked up by worker      |
| `running`        | Currently being executed by a worker           |
| `completed`      | Successfully finished                          |
| `failed`         | Finished with an error                         |
| `skipped`        | Not executed (deps not satisfied or cascaded)  |

#### Cascade Behavior

When an activity is skipped, downstream activities with unconditional dependencies are automatically skipped (cascade):

```yaml
- key: step1
  depends_on:
    - activity_key: check
      conditions: ["{{ check.result.ok == true }}"]
- key: step2
  depends_on: [step1]
- key: step3
  depends_on: [step2]

# If check completes with ok false:
# - step1: skipped (its only dependency does not apply)
# - step2: skipped (unconditional dep on skipped activity)
# - step3: skipped (unconditional dep on skipped activity)
```

This prevents workflows from hanging with activities stuck waiting for dependencies that can never be satisfied.

A failed activity cascades the same way in a workflow that carries on after it (`settings.success`). In any other workflow the failure fails the workflow, and every activity that had not started is marked `skipped` as the workflow ends (see [How a Workflow Ends](#how-a-workflow-ends)).

**A skip can also make an activity ready.** A branch on `{{ step.status == 'skipped' }}`, for example, becomes ready only once `step` is skipped:

```yaml
- key: maybe
  depends_on:
    - activity_key: first
      conditions: ["{{ first.result.value == 2 }}"]
- key: fallback
  depends_on:
    - activity_key: maybe
      conditions: ["{{ maybe.status == 'skipped' }}"]
```

When processing an event, the orchestrator therefore repeats *find ready activities → schedule them → mark skips* until a pass skips nothing. **Why** (#25): skips are applied after scheduling, and marking an activity skipped publishes no event. With a single pass, `fallback` stayed `not_scheduled` with nothing left to evaluate it, and the workflow stayed `running`. Each repeat follows at least one new skip, so the loop always ends.

### Long-Running Activities

Activities post heartbeats to prevent timeout:
```
POST /api/v1/activities/{id}/heartbeat
```

Configuration per activity:
```yaml
settings:
  timeout:
    timeout: 300
    enable_heartbeat: true
    heartbeat_interval: 30
```

### Iterative Workflows (Loops)

Kruxia Flow supports iterative workflows through back-edges in the dependency graph. When an activity depends on a later activity in the workflow, it creates a loop that executes until an exit condition is met.

```yaml
# Example: Research loop that iterates until sufficient data is gathered
activities:
  - key: perform_search
    activity_name: llm_prompt
    iteration_scoped: true    # Store results from each iteration as array
    iteration_limit: 5        # Safety bound: max 5 iterations
    parameters:
      prompt: "Research topic: {{INPUT.topic}}. Previous findings: {{perform_search.findings | json}}"
    depends_on:
      - initialize
      - activity_key: evaluate
        conditions:
          - "{{evaluate.result.content | contains(substring='CONTINUE')}}"

  - key: evaluate
    activity_name: llm_prompt
    iteration_scoped: true
    parameters:
      prompt: "Evaluate if research is sufficient. Respond CONTINUE or SUFFICIENT."
    depends_on:
      - perform_search

  - key: compile_report
    depends_on:
      - activity_key: evaluate
        conditions:
          - "{{evaluate.result.content | contains(substring='SUFFICIENT')}}"
```

**Loop Features**:

- **Back-edge detection**: Loops are detected when an activity depends on another activity that appears later in execution order. When the dependency graph has a cycle, the validator finds back-edges by a depth-first search that starts from the activities in written (list) order and visits dependents in written order; a dependency leading back to an activity on the current path is a back-edge. In a two-step loop, if only the other dependency has conditions, that one is the back-edge. Loop metadata (`is_back_edge`, `is_loop_activity`) is always recomputed at validation, never taken from the input, and `normalize` keeps `is_back_edge` on dependencies converted from `dependency_of`. **Why** (#26): the search used to start from the alphabetically first key, so renaming a step could move the back-edge, starting a loop at the wrong step or failing validation of a valid loop. Written order is what the author controls and what reads as "later" in the definition. Stored definitions keep their persisted back-edges (runs load the definition they started with); a redeploy stores a new version, since the content hash includes `is_back_edge`
- **Iteration-scoped storage**: Activities with `iteration_scoped: true` store results as arrays, with each iteration appending to the array
- **Iteration limits**: `iteration_limit` prevents infinite loops by enforcing a maximum number of iterations
- **Conditional exit**: Loop exits when the back-edge condition evaluates to false
- **Loop membership**: every activity on the cycle is a loop activity (`is_loop_activity`), not only the two ends of the back-edge, so every step of a longer loop runs each round. Membership is computed at validation and stored with the definition, and completed again from the stored back-edges whenever the orchestrator loads a definition (`WorkflowDefinition::mark_loop_members`), so definitions stored before #18 was fixed need no redeploy
- **New input only**: a completed loop activity is scheduled again only when one of its dependencies completed after it last did (a self back-edge counts as new input; a dependency that completes only once, such as a step before the loop, never triggers a round). Each completion gets a per-workflow sequence number, `completion_seq`, in the activity's materialized state for this comparison. **Why** (#18): without it, a dependency still `Completed` from an earlier round re-triggered the activity, so a loop's tail re-ran on stale input until the iteration cap
- **Steps after a loop**: an activity that depends on a loop member without being one (a loop's exit step) is not skipped while any loop member is `Pending`, `Running` or `Waiting`; once none is, the loop has ended and it is skipped as usual. The orchestrator schedules a loop's next step in the same pass that handles the previous completion, before it looks for activities to skip, so a running loop always has a member in one of those states. Each pass then repeats scheduling and skipping until nothing more is skipped, so what depends on a skipped activity (skip it too, or run it on a `status == 'skipped'` condition) is decided in the same pass. **Why** (#27): `Skipped` is terminal, so an exit step whose condition was false in the first round was skipped for good, and the workflow completed without it. Deferring the skip moves it to the loop's last pass, after which no event may come, which is why that pass must follow skips through
- **Running steps after a loop**: an activity that has never been scheduled and depends on a loop member it doesn't share a loop with (a step after a loop, or the head of a later loop) is not scheduled while any activity on a cycle with that dependency is `Pending`, `Running` or `Waiting`, or is being scheduled in the same pass (`hold_back_steps_after_running_loops`, applied by both readiness functions after the whole-rounds hold below). Once none is, the loop has ended, and the activity runs or is skipped on the loop's last round, whatever its conditions said after earlier rounds. Other loops never hold it back. It cannot hang: every blocker is in flight or being scheduled in this pass, so another event follows. **Why** (#40): a loop member is `Completed` after every round, so a step after it with no condition (or a condition already true) was ready after the first round and, since it runs once, never saw the rest of the loop; a later loop's head started its loop alongside the earlier one. The skip side already waited for the loop (#27); the run side now waits too, but only for the loop the activity depends on, because holding a run back for an unrelated loop would delay real work for as long as that loop runs
- **Whole rounds upstream**: a completed loop activity with new input still waits while any activity upstream of it in the same loop is in flight (`Pending`, `Running`, `Waiting`) or is itself ready to be scheduled. Upstream means reachable backwards through forward (non-back-edge) dependencies and not also downstream through them; same loop means on a cycle with the activity, so this hold never waits on an earlier, separate loop (a later loop's head waits for an earlier loop under **Running steps after a loop**). The dependency graph is walked (O(V + E)) only while a completed loop activity is otherwise ready to run again, not on every evaluation. **Why** (#28): with new input from *any* dependency, a join of parallel branches of different lengths ran as soon as the short branch finished, on the long branch's output from the previous round, and then again. Requiring *every* input to be new would hang the join whenever a branch's condition is false in a later round, because that branch stays `Completed` from an earlier round. Waiting only on what can still run this round tells the two apart, and cannot hang: every blocker is in flight or being scheduled, or held back by one further upstream, and upstream is a strict order
- **Entering a loop**: an activity that has never been scheduled leaves its back-edges out, both when deciding whether it is ready and when deciding whether to skip it (`deciding_dependencies`). Its other dependencies (for a loop's head, those from outside the loop) decide round 0 with the usual rules: a false condition, or an unconditional dependency on a skipped or failed activity, keeps it from running, and once those dependencies are terminal it is skipped, which cascades. An activity with nothing but back-edges has no dependency left, so its loop starts with the workflow. From round 1 on, the back-edges decide as before (`evaluate_loop_condition`). A loop activity whose way in depends on a step of another loop waits for that loop to end before it is skipped, like a step after a loop; a dependency on a step of its own loop (a tail on its head) is skipped at once. **Why** (#38): a back-edge points at a step of the loop that hasn't run yet, for a self-loop the activity itself. Counted as satisfied on round 0, it was an applicable dependency, so a loop behind a false condition ran anyway; counted as unfinished, it kept the skip pass waiting for that step, which never runs before the loop does, so a loop behind a skipped step stayed `not_scheduled` and the workflow hung. Neither outcome means anything on round 0, so the back-edge is left out until there is a round to loop back from
- **Stale completions**: a completion whose `iteration` does not match the activity's current iteration (a re-delivery from an earlier round) is ignored, since a re-scheduled loop activity is `Pending` again and passes the status-based duplicate guard

**Iteration Context Variables**:

- `{{ACTIVITY.iteration}}` - The round of this activity being scheduled (0-indexed); the same value as `{{<its key>.iteration}}`
- `{{ACTIVITY.accumulated_cost_usd}}` - Number: USD this activity has spent in earlier rounds and failed attempts (the reported and computed costs recorded for it)
- `{{ACTIVITY.remaining_budget_usd}}` - Number: the activity's own `settings.budget.limit` minus `accumulated_cost_usd`, never below 0; `null` when the activity has no budget. The workflow-level budget is not included.
- `ACTIVITY` is the activity whose templates are being resolved: its `parameters`, `delay` and `scheduled_for` when it is scheduled (and its parameters again when an LLM retry is budget-checked), and the conditions on its own `depends_on`. In a condition it is the activity the condition gates, not the one the condition names.
- `{{activity_key.iteration}}` - Rounds of `activity_key` completed so far (0 before its first completion), in parameters and conditions alike. An output named `iteration` takes precedence.

**Conditions** are one expression: `"{{ fetch.iteration < (INPUT.n | default(3)) }}"`. In a condition, `INPUT` is the workflow's submitted input, the same as in parameters.

**Why**: Conditions read `INPUT` from `state_data`, which submission leaves empty, so every `INPUT.*` in a condition was undefined, and `{{activity_key.iteration}}` was missing from the template context although the iteration is tracked. Example 08a used both, and failed on its first activity.

**Why `ACTIVITY` is set per activity**: one template context is built per event and reused for every activity scheduled from it; `TemplateContext::set_current_activity` points `ACTIVITY` at each activity in turn, before its templates are resolved. Nothing set it before (#32), so every template using `ACTIVITY.*` failed with `undefined value`. In conditions, `ACTIVITY` is the gated activity because that is the activity a condition decides to schedule, so a loop's back-edge condition reads the loop's own round and budget, as its parameters do. The costs are numbers, not strings, because a string such as `"7.50"` compares greater than every number in MiniJinja, which made `ACTIVITY.accumulated_cost_usd < 5` silently false. With no budget, `remaining_budget_usd` is `null`, not `0`, so it cannot be mistaken for an exhausted budget.

**Array Filters for Iteration Results**:

- `{{activity_key.output | last}}` - Get the most recent iteration's result
- `{{activity_key.output | length}}` - Get the number of iterations completed
- `{{activity_key.output | json}}` - Serialize all iteration results to JSON

**Loop Exit Scenarios**:
1. **Normal exit**: Back-edge condition evaluates to false
2. **Iteration limit**: Maximum iterations reached
3. **Budget exceeded**: Total cost exceeds budget limit
4. **Activity failure**: Any activity in the loop fails

### Scheduled and Delayed Activities

Activities can be scheduled for future execution using delays or absolute timestamps.

**Relative Delay** (for rate limiting):
```yaml
- key: call_api
  activity_name: http_request
  parameters:
    url: "https://api.example.com/data"
  settings:
    delay: "5s"  # Wait 5 seconds after dependencies are met
  depends_on:
    - previous_call
```

**Absolute Scheduling** (for scheduled jobs):
```yaml
- key: daily_report
  activity_name: http_request
  parameters:
    url: "{{INPUT.report_url}}"
  settings:
    scheduled_for: "{{INPUT.run_at}}"  # ISO 8601 timestamp
```

**Delay Format**: Supports human-readable durations: `"5s"`, `"30m"`, `"2h"`, `"1d"`

### Recurring Schedules

A **schedule** is a first-class resource (`/api/v1/schedules`, table
`workflow_schedules`) that submits a workflow definition on a cadence —
standard 5-field crontab (optional IANA `timezone`, default UTC) or a fixed
`interval_seconds`. A 5-field expression's day of the week is crontab's (0
and 7 are Sunday, 1 is Monday): the scheduler rewrites it to day names before
the `cron` crate parses it, because the crate numbers the days from 1 for
Sunday. A 6- or 7-field expression (leading seconds, optional year) is handed
to the crate as written and keeps the crate's numbering. The scheduler loop runs inside `serve` and the
distributed `orchestrator` service (env-gated via
`KRUXIAFLOW_SCHEDULER_ENABLED`, tick `KRUXIAFLOW_SCHEDULER_TICK_INTERVAL_MS`,
batch `KRUXIAFLOW_SCHEDULER_BATCH_LIMIT`) and submits through
`WorkflowService` in-process — recurrence carries no client credentials, so
nothing can stale mid-chain and schedule death is impossible short of engine
death.

Semantics:
- **Fire-once misfire policy**: `next_run_at` always advances to the next
  occurrence strictly in the future; scheduler downtime collapses any backlog
  into at most one catch-up run. Interval schedules keep their phase.
- **Idempotent runs**: each occurrence is submitted with
  `unique_key = schedule:<name>:<occurrence epoch>` — multiple engine
  instances (SKIP LOCKED claims) or a crash between submit and advance cannot
  duplicate a run.
- **Overlap policy**: `skip` (default) suppresses submission while the
  previous run is non-terminal; `allow` always submits.
- Re-enabling a disabled schedule recomputes `next_run_at` (a stale past-due
  time does not fire immediately).
- When the scheduler starts it recomputes `next_run_at` for every enabled
  cron schedule that is not yet due, so a time stored by a version that read
  the expression differently is not kept.

### Activity Retry (Single Authority)

The **queue is the sole retry decision-maker** for failed activities. On
`POST /activities/{id}/fail`, `PostgresQueue::fail` decides
retry-vs-terminal from its own columns (`retry_count` vs `max_retries`,
where `retry.max_attempts` means total attempts) and requeues with real
backoff: `scheduled_for = NOW() + backoff` computed from the definition's
`retry` policy (default shape when absent: exponential, base 2s, factor 2,
cap 300s). The decision is published in the `ActivityFailed` payload as
`will_retry`, and the orchestrator **follows** it — bookkeeping only on
retry; on terminal failure the activity fails in workflow state, skips
propagate, and `WorkflowFailed` publishes within one poll interval with no
restart required. Orchestrator-internal `ActivityFailed` publishers are
terminal by construction (`will_retry: false`; absent also means false):
poison events, stale-activity timeout, signal expiry, and an activity the
orchestrator does not schedule (a template error, `TEMPLATE_ERROR`; a budget
refusal, `BUDGET_EXCEEDED`; a signal wait that cannot be opened,
`SIGNAL_SUBSCRIPTION_FAILED`). A retry of
any activity whose budget is already reached, or of an LLM activity that
would exceed one on its estimate, is withdrawn via
`ActivityQueue::cancel_pending` and fails permanently, preserving budget
enforcement on the retry path.

The number of retries comes from the first of these that is given: the
activity's `settings.retry.max_attempts` (total tries, so one less in the
`max_retries` column), the workflow's `settings.max_retries`, the server's
`KRUXIAFLOW_QUEUE_DEFAULT_MAX_RETRIES` (3). The orchestrator resolves the
first two when it schedules an activity
(`WorkflowDefinition::retry_policy_for`) and queues it with the resulting
`settings.retry`, so the queue reads one place.

Event dedup is **attempt-aware**: the `workflow_events` unique index includes
the payload's `attempt`, so each attempt's `ActivityFailed` (and retry
`ActivityScheduled`) is a distinct event while replays of the same attempt
still dedupe. Event types that carry no attempt keep one-slot idempotency
(`NULLS NOT DISTINCT`). Without this, the first retryable failure would
occupy the activity's only `ActivityFailed` slot and the terminal failure
event would be silently dropped — the workflow could never fail live.

### Workflow Cancellation

`POST /api/v1/workflows/{id}/cancel` (and the MCP `cancel_workflow` tool)
ends a workflow that has not ended, with the status `cancelled`.
`WorkflowService::cancel_workflow` only publishes a `WorkflowCancelled`
event; the orchestrator is still the single writer of workflow state, and
applies the event in order with the workflow's other events.

```mermaid
sequenceDiagram
    participant C as Client
    participant A as API Server
    participant S as Event Stream
    participant O as Orchestrator
    participant Q as Activity Queue
    participant W as Worker

    C->>A: POST /api/v1/workflows/ID/cancel
    A->>S: publish WorkflowCancelled
    A-->>C: 202, outcome requested
    S->>O: WorkflowCancelled
    O->>O: status cancelled, unstarted activities skipped
    O->>Q: withdraw rows no worker has claimed
    O->>O: close signal waits, discard held signals
    W->>A: complete or fail a running activity
    A->>S: publish ActivityCompleted or ActivityFailed
    S->>O: record outputs and cost, schedule nothing
```

- **Applying it** (`apply_event_to_state`): a workflow that is not terminal
  becomes `Cancelled`, with `Workflow cancelled[: reason]` as its
  `error_message`. A request that arrives after the workflow completed or
  failed changes nothing, and a `WorkflowCompleted` or `WorkflowFailed` that
  arrives after the cancellation does not replace it: the first terminal
  status stands. The API reads the status only to answer the caller (404,
  409 for a workflow that has ended, 200 for one already cancelled); the
  event has one dedup slot per workflow, so repeated requests publish once.
- **Terminal handling**: `cancelled` is terminal (`WorkflowStatus::is_terminal`),
  so every later pass skips scheduling. The pass that processes
  `WorkflowCancelled` withdraws the queue rows no worker has claimed
  (`cancel_workflow_pending`, as for a workflow failed from outside), discards
  held signals and closes open signal waits. It then marks as `Skipped` every
  activity that had not started: `NotScheduled`, `Waiting`, and `Pending`
  ones whose queue row is not `running`.
- **Running activities are not interrupted.** There is no hot cancellation:
  the worker is not told, and its heartbeats are accepted. The activity stays
  `Pending` in state, so its `ActivityCompleted` or `ActivityFailed` passes
  the duplicate guard and its outputs and cost are recorded; the terminal
  check then stops the pass before anything is scheduled.
- **No new attempt runs for an ended workflow.** The queue decides retries
  before the orchestrator sees a failure and does not know the workflow has
  ended, so a retryable failure is requeued; the orchestrator withdraws that
  row (`retry_in_ended_workflow`) and the failure is terminal. If a worker
  claimed the retry first, that attempt is in flight like any other and is
  left to report. A running activity that never reports is failed, not
  reset, when its timeout passes: `reclaim_stale_activities` does not requeue
  an activity whose workflow is completed, failed or cancelled. Both hold for
  a workflow failed from outside (its timeout) as well.
- **`unique_key`** is released by a cancelled workflow as by a failed one
  (the partial unique index excludes both).

**Why**: a workflow could only end by completing, failing or timing out. A
wait with no timeout (#70) made that pressing: a workflow waiting for a
decision nobody would make stayed `running` for good. `cancelled` is a status
of its own, not `failed`, so that a deliberate stop reads as one in lists,
filters and dashboards. Running activities are left alone because stopping
one safely needs the worker's cooperation, and an activity cut off part-way
may have spent money or changed something that its report would have
recorded.

### Workflow State Management

**Materialized State Approach**: Current workflow state is stored in `workflows.state_data` JSONB column for O(1) access:

```rust
async fn get_workflow_state(pool: &PgPool, workflow_id: Uuid) -> Result<WorkflowState> {
    let row = sqlx::query!(
        "SELECT state_data FROM workflows WHERE id = $1",
        workflow_id
    )
    .fetch_one(pool)
    .await?;

    // Deserialize JSONB to WorkflowState struct
    serde_json::from_value(row.state_data)
        .map_err(|e| Error::StateDeserialization(e.to_string()))
}
```

**Orchestrator State Update Flow**:
```rust
// 1. Load current state (O(1))
let mut state = get_workflow_state(&pool, workflow_id).await?;

// 2. Apply new event incrementally
apply_event_to_state(&mut state, &event)?;

// 3. Save updated state
let state_json = serde_json::to_value(&state)?;
sqlx::query!(
    "UPDATE workflows SET state_data = $1, updated_at = NOW() WHERE id = $2",
    state_json,
    workflow_id
)
.execute(&pool)
.await?;
```

**Event Reconstruction (Verification Only)**:

For verification and debugging, state can be reconstructed from complete event history:

```rust
async fn reconstruct_state_from_events(
    pool: &PgPool,
    workflow_id: Uuid
) -> Result<WorkflowState> {
    // Load ALL events (expensive - only for verification)
    let events = sqlx::query_as!(
        WorkflowEvent,
        "SELECT * FROM workflow_events WHERE workflow_id = $1 ORDER BY id ASC",
        workflow_id
    )
    .fetch_all(pool)
    .await?;

    // Apply all events to reconstruct state
    let mut state = WorkflowState::new(workflow_id);
    for event in &events {
        apply_event_to_state(&mut state, event)?;
    }

    Ok(state)
}
```

**Why Materialized State**:
- ✅ **O(1) performance** - Constant time regardless of workflow length (meets <1ms target)
- ✅ **Events preserved** - Complete audit trail in `workflow_events` table
- ✅ **Verification possible** - Can reconstruct from events to verify correctness
- ❌ **NOT event sourcing** - Reconstruction from all events would be O(n) and violate performance targets for large workflows

---

## Service Interfaces

### Design Pattern: Wrapped Infrastructure

All connections with external systems are wrapped in service interfaces. This allows supporting different infrastructure services by implementing the interface and configuring which implementation to use.

### Authentication Service Interface

```rust
#[async_trait]
pub trait AuthenticationService: Send + Sync {
    // Token issuance (for public auth endpoints)
    async fn authenticate_client(&self, client_id: &str, client_secret: &str) -> Result<TokenResponse>;
    async fn authenticate_password(&self, username: &str, password: &str) -> Result<TokenResponse>;
    async fn refresh_token(&self, refresh_token: &str) -> Result<TokenResponse>;

    // Token validation (for protected endpoints)
    async fn validate_token(&self, token: &str) -> Result<Claims>;
    async fn get_signing_keys(&self) -> Result<Vec<JwtKey>>;
}

pub struct Auth0Service { /* ... */ }
pub struct OktaService { /* ... */ }  
pub struct PostgresAuthService { /* ... */ }

pub struct TokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
    pub refresh_token: Option<String>,
}
```

**Implementation Notes**:
- **Auth0/Okta**: Proxy to external identity provider's token endpoints (Post-MVP)
- **Custom (MVP)**: Direct JWT signing using configured private key, PostgreSQL for user storage
- Built-in workers can use same authentication flow or bypass (direct internal access)

**API Keys**: a credential for a client that sends one fixed `Authorization` header and
cannot renew a token (an MCP client's configuration, a script). A key is `kfk_` followed
by 256 random bits in hex, sent as the Bearer value. `validate_token` tells a key from an
access token by that prefix and looks the key up by its SHA-256 in `oauth_api_keys`, so
every surface that authenticates a request (HTTP middleware, WebSocket handlers, MCP
server) accepts keys with no code of its own. The lookup runs on every request: a
revocation holds from the next request on every server, at the cost of one indexed query
that an access token (verified by signature alone) does not need. Only the hash is
stored. A request made with a key has the subject `api-key:<name>`, which is neither a
client's nor a user's id, so a key cannot do what is reserved to clients (creating
users). Keys are created, listed and revoked by `kruxiaflow api-key`, which writes to
the database directly, as `seed-client` and `seed-user` do.

**Insecure Dev Mode** (`KRUXIAFLOW_INSECURE_DEV` / `--insecure-dev`): a local-development
escape hatch that removes the token requirement. All enforcement points (HTTP auth
middleware and the WebSocket handlers) funnel through a single
`authenticate_optional_token` seam: a presented Bearer token is always validated
normally; an absent credential yields a synthetic dev principal (`sub: insecure-dev`)
only when the flag is on, and a 401 otherwise. Guard rails: startup refuses non-loopback
bind addresses unless `KRUXIAFLOW_INSECURE_DEV_ALLOW_NONLOOPBACK` is also set (container
deployments must publish ports bound to `127.0.0.1` on the host), a prominent startup
warning is logged, and the flag is surfaced in `GET /health` and `GET /api/v1/info`
(`insecure_dev: true`). Production behavior with the flag absent is unchanged.

Configuration:
```bash
# MVP: Custom auth provider (PostgreSQL backend)
KRUXIAFLOW_OAUTH_PROVIDER=custom
KRUXIAFLOW_OAUTH_JWT_SECRET=your-secret-key-here
KRUXIAFLOW_OAUTH_JWT_ISSUER=kruxiaflow
KRUXIAFLOW_OAUTH_JWT_AUDIENCE=kruxiaflow-api
KRUXIAFLOW_OAUTH_TOKEN_TTL=3600  # 1 hour

# Post-MVP: External identity providers
KRUXIAFLOW_OAUTH_PROVIDER=auth0
KRUXIAFLOW_OAUTH_DOMAIN=example.auth0.com
KRUXIAFLOW_OAUTH_CLIENT_ID=worker_app
KRUXIAFLOW_OAUTH_CLIENT_SECRET=secret_xyz
```

#### Postgres OAuth Provider Implementation (MVP)

For MVP, Kruxia Flow includes a built-in Postgres OAuth Provider that uses PostgreSQL as the backend, eliminating external identity provider dependencies.

**Database Schema**:

```sql
-- Users table (for password grant flow and user management)
CREATE TABLE oauth_users (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    username TEXT UNIQUE NOT NULL,
    email TEXT UNIQUE NOT NULL,
    password_hash TEXT NOT NULL,  -- bcrypt hash
    is_active BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_auth_users_username ON oauth_users(username);
CREATE INDEX idx_auth_users_email ON oauth_users(email);

-- Service accounts/clients (for client_credentials flow)
CREATE TABLE oauth_clients (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    client_id TEXT UNIQUE NOT NULL,
    client_secret_hash TEXT NOT NULL,  -- bcrypt hash
    name TEXT NOT NULL,
    description TEXT,
    scopes TEXT[] NOT NULL DEFAULT '{}',
    is_active BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_auth_clients_client_id ON oauth_clients(client_id);

-- Refresh tokens (for token refresh)
CREATE TABLE oauth_refresh_tokens (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    token_hash TEXT UNIQUE NOT NULL,
    user_id UUID REFERENCES oauth_users(id) ON DELETE CASCADE,
    client_id UUID REFERENCES oauth_clients(id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    revoked_at TIMESTAMPTZ
);

CREATE INDEX idx_auth_refresh_tokens_user ON oauth_refresh_tokens(user_id);
CREATE INDEX idx_auth_refresh_tokens_expires ON oauth_refresh_tokens(expires_at);
```

**PostgresAuthService Implementation**:

```rust
pub struct PostgresAuthService {
    pool: PgPool,
    jwt_secret: String,
    jwt_issuer: String,
    jwt_audience: String,
    token_ttl: u64,
}

impl PostgresAuthService {
    pub fn new(pool: PgPool, config: AuthConfig) -> Self {
        Self {
            pool,
            jwt_secret: config.jwt_secret,
            jwt_issuer: config.jwt_issuer,
            jwt_audience: config.jwt_audience,
            token_ttl: config.token_ttl,
        }
    }

    fn sign_jwt(&self, claims: Claims) -> Result<String> {
        use jsonwebtoken::{encode, Header, EncodingKey, Algorithm};

        let header = Header::new(Algorithm::HS256);
        let key = EncodingKey::from_secret(self.jwt_secret.as_bytes());

        encode(&header, &claims, &key)
            .map_err(|e| Error::JwtSigning(e.to_string()))
    }

    fn verify_jwt(&self, token: &str) -> Result<Claims> {
        use jsonwebtoken::{decode, DecodingKey, Validation, Algorithm};

        let key = DecodingKey::from_secret(self.jwt_secret.as_bytes());
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[&self.jwt_issuer]);
        validation.set_audience(&[&self.jwt_audience]);

        decode::<Claims>(token, &key, &validation)
            .map(|data| data.claims)
            .map_err(|e| Error::JwtValidation(e.to_string()))
    }
}

#[async_trait]
impl AuthenticationService for PostgresAuthService {
    async fn authenticate_client(
        &self,
        client_id: &str,
        client_secret: &str,
    ) -> Result<TokenResponse> {
        // Lookup client in database
        let client = sqlx::query_as!(
            OAuthClient,
            "SELECT * FROM oauth_clients WHERE client_id = $1 AND is_active = true",
            client_id
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::InvalidCredentials)?;

        // Verify client secret (bcrypt)
        use bcrypt::verify;
        if !verify(client_secret, &client.client_secret_hash)? {
            return Err(Error::InvalidCredentials);
        }

        // Generate JWT
        let now = Utc::now();
        let claims = Claims {
            sub: client.id.to_string(),
            iss: self.jwt_issuer.clone(),
            aud: self.jwt_audience.clone(),
            exp: (now + Duration::seconds(self.token_ttl as i64)).timestamp(),
            iat: now.timestamp(),
            client_id: Some(client.client_id.clone()),
            scopes: client.scopes.clone(),
            ..Default::default()
        };

        let access_token = self.sign_jwt(claims)?;

        Ok(TokenResponse {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: self.token_ttl,
            refresh_token: None,  // Client credentials don't get refresh tokens
        })
    }

    async fn authenticate_password(
        &self,
        username: &str,
        password: &str,
    ) -> Result<TokenResponse> {
        // Lookup user in database
        let user = sqlx::query_as!(
            OAuthUser,
            "SELECT * FROM oauth_users WHERE username = $1 AND is_active = true",
            username
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::InvalidCredentials)?;

        // Verify password (bcrypt)
        use bcrypt::verify;
        if !verify(password, &user.password_hash)? {
            return Err(Error::InvalidCredentials);
        }

        // Generate JWT
        let now = Utc::now();
        let claims = Claims {
            sub: user.id.to_string(),
            iss: self.jwt_issuer.clone(),
            aud: self.jwt_audience.clone(),
            exp: (now + Duration::seconds(self.token_ttl as i64)).timestamp(),
            iat: now.timestamp(),
            username: Some(user.username.clone()),
            email: Some(user.email.clone()),
            ..Default::default()
        };

        let access_token = self.sign_jwt(claims)?;

        // Generate refresh token
        let refresh_token = generate_secure_token();
        let refresh_token_hash = bcrypt::hash(&refresh_token, bcrypt::DEFAULT_COST)?;

        sqlx::query!(
            "INSERT INTO oauth_refresh_tokens (token_hash, user_id, expires_at)
             VALUES ($1, $2, $3)",
            refresh_token_hash,
            user.id,
            Utc::now() + Duration::days(30)
        )
        .execute(&self.pool)
        .await?;

        Ok(TokenResponse {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: self.token_ttl,
            refresh_token: Some(refresh_token),
        })
    }

    async fn refresh_token(&self, refresh_token: &str) -> Result<TokenResponse> {
        let refresh_token_hash = bcrypt::hash(refresh_token, bcrypt::DEFAULT_COST)?;

        // Lookup and validate refresh token
        let token_record = sqlx::query!(
            "SELECT user_id, expires_at, revoked_at
             FROM oauth_refresh_tokens
             WHERE token_hash = $1",
            refresh_token_hash
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::InvalidRefreshToken)?;

        // Check if expired or revoked
        if token_record.revoked_at.is_some() {
            return Err(Error::RevokedToken);
        }
        if token_record.expires_at < Utc::now() {
            return Err(Error::ExpiredToken);
        }

        // Get user
        let user = sqlx::query_as!(
            OAuthUser,
            "SELECT * FROM oauth_users WHERE id = $1 AND is_active = true",
            token_record.user_id
        )
        .fetch_one(&self.pool)
        .await?;

        // Generate new access token
        let now = Utc::now();
        let claims = Claims {
            sub: user.id.to_string(),
            iss: self.jwt_issuer.clone(),
            aud: self.jwt_audience.clone(),
            exp: (now + Duration::seconds(self.token_ttl as i64)).timestamp(),
            iat: now.timestamp(),
            username: Some(user.username.clone()),
            email: Some(user.email.clone()),
            ..Default::default()
        };

        let access_token = self.sign_jwt(claims)?;

        Ok(TokenResponse {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: self.token_ttl,
            refresh_token: Some(refresh_token.to_string()),  // Return same refresh token
        })
    }

    async fn validate_token(&self, token: &str) -> Result<Claims> {
        self.verify_jwt(token)
    }

    async fn get_signing_keys(&self) -> Result<Vec<JwtKey>> {
        // For HS256, we don't expose the secret
        // This would be used for RS256 with public keys
        Ok(vec![])
    }
}
```

**Initial Setup / Bootstrap**:

```rust
// CLI command: kruxiaflow admin create-client
pub async fn create_client(pool: &PgPool, name: &str) -> Result<(String, String)> {
    use bcrypt::hash;
    use uuid::Uuid;

    let client_id = format!("client_{}", Uuid::now_v7());
    let client_secret = generate_secure_token();
    let client_secret_hash = hash(&client_secret, bcrypt::DEFAULT_COST)?;

    sqlx::query!(
        "INSERT INTO oauth_clients (client_id, client_secret_hash, name, scopes)
         VALUES ($1, $2, $3, $4)",
        client_id,
        client_secret_hash,
        name,
        &["workflow:read", "workflow:write", "activity:execute"] as &[&str]
    )
    .execute(pool)
    .await?;

    println!("Client created successfully!");
    println!("Client ID: {}", client_id);
    println!("Client Secret: {}", client_secret);
    println!("⚠️  Save these credentials - the secret cannot be retrieved again!");

    Ok((client_id, client_secret))
}

// CLI command: kruxiaflow admin create-user
pub async fn create_user(
    pool: &PgPool,
    username: &str,
    email: &str,
    password: &str,
) -> Result<Uuid> {
    use bcrypt::hash;

    let password_hash = hash(password, bcrypt::DEFAULT_COST)?;

    let user = sqlx::query_as!(
        OAuthUser,
        "INSERT INTO oauth_users (username, email, password_hash)
         VALUES ($1, $2, $3)
         RETURNING *",
        username,
        email,
        password_hash
    )
    .fetch_one(pool)
    .await?;

    println!("User created successfully!");
    println!("User ID: {}", user.id);
    println!("Username: {}", user.username);

    Ok(user.id)
}
```

**CLI Commands for Management**:

```bash
# Create initial admin client for built-in worker
kruxiaflow admin create-client "Built-in Worker"
# Output: client_abc123 / secret_xyz789

# Create user account for testing/admin
kruxiaflow admin create-user --username admin --email admin@example.com
# Prompts for password

# List clients
kruxiaflow admin list-clients

# Revoke client
kruxiaflow admin revoke-client client_abc123

# Reset user password
kruxiaflow admin reset-password --username admin
```

**JWT Claims Structure**:

```rust
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,           // Subject (user_id or client_id)
    pub iss: String,           // Issuer (kruxiaflow)
    pub aud: String,           // Audience (kruxiaflow-api)
    pub exp: i64,              // Expiration time
    pub iat: i64,              // Issued at
    pub client_id: Option<String>,  // For client_credentials flow
    pub username: Option<String>,   // For password flow
    pub email: Option<String>,      // For password flow
    pub scopes: Vec<String>,        // Permissions
}
```

**Benefits of Postgres OAuth Provider (MVP)**:

- ✅ **True single-server deployment**: No external identity provider dependency
- ✅ **PostgreSQL only**: All data in one database
- ✅ **Simple setup**: CLI commands to create clients and users
- ✅ **Standard OAuth 2.0 flows**: client_credentials and password grant
- ✅ **Secure**: bcrypt for password hashing, JWT for tokens
- ✅ **No network latency**: Local validation, no external API calls
- ✅ **Edge-ready**: Works in air-gapped environments

**Migration Path to External IdP (Post-MVP)**:

When scaling to enterprise, can switch to Auth0/Okta:
```bash
# Switch from custom to Auth0
KRUXIAFLOW_OAUTH_PROVIDER=auth0
KRUXIAFLOW_OAUTH_DOMAIN=company.auth0.com
```

The same AuthenticationService interface ensures no code changes required in core services.

### Activity Queue Interface

```rust
#[async_trait]
pub trait ActivityQueue: Send + Sync {
    async fn schedule(&self, workflow_id: Uuid, activities: Vec<Activity>) -> Result<()>;
    async fn claim_next(&self, worker: &str, name: &str) -> Result<Option<QueuedActivity>>;
    async fn complete(&self, activity_id: Uuid, result: ActivityResult) -> Result<()>;
    // A worker's report: the queue change and its event in one transaction
    async fn complete_with_event(&self, activity_id: Uuid, result: ActivityResult, event: NewWorkflowEvent) -> Result<()>;
    async fn fail_with_event(&self, activity_id: Uuid, retryable: bool, result: ActivityResult, event: FailureEvent) -> Result<bool>;
    async fn heartbeat(&self, activity_id: Uuid) -> Result<()>;
}

pub struct PostgresQueue { /* ... */ }         // MVP: PostgreSQL-based queue
pub struct SqsQueue { /* ... */ }              // Post-MVP: AWS SQS
pub struct RabbitMqQueue { /* ... */ }         // Post-MVP: RabbitMQ
pub struct RedisQueue { /* ... */ }            // Post-MVP: Redis-based queue
```

**MVP Implementation: PostgreSQL Queue**

```rust
pub struct PostgresQueue {
    pool: PgPool,
}

#[async_trait]
impl ActivityQueue for PostgresQueue {
    async fn schedule(&self, workflow_id: Uuid, activities: Vec<Activity>) -> Result<()> {
        // Idempotent insert - prevents duplicate scheduling
        for activity in activities {
            sqlx::query!(
                "INSERT INTO activity_queue
                 (workflow_id, activity_key, worker, name, parameters, settings, scheduled_for)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (workflow_id, activity_key) DO NOTHING",
                workflow_id,
                activity.key,
                activity.worker,
                activity.name,
                activity.parameters,
                activity.settings,
                activity.scheduled_for.unwrap_or_else(|| Utc::now())
            )
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    async fn claim_next(&self, worker: &str, name: &str) -> Result<Option<QueuedActivity>> {
        // FOR UPDATE SKIP LOCKED ensures safe concurrent claiming
        let activity = sqlx::query_as!(
            QueuedActivity,
            "UPDATE activity_queue
             SET status = 'running',
                 claimed_at = NOW(),
                 claimed_by = $3
             WHERE id = (
                 SELECT id FROM activity_queue
                 WHERE status = 'pending'
                   AND scheduled_for <= NOW()
                   AND worker = $1
                   AND name = $2
                 ORDER BY scheduled_for ASC
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED
             )
             RETURNING *",
            worker,
            name,
            Uuid::now_v7()  // Worker instance ID
        )
        .fetch_optional(&self.pool)
        .await?;

        Ok(activity)
    }

    async fn complete(&self, activity_id: Uuid, result: ActivityResult) -> Result<()> {
        // Remove from queue and publish completion event
        sqlx::query!(
            "DELETE FROM activity_queue WHERE id = $1",
            activity_id
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn heartbeat(&self, activity_id: Uuid) -> Result<()> {
        sqlx::query!(
            "UPDATE activity_queue
             SET last_heartbeat = NOW()
             WHERE id = $1",
            activity_id
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }
}
```

**Post-MVP: Cloud-Hosted Task Queues**

For high-scale deployments, can swap to managed queue services:

```rust
// AWS SQS implementation
pub struct SqsQueue {
    client: aws_sdk_sqs::Client,
    queue_url: String,
    pool: PgPool,  // Still track state in PostgreSQL
}

// RabbitMQ implementation
pub struct RabbitMqQueue {
    connection: lapin::Connection,
    channel: lapin::Channel,
    pool: PgPool,  // Still track state in PostgreSQL
}
```

**Queue Backend Comparison**:

| Provider | MVP | Scalability | Latency | Operations |
|----------|-----|-------------|---------|------------|
| **PostgreSQL** | ✅ Yes | ~10,000 activities/sec | <5ms | Single database, simple |
| **AWS SQS** | ❌ Post-MVP | Unlimited | ~10-50ms | Managed, pay-per-use |
| **RabbitMQ** | ❌ Post-MVP | ~50,000 activities/sec | <1ms | Self-hosted, high throughput |
| **Redis** | ❌ Post-MVP | ~100,000 activities/sec | <1ms | In-memory, requires persistence setup |

**Why PostgreSQL Queue for MVP**:

✅ **Single database** - No additional infrastructure
✅ **Transactional** - ACID guarantees with workflow state
✅ **FOR UPDATE SKIP LOCKED** - Safe concurrent claiming
✅ **Simple operations** - Standard SQL queries
✅ **Sufficient throughput** - >10,000 activities/sec
✅ **Cost-effective** - No additional service costs

**When to Consider Cloud Queues (Post-MVP)**:

- Need >50,000 activities/sec throughput
- Want managed service with auto-scaling
- Multi-region distribution requirements
- Separate queue scaling from database scaling

Configuration example:
```bash
# MVP (default)
KRUXIAFLOW_QUEUE_PROVIDER=postgresql

# Post-MVP: AWS SQS
KRUXIAFLOW_QUEUE_PROVIDER=sqs
KRUXIAFLOW_QUEUE_SQS_URL=https://sqs.us-east-1.amazonaws.com/123456/kruxiaflow-activities
KRUXIAFLOW_QUEUE_SQS_REGION=us-east-1
```

**A worker's report and its event commit together**

A worker's completion or failure changes the activity's queue row and writes the event the orchestrator acts on (`ActivityCompleted` or `ActivityFailed`). `PostgresQueue::complete_with_event` does both in one statement: the update, then the event insert from the row it returned, in a single round trip. `fail_with_event` does both in one transaction, since it first reads the row `FOR UPDATE` to decide on a retry, and writes the event with `events::insert_event`, the same insert `PostgresEventSource::publish` makes. If the engine stops partway, neither is recorded: the row is still the worker's running claim, so the claim timeout runs the activity again, and a retried report succeeds. A row already completed by the same worker is a success, and its event is written again, which the event dedup drops if it exists. Once the statement or transaction commits, the queue announces the event (and a retry's requeued row), as `publish` would: `insert_event` itself announces nothing. As two separate writes, a stop between them left the row completed with no event, so the activity never ran again and its workflow never moved on (#55).

**Why:** the MVP keeps the queue and the event store in one PostgreSQL database, so one transaction is exact and costs no new moving parts. It ties `PostgresQueue` to the PostgreSQL event store: a queue or an event store outside PostgreSQL (post-MVP SQS or Kafka) would write the event to an outbox table in the queue's transaction and relay it from there, instead of calling `insert_event`.

**A timeout's failure and its event commit together**

The orchestrator's stale sweep calls `ActivityQueue::reclaim_stale_activities`, which finds running activities past their timeout. One with a try left is reset to `pending`, with no event: the next attempt's report is what the workflow hears. One with no try left, or whose workflow has ended, is marked `failed`, and `PostgresQueue` writes its terminal `ActivityFailed` event (`StaleActivityInfo::timed_out_event`, `error_code` `ACTIVITY_TIMEOUT`) with `events::insert_event` in the same transaction, and announces it once the transaction commits. The sweep itself publishes nothing. If the engine stops partway, or the event cannot be written, neither is recorded: the row is still `running` and past its timeout, so the next sweep reclaims it again. As two separate writes, a stop between them left the row `failed` with no event; the sweep reads only `running` rows, so nothing found it again and its workflow stayed `running` for good (#85).

**Why:** the same as for a worker's report. The sweep is the last thing that looks at such a row, so a failure it records without the event is lost for good; the transaction makes that impossible instead of adding a second sweep to repair it. One transaction covers the whole batch (up to 100 rows), so an event that cannot be written holds back the batch until the next sweep (`KRUXIAFLOW_ORCHESTRATOR_TIMEOUT_CHECK_INTERVAL_SECS`, 30 by default).

**Worker wake: claiming without a short poll timer**

Workers claim activities only through `claim_next` (`POST /api/v1/workers/poll`). What changes with the wake is when they ask. An activity becomes claimable in one of two ways, and each is handled differently:

| An activity becomes claimable when...                        | The worker learns of it by...                                                        |
|--------------------------------------------------------------|--------------------------------------------------------------------------------------|
| A transaction that wrote it as pending, due now, commits     | A wake: announcer → `NOTIFY activity_queue` → API listener → SSE stream → worker polls |
| The clock reaches its `scheduled_for` (delay, retry backoff) | The `next_due_ms` in the answer to its last empty poll                                 |
| A running activity passes its timeout                        | Its idle timer (5 s), or the orchestrator's 30 s stale sweep (which then wakes it)     |

- **Announcer.** `PostgresQueue` announces each activity it writes as `pending`, after the write commits: a new row (`schedule`), a retry (`fail`, `fail_with_event`), or a reclaimed stale row (`reclaim_stale_activities`). Claims and heartbeats announce nothing, and completions only their events. The announcement wakes the process's own subscribers of that worker type in memory, and reaches other processes as a notification on the channel `activity_queue` with the worker type as payload (see **NOTIFY as a wake, never as data**, below). The payload is a routing hint only.
- **Fan-out.** The API process's one `LISTEN` connection carries this channel alongside `workflow_events`, with one wake counter per worker type. A reconnect or listener error wakes every subscriber. There is no transaction-id gate here: a row is claimable by any statement that starts after its commit.
- **Stream.** `GET /api/v1/workers/wake?worker=<type>` sends a `wake` event on connection and on each notification, with a keepalive comment every 15 s. Events carry no data. The endpoint answers 503 when the process has no listener (`KRUXIAFLOW_EVENT_WAKE=poll`, or `LISTEN` failed).
- **Worker loop.** After an empty poll the worker waits for a wake, for `next_due_ms`, or for its timer, whichever is first. The timer is `wake_poll_interval` (5 s) only while the stream is connected; otherwise it is the ordinary `poll_interval` (100 ms), so a worker that cannot get a stream behaves as it always did. A wake that arrives while a poll is in flight ends the next wait at once.
- **SSE, not a held poll.** The worker never cancels a poll in flight, because the server may already have assigned work that would then be stranded until its timeout. A long-held poll would make shutdown wait out the hold; with a separate stream the claim stays a short request.
- **Herd.** A notification wakes every idle worker of that type, and all but the winners poll for nothing (`SKIP LOCKED` keeps that safe). That is one wasted request per idle worker per activity, against ten per second per idle worker on the timer.

### Event Source Interface (Publish/Subscribe)

```rust
#[async_trait]
pub trait EventSource: Send + Sync {
    async fn publish(&self, event: NewWorkflowEvent) -> Result<()>;
    /// Events past the consumer's durable cursor, in cursor order
    async fn poll(&self, consumer_id: &str) -> Result<Vec<WorkflowEvent>>;
    /// Store the consumer's cursor after processing (forward-only)
    async fn update_position(&self, consumer_id: &str, cursor: EventCursor) -> Result<()>;
    /// WebSocket reconnection replay from an event id
    async fn get_events_from_id(&self, from_event_id: Uuid, workflow_ids: Option<&[Uuid]>, limit: i64)
        -> Result<Vec<WorkflowEvent>>;
    /// Optional wake-up signal; consumers must be correct without it
    fn wake(&self) -> Option<WakeReceiver> { None }
}

pub struct PostgresEventSource { /* ... */ }               // MVP: commit-safe cursor + NOTIFY wake
pub struct PostgresLogicalReplicationSource { /* ... */ }  // Post-MVP: Logical replication
pub struct KafkaEventSource { /* ... */ }                  // Post-MVP: Kafka, Redpanda, WarpStream
pub struct NatsEventSource { /* ... */ }                   // Post-MVP: NATS JetStream
```

**MVP Implementation: Delivery: commit-order cursor with a NOTIFY wake**

Events live in `workflow_events`. Besides its UUIDv7 `id`, each row carries
two database-assigned columns that define the read order:

| Column     | Type                                    | Purpose                                                |
|------------|-----------------------------------------|--------------------------------------------------------|
| `tx`       | `xid8` (default `pg_current_xact_id()`) | The inserting transaction (instance-wide, never wraps) |
| `position` | `bigint GENERATED ALWAYS AS IDENTITY`   | Insert order within the table                          |

Each consumer stores a durable cursor `(last_tx, last_position)` in
`workflow_event_consumers` and polls:

```sql
SELECT ... FROM workflow_events
WHERE (tx, position) > (<consumer last_tx>, <consumer last_position>)
  AND tx < pg_snapshot_xmin(pg_current_snapshot())
ORDER BY tx, position
LIMIT 1000
```

`pg_snapshot_xmin` is the oldest transaction still in progress anywhere on
the instance. Every transaction below it has committed (its rows are visible
to the poll) or aborted (its rows never will be), so the set of rows the
predicate admits never grows behind the cursor: a row that becomes visible
later belongs to a transaction at or above that xmin and sorts after every
row returned so far. A consumer can store the cursor of the last event it
processed with nothing left behind it, with no grace window and no clock.

Why not `id` (or `position`) alone: ids and positions are assigned when the
INSERT executes, but rows become visible in commit order. A reader of
`id > cursor` can read event 101, advance past it, and never see event 100
whose transaction commits a moment later (observed in 0.8.1 at 100-way
concurrency). A position-only cursor with the `tx < xmin` filter still has a
hole, because a transaction can take its xid before another one and insert its
event after it (a lower `tx` with a higher `position`); ordering by
`(tx, position)` closes it.

**Trade-off: head-of-line blocking.** Transaction ids are instance-wide, so one
long-running *writing* transaction in any database on the instance holds xmin
down and delays every consumer until it ends (read-only transactions take no
xid and block nothing). Kruxia Flow's own transactions are short. While
committed events are waiting behind the horizon, at most once a minute, the
event source looks for a writing transaction open longer than 30s and logs it
at `warn` with its `pid`, so an operator can tell a stall from idleness.
Sharing the Postgres instance with other write-heavy applications couples
their long transactions to event latency; the consumer loop below bounds what
that costs once the transaction ends.

**Trade-off: cursors belong to the cluster.** `tx` values and consumer cursors
are stored as data, but the transaction-id counter belongs to the PostgreSQL
cluster. `pg_upgrade`, streaming-replica promotion and physical point-in-time
recovery carry the counter along. A `pg_dump`/restore or a logical-replication
migration (including the blue/green upgrades of some managed services) does
not: restored events sit above the new cluster's xmin and are held back, and
new events sort behind every restored cursor. Both would be silent, so:

- `serve`, `api` and `orchestrator` check at startup that no stored `tx` or
  cursor is at or above the cluster's next transaction id (a committed row
  never is, so the check has no false positives) and refuse to start
  otherwise. For a database swapped under a running process without a
  restart, the process repeats the check once a minute while idle and logs at
  `error`, and `/health/ready` reports the event source unhealthy (503).
- `kruxiaflow rebase-events` (all processes stopped) renumbers the stored
  events to `tx = 0`, `position` = rank in the stream, and maps each cursor to
  its rank. Events published after the restore are placed last, so they are
  delivered; a restored event whose old `tx` is below the new counter cannot
  be told apart from those and may be delivered again (handlers are
  idempotent).

`tx = 0` is below every transaction id a cluster assigns, so rows that carry
it (pre-migration history, rebased history) are always deliverable and always
sort first.

**NOTIFY as a wake, never as data.** The application announces its own
writes; no trigger notifies. A writer that has committed an event (`publish`,
a submission's first event, a worker's report through `complete_with_event`
or `fail_with_event`, or a signal's `ActivitySignaled`) or a claimable activity
tells its process's
`Announcer` (`core/src/events/wake.rs`). The announcer wakes the process's own
consumers in memory at once, and queues a notification for the others. One
sender task per process sends everything queued as a single `pg_notify`
statement, on its own connection, with `synchronous_commit = off`; whatever is
announced while a send is in flight goes in the next one.

The reason is a PostgreSQL lock. Commits of transactions that sent a NOTIFY
take turns on one database-wide lock, held through the commit's WAL flush.
When every writing transaction notified, as the triggers of migrations
`20261108000002` and `20261108000004` made them do, those commits queued
behind one another under load. Now each process has at most one notifying
transaction at a time, and it writes nothing else.

Each process holds one `PgListener` and fans notifications out to its
consumers (orchestrator, WebSocket broadcast poller) through a
`tokio::sync::watch` counter, which keeps a notification that arrives between
a consumer's poll and its wait. It ignores the notifications its own sender
sent (recognized by the sending backend's process id), whose wake was already
delivered in memory. A row written by anything but the application (SQL by
hand) wakes nobody and is found on the consumers' timers. Three rules keep the
data path honest:

1. The payload is empty and never read: a wake means "poll from your cursor
   until empty".
2. Every wake and every backoff timer tick runs the same catch-up poll, so a
   missed notification only delays an event until the next tick.
3. A listener reconnect or error counts as a wake, because notifications sent
   during the outage are gone.

`KRUXIAFLOW_EVENT_WAKE=notify` (default) or `poll` (`--event-wake`). If
`LISTEN` fails (no permission, a transaction-mode connection pooler), the
process logs a warning and runs on the timer alone.

```mermaid
sequenceDiagram
    participant W as Writer (API / worker / orchestrator)
    participant A as Announcer (one per process)
    participant PG as PostgreSQL
    participant L as PgListener (one per process)
    participant C as Consumer loop

    W->>PG: INSERT INTO workflow_events (in a transaction)
    W->>PG: COMMIT
    W->>A: announce (after the commit)
    A-->>C: watch counter bump, same process (wake)
    A->>PG: one pg_notify for every announcement since the last send
    PG-->>L: NOTIFY workflow_events, in each other process
    L-->>C: watch counter bump (wake)
    C->>PG: poll: (tx, position) > cursor AND tx < xmin
    PG-->>C: events (committed, final)
    C->>C: process (replay-idempotent)
    C->>PG: update_position(cursor of last resolved event)
    C->>PG: poll again until empty, then wait for wake or timer
```

**Consumer loop (orchestrator and broadcast poller): drain, then wait.**
After a non-empty batch the loop polls again at once (the `LIMIT` bounds each
iteration). After an empty poll it waits for the wake or a timer, whichever
comes first. Both loops take the timer from one shared policy
(`ConsumerPacing`):

| Empty poll                                                   | Next poll                                                    |
|--------------------------------------------------------------|--------------------------------------------------------------|
| The first after a batch or a wake                            | On the wake, or after 50ms. Nothing is asked.                |
| A later one, nothing pending, wake attached                  | On the wake, or after the idle maximum (5s)                  |
| A later one, nothing pending, timer only                     | After the backoff interval, growing to the idle maximum (1s) |
| A later one, committed events are pending behind the horizon | After 50ms, growing to at most 1s, in either mode            |

`KRUXIAFLOW_ORCHESTRATOR_POLL_INTERVAL_MAX_MS` overrides both maximums.

**Held-back events.** An empty poll does not always mean the consumer is
caught up. An event can be committed and still be withheld, because an older
writing transaction is open; the consumer may even have been woken by that
event's commit. The older transaction's end notifies nobody, so the wake
cannot say when the event becomes deliverable. Before any wait longer than
50ms the loop therefore asks the event source whether committed events lie
past its cursor (`EventSource::has_pending_events`, one index probe with no
transaction-id bound; the orchestrator, which reads ahead of its durable
cursor, asks about the last event it fetched with
`has_pending_events_after`). While the answer is yes it retries on a short backoff
that starts again at 50ms and is capped at the timer-only maximum (1s), not
the 5s wake-mode idle maximum.

The question is not asked on the first empty poll after a batch or a wake. A
busy consumer reaches an empty poll after almost every event and is woken
again within milliseconds, so asking there would add a query to each turn of
a loop that is already the throughput limit (measured: 8-10% of suite
throughput). The 50ms wait covers a short blocker on its own; the question is
asked when that wait runs out with nothing new, which is the only time the
answer changes what the loop does.

The cost of a blocking transaction, measured from the moment it ends: at most
50ms if it was open for less than 50ms; otherwise up to about half as long
again as it was open (orchestrator, multiplier 1.5) or as long again
(broadcast poller, multiplier 2), and never more than 1s. When nothing is
pending, a wake that brought nothing (a duplicate publish, for example) costs
two polls and one probe before the loop is back in its idle wait.

The orchestrator advances its durable cursor only through the contiguous
prefix of resolved events (see Concurrency under the orchestrator component),
so a transiently failing event pins the cursor and is genuinely retried by
its partition (spaced by the minimum
poll interval) rather than skipped; after 5 failures it is treated as a poison
message. Connection errors are not counted toward those 5. Delivery is at-least-once (a crash between processing and the cursor
write replays the batch; orchestrators sharing a consumer id race), so every
event handler is replay-idempotent: duplicate `WorkflowCreated` /
`ActivityCompleted` / `ActivityFailed` / `ActivityWaiting` / `ActivitySignaled`
events are guarded no-ops.

**Signal waits** (`settings.wait_for_signal`): scheduling such an activity
creates one row in `activity_event_subscriptions` (one per activity, holding
the loop round in `iteration`) and marks the activity `Waiting` instead of
queueing it. The REST signal endpoint marks the row and publishes
`ActivitySignaled` stamped with the row's `iteration`; the expiry checker does
the same for a timeout, then deletes the row by id (by then the next round may
have its own row for the same activity). The orchestrator handles an
`ActivitySignaled` for an activity that is `Waiting` in the round the event
carries by deleting the row and queueing the activity in the same pass,
without evaluating its dependencies again (they held when the wait began). An
event for another round, such as a replay of an earlier round's signal,
changes nothing. In the next loop round the activity waits again, on a new
row.

**Why**: The orchestrator used to evaluate the signaled activity like any
other and, finding `wait_for_signal`, create its subscription again. The row
was still there, so every signaled activity failed with "Subscription already
exists", in or out of a loop. Deleting the row lets a loop round wait again,
and the round's `iteration` on the event keeps the dedup index
`(workflow_id, event_type, activity_key, iteration, attempt)` from dropping
every signal after the first as a duplicate.

**Signal data** is `{{SIGNAL}}` in the templates of the activity it resumed:
its `parameters`, `delay` and `scheduled_for`, and its parameters again on a
retry. It is the signal's `data` (or a held signal's, when a `hold_early` wait
takes one instead of waiting), or `null` when the signal carried none or
the wait timed out with `on_timeout: continue`. On an activity without
`wait_for_signal`, `SIGNAL` is undefined. Whether an activity waits is decided
from its settings before any of its templates are resolved; they are resolved
only when the wait ends, so a budget check also happens then. Later steps read
the data through the resumed activity's outputs.

**Why**: `TemplateContext::signal` existed but nothing outside a unit test set
it (#37), and parameters were resolved before the wait was decided and then
thrown away. So `{{SIGNAL.*}}` was undefined in every run, and an activity
using it failed with "undefined value" as soon as it became ready, before it
could wait.

**One signal per wait**: the row's `signaled_at` marks that the wait took
its signal and `expired_at` that it timed out; `signal_data` is only the
signal's payload, NULL when the signal had none. The signal API accepts a
signal (`"signaled": true`) only while both markers are NULL, and the expiry
checker (`expire_subscriptions`) only picks rows whose `signaled_at` is NULL,
so a wait ends once: by its signal or by its timeout. Each is a single
`UPDATE` of the row, so concurrent signals and the checker serialize on its
row lock. The checker repeats its conditions outside its `id IN (subquery)`,
because PostgreSQL re-checks only those on a row changed under it. The mark
and its `ActivitySignaled` event are written in one transaction
(`PostgresSubscriptionService::signal_activity`, and `hold_signal` when the
wait opened meanwhile, both through `events::insert_event`): if the event
can't be written, neither is recorded, the API answers 500, and the client
can retry while the timeout still applies. An engine that stops partway
leaves the wait open the same way. `insert_event` announces nothing; the
subscription service announces the event once the transaction commits. As two writes, with the mark cleared again
only when the publish returned an error, a stop between them left the wait
signaled with no event, and the step waiting for good (#56).

**Why** one transaction: the MVP keeps subscriptions and the event store in
one PostgreSQL database, so it is exact and adds no moving parts. It ties the
subscription service to the PostgreSQL event store: an event store outside
PostgreSQL (post-MVP Kafka) would write the event to an outbox table in the
same transaction and relay it from there.

**Why**: the "signaled" marker used to be `signal_data IS NULL`. A signal
without `data` left the row looking unsignaled until the orchestrator deleted
it, so a second signal was accepted (its event dropped by the dedup index, its
data lost) and the expiry checker could still expire the wait, failing a step
with `on_timeout: fail` whose signal had arrived in time (#33). A signal was
also accepted after its wait had expired. Migration `20261119000002` adds
`signaled_at` and backfills it where `signal_data` is set; its down migration
turns a data-less signal's NULL into JSON `null` so the old marker still sees
it as signaled.

**Held signals** (`wait_for_signal.hold_early`, #42): a signal that no open
wait takes is refused, unless the activity's wait in the workflow's
definition sets `hold_early`. Then `deliver_signal` stores it in
`held_signals` (`SubscriptionService::hold_signal`) and publishes nothing yet.
When the orchestrator is about to open that activity's wait, it first takes
the oldest held signal for it (`take_held_signal`); if there is one, the
activity is queued in that pass with the signal's data and never enters
`Waiting`, so there is no subscription row and no timeout. The take runs on
the pass's own transaction, so a held signal is consumed only if the state
that queued the activity is saved; a failed pass leaves it held.

**Waits with no timeout** (#70): `timeout_seconds` is optional. Without it
the subscription row's `timeout_at` is NULL, and the expiry checker, which
reads `timeout_at <= now`, never picks the row: the wait ends when its signal
arrives. Nothing about the wait lives in memory, so it holds across restarts
exactly as a timed wait does. `on_timeout` describes a timeout such a wait
doesn't have, so a definition that gives it without `timeout_seconds` is
refused at deployment (`WaitForSignalSettings` is deserialized through
`WaitForSignalFields`, where `on_timeout` is optional, so "given" can be told
from "left out"), and it is not written back for such a wait.

When a workflow ends (`WorkflowCompleted`, `WorkflowFailed` or
`WorkflowCancelled`), the
orchestrator deletes the subscription rows it still has (`close_waits`), with
its held signals. A timed wait left open by a workflow that failed around it
used to stay until it expired; one with no timeout would stay for good, and
the signal API would answer `"signaled": true` for a workflow in which
nothing can run. With the row gone the signal is refused with
`workflow_ended`.

Taking a held signal publishes its `ActivitySignaled` event, with the
activity's loop round and `"held": true` in the payload beside `event_name`
and `signal_data`, so the workflow's history shows the signal as it does for
a waiting activity. The orchestrator has already acted on it: when it reads
the event back the activity is not waiting, so the event is a no-op, and a
retried pass's second copy is dropped by the dedup index.

Both sides take a transaction advisory lock on `(workflow_id, activity_key)`:
`hold_signal` before it re-checks for an open wait and inserts, the
orchestrator before it looks for a held signal, keeping it until the pass
commits. A signal therefore either reaches the wait the pass opened or is
held where the next wait finds it. Without the lock, a signal could be held
just after its wait opened and stay held while the activity waited.

An activity holds at most 100 signals per event name (`MAX_HELD_SIGNALS`);
`WorkflowCompleted` / `WorkflowFailed` / `WorkflowCancelled` discard what is
still held, and the
rows cascade with the workflow.

**Why**: a loop that waits for input each round is not waiting while the
round's other steps run, and a sender cannot see that window. Refusing its
signal left the sender to poll and retry, racing the orchestrator. Holding is
opt-in on the wait, not on the request, so only activities declared this way
accumulate signals and senders need no change.

**WebSocket replay** resolves `from_event_id` to that event's `(tx, position)`
and reads with the same predicate, so a reconnecting client cannot miss an
event that committed late. An unknown id yields an empty replay (logged at
`warn`) and the connection continues live. Messages carry `position` for
information; clients deduplicate by `id`.

**Guaranteed Delivery is Critical**: Workflow orchestration cannot tolerate
missed events. A single missed "activity completed" event would cause a
workflow to hang indefinitely. The durable cursor and the commit-safe predicate
guarantee delivery; `NOTIFY` only reduces latency, and every consumer is
correct with it disabled.

**What LISTEN/NOTIFY can and cannot do**: notifications are delivered only on
commit (they are transactional), but they are lost when the listening
connection drops, there is no backlog for a subscriber that was not listening,
and they are bound to a session connection (not usable through a
transaction-mode pooler). That is why `NOTIFY` is a wake-up and never the
delivery path.

**Performance Characteristics**:

- **Wake mode (default)**: an event is picked up within milliseconds of its
  commit; the timer only catches lost notifications. Measured (`benchmarks/README.md`,
  2026-11-08): about 6 ms for the first event after idle and 2 ms for
  follow-up events on a quiet system, 7 ms at 10 concurrent workflows
- **Timer only (`poll`)**: latency is the current backoff interval, 50ms when
  busy up to 1s when idle (measured: 486 ms on average for the first event
  after idle)
- **Under load, reaction time is queueing behind earlier events, and
  partitions divide the queue**: measured at 100 concurrent workflows
  (`benchmarks/README.md`, 2026-11-09), about 130 ms with one partition, 42 ms
  with four, 22 ms with eight (the default) and 10 ms with sixteen; at 10
  concurrent workflows 12 ms with one and 4 ms with eight. Suite throughput
  about doubles from one partition to eight and does not rise further with
  sixteen
- **Activity round trip with the worker wake**: about 2 ms from
  `ActivityScheduled` to `ActivityCompleted` for an echo activity (it was
  65-100 ms on the worker's 100 ms poll timer, which still applies to a worker
  without a wake stream). A quiet five-step workflow completes in about 30 ms
- **No re-reads**: each poll returns only new rows, so throughput is bounded
  by processing, not by a fixed window (the 0.8.1 grace window capped it near
  2,000 events/sec)
- **Database overhead**: an index range scan on `idx_events_consumer_poll`
  `(tx, position)`; idle consumers in wake mode poll every 5s
- **Scalability**: multiple consumers poll independently, each with its own
  cursor

**Post-MVP: Alternative Event Streaming Options**

When scaling beyond MVP, several options provide guaranteed delivery with lower latency:

**1. PostgreSQL Logical Replication**

```rust
pub struct PostgresLogicalReplicationSource {
    // Uses PostgreSQL logical replication slots
    // Streams changes as they happen (push model)
    // Guarantees delivery (replication slot tracks position)
    // More complex but provides <1ms latency
}
```

Best for: Staying with PostgreSQL while achieving sub-10ms latency

**2. Kafka-Protocol Services**

```rust
pub struct KafkaEventSource {
    producer: rdkafka::producer::FutureProducer,
    consumer: rdkafka::consumer::StreamConsumer,
    topic: String,
}

// Compatible with:
// - Apache Kafka
// - Redpanda (Kafka-compatible, simpler ops)
// - WarpStream (S3-backed, serverless Kafka)
```

Best for: High-throughput (>100k events/sec), multi-consumer patterns, long retention

**3. NATS JetStream**

```rust
pub struct NatsEventSource {
    client: async_nats::Client,
    jetstream: async_nats::jetstream::Context,
    stream: String,
}
```

Best for: Low latency (<1ms), simple ops, smaller scale (<50k events/sec)

**Event Streaming Backend Comparison**:

| Provider                  | MVP         | Delivery Guarantee | Latency | Throughput | Complexity | Operations                                |
|---------------------------|-------------|--------------------|---------|------------|------------|-------------------------------------------|
| **PostgreSQL Polling**    | ✅ Yes      | ✅ Guaranteed      | ~1ms*   | ~10k/sec   | Low        | Single database; *with the NOTIFY wake    |
| **Postgres Logical Repl** | ❌ Post‑MVP | ✅ Guaranteed      | <1ms    | ~10k/sec   | High       | Replication slots, connection management  |
| **Kafka / Redpanda**      | ❌ Post‑MVP | ✅ Guaranteed      | ~5ms    | >100k/sec  | Medium     | Topic management, consumer groups         |
| **WarpStream**            | ❌ Post‑MVP | ✅ Guaranteed      | ~10ms   | >100k/sec  | Low        | Managed, S3‑backed                        |
| **NATS JetStream**        | ❌ Post‑MVP | ✅ Guaranteed      | <1ms    | ~50k/sec   | Low        | Simple, lightweight                       |
| **LISTEN/NOTIFY**         | Wake only   | ❌ Best‑effort     | <1ms    | ~1k/sec    | Medium     | ❌ Never the delivery path (lost on drop) |

**Why Kafka-Protocol Services for High Scale**:

✅ **Proven at scale** - Battle-tested for millions of events/sec
✅ **Multi-consumer** - Multiple orchestrator instances consume in parallel
✅ **Consumer groups** - Automatic partition assignment and rebalancing
✅ **Offset tracking** - Each consumer tracks its position independently
✅ **Long retention** - Keep events for debugging/replay (hours to days)
✅ **Ecosystem** - Rich tooling, monitoring, and operational experience

**When to Consider Event Streaming Services (Post-MVP)**:

- Need >50,000 events/sec throughput
- Want <5ms event delivery latency
- Require multi-region event distribution
- Need multiple consumers (orchestrators + analytics + audit)
- Want to separate event streaming scaling from database scaling

**Configuration Examples**:

```bash
# MVP (default)
KRUXIAFLOW_EVENT_SOURCE=postgresql-polling

# Post-MVP: Kafka
KRUXIAFLOW_EVENT_SOURCE=kafka
KRUXIAFLOW_KAFKA_BROKERS=localhost:9092
KRUXIAFLOW_KAFKA_TOPIC=kruxiaflow-events

# Post-MVP: Redpanda (Kafka-compatible, simpler)
KRUXIAFLOW_EVENT_SOURCE=kafka
KRUXIAFLOW_KAFKA_BROKERS=redpanda:9092
KRUXIAFLOW_KAFKA_TOPIC=kruxiaflow-events

# Post-MVP: NATS JetStream
KRUXIAFLOW_EVENT_SOURCE=nats
KRUXIAFLOW_NATS_URL=nats://localhost:4222
KRUXIAFLOW_NATS_STREAM=KRUXIAFLOW_EVENTS
```

For MVP, polling with adaptive backoff provides guaranteed delivery with acceptable latency and minimal complexity. Event streaming services can be added post-MVP when throughput or latency requirements exceed PostgreSQL's capabilities.

### Workflow Storage Interface

```rust
#[async_trait]
pub trait WorkflowStorage: Send + Sync {
    async fn store_artifact(
        &self,
        workflow_id: Uuid,
        artifact_key: &str,
        data: impl AsyncRead + Send,
        metadata: ArtifactMetadata,
    ) -> Result<StoredArtifact>;

    async fn retrieve_artifact(
        &self,
        workflow_id: Uuid,
        artifact_key: &str,
    ) -> Result<impl AsyncRead + Send>;

    async fn get_artifact_metadata(
        &self,
        workflow_id: Uuid,
        artifact_key: &str,
    ) -> Result<ArtifactMetadata>;

    async fn delete_artifact(
        &self,
        workflow_id: Uuid,
        artifact_key: &str,
    ) -> Result<()>;

    async fn list_artifacts(
        &self,
        workflow_id: Uuid,
    ) -> Result<Vec<StoredArtifact>>;
}

pub struct PostgresStorage { /* ... */ }      // MVP: PostgreSQL Large Objects
pub struct S3Storage { /* ... */ }            // S3-compatible storage (object_store crate)
pub struct FilesystemStorage { /* ... */ }    // Post-MVP: Local filesystem

pub struct ArtifactMetadata {
    pub content_type: Option<String>,
    pub size_bytes: i64,
    pub expires_at: Option<DateTime<Utc>>,
}

pub struct StoredArtifact {
    pub workflow_id: Uuid,
    pub artifact_key: String,
    pub metadata: ArtifactMetadata,
    pub created_at: DateTime<Utc>,
}
```

**Implementation Strategy**:

**MVP - PostgreSQL Large Objects**:
```rust
// PostgreSQL Large Objects API for binary data storage
pub struct PostgresStorage {
    pool: PgPool,
}

impl PostgresStorage {
    async fn store_artifact(&self, ...) -> Result<StoredArtifact> {
        let mut tx = self.pool.begin().await?;

        // Create large object
        let oid = tx.execute("SELECT lo_create(0)").await?;

        // Write data in chunks
        let fd = tx.execute("SELECT lo_open($1, 131072)", oid).await?;
        // ... write data via lo_write ...

        // Store metadata in workflow_artifacts table
        sqlx::query!(
            "INSERT INTO workflow_artifacts
             (workflow_id, artifact_key, storage_path, content_type, size_bytes, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
            workflow_id, artifact_key, format!("lo:{}", oid),
            metadata.content_type, metadata.size_bytes, metadata.expires_at
        ).execute(&mut *tx).await?;

        tx.commit().await?;
    }
}
```

**S3-compatible Storage** (`core/src/storage/s3_storage.rs`):
```rust
pub struct S3Storage {
    pool: PgPool,                   // metadata stays in workflow_files
    store: Arc<dyn ObjectStore>,    // object_store's AmazonS3 client
    prefix: Path,                   // KRUXIAFLOW_STORAGE_S3_PREFIX
}
```

Both providers share the `workflow_files` row logic (`core/src/storage/file_rows.rs`). Each row holds exactly one location, a Large Object `oid` or an object `storage_key` (enforced by a CHECK constraint), so either provider can recognize rows written by the other. The `object_store` crate (0.13, on the workspace's reqwest 0.12 + ring TLS stack) provides the S3 client; its `LocalFileSystem` store is the natural basis for the post-MVP Filesystem provider (`S3Storage::with_store` already accepts any `ObjectStore`).

### Service Interface Summary

Kruxia Flow uses four pluggable service interfaces to wrap infrastructure dependencies:


| Interface                | Purpose                                       | MVP Implementation                                  | Post-MVP Options                 |
|-------------------------|-----------------------------------------------|-----------------------------------------------------|----------------------------------|
| **AuthenticationService** | JWT token issuance and validation            | PostgresAuthService (JWT + PostgreSQL)              | Auth0, Okta, additional IdPs     |
| **ActivityQueue**        | Activity scheduling and worker polling        | PostgresQueue                                       | AWS SQS, RabbitMQ, Redis         |
| **EventSource**          | Workflow event publish/subscribe              | PostgresPollingEventSource (Polling with adaptive backoff) | Kafka, Redpanda, NATS, Logical Replication |
| **WorkflowStorage**      | Large file / artifact storage                 | PostgresStorage (Large Objects), S3Storage          | Filesystem                       |

**Design Benefits**:
- Single database (PostgreSQL) for MVP simplicity
- Clean abstraction boundaries for future flexibility
- Easy to add new implementations without changing core logic
- Configuration-driven selection via environment variables

**PostgreSQL MVP Strategy**:

For MVP, PostgreSQL serves all roles:
```rust
pub struct StreamFlowServices {
    auth: Box<dyn AuthenticationService>,           // PostgresAuthService (PostgreSQL)
    queue: Box<dyn ActivityQueue>,                   // PostgresQueue
    events: Box<dyn EventSource>,                    // PostgresPollingEventSource
    storage: Box<dyn WorkflowStorage>,               // PostgresStorage
}
```

This provides:
- ✅ **Single database to deploy and manage** - PostgreSQL only
- ✅ **Zero external dependencies** - No Auth0, Okta, or other services required
- ✅ **Transactional consistency** across all operations
- ✅ **No network latency** between services (all local)
- ✅ **Minimal dependencies** for edge deployment (10MB binary + PostgreSQL)
- ✅ **Air-gapped deployment ready** - Works without internet access

Post-MVP flexibility (enterprise scaling):
```rust
pub struct StreamFlowServices {
    auth: Box<dyn AuthenticationService>,           // → Auth0Service or OktaService
    queue: Box<dyn ActivityQueue>,                   // PostgresQueue (unchanged)
    events: Box<dyn EventSource>,                    // PostgresPollingEventSource (unchanged)
    storage: Box<dyn WorkflowStorage>,               // → S3Storage for large files (available now)
}
```

**Simple configuration switch**:
```bash
# MVP (default)
KRUXIAFLOW_OAUTH_PROVIDER=custom

# Enterprise (just change one env var)
KRUXIAFLOW_OAUTH_PROVIDER=auth0
KRUXIAFLOW_OAUTH_DOMAIN=company.auth0.com
```

### Service Configuration

Services are configured entirely through environment variables and command-line parameters. **No .env files, TOML, or other config files.**

Command-line takes precedence over environment:
```bash
# Environment
export KRUXIAFLOW_OAUTH_PROVIDER=auth0
export DATABASE_URL=postgres://localhost/kruxiaflow
export KRUXIAFLOW_STORAGE_PROVIDER=postgresql

# Command-line override
kruxiaflow serve \
  --auth-provider=okta \
  --database-url=postgres://prod/kruxiaflow \
  --storage-provider=s3
```

---

## Deployment Architecture

### Single Binary, Multiple Services

The main binary includes three services launchable from different subcommands:

```bash
# Launch API server only
kruxiaflow api --port=8080

# Launch orchestrator only
kruxiaflow orchestrator

# Launch built-in worker only
kruxiaflow worker

# Launch all three together
kruxiaflow serve
```

When launched together with `kruxiaflow serve`, services run on separate independent threads, each capable of running multiple instances:

```rust
#[tokio::main]
async fn main() {
    let config = load_config();

    // Launch on separate threads
    let api_handle = tokio::spawn(run_api_server(config.clone()));
    let orchestrator_handle = tokio::spawn(run_orchestrator(config.clone()));
    let worker_handle = tokio::spawn(run_worker(config.clone()));

    // Each service can run N instances on separate OS threads
    tokio::join!(api_handle, orchestrator_handle, worker_handle).await;
}
```

### Multi-Instance Deployment

Each service supports running multiple instances:

**API Server**: Axum handles multiple instances transparently via Tokio async runtime
```bash
# Single binary, multiple API instances on different ports
kruxiaflow api --port=8080 --instances=4
```

**Orchestrator**: Multiple instances consume from partitioned event stream
```bash
# Multiple orchestrator instances for parallel processing
kruxiaflow orchestrator --instances=3
```

**Worker**: Multiple workers poll queue with `FOR UPDATE SKIP LOCKED` for safe concurrency
```bash
# Scale workers for parallel activity execution
kruxiaflow worker --instances=10
```

### Deployment Topologies

**1. All-in-One (Development/Edge)**
```bash
kruxiaflow serve
```
Single process, all services in one binary. Suitable for:
- Development environments
- Edge deployments (Raspberry Pi)
- Low-traffic production (<100 workflows/sec)

**2. Separated Services (Production)**
```bash
# Machine 1: API servers (scale horizontally)
kruxiaflow api --instances=4

# Machine 2: Orchestrators (scale horizontally)
kruxiaflow orchestrator --instances=2

# Machine 3: Workers (scale horizontally)
kruxiaflow worker --instances=10
```

**3. Kubernetes Deployment**
```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: kruxiaflow-api
spec:
  replicas: 3
  template:
    spec:
      containers:
      - name: kruxiaflow
        image: kruxiaflow:latest
        args: ["api", "--port=8080"]
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: kruxiaflow-orchestrator
spec:
  replicas: 2
  template:
    spec:
      containers:
      - name: kruxiaflow
        image: kruxiaflow:latest
        args: ["orchestrator"]
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: kruxiaflow-worker
spec:
  replicas: 5
  template:
    spec:
      containers:
      - name: kruxiaflow
        image: kruxiaflow:latest
        args: ["worker"]
```

### State Management

**Mutable state is avoided as much as possible**. Services are designed to be stateless where feasible:

**Stateless** (can scale freely):
- API server: No state (all in PostgreSQL)
- Orchestrator: Loads state from events, stateless between evaluations
- Worker: Claims activity, executes, reports back

**Cached state** (for performance):
- App settings (loaded at startup)
- JWT signing keys (cached with TTL)
- Workflow definitions (LRU cache, optional)

**Redis (Optional)**:
- Result caching for activities
- NOT required for core functionality
- Graceful degradation when unavailable

---

## Technology Stack

### Core Technologies

**Language**: Rust (async, compiled binary)

**Project Structure**: Cargo workspace with multiple crates
- `core` - Core orchestration engine (activity queue, event sourcing, workflow execution)
- `api` - API server (HTTP/WebSocket endpoints, authentication, routing)
- `activity` - Built-in activities and built-in activity worker
- `dashboard` - Built-in dashboard UI: a leaf assets crate whose self-contained
  HTML pages are embedded in the binary (`include_str!`, no Node build, no CDN
  assets) and mounted by `api` at `/dashboard` as a public route; the page's
  data calls use the normal API auth (credential-free under dev mode). First
  page: cost analytics. Dependency direction is `api → dashboard` so the same
  routes are served by `kruxiaflow serve`, `kruxiaflow api`, and tests.
- Additional crates added as needed for distinct functionality

**Web Framework**: Axum (async HTTP/WebSocket server)

**Database Driver**: sqlx
- Compile-time query validation
- Connection pooling
- Migration management
- Prepared statement support

**Database**: PostgreSQL 17+
- Activity queue
- Event sourcing
- Workflow state
- Workflow definitions

**Async Runtime**: Tokio
- Async I/O for all services
- Thread pool management
- Multi-instance orchestrator/worker

### Optional Dependencies

**Redis**: Result caching for activities (post-MVP)

**Auth0/Okta**: External identity provider for JWT validation

### Build Configuration

**Release optimizations** (optimize for size to meet business goals):
```toml
[profile.release]
opt-level = 'z'     # Optimize for size
lto = true          # Link-time optimization
codegen-units = 1   # Better optimization
strip = true        # Strip symbols
```

**Target binary size**: 10-15MB

**Target memory footprint**: 50MB base + ~1KB per workflow

### Migrations

Database migrations managed by sqlx:
```bash
# Create migration
sqlx migrate add create_activity_queue

# Run migrations
sqlx migrate run

# Revert migration
sqlx migrate revert
```

Migrations are embedded in the binary and run automatically on startup.

---

## Performance Targets

### Throughput

- **>100 workflows/sec**: Sustained throughput on commodity hardware
- **>10,000 activities/sec**: Activity execution throughput
- **<1ms orchestrator evaluation**: Time to determine next activities

### Latency

- **<10ms P99**: Workflow start latency (API call → first activity scheduled)
- **<1ms P99**: Activity schedule latency (activity complete → next scheduled)
- **<2ms average**: Workflow status query latency
- **<1ms**: Orchestrator evaluation latency

### Resource Efficiency

- **<50MB RAM**: Base footprint (all services)
- **<1KB RAM per workflow**: Active workflow memory
- **<10MB binary**: Single executable size

### Comparison to Competitors

| Platform     | Workflows/sec | Start Latency | Architecture                      |
|--------------|---------------|---------------|-----------------------------------|
| **Kruxia Flow** | **>1,000**  | **<10ms**     | Single binary                     |
| Temporal     | 35-100        | 50-200ms      | 4+ services, 2GB+ RAM             |
| Conductor    | 35-100        | 50-150ms      | 4+ services, 1GB+ RAM             |
| Airflow      | ~10-50        | 100-500ms     | 6+ services, 1GB+ RAM             |

### Optimization Strategy

**MVP**: Event-driven DAG evaluation
- Event-driven orchestration eliminates polling overhead
- Idempotent scheduling prevents duplicate work
- PostgreSQL query optimization with prepared statements
- ~1ms orchestration latency
- Target >100 workflows/sec with query and index optimization

### Performance Benchmarking

Kruxia Flow includes comprehensive performance testing infrastructure to ensure we meet throughput and latency targets.

**Benchmark Types**:

1. **HTTP API Load Tests** (Primary):
   - End-to-end workflow throughput and latency measurements
   - Tests via production HTTP API (comparable to Temporal, Conductor)
   - 4 test scenarios: Sequential, Parallel, High-Concurrency, Sustained Load
   - Metrics: Throughput (wf/sec), End-to-End Latency (P50/P95/P99), Success Rate

2. **Micro-benchmarks** (Future - US-2.X):
   - Workflow evaluation time
   - Activity scheduling latency
   - Event publishing overhead
   - State query performance

**CI Integration**:
- Automated benchmarks run on every commit to main and PRs
- Regression detection: >10% performance degradation fails CI
- Historical trend tracking via GitHub artifacts
- Automated PR comments with performance comparison

**Test Scenarios**:
- Sequential workflow (5 activities, 1000 workflows): ≥100 wf/sec target
- Parallel workflow (10 parallel activities, 500 workflows): ≥50 wf/sec target
- High concurrency (3 activities, 5000 workflows, 100 concurrent): ≥200 wf/sec target
- Sustained throughput (60 seconds continuous load): ≥100 wf/sec target

See [Performance Testing Guide](performance-testing.md) for details on running and interpreting benchmarks.

---

## Multi-Tenancy and Authorization

**MVP**: Authentication implies authorization
- Single tenant per deployment
- JWT validation for authentication only
- No row-level security or tenant isolation

**Post-MVP**: Multi-tenancy support
- Tenant ID in all tables
- Row-level security policies
- Tenant-scoped API queries
- Per-tenant resource limits

---

## Workflow Definition Languages

### YAML DSL (Primary)

Declarative workflow definitions covering 70-80% of use cases. Activities are defined with their `depends_on` and/or `dependency_of` relationships to form a directed graph:

```yaml
name: payment_processing
# Process payment with validation and authorization

activities:
  - key: validate_payment
    worker: payments  # Optional - defaults to "std"
    activity_name: validate_card
    parameters:
      card_token: "{{INPUT.card_token}}"
    outputs:
      - valid
      - reason

  - key: authorize_card
    worker: payments
    activity_name: authorize
    parameters:
      card_token: "{{INPUT.card_token}}"
    depends_on:
      - activity_key: validate_payment
        conditions:
          - "{{validate_payment.valid == true}}"

  - key: capture_payment
    worker: payments
    activity_name: capture
    depends_on:
      - authorize_card
```

**Implemented Features**:
- Sequential workflows with `depends_on`
- Template expressions: `{{INPUT.*}}`, `{{activity_key.output}}`, `{{SECRET.*}}`, `{{WORKFLOW.*}}`, `{{ACTIVITY.*}}`
- Conditional execution with MiniJinja expressions
- Parallel execution with fan-out/fan-in patterns
- File outputs and `{{FILE.*}}` references
- Flexible condition syntax: single `condition` or array `conditions`

**Built-in Activities**:
- `http_request`: HTTP requests with headers, query params, body, timeout, and file upload/download
- `postgres_query`: Single PostgreSQL query with parameterized values and RETURNING support
- `postgres_transaction`: Atomic multi-statement transactions with rollback on failure
- `llm_prompt`: LLM completions with multi-model fallback, budget awareness, and streaming
- `email_send`: HTML/text email via SMTP with attachments support

**Activity Settings** (`settings:` on an activity):
- `retry`: Configurable retry with exponential backoff (`max_attempts`, `strategy`, `base_seconds`, `factor`, `max_seconds`). `max_attempts` counts every try, the first included
- `timeout_seconds`: Activity execution timeout
- `budget`: A limit of the activity's own (`limit`, `action`); without a limit, makes a `std` activity budgeted (`{}`) or exempts another worker's (`action: continue`)
- `delay`: Delayed execution for rate limiting (e.g., `"5s"`)
- `scheduled_for`: Absolute scheduling timestamp
- `delay` and `scheduled_for` apply each time the orchestrator schedules the activity: its first run and every later round of a loop. A retry is rescheduled by the queue with the retry backoff instead

**Workflow Settings** (top-level `settings:` in the definition):
- `timeout`: Maximum workflow run time in seconds, measured from creation.
  Submission fixes the deadline in `workflows.timeout_at`; the orchestrator's
  timeout checker (every `KRUXIAFLOW_ORCHESTRATOR_TIMEOUT_CHECK_INTERVAL_SECS`,
  default 30) fails a running workflow past it with `WorkflowFailed`, reading
  only a partial index of running workflows that have a deadline. There is no
  server-wide workflow timeout: a workflow whose definition sets none runs
  until it completes or fails, for years if need be, at no cost to the
  checker. Activity timeouts (`timeout_seconds`) and signal waits with a
  timeout still bound their own steps; a signal wait with no timeout lasts
  until its signal arrives or the workflow ends.
- `max_retries`: How many times an activity that has no `retry` of its own
  is tried again after it fails retryably; `0` is one try and no more. The
  delay between tries is the default one (exponential, 2 s doubling, at most
  300 s). Without it the server's default applies
  (`KRUXIAFLOW_QUEUE_DEFAULT_MAX_RETRIES`, 3: four tries in all).
- `budget`: Workflow-level cost limit (`limit`, `action`)
- `success`: The activities whose completion makes the workflow a success:
  `all_of` (every one of them), `any_of` (at least one), or both. Without
  it, a workflow has succeeded when no activity failed, and the first
  failure fails it. See [How a Workflow Ends](#how-a-workflow-ends)

**Unknown keys are refused.** A definition has the keys `name`, `activities`
and `settings`. An activity has `key`, `worker`, `activity_name`,
`parameters`, `outputs`, `depends_on`, `dependency_of`, `settings`,
`iteration_scoped`, `iteration_limit` and `streaming`; its settings are those
above with `cache`, `cache_ttl`, `iteration_limit` and `wait_for_signal`. A
key that is not one of these, or a key that `retry`, `budget`,
`wait_for_signal`, an entry of `depends_on` or an output doesn't have, fails
the deployment with a 422 that names the key and the keys that exist. A
misspelt `depends_on`, `timeout` written for `timeout_seconds`, `max_retries`
on an activity or a `description` would otherwise be dropped and the
definition accepted. Only an activity's `parameters` are left to the
activity. `streaming` is set on the activity and is refused under its
`settings`, where the orchestrator would overwrite it. The check is made on
the source of a definition as it is deployed
(`WorkflowDefinition::from_yaml` / `from_json`), not when a stored
definition is read, so stored definitions stay readable.

**Iterative Workflows (Loops)**:
- Loop detection via back-edges in dependency graph
- `iteration_scoped: true` for array storage of results across iterations
- `iteration_limit` to prevent infinite loops
- Iteration context: `{{ACTIVITY.iteration}}`, `{{ACTIVITY.accumulated_cost_usd}}`, `{{ACTIVITY.remaining_budget_usd}}`
- Array filters: `| last`, `| length`, `| json`

**LLM Token Streaming**:
- `streaming: true` flag on activities to enable real-time token delivery
- WebSocket endpoint: `GET /api/v1/activities/{id}/ws?token=<jwt>`
- StreamMessage types: `token`, `complete`, `error`
- Automatic fallback to non-streaming when no WebSocket subscribers

### Programmatic (Python/JavaScript/Rust)

For complex workflows requiring type safety and reusable components:
```python
from kruxiaflow import Workflow, Activity

workflow = Workflow("payment_processing")
validate = Activity("validate_payment", worker="payments")
authorize = Activity("authorize_card", worker="payments") \
    .with_depends_on(validate) \
    .when(validate.outputs.valid == True)
workflow.add_activities(validate, authorize)
```

**Key insight**: Programmatic definitions **compile to YAML at deployment time**, not runtime. This provides type safety and IDE support while maintaining the same <1ms runtime performance as hand-written YAML. The compiled YAML uses the same `depends_on`/`dependency_of` structure to define the directed graph.

---

## Summary

Kruxia Flow's architecture is designed for:

1. **Operational Simplicity**: Single binary, PostgreSQL-first, minimal dependencies
2. **High Performance**: Event-driven orchestration, compiled workflows, optimized queries
3. **Edge-to-Cloud**: 50MB footprint to 1000+ workflows/sec
4. **Flexibility**: Multiple deployment topologies, pluggable service interfaces
5. **Developer Experience**: Multiple definition languages, all compiling to same efficient runtime

The system achieves these goals through careful architectural choices:
- Event sourcing for complete state reconstruction
- Idempotent scheduling for safe concurrency
- Service interfaces for infrastructure portability
- Stateless services for horizontal scaling
- Compile-time optimization (sqlx query validation, Rust performance)

This architecture positions Kruxia Flow as the highest-performance, most operationally simple workflow orchestration platform for both traditional and AI-native workloads.
