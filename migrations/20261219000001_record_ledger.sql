-- A separate namespace: no inode, layer or legacy tenant deletion cascades
-- into sealed records. Provisioning is restricted to the deployment owner.
CREATE TABLE record_policy (
    tenant_id uuid PRIMARY KEY REFERENCES tenants ON DELETE RESTRICT,
    policy_id uuid NOT NULL,
    max_bytes bigint NOT NULL CHECK(max_bytes > 0),
    enabled boolean NOT NULL DEFAULT false
);
CREATE TABLE record_credentials (
    credential_id uuid PRIMARY KEY,
    tenant_id uuid NOT NULL REFERENCES record_policy,
    token_digest bytea UNIQUE NOT NULL CHECK(octet_length(token_digest)=32),
    issuer text NOT NULL CHECK(btrim(issuer)<>''),
    subject text NOT NULL CHECK(btrim(subject)<>''),
    display_name text NOT NULL CHECK(btrim(display_name)<>''),
    principal_id uuid NOT NULL,
    session_id uuid NOT NULL,
    kind text NOT NULL CHECK(kind IN ('user','agent','service')),
    delegated_by uuid,
    access_role text NOT NULL CHECK(access_role IN ('writer','reviewer')),
    expires_at timestamptz NOT NULL,
    revoked_at timestamptz,
    CHECK(kind <> 'agent' OR delegated_by IS NOT NULL)
);
CREATE TABLE record_heads (
    tenant_id uuid PRIMARY KEY REFERENCES record_policy,
    seq bigint NOT NULL DEFAULT 0,
    digest bytea NOT NULL DEFAULT decode(repeat('00',32),'hex'),
    recorded_at timestamptz,
    retained_bytes bigint NOT NULL DEFAULT 0
);
CREATE TABLE record_events (
    tenant_id uuid NOT NULL REFERENCES record_heads,
    seq bigint NOT NULL CHECK(seq>0),
    event_id uuid NOT NULL,
    body jsonb NOT NULL,
    digest bytea NOT NULL CHECK(octet_length(digest)=32),
    PRIMARY KEY(tenant_id,seq),
    UNIQUE(tenant_id,event_id)
);
CREATE TABLE record_outbox (
    tenant_id uuid NOT NULL,
    seq bigint NOT NULL,
    destination text NOT NULL CHECK(destination IN ('archive','anchor')),
    PRIMARY KEY (tenant_id,seq,destination),
    FOREIGN KEY (tenant_id,seq) REFERENCES record_events
);
CREATE TABLE record_versions (
    tenant_id uuid NOT NULL,
    record_id uuid NOT NULL,
    version_id uuid NOT NULL,
    parent_id uuid,
    source_id uuid,
    event_id uuid NOT NULL,
    path text NOT NULL,
    kind text NOT NULL CHECK(kind IN ('original','correction','restore','rename','tombstone','derived')),
    content bytea NOT NULL,
    manifest jsonb NOT NULL,
    PRIMARY KEY(tenant_id,version_id),
    UNIQUE(tenant_id,record_id,version_id),
    UNIQUE(tenant_id,event_id),
    FOREIGN KEY(tenant_id,event_id) REFERENCES record_events(tenant_id,event_id),
    FOREIGN KEY(tenant_id,record_id,parent_id) REFERENCES record_versions(tenant_id,record_id,version_id),
    FOREIGN KEY(tenant_id,source_id) REFERENCES record_versions(tenant_id,version_id)
);
CREATE INDEX record_sources ON record_versions(tenant_id,source_id);
CREATE TABLE record_current (
    tenant_id uuid NOT NULL,
    record_id uuid NOT NULL,
    version_id uuid NOT NULL,
    live_path text,
    PRIMARY KEY(tenant_id,record_id),
    UNIQUE(tenant_id,live_path),
    FOREIGN KEY(tenant_id,record_id,version_id) REFERENCES record_versions(tenant_id,record_id,version_id)
);
CREATE TABLE record_results (
    tenant_id uuid NOT NULL,
    principal_id uuid NOT NULL,
    request_id uuid NOT NULL,
    request_digest bytea NOT NULL,
    version_id uuid NOT NULL,
    PRIMARY KEY(tenant_id,principal_id,request_id),
    FOREIGN KEY(tenant_id,version_id) REFERENCES record_versions
);
DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['record_events','record_versions','record_results','record_outbox'] LOOP
        EXECUTE format('CREATE TRIGGER immutable_rows BEFORE UPDATE OR DELETE OR TRUNCATE ON %I FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation()',t);
    END LOOP;
END $$;
