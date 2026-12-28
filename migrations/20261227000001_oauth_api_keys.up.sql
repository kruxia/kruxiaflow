-- API keys: long-lived credentials for clients that send one fixed
-- Authorization header (an MCP client's configuration, a script). A key is
-- accepted wherever an access token is, until it is revoked or expires.

CREATE TABLE oauth_api_keys (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    name TEXT NOT NULL,
    key_hash TEXT UNIQUE NOT NULL,  -- SHA-256 of the key; the key itself is never stored
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at TIMESTAMPTZ,         -- NULL: no expiry
    revoked_at TIMESTAMPTZ
);

-- One key in use per name. A revoked key keeps its row (the name is what
-- audit fields record) and frees the name for a new key.
CREATE UNIQUE INDEX idx_oauth_api_keys_name_in_use
    ON oauth_api_keys (name)
    WHERE revoked_at IS NULL;
