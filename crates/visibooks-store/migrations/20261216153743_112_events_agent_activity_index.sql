-- Issue #112: Supporting indexes for agent.activity queries filtered by actor_kind = 'agent'.
CREATE INDEX events_company_agent_activity
    ON events (company_id, id DESC)
    WHERE actor_kind = 'agent';
CREATE INDEX events_company_agent_key_activity
    ON events (company_id, actor_id, id DESC)
    WHERE actor_kind = 'agent' AND actor_id IS NOT NULL;
