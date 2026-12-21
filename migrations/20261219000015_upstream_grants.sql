-- Keep existing authorization and immutable actor references. Personal bearer
-- secrets and session lifecycle are no longer part of the authorization model.
ALTER TABLE record_credentials RENAME TO record_grants;
ALTER TABLE record_grants RENAME COLUMN credential_id TO grant_id;
ALTER TABLE record_grants DROP COLUMN token_digest, DROP COLUMN session_id;
CREATE INDEX record_grants_lookup ON record_grants(tenant_id,issuer,subject)
    WHERE revoked_at IS NULL;
