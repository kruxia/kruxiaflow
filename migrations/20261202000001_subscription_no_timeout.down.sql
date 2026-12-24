-- Waits with no timeout cannot be kept: give those still open a deadline far
-- enough away that they go on waiting.
UPDATE activity_event_subscriptions
SET timeout_at = created_at + INTERVAL '100 years'
WHERE timeout_at IS NULL;

ALTER TABLE activity_event_subscriptions ALTER COLUMN timeout_at SET NOT NULL;

COMMENT ON COLUMN activity_event_subscriptions.timeout_at IS 'When to timeout if no signal received';
COMMENT ON COLUMN activity_event_subscriptions.on_timeout IS 'Action when timeout occurs: continue (run activity), skip, or fail';
