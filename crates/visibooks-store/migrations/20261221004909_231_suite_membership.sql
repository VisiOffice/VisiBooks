-- Issue #231: Suite membership webhook deduplication, agent key review flagging,
-- and pending grants keyed by suite invitation id.

-- Installation-wide dedupe table for signed suite membership webhooks.
-- Intentionally has no company_id (and no per-company RLS) because a webhook
-- delivery is scoped to an organisation, which may own zero, one, or many
-- companies.
CREATE TABLE suite_webhook_events (
    id uuid PRIMARY KEY,
    event_type text NOT NULL,
    organisation_id uuid NOT NULL,
    occurred_at timestamptz NOT NULL,
    received_at timestamptz NOT NULL
);
CREATE INDEX suite_webhook_events_received_at
    ON suite_webhook_events (received_at);

-- Flag remaining company agent keys for owner review when a member leaves.
ALTER TABLE agent_keys
    ADD COLUMN review_flagged_at timestamptz,
    ADD COLUMN review_reason text;

-- Pending company grants created via `grant.invite` while waiting for the
-- invitee to accept the suite organisation invitation and sign in.
CREATE TABLE pending_grants (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    organisation_id uuid NOT NULL,
    invitation_id uuid NOT NULL,
    email text NOT NULL,
    role text NOT NULL CHECK (role IN ('viewer', 'accountant', 'admin', 'owner')),
    invited_by uuid NOT NULL REFERENCES people(id),
    expires_at timestamptz,
    accepted_at timestamptz,
    accepted_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    UNIQUE (company_id, invitation_id)
);
CREATE INDEX pending_grants_company_invitation
    ON pending_grants (company_id, invitation_id);
CREATE INDEX pending_grants_company_email
    ON pending_grants (company_id, lower(email));
SELECT visibooks_enable_rls('pending_grants');
