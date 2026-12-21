-- New generations become visible atomically with inode changes, including
-- mutations from other processes. Readers never rely on best-effort NOTIFY.
CREATE TABLE inode_generations (
    tenant_id uuid PRIMARY KEY REFERENCES tenants ON DELETE CASCADE,
    generation uuid NOT NULL DEFAULT gen_random_uuid()
);
INSERT INTO inode_generations(tenant_id) SELECT tenant_id FROM tenants;
CREATE FUNCTION initialize_inode_generation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO inode_generations(tenant_id) VALUES (NEW.tenant_id);
    RETURN NULL;
END $$;
CREATE TRIGGER initialize_generation AFTER INSERT ON tenants
FOR EACH ROW EXECUTE FUNCTION initialize_inode_generation();
CREATE FUNCTION invalidate_inode_generation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP='TRUNCATE' THEN
        UPDATE inode_generations SET generation=gen_random_uuid();
    ELSE
        UPDATE inode_generations SET generation=gen_random_uuid()
        WHERE tenant_id IN (OLD.tenant_id,NEW.tenant_id);
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER invalidate_inode AFTER INSERT OR UPDATE OR DELETE ON inodes
FOR EACH ROW EXECUTE FUNCTION invalidate_inode_generation();
CREATE TRIGGER invalidate_all_inodes AFTER TRUNCATE ON inodes
FOR EACH STATEMENT EXECUTE FUNCTION invalidate_inode_generation();
