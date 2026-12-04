-- A wait for a signal can have no timeout (#70): `wait_for_signal` without
-- `timeout_seconds`. Such a wait has no deadline, so timeout_at is NULL and
-- the expiry checker, which reads `timeout_at <= now`, never picks it. It ends
-- when its signal arrives, or is removed when its workflow ends.
ALTER TABLE activity_event_subscriptions ALTER COLUMN timeout_at DROP NOT NULL;

COMMENT ON COLUMN activity_event_subscriptions.timeout_at IS 'When to timeout if no signal received; NULL for a wait with no timeout';
COMMENT ON COLUMN activity_event_subscriptions.on_timeout IS 'Action when timeout occurs: continue (run activity), skip, or fail; not used when timeout_at is NULL';
