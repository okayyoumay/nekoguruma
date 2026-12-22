-- The actuator test (design 5.1, 6.3, 6.8, ADR-558): a job kind of its own, the role that allows
-- it (held beside `worker`), its default confirmation level, and the mark a stored IR document
-- carries.
ALTER TABLE jobs DROP CONSTRAINT jobs_kind_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_kind_check CHECK (kind IN
    ('acquire','monitorSession','monitorCapture','runSequence','writeSettings','reprogram',
     'identify','actuatorTest'));

ALTER TABLE operator_roles DROP CONSTRAINT operator_roles_role_check;
ALTER TABLE operator_roles ADD CONSTRAINT operator_roles_role_check CHECK (role IN
    ('viewer','worker','reprogrammer','remote','approver','admin','actuatorTester'));

ALTER TABLE confirmation_defaults DROP CONSTRAINT confirmation_defaults_kind_check;
ALTER TABLE confirmation_defaults ADD CONSTRAINT confirmation_defaults_kind_check CHECK (kind IN
    ('acquire','monitorSession','monitorCapture','runSequence','writeSettings','reprogram',
     'identify','actuatorTest'));

INSERT INTO confirmation_defaults (kind, level) VALUES ('actuatorTest', 'onSiteApproval');

-- Whether the document's procedure program carries the actuator-test mark (`Program.actuator_test`),
-- read when the document is stored; job creation compares it with the kind the request names. A
-- document without a readable program has no mark, and so have the rows stored before this column.
ALTER TABLE ir_documents ADD COLUMN actuator_test boolean NOT NULL DEFAULT false;
