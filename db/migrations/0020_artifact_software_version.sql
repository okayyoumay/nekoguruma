-- The software version an artifact's image installs (design 11.2, ADR-534): the raw bytes the
-- ECU answers for its software-version field, the form ADR-268 compares bytewise. Job creation
-- copies it into the signed instruction of a job that names the artifact, and refuses such a job
-- while it is NULL. 1 to 1024 bytes, the instruction's bound for the field.
ALTER TABLE artifacts
    ADD COLUMN software_version bytea
        CONSTRAINT artifacts_software_version_len
        CHECK (octet_length(software_version) BETWEEN 1 AND 1024);

COMMENT ON COLUMN artifacts.software_version IS
    'Software version the image installs, as the raw bytes of the ECU''s software-version field; NULL when not recorded';
