-- Temporary platform rights. Each grant comes from one approved request.

CREATE TABLE access_grants (
    id             uuid PRIMARY KEY,
    approval_id    uuid NOT NULL UNIQUE REFERENCES approvals (id) ON DELETE CASCADE,
    user_id        uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- Never platform_owner: owners decide about grants.
    role           text NOT NULL CHECK (role = 'platform_admin'),
    reason         text NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 500),
    granted_by     uuid REFERENCES users (id) ON DELETE SET NULL,
    starts_at      timestamptz NOT NULL,
    expires_at     timestamptz NOT NULL,
    revoked_at     timestamptz,
    -- NULL with a revoked_at: ended together with the membership or the account.
    revoked_by     uuid REFERENCES users (id) ON DELETE SET NULL,
    revoke_reason  text CHECK (char_length(revoke_reason) BETWEEN 1 AND 500),
    created_at     timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT access_grants_two_people CHECK (granted_by <> user_id),
    CONSTRAINT access_grants_lifetime CHECK (
        expires_at > starts_at AND expires_at <= starts_at + interval '4 hours'),
    CONSTRAINT access_grants_revocation CHECK (
        revoked_at IS NOT NULL OR (revoked_by IS NULL AND revoke_reason IS NULL))
);
CREATE INDEX access_grants_user_idx ON access_grants (user_id, expires_at);

CREATE FUNCTION access_grants_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.revoked_at IS NOT NULL OR NEW.starts_at > clock_timestamp() OR NOT EXISTS (
            SELECT 1 FROM approvals a
            WHERE a.id = NEW.approval_id AND a.tenant_id IS NULL
              AND a.action = 'platform.access.elevate' AND a.status = 'approved'
              AND a.requested_by = NEW.user_id AND a.approved_by = NEW.granted_by) THEN
            RAISE EXCEPTION 'a grant needs its approved request'
                USING ERRCODE = 'insufficient_privilege';
        END IF;
        RETURN NEW;
    END IF;
    IF (NEW.id, NEW.approval_id, NEW.user_id, NEW.role, NEW.reason, NEW.starts_at, NEW.expires_at,
        NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.approval_id, OLD.user_id, OLD.role, OLD.reason, OLD.starts_at, OLD.expires_at,
        OLD.created_at)
       OR (NEW.granted_by IS NOT NULL AND NEW.granted_by IS DISTINCT FROM OLD.granted_by)
       OR (OLD.revoked_at IS NOT NULL
           AND ((NEW.revoked_at, NEW.revoke_reason)
                    IS DISTINCT FROM (OLD.revoked_at, OLD.revoke_reason)
                OR (NEW.revoked_by IS NOT NULL AND NEW.revoked_by IS DISTINCT FROM OLD.revoked_by)))
    THEN
        RAISE EXCEPTION 'a grant can only be revoked' USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER access_grants_guard BEFORE INSERT OR UPDATE ON access_grants
    FOR EACH ROW EXECUTE FUNCTION access_grants_guard();

-- Losing a platform role or the account ends temporary rights for good. Getting the role back
-- within the time of a grant must not bring it back.
CREATE FUNCTION access_grants_end_with_membership() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE access_grants SET revoked_at = clock_timestamp()
    WHERE user_id = OLD.user_id AND revoked_at IS NULL AND expires_at > clock_timestamp();
    RETURN NULL;
END;
$$;
CREATE TRIGGER access_grants_end AFTER DELETE OR UPDATE OF user_id, role ON platform_memberships
    FOR EACH ROW EXECUTE FUNCTION access_grants_end_with_membership();

CREATE FUNCTION access_grants_end_with_account() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE access_grants SET revoked_at = clock_timestamp()
    WHERE user_id = OLD.id AND revoked_at IS NULL AND expires_at > clock_timestamp();
    RETURN NULL;
END;
$$;
CREATE TRIGGER access_grants_end AFTER UPDATE OF status ON users
    FOR EACH ROW WHEN (NEW.status <> 'active')
    EXECUTE FUNCTION access_grants_end_with_account();

ALTER TABLE access_grants ENABLE ROW LEVEL SECURITY;
ALTER TABLE access_grants FORCE ROW LEVEL SECURITY;
CREATE POLICY platform_access ON access_grants
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');
