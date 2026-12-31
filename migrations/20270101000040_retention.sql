-- How long a tenant keeps message contents and what is known about messages.
-- See docs/adr/0009-content-encryption-retention.md.

-- No row = the defaults: contents 90 days, metadata 730 days.
CREATE TABLE retention_settings (
    tenant_id      uuid PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    contents_days  integer NOT NULL CHECK (contents_days BETWEEN 1 AND 3650),
    metadata_days  integer NOT NULL CHECK (metadata_days BETWEEN 1 AND 3650),
    -- Nothing is removed before this. NULL = at once.
    deletion_starts_at timestamptz,
    created_at     timestamptz NOT NULL DEFAULT now(),
    updated_at     timestamptz NOT NULL DEFAULT now(),
    CHECK (contents_days <= metadata_days)
);
-- Tenants from before this migration get 30 days to choose their periods.
SELECT set_config('app.platform', 'on', true);
INSERT INTO retention_settings (tenant_id, contents_days, metadata_days, deletion_starts_at)
SELECT id, 90, 730, now() + interval '30 days' FROM tenants;
ALTER TABLE retention_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE retention_settings FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON retention_settings
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON retention_settings
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');

-- A message has contents until they are removed, and one that is still to be sent always has them.
ALTER TABLE messages
    ADD COLUMN contents_removed_at timestamptz,
    DROP CONSTRAINT messages_one_payload,
    ADD CONSTRAINT messages_contents CHECK (
        CASE WHEN contents_removed_at IS NULL
             THEN num_nonnulls(payload, encrypted_payload) = 1
             ELSE num_nonnulls(payload, encrypted_payload, sender_name, encrypted_sender_name,
                               media_id) = 0
                  AND status NOT IN ('QUEUED', 'PROCESSING')
        END);

-- A message that a queued one replies or reacts to is kept until that one was sent. The target of a
-- reaction is otherwise only in its encrypted contents. It stays unknown for reactions that are
-- queued by now: they expire long before anything is removed.
ALTER TABLE messages ADD COLUMN reaction_to_message_id uuid;
CREATE INDEX messages_pending_reply_idx ON messages (tenant_id, reply_to_message_id)
    WHERE status IN ('QUEUED', 'PROCESSING') AND reply_to_message_id IS NOT NULL;
CREATE INDEX messages_pending_reaction_idx ON messages (tenant_id, reaction_to_message_id)
    WHERE status IN ('QUEUED', 'PROCESSING') AND reaction_to_message_id IS NOT NULL;

-- The name of a contact is as old as the message that brought it, however long others follow.
ALTER TABLE conversations ADD COLUMN display_name_at timestamptz;
UPDATE conversations c
SET display_name_at = COALESCE(
    (SELECT max(m.created_at) FROM messages m
     WHERE m.tenant_id = c.tenant_id AND m.conversation_id = c.id AND m.direction = 'inbound'
       AND (m.sender_name IS NOT NULL OR m.encrypted_sender_name IS NOT NULL)),
    c.created_at)
WHERE display_name IS NOT NULL OR encrypted_display_name IS NOT NULL;
SELECT set_config('app.platform', '', true);

-- What is due, per tenant and oldest first.
CREATE INDEX messages_age_idx ON messages (tenant_id, created_at);
CREATE INDEX messages_contents_age_idx ON messages (tenant_id, created_at)
    WHERE contents_removed_at IS NULL;
CREATE INDEX conversations_age_idx ON conversations (tenant_id, last_message_at);
CREATE INDEX conversations_name_age_idx
    ON conversations (tenant_id, COALESCE(display_name_at, created_at))
    WHERE display_name IS NOT NULL OR encrypted_display_name IS NOT NULL;
-- Files in use are looked at again from time to time, across tenants.
CREATE INDEX media_files_kept_idx ON media_files (kept_at) WHERE status = 'READY';
CREATE INDEX media_files_deleted_age_idx ON media_files (tenant_id, created_at)
    WHERE status = 'DELETED';
