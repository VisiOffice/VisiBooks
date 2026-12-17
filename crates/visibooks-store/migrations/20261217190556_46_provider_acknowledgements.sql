-- Issue #46: Provider status acknowledgements for feed health.
--
-- In Rails, acknowledgements were mutated into `imported_transactions.raw_payload`
-- under a `visibooks` key. Per issue #46 ("Don't carry over"), we store them as
-- append-only side records so `raw_payload` remains verbatim what the provider
-- reported, and every sign-off (actor, note, exact provider status + amount)
-- stays auditable even if the provider later changes its verdict again.

CREATE TABLE provider_acknowledgements (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    imported_transaction_id uuid NOT NULL,
    provider_status text NOT NULL CHECK (length(btrim(provider_status)) > 0),
    provider_amount_cents bigint,
    note text NOT NULL CHECK (length(btrim(note)) >= 5 AND length(note) <= 1000),
    actor_kind text NOT NULL CHECK (actor_kind IN ('person', 'agent', 'system')),
    actor_id uuid,
    acknowledged_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL,

    CONSTRAINT provider_acknowledgements_txn_fk FOREIGN KEY (company_id, imported_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT provider_acknowledgements_actor_consistency CHECK (
        actor_id IS NULL OR actor_kind IN ('person', 'agent')
    )
);

CREATE INDEX provider_acknowledgements_company_txn
    ON provider_acknowledgements (company_id, imported_transaction_id, acknowledged_at DESC, id DESC);

CREATE FUNCTION provider_acknowledgements_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'provider_acknowledgements are append-only and cannot be modified or deleted'
        USING ERRCODE = 'check_violation', CONSTRAINT = 'provider_acknowledgements_append_only';
END $$;

CREATE TRIGGER provider_acknowledgements_01_append_only
    BEFORE UPDATE OR DELETE ON provider_acknowledgements
    FOR EACH ROW EXECUTE FUNCTION provider_acknowledgements_append_only();

SELECT visibooks_enable_rls('provider_acknowledgements');
