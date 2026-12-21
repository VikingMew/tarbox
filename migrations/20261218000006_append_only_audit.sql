-- Historical identifiers must survive tenant and inode deletion.
ALTER TABLE audit_logs DROP CONSTRAINT audit_logs_tenant_id_fkey,
                       DROP CONSTRAINT audit_logs_tenant_id_inode_id_fkey;

CREATE FUNCTION reject_audit_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'audit logs are append-only';
END;
$$;
CREATE TRIGGER immutable_audit_rows BEFORE UPDATE OR DELETE ON audit_logs
FOR EACH ROW EXECUTE FUNCTION reject_audit_mutation();
CREATE TRIGGER immutable_audit_table BEFORE TRUNCATE ON audit_logs
FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
