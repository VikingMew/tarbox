-- Notifications carry no path or identity. Clients fetch the committed row
-- using the tenant binding, partition key and identifier.
CREATE FUNCTION announce_audit_row() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('tarbox_'||replace(NEW.tenant_id::text,'-',''),
        NEW.log_date::text||'/'||NEW.log_id::text);
    RETURN NEW;
END $$;
CREATE TRIGGER announce_audit AFTER INSERT ON audit_logs
FOR EACH ROW EXECUTE FUNCTION announce_audit_row();
