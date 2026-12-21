-- A personal signing key is never reassigned. Old public keys remain available
-- to validate historical signatures after revocation or credential rotation.
CREATE TABLE record_signing_keys (
    tenant_id uuid NOT NULL REFERENCES record_policy,
    key_id uuid NOT NULL,
    principal_id uuid NOT NULL,
    issuer text NOT NULL CHECK (btrim(issuer) <> ''),
    subject text NOT NULL CHECK (btrim(subject) <> ''),
    public_key bytea NOT NULL UNIQUE CHECK (octet_length(public_key)=32),
    enrollment_ref text NOT NULL CHECK (btrim(enrollment_ref) <> ''),
    enrolled_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id,key_id),
    CHECK (expires_at > enrolled_at)
);
CREATE TABLE record_key_revocations (
    tenant_id uuid NOT NULL,
    key_id uuid NOT NULL,
    reason text NOT NULL CHECK (btrim(reason) <> ''),
    revoked_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,key_id),
    FOREIGN KEY (tenant_id,key_id) REFERENCES record_signing_keys
);
CREATE TRIGGER immutable_keys BEFORE UPDATE OR DELETE OR TRUNCATE ON record_signing_keys
FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
CREATE TRIGGER immutable_revocations BEFORE UPDATE OR DELETE OR TRUNCATE ON record_key_revocations
FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();

-- The signed event is the approval record. No separate mutable status flag.
CREATE UNIQUE INDEX single_signature_per_challenge ON record_events
    (tenant_id, (body #>> '{details,challenge_id}')) WHERE body->>'outcome'='signed';
CREATE INDEX signatures_by_version ON record_events
    (tenant_id, (body #>> '{details,version_id}'),seq) WHERE body->>'outcome'='signed';

-- Serialize revocation and signing even when the revocation is issued directly
-- by an administrator instead of the HTTP service.
CREATE FUNCTION record_revoke_key() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM record_signing_keys WHERE tenant_id=NEW.tenant_id AND key_id=NEW.key_id FOR UPDATE;
    NEW.revoked_at := clock_timestamp();
    RETURN NEW;
END $$;
CREATE TRIGGER revoke_signing_key BEFORE INSERT ON record_key_revocations
FOR EACH ROW EXECUTE FUNCTION record_revoke_key();
