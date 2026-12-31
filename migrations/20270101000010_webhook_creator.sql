-- Who created a webhook. It belongs to the tenant and keeps working after that person leaves, but
-- the tenant is told about it then.

-- For a webhook created with an API key: whoever created the key.
ALTER TABLE webhooks ADD COLUMN created_by uuid REFERENCES users (id) ON DELETE SET NULL;

-- Fill it in from the audit log. Audit entries hold IDs the way the API shows them: a prefix and
-- the 128 bits, padded to 130, as 26 characters of Crockford base32.
CREATE FUNCTION webhook_creator_public_id(prefix text, id uuid) RETURNS text
LANGUAGE sql IMMUTABLE AS $$
    SELECT prefix || '_' || string_agg(
               substr('0123456789ABCDEFGHJKMNPQRSTVWXYZ',
                      substring(b.bits FROM i * 5 + 1 FOR 5)::bit(5)::integer + 1, 1),
               '' ORDER BY i)
    FROM (SELECT B'00' || ('x' || replace(id::text, '-', ''))::bit(128) AS bits) b,
         generate_series(0, 25) AS i
$$;

-- The owner of the tables is subject to row-level security too. Only for this transaction.
SELECT set_config('app.platform', 'on', true);

UPDATE webhooks w SET created_by = u.id
FROM audit_logs l, users u
WHERE l.action = 'webhook.created' AND l.actor_type = 'user'
  AND l.tenant_id = w.tenant_id
  AND l.resource_id = webhook_creator_public_id('whk', w.id)
  AND l.actor_id = webhook_creator_public_id('usr', u.id);

UPDATE webhooks w SET created_by = k.created_by
FROM audit_logs l, api_keys k
WHERE l.action = 'webhook.created' AND l.actor_type = 'api_key'
  AND l.tenant_id = w.tenant_id AND k.tenant_id = w.tenant_id
  AND l.resource_id = webhook_creator_public_id('whk', w.id)
  AND l.actor_id = webhook_creator_public_id('key', k.id);

SELECT set_config('app.platform', '', true);
DROP FUNCTION webhook_creator_public_id(text, uuid);

CREATE INDEX webhooks_creator_idx ON webhooks (tenant_id, created_by);

-- As with API keys: the tenant can still see who created a webhook it has.
CREATE POLICY webhook_creator_read ON users FOR SELECT
    USING (EXISTS (
        SELECT 1 FROM webhooks w
        WHERE w.created_by = users.id AND w.deleted_at IS NULL
          AND w.tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid
    ));

ALTER TABLE notifications DROP CONSTRAINT notifications_event_type_check;
ALTER TABLE notifications ADD CONSTRAINT notifications_event_type_check CHECK (event_type IN (
    'session.disconnected', 'session.action_required', 'session.recovered',
    'webhook.disabled', 'webhook.creator_removed'));
