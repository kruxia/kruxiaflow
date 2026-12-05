-- Cancelled workflows hold their keys again. Where a cancelled workflow
-- shares its key with a later submission, the index cannot be built until
-- one of them gives the key up: clear it on the cancelled one.
UPDATE workflows w
SET unique_key = NULL
WHERE w.status = 'cancelled'
  AND w.unique_key IS NOT NULL
  AND EXISTS (
      SELECT 1 FROM workflows o
      WHERE o.unique_key = w.unique_key AND o.id <> w.id AND o.status <> 'failed'
  );

DROP INDEX idx_workflows_unique_key_active;

CREATE UNIQUE INDEX idx_workflows_unique_key_active
ON workflows(unique_key)
WHERE unique_key IS NOT NULL AND status <> 'failed';
