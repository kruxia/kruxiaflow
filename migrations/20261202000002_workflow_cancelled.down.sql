-- PostgreSQL cannot remove a value from an enum type. 'cancelled' and
-- 'WorkflowCancelled' stay in their types; earlier versions never write them.
-- Workflows already cancelled keep the status, which those versions cannot
-- read: fail them first if they must stay readable.
UPDATE workflows
SET status = 'failed',
    error_message = COALESCE(error_message, 'Workflow cancelled')
WHERE status = 'cancelled';

DELETE FROM workflow_events WHERE event_type = 'WorkflowCancelled';
