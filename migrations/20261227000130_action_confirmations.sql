-- Confirmations that an API key has to repeat before a destructive action. One is open at a time
-- per key, action and resource, so asking again replaces it.

CREATE TABLE action_confirmations (
    tenant_id    uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    api_key_id   uuid NOT NULL REFERENCES api_keys (id) ON DELETE CASCADE,
    action       text NOT NULL CHECK (char_length(action) BETWEEN 1 AND 64),
    -- No foreign key: it can be any kind of resource.
    resource_id  uuid NOT NULL,
    -- SHA-256. The token itself is only in the answer.
    token_hash   bytea NOT NULL CHECK (octet_length(token_hash) = 32),
    expires_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, api_key_id, action, resource_id)
);
CREATE INDEX action_confirmations_key_idx ON action_confirmations (api_key_id);

ALTER TABLE action_confirmations ENABLE ROW LEVEL SECURITY;
ALTER TABLE action_confirmations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON action_confirmations
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON action_confirmations
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');
