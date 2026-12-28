-- A dataset's annotation count (design 4.3), so that the dataset list shows it without reading
-- the annotations.
--
--   datasets.annotation_count  the annotations the dataset holds; the routes that add and delete
--                              an annotation keep it

ALTER TABLE datasets
    ADD COLUMN annotation_count integer NOT NULL DEFAULT 0;

UPDATE datasets d
SET annotation_count = (
    SELECT count(*) FROM annotations a WHERE a.tenant_id = d.tenant_id AND a.dataset_id = d.id
);
