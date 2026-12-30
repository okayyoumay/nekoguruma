-- The verdict of a work record item's value against its template's `criteria.pass` (design
-- 4.3.1, ADR-602): `ok`, `ng` or, where there is nothing to judge, null. Rows written before this
-- migration stay null; the server computes an item's verdict when it reads such a row, and a
-- history row keeps null.
--
-- Adding a nullable column without a default changes only the catalogue, and `NOT VALID` adds
-- each constraint without reading the rows there, which all hold null. New and updated rows are
-- checked.
ALTER TABLE work_record_items ADD COLUMN verdict text;
ALTER TABLE work_record_items
    ADD CONSTRAINT work_record_items_verdict_check CHECK (verdict IN ('ok', 'ng')) NOT VALID;

ALTER TABLE work_record_history ADD COLUMN verdict text;
ALTER TABLE work_record_history
    ADD CONSTRAINT work_record_history_verdict_check CHECK (verdict IN ('ok', 'ng')) NOT VALID;
