# Kruxia Flow Development Guidelines for Claude

This document contains guidelines and best practices for AI assistants (Claude) working on the Kruxia Flow codebase.

## Documentation Standards

### Mermaid Diagrams

- **Use Mermaid for all diagrams in markdown files**: Kruxia Flow uses Mermaid.js for code-based diagramming
- **GitHub native support**: Mermaid diagrams render automatically in GitHub markdown
- **mdBook support**: Configured via `mdbook-mermaid` preprocessor
- **Syntax**: Use fenced code blocks with `mermaid` language identifier
- **Diagram types available**:
  - `flowchart` / `graph`: Architecture diagrams, process flows, component relationships
  - `sequenceDiagram`: API interactions, event flows, message passing
  - `stateDiagram-v2`: Workflow states, lifecycle management
  - `erDiagram`: Database schemas, entity relationships
  - `gantt`: Project timelines, phase planning
  - `gitGraph`: Branch strategies, release workflows
  - `C4Context`: System context diagrams (C4 architecture)

**Example architecture diagram**:
````markdown
```mermaid
flowchart TB
    Client[HTTP Client/AI Agent]
    API[API Server :8080]
    Stream[(Event Stream<br/>PostgreSQL)]
    Orch[Orchestrator]
    Worker[Worker Pool]

    Client -->|POST /api/v1/workflows| API
    API -->|publish workflow-commands| Stream
    Stream -->|subscribe| Orch
    Orch -->|publish activity-tasks| Stream
    Stream -->|subscribe| Worker
    Worker -->|publish activity-results| Stream
```
````

**Example sequence diagram**:
````markdown
```mermaid
sequenceDiagram
    participant C as Client
    participant A as API Server
    participant S as Event Stream
    participant O as Orchestrator

    C->>A: POST /api/v1/workflows
    A->>S: publish(workflow-commands)
    S->>O: poll(workflow-commands)
    O->>S: publish(activity-tasks)
    A-->>C: 200 OK {workflow_id}
```
````

**Best practices**:
- Use descriptive node labels
- Add comments to explain complex relationships
- Keep diagrams focused on one concern
- Use subgraphs for logical grouping
- Prefer `flowchart` over legacy `graph` syntax
- Test diagrams render correctly in both GitHub and mdBook

**List formatting in node labels**:
- **NEVER use markdown list syntax** (`1.`, `2.`, `-`, `*`) - Mermaid interprets these as markdown and shows "Unsupported markdown: list" errors
- **For numbered items**: Use format `1)`, `2)`, `3)` or `1:`, `2:`, `3:` (with colon, not period)
- **For bullet points**: Use `<br/>•` for line breaks with bullet character
- **Example**:
  ```mermaid
  flowchart TB
      Step1["1: Validate Input<br/>• Check format<br/>• Verify data<br/>• Max 2 retries"]
      Step2["2: Process Data<br/>• Transform<br/>• Validate<br/>• Max 3 retries"]
  ```

## Architecture Guidelines

### Workflow Definition Language

- Workflows are defined as **Directed Graphs** where nodes are activities and edges are defined by dependency relationships
- **Never use "edges" terminology** in workflow definitions - always use `depends_on` and `dependency_of`
- Activities can specify:
  - `depends_on: [list of activities that must complete before this one]` (fan-in)
  - `dependency_of: [list of activities that depend on this one]` (fan-out)
  - Conditions on these relationships
- **Normalization**: Internally, workflows are normalized to use only `depends_on` for simplicity
  - User-facing YAML/JSON supports both `depends_on` and `dependency_of`
  - After parsing, `dependency_of` relationships are converted to `depends_on` on the target activities
  - All orchestration logic uses the normalized `depends_on` representation

### How a Workflow Ends (decided)

These rules are settled (2026-12-23; `docs/architecture.md`, "How a Workflow Ends", is the full statement). Do not design, implement, recommend or merge anything that contradicts them. A proposal that needs an exception is to be refused on that ground; changing a rule is a decision for the maintainer, made in `docs/architecture.md` first.

- **A workflow fails at the moment its success can no longer be reached**, and from then on nothing is scheduled
- **A failed workflow is done.** Nothing runs because a workflow failed: no failure handler, no cleanup or `finally` step, no step after the end. What follows a failure is the caller's job
- **Success is the definition's to say**: without `settings.success`, no activity failed (so the first activity to fail for good fails the workflow); with it, the activities it names (`all_of`, `any_of`) completed
- **A step conditioned on a failure (`{{ step.status == 'failed' }}`) is a way to still succeed**, never a reaction to the workflow's failure. A definition where such a dependency can never apply is refused at deployment
- **A workflow ends `completed` only when every activity has ended**, and the first terminal status stands
- An activity a worker is already running when the workflow ends finishes and is recorded; that is not new work

### Service Interface Pattern

All external infrastructure dependencies are wrapped in service interfaces:

1. **AuthenticationService**: JWT token issuance and validation (PostgresAuthService)
2. **ActivityQueue**: Activity scheduling and worker polling (PostgresQueue)
3. **EventSource**: Workflow event publish/subscribe (PostgresEventSource: polling from a durable commit-safe cursor, woken by NOTIFY)
4. **WorkflowStorage**: Artifact/large file storage (PostgresStorage using Large Objects)

**MVP Implementation**: All interfaces use PostgreSQL
- **EventSource delivers by polling** a durable `(tx, position)` cursor with `tx < pg_snapshot_xmin(...)`, so no event can commit behind a cursor; adaptive backoff (50ms-1s timer only, 5s idle wait with the wake, 50ms-1s retries while committed events are held back)
  - **LISTEN/NOTIFY is a wake-up only**: each process announces its own committed writes (in memory for its own consumers, one coalesced NOTIFY per batch for the others; no triggers), consumers poll from their cursor on every wake *and* on the timer
  - **Critical**: LISTEN/NOTIFY cannot guarantee event delivery (lost on connection drop, no backlog) - the poll is the only data path
  - Workflow orchestration requires guaranteed delivery (missed events = hung workflows)
  - Only polling and logical replication provide delivery guarantees
- **The orchestrator is parallel across workflows and serial within one**: a poller dispatches events to partitions by workflow id (`KRUXIAFLOW_ORCHESTRATOR_PARTITIONS`, default 8); the durable cursor follows the resolved prefix of a bounded in-flight window, so every event handler must stay replay-idempotent
- **Auth uses custom JWT provider** (not external IdP like Auth0/Okta)
- **ActivityQueue uses PostgreSQL** with FOR UPDATE SKIP LOCKED for safe concurrency

**Post-MVP Options**:
- AuthenticationService → Auth0, Okta
- ActivityQueue → AWS SQS, RabbitMQ, Redis (for >50k activities/sec or managed service)
- EventSource → Kafka/Redpanda/WarpStream (>100k events/sec), NATS JetStream (<1ms latency), Logical Replication
- WorkflowStorage → S3-compatible storage, Filesystem

**Never Use**:
- ❌ LISTEN/NOTIFY as the delivery path for workflow events; it is a wake-up only, and every consumer must be correct with it disabled

### Configuration

- **Environment variables and CLI parameters only** - no .env files, TOML, or config files
- CLI parameters take precedence over environment variables
- All services configurable via `KRUXIAFLOW_*` environment variables

### Optimization Scope

- **MVP focus**: Standard event-driven DAG evaluation, ~1ms orchestration latency
- **Do not discuss**: Compiled workflow optimizations (post-MVP feature)
- **Target performance**: >1,000 workflows/sec via PostgreSQL query optimization

## Code Standards

### Database

- Use sqlx for all database access
- Leverage compile-time query validation
- Store most queries as PostgreSQL stored procedures
- Use prepared statements for hot paths
- Aggressive vacuuming of completed activities

### Async Rust

- Use Tokio as async runtime
- Axum for HTTP/WebSocket server
- All I/O should be async
- Services should be stateless where possible

### Error Handling

- Return `Result<T>` for all fallible operations
- Use custom error types with context
- Never panic in production code paths

## Documentation

- Keep docs in `docs/` directory
- Use Mermaid for all diagrams
- Update architecture.md when making architectural changes
- Document service interfaces clearly
- When creating implementation plans (in docs/implementation), don't write a first draft of the code; instead, describe what has to be built in terms of the requirements and the architecture.
- When implementing code, always refer to docs/architecture.md in addition to the specific requirements of the current implementation. Update any corresponding docs/implementation document with information about what has been implemented and the completion status of each part of the plan.
- Test cases should always be added to cover any new behavior.
- When we decide to postpone an epic/feature/story to post-MVP, update docs/post-mvp.md to include it.
- align markdown tables