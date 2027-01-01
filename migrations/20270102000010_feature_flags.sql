-- Settings that platform staff change while the instance runs. The first ones are the kill
-- switches of the providers: key `provider.<type>`, where anything but `true` means off.
--
-- A flag without a row has its default, which is "on" for a kill switch. What a flag of one tenant
-- means next to the global one is up to the reader; a provider is off when either is off.
-- Another scope, such as a plan, needs its own nullable reference and a wider check.

CREATE TABLE feature_flags (
    id          uuid PRIMARY KEY,
    key         text NOT NULL CHECK (key ~ '^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)*$'
                                     AND char_length(key) <= 100),
    scope       text NOT NULL CHECK (scope IN ('global', 'tenant')),
    -- Set for the scope `tenant` only. A reference, so that no flag outlives its tenant.
    tenant_id   uuid REFERENCES tenants (id) ON DELETE CASCADE,
    value       jsonb NOT NULL CHECK (octet_length(value::text) <= 4096),
    updated_by  uuid REFERENCES users (id) ON DELETE SET NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    CHECK ((scope = 'tenant') = (tenant_id IS NOT NULL)),
    CHECK (key NOT LIKE 'provider.%' OR jsonb_typeof(value) = 'boolean'),
    UNIQUE NULLS NOT DISTINCT (tenant_id, key)
);

-- A tenant can read its own flags and never write any: they are platform decisions.
ALTER TABLE feature_flags ENABLE ROW LEVEL SECURITY;
ALTER TABLE feature_flags FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_read ON feature_flags FOR SELECT
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON feature_flags
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');
