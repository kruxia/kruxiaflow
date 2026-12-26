# Post-MVP

Features and work that have been deliberately postponed. Each entry says what was postponed, why, and what a later design has to settle.

## Dividing orchestration between processes

**Postponed:** 2026-11-09, with parallel event processing inside one orchestrator process (`docs/implementation/2026-11-09-parallel-orchestrator.md`, §2.7).

**Today:** one orchestrator process handles events of different workflows concurrently in its partitions. Two orchestrator processes share one consumer and each handles every event; the handlers are idempotent, so that is safe, but it does not divide the work.

**The idea:** the same partitioning across processes. K consumers, each reading only the workflows whose hash falls in its share and keeping its own durable cursor, each running its own in-process partitions.

**What a design has to settle:**

- A workflow hash that is stable across processes and releases (the in-process one only has to be stable for the life of a process).
- Consumer naming, and how a process learns K and its share.
- Changing K: new consumers must start from the lowest cursor of the old ones, which replays events (safe, the handlers are idempotent) and must be bounded.
- Reading a share efficiently: a filter on the hash in the poll, or an indexed partition column on `workflow_events`.
- What takes over a share when its process dies.

**Why not now:** in-process partitions remove the limit the benchmarks showed (the serial orchestrator). With eight partitions throughput no longer rises with more, so the orchestrator is not what limits a single node; what does has not been measured, and that measurement should come before this work.

## Retention of workflow files

**Postponed:** 2026-12-23, with the routes that delete a workflow's files ([#64](https://github.com/kruxia/kruxiaflow/issues/64)).

**Today:** Kruxia Flow keeps every file a workflow writes until a client deletes it: one file with `DELETE /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}`, or all of a workflow's with `DELETE /api/v1/workflows/{workflow_id}/files`. A client that wants a retention period keeps it itself. Through 0.14.0 `docs/architecture.md` described a retention period, a background job and `KRUXIAFLOW_ARTIFACT_RETENTION_DAYS`; none of them was ever built.

**The idea:** a retention period for files, and a background job that removes the files of workflows that ended longer ago than that.

**What a design has to settle:**

- Whether files are the right unit. Nothing else of a workflow is ever removed either: its row, its events, its activities and its cost rows are kept for good. Files that expire while outputs still name them leave a workflow that reads as complete and cannot be read in full; retention of the whole workflow may be the better feature.
- Where the period is set: a server default, a definition's setting, a value given at submission, or all three, and which of them wins.
- What it counts from: the workflow's end, or each file's upload. A workflow that waits on a signal for a month has files a month old and still needs them.
- Which process runs the job, and how two servers are kept from running it at once.
- What a download of an expired file answers, so that a client can tell "expired" from "never written".
- With the s3 provider, whether the bucket's own lifecycle rule should do the work, with the rows removed to match.

**Why not now:** the client that asked keeps its own retention and needs only the routes. A period chosen by the engine would be a guess at what other clients want, and a deleted file cannot be brought back.
