-- A workflow can be cancelled: `POST /api/v1/workflows/:id/cancel` publishes
-- WorkflowCancelled, and the orchestrator ends the workflow with the status
-- 'cancelled'. Nothing more is scheduled, unclaimed queued activities are
-- withdrawn and open signal waits are closed; activities already running
-- finish on their own.
--
-- The new values are only added here. PostgreSQL does not let a transaction
-- use an enum value it has added, so what uses them is in the next migration.
ALTER TYPE workflow_status ADD VALUE IF NOT EXISTS 'cancelled';
ALTER TYPE workflow_event_type ADD VALUE IF NOT EXISTS 'WorkflowCancelled';
