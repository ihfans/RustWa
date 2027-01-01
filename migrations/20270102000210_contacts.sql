-- Contacts of a tenant and how they are recognised.
-- What is readable here and what is encrypted: docs/adr/0010-contact-data-encryption.md.

-- No row = the country of the tenant itself.
CREATE TABLE contact_settings (
    tenant_id        uuid PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    -- Numbers without a country code belong to this country.
    default_country  text NOT NULL CHECK (default_country ~ '^[A-Z]{2}$'),
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE contacts (
    id                  uuid PRIMARY KEY,
    tenant_id           uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    -- Copies of the identities of these types, NULL without one.
    phone_e164          text CHECK (phone_e164 ~ '^[+][1-9][0-9]{6,14}$'),
    email               text CHECK (char_length(email) BETWEEN 3 AND 254),
    name                text CHECK (char_length(name) BETWEEN 1 AND 200),
    nickname            text CHECK (char_length(nickname) BETWEEN 1 AND 100),
    company             text CHECK (char_length(company) BETWEEN 1 AND 200),
    job_title           text CHECK (char_length(job_title) BETWEEN 1 AND 100),
    country             text CHECK (country ~ '^[A-Z]{2}$'),
    city                text CHECK (char_length(city) BETWEEN 1 AND 100),
    locale              text CHECK (char_length(locale) BETWEEN 2 AND 35),
    timezone            text CHECK (char_length(timezone) BETWEEN 1 AND 64),
    -- Derived from the country. A zone that somebody entered is never replaced.
    timezone_guessed    boolean NOT NULL DEFAULT false,
    birthday            date,
    -- Free text, encrypted with the data key of the tenant. 58 bytes longer than the text.
    encrypted_notes     bytea CHECK (octet_length(encrypted_notes) BETWEEN 58 AND 20000 + 58),
    source              text NOT NULL
                        CHECK (source IN ('manual', 'api', 'import', 'inbound', 'form', 'integration')),
    status              text NOT NULL DEFAULT 'active'
                        CHECK (status IN ('active', 'blocked', 'invalid')),
    consent_status      text NOT NULL DEFAULT 'unknown'
                        CHECK (consent_status IN ('opted_in', 'opted_out', 'unknown')),
    consent_updated_at  timestamptz,
    -- ID of the field definition -> value. Values of deleted definitions may remain here; readers
    -- ignore them, and the next change of the custom fields drops them.
    custom_fields       jsonb NOT NULL DEFAULT '{}'::jsonb
                        CHECK (jsonb_typeof(custom_fields) = 'object'
                               AND octet_length(custom_fields::text) <= 32768),
    deleted_at          timestamptz,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    CHECK (NOT timezone_guessed OR timezone IS NOT NULL),
    CHECK (consent_status = 'unknown' OR consent_updated_at IS NOT NULL),
    -- Target for composite foreign keys.
    UNIQUE (tenant_id, id)
);
-- Second line of defence; contact_identities decides first.
CREATE UNIQUE INDEX contacts_phone_idx ON contacts (tenant_id, phone_e164)
    WHERE phone_e164 IS NOT NULL AND deleted_at IS NULL;
CREATE INDEX contacts_list_idx ON contacts (tenant_id, id) WHERE deleted_at IS NULL;
CREATE INDEX contacts_status_idx ON contacts (tenant_id, status, id) WHERE deleted_at IS NULL;

-- What makes a contact recognisable. Deleted together with the contact, also when that is only
-- marked as deleted, so that a new contact can have them.
CREATE TABLE contact_identities (
    id          uuid PRIMARY KEY,
    tenant_id   uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    contact_id  uuid NOT NULL,
    type        text NOT NULL
                CHECK (type IN ('phone_e164', 'wa_id', 'bsuid', 'username', 'email', 'external')),
    value       text NOT NULL CHECK (char_length(value) BETWEEN 1 AND 255),
    -- Which system an external ID comes from: two systems may use the same ID.
    provider    text CHECK (char_length(provider) BETWEEN 1 AND 64),
    created_at  timestamptz NOT NULL DEFAULT now(),
    CHECK (provider IS NULL OR type = 'external'),
    CONSTRAINT contact_identities_key UNIQUE NULLS NOT DISTINCT (tenant_id, type, value, provider),
    -- Deferred: identities are claimed before the contact is written.
    FOREIGN KEY (tenant_id, contact_id) REFERENCES contacts (tenant_id, id)
        ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
);
CREATE INDEX contact_identities_contact_idx ON contact_identities (tenant_id, contact_id);

-- Words of names, numbers, and addresses in lower case, to find contacts by how those begin.
-- An index on contacts cannot do that: with row-level security PostgreSQL uses an index only for
-- leakproof operators, which LIKE and the trigram and array operators are not. Comparing text is.
CREATE TABLE contact_search_terms (
    tenant_id   uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    term        text COLLATE "C" NOT NULL CHECK (char_length(term) BETWEEN 1 AND 64),
    contact_id  uuid NOT NULL,
    PRIMARY KEY (tenant_id, term, contact_id),
    FOREIGN KEY (tenant_id, contact_id) REFERENCES contacts (tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX contact_search_terms_contact_idx ON contact_search_terms (tenant_id, contact_id);

ALTER TABLE contact_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE contact_settings FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON contact_settings
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON contact_settings
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');

ALTER TABLE contacts ENABLE ROW LEVEL SECURITY;
ALTER TABLE contacts FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON contacts
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON contacts
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');

ALTER TABLE contact_identities ENABLE ROW LEVEL SECURITY;
ALTER TABLE contact_identities FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON contact_identities
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON contact_identities
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');

ALTER TABLE contact_search_terms ENABLE ROW LEVEL SECURITY;
ALTER TABLE contact_search_terms FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON contact_search_terms
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON contact_search_terms
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');
