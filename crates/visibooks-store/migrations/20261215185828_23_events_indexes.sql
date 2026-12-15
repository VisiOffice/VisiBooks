-- Supporting indexes for filtering the event log by kind and timestamp (`since`).
CREATE INDEX events_company_kind ON events (company_id, kind, id DESC);
CREATE INDEX events_company_created_at ON events (company_id, created_at DESC, id DESC);
