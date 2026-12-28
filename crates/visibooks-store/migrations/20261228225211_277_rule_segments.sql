-- Issue #277: Segment assignments on categorization rules.
--
-- Allows versioned categorization rules (including rules learned via
-- "approve and always do this") to carry reporting segment assignments
-- (at most one segment per segment type per rule), enforced with composite
-- company-scoped foreign keys and forced row-level security.

CREATE TABLE categorization_rule_segments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    rule_id uuid NOT NULL,
    segment_type_id uuid NOT NULL,
    segment_id uuid NOT NULL,
    created_at timestamptz NOT NULL,

    CONSTRAINT categorization_rule_segments_rule_type_unique
        UNIQUE (company_id, rule_id, segment_type_id),
    CONSTRAINT categorization_rule_segments_rule_fk
        FOREIGN KEY (company_id, rule_id)
        REFERENCES categorization_rules (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT categorization_rule_segments_type_fk
        FOREIGN KEY (company_id, segment_type_id)
        REFERENCES segment_types (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT categorization_rule_segments_segment_fk
        FOREIGN KEY (company_id, segment_type_id, segment_id)
        REFERENCES segments (company_id, segment_type_id, id) ON DELETE RESTRICT
);

CREATE INDEX categorization_rule_segments_rule
    ON categorization_rule_segments (company_id, rule_id);

CREATE INDEX categorization_rule_segments_segment
    ON categorization_rule_segments (company_id, segment_id);

SELECT visibooks_enable_rls('categorization_rule_segments');
