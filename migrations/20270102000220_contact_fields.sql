-- Fields that a tenant adds to its contacts. The values are in contacts.custom_fields under the ID
-- of the definition, so a new field never inherits the values of a deleted one with the same key.
CREATE TABLE contact_field_definitions (
    id          uuid PRIMARY KEY,
    tenant_id   uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    key         text NOT NULL CHECK (key ~ '^[a-z][a-z0-9_]{0,49}$'),
    label       text NOT NULL CHECK (char_length(label) BETWEEN 1 AND 100),
    type        text NOT NULL CHECK (type IN ('text', 'number', 'date', 'choice', 'boolean')),
    options     text[] NOT NULL DEFAULT '{}'
                CHECK (cardinality(options) <= 100 AND array_position(options, NULL) IS NULL),
    required    boolean NOT NULL DEFAULT false,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    CHECK ((type = 'choice') = (cardinality(options) > 0)),
    UNIQUE (tenant_id, key),
    UNIQUE (tenant_id, id)
);

ALTER TABLE contact_field_definitions ENABLE ROW LEVEL SECURITY;
ALTER TABLE contact_field_definitions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON contact_field_definitions
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON contact_field_definitions
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');
