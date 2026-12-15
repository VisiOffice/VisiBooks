-- Issue #12 (second half): Line segments attaching reporting dimensions to journal lines.
--
-- Protected by forced RLS per company. Composite foreign keys enforce:
--   1. Every line segment references a journal_line, segment_type, and segment
--      in the same company.
--   2. At most one segment per segment type per journal line.
--   3. The assigned segment belongs to the declared segment type.
--   4. Deleting a draft journal line cascades its line_segments, while deleting
--      a segment or segment_type still referenced by any line is refused.
--
-- `line_segments` is intentionally outside the posted-entry immutability trigger
-- so `line_segment.batch_assign` can assign or reclassify reporting dimensions
-- on posted lines (with audit events) without mutating posted debits/credits.
-- Draft entries still have `edit_revision` bumped on direct SQL changes.

CREATE TABLE line_segments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    journal_line_id uuid NOT NULL,
    segment_type_id uuid NOT NULL,
    segment_id uuid NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT line_segments_line_type_unique UNIQUE (company_id, journal_line_id, segment_type_id),
    CONSTRAINT line_segments_line_fk FOREIGN KEY (company_id, journal_line_id)
        REFERENCES journal_lines (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT line_segments_type_fk FOREIGN KEY (company_id, segment_type_id)
        REFERENCES segment_types (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT line_segments_segment_fk FOREIGN KEY (company_id, segment_type_id, segment_id)
        REFERENCES segments (company_id, segment_type_id, id)
        ON DELETE RESTRICT
);

CREATE INDEX line_segments_company_type_line
    ON line_segments (company_id, segment_type_id, journal_line_id);

CREATE INDEX line_segments_company_segment
    ON line_segments (company_id, segment_id);

SELECT visibooks_enable_rls('line_segments');

CREATE FUNCTION line_segments_bump_draft_revision() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_line uuid;
    new_line uuid;
    target_entry uuid;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_line := OLD.journal_line_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_line := NEW.journal_line_id; END IF;

    FOR target_entry IN
        SELECT DISTINCT jl.journal_entry_id
        FROM journal_lines jl
        WHERE jl.id IN (old_line, new_line)
        ORDER BY jl.journal_entry_id
    LOOP
        UPDATE journal_entries
        SET edit_revision = edit_revision + 1
        WHERE id = target_entry AND status = 'draft';
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER line_segments_01_bump_draft_revision
    BEFORE INSERT OR UPDATE OR DELETE ON line_segments
    FOR EACH ROW EXECUTE FUNCTION line_segments_bump_draft_revision();
