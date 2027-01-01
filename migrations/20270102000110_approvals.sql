-- Requests that a second person has to approve before they take effect.
--
-- The rules that matter most hold here too, not only in the application: nobody approves their own
-- request, what was requested never changes, and a request is decided once.

CREATE TABLE approvals (
    id               uuid PRIMARY KEY,
    -- NULL: a request about the whole instance.
    tenant_id        uuid REFERENCES tenants (id) ON DELETE CASCADE,
    action           text NOT NULL CHECK (action ~ '^[a-z0-9_]+(\.[a-z0-9_]+)*$'
                                          AND char_length(action) <= 64),
    -- What the approver sees and what is executed. Never a secret.
    payload          jsonb NOT NULL CHECK (jsonb_typeof(payload) = 'object'
                                           AND octet_length(payload::text) <= 8192),
    -- Why it is requested.
    reason           text NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 500),
    requested_by     uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    status           text NOT NULL DEFAULT 'pending' CHECK (status IN
                         ('pending', 'approved', 'rejected', 'cancelled', 'expired')),
    approved_by      uuid REFERENCES users (id) ON DELETE SET NULL,
    rejected_by      uuid REFERENCES users (id) ON DELETE SET NULL,
    decision_reason  text CHECK (char_length(decision_reason) BETWEEN 1 AND 500),
    decided_at       timestamptz,
    created_at       timestamptz NOT NULL DEFAULT now(),
    expires_at       timestamptz NOT NULL,
    CONSTRAINT approvals_two_people CHECK (approved_by <> requested_by AND rejected_by <> requested_by),
    CONSTRAINT approvals_decision CHECK (
        (approved_by IS NULL OR status = 'approved')
        AND (rejected_by IS NULL OR status = 'rejected')
        AND (decided_at IS NULL) = (status = 'pending')),
    CONSTRAINT approvals_lifetime CHECK (
        expires_at > created_at AND expires_at <= created_at + interval '7 days')
);
CREATE INDEX approvals_tenant_idx ON approvals (tenant_id, id DESC);
CREATE INDEX approvals_requester_idx ON approvals (requested_by);
CREATE INDEX approvals_due_idx ON approvals (expires_at) WHERE status = 'pending';
-- One open request for temporary rights per person.
CREATE UNIQUE INDEX approvals_one_open_elevation_key ON approvals (requested_by)
    WHERE status = 'pending' AND action = 'platform.access.elevate';

CREATE FUNCTION approvals_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.status <> 'pending' THEN
            RAISE EXCEPTION 'a request starts as pending' USING ERRCODE = 'insufficient_privilege';
        END IF;
        RETURN NEW;
    END IF;
    IF (NEW.id, NEW.tenant_id, NEW.action, NEW.payload, NEW.reason, NEW.requested_by,
        NEW.created_at, NEW.expires_at)
       IS DISTINCT FROM
       (OLD.id, OLD.tenant_id, OLD.action, OLD.payload, OLD.reason, OLD.requested_by,
        OLD.created_at, OLD.expires_at) THEN
        RAISE EXCEPTION 'a request cannot be changed' USING ERRCODE = 'insufficient_privilege';
    END IF;
    IF OLD.status <> 'pending' THEN
        -- Only the reference to a deleted account may go away.
        IF (NEW.status, NEW.decision_reason, NEW.decided_at)
               IS DISTINCT FROM (OLD.status, OLD.decision_reason, OLD.decided_at)
           OR (NEW.approved_by IS NOT NULL AND NEW.approved_by IS DISTINCT FROM OLD.approved_by)
           OR (NEW.rejected_by IS NOT NULL AND NEW.rejected_by IS DISTINCT FROM OLD.rejected_by)
        THEN
            RAISE EXCEPTION 'a request is decided once' USING ERRCODE = 'insufficient_privilege';
        END IF;
    ELSIF NEW.status = 'approved'
          AND (NEW.approved_by IS NULL OR OLD.expires_at <= clock_timestamp()) THEN
        RAISE EXCEPTION 'an approval needs an approver, in time'
            USING ERRCODE = 'insufficient_privilege';
    ELSIF NEW.status = 'rejected' AND NEW.rejected_by IS NULL THEN
        RAISE EXCEPTION 'a rejection needs a person' USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER approvals_guard BEFORE INSERT OR UPDATE ON approvals
    FOR EACH ROW EXECUTE FUNCTION approvals_guard();

ALTER TABLE approvals ENABLE ROW LEVEL SECURITY;
ALTER TABLE approvals FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON approvals
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY platform_access ON approvals
    USING (NULLIF(current_setting('app.platform', true), '') = 'on')
    WITH CHECK (NULLIF(current_setting('app.platform', true), '') = 'on');
