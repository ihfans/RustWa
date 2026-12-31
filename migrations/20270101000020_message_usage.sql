-- Outbound messages accepted per tenant and calendar month (UTC), for the message quota.
--
-- A counter instead of count(*) over messages: it is read and changed with every request that
-- queues messages. It is counted whether or not a limit is set. Old months stay as history.

CREATE TABLE message_usage (
    tenant_id   uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    -- First day of the month.
    period      date NOT NULL CHECK (extract(day FROM period) = 1),
    messages    bigint NOT NULL CHECK (messages >= 0),
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, period)
);

-- The current month so far. The migrator role is subject to forced RLS on messages: without this
-- setting, which ends with the transaction, it would silently see no rows.
SELECT set_config('app.platform', 'on', true);
INSERT INTO message_usage (tenant_id, period, messages)
SELECT tenant_id, date_trunc('month', now() AT TIME ZONE 'UTC')::date, count(*)
FROM messages
WHERE direction = 'outbound'
  AND created_at >= date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
GROUP BY tenant_id;
SELECT set_config('app.platform', '', true);

ALTER TABLE message_usage ENABLE ROW LEVEL SECURITY;
ALTER TABLE message_usage FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON message_usage
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON message_usage
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');
