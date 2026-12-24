-- A cancelled workflow releases its unique_key, as a failed one does: the
-- submission can be made again under the same key. At most one workflow that
-- is neither failed nor cancelled can hold a key.
DROP INDEX idx_workflows_unique_key_active;

CREATE UNIQUE INDEX idx_workflows_unique_key_active
ON workflows(unique_key)
WHERE unique_key IS NOT NULL AND status NOT IN ('failed', 'cancelled');
