-- Do not rewrite previously applied migrations or erase existing evidence.
DROP INDEX single_signature_per_challenge;
DROP INDEX signatures_by_version;
DROP TRIGGER revoke_signing_key ON record_key_revocations;
DROP FUNCTION record_revoke_key();
DO $$
BEGIN
    IF EXISTS(SELECT 1 FROM record_signing_keys) THEN
        ALTER TABLE record_key_revocations RENAME TO legacy_record_key_revocations;
        ALTER TABLE record_signing_keys RENAME TO legacy_record_signing_keys;
        CREATE TRIGGER retired BEFORE INSERT ON legacy_record_signing_keys
            FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
        CREATE TRIGGER retired BEFORE INSERT ON legacy_record_key_revocations
            FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
    ELSE
        DROP TABLE record_key_revocations, record_signing_keys;
    END IF;
    IF EXISTS(SELECT 1 FROM record_publications) THEN
        ALTER TABLE record_publications RENAME COLUMN signature TO legacy_proof;
        ALTER TABLE record_publications ALTER COLUMN legacy_proof DROP NOT NULL;
        ALTER TABLE record_publications ADD CONSTRAINT retired_proof CHECK (legacy_proof IS NULL) NOT VALID;
    ELSE
        ALTER TABLE record_publications DROP COLUMN signature;
    END IF;
END $$;
