-- Checkpoints use the same independently retained row images and block
-- references as CSI, but are never advertised as CSI snapshots.
CREATE TABLE layer_checkpoints (
    layer_id uuid PRIMARY KEY REFERENCES layers ON DELETE CASCADE,
    tenant_id uuid NOT NULL REFERENCES tenants ON DELETE CASCADE
);
CREATE INDEX checkpoint_inode ON csi_inodes(snapshot_id,((item).inode_id));
CREATE INDEX checkpoint_parent ON csi_inodes(snapshot_id,((item).parent_id),((item).name));
CREATE INDEX checkpoint_blocks ON csi_blocks(snapshot_id,((item).inode_id));
CREATE INDEX checkpoint_lines ON csi_lines(snapshot_id,((item).inode_id));

CREATE FUNCTION seal_layer(t uuid, src uuid) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO layer_checkpoints VALUES(src,t);
    INSERT INTO csi_inodes SELECT src,i FROM inodes i WHERE tenant_id=t;
    INSERT INTO csi_blocks SELECT src,b FROM data_blocks b WHERE tenant_id=t;
    INSERT INTO csi_metadata SELECT src,m FROM text_file_metadata m WHERE tenant_id=t AND layer_id=src;
    INSERT INTO csi_lines SELECT src,l,block_id FROM text_line_map l WHERE tenant_id=t AND layer_id=src;
END $$;

CREATE FUNCTION inherit_layer(t uuid, src uuid, dest uuid, restore boolean) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS(SELECT 1 FROM layer_checkpoints WHERE tenant_id=t AND layer_id=src)
       OR NOT EXISTS(SELECT 1 FROM layers WHERE tenant_id=t AND layer_id=dest AND parent_layer_id=src AND NOT is_readonly)
       OR NOT EXISTS(SELECT 1 FROM tenant_current_layer WHERE tenant_id=t AND current_layer_id=dest)
    THEN RAISE EXCEPTION 'Invalid checkpoint'; END IF;
    IF restore THEN
        -- Only a confirmed branch discards future working data. Preserve
        -- shared inodes so historical layer entries keep their references.
        DELETE FROM data_blocks WHERE tenant_id=t;
        DELETE FROM inodes i WHERE i.tenant_id=t AND NOT EXISTS(
            SELECT 1 FROM csi_inodes s WHERE s.snapshot_id=src AND (s.item).inode_id=i.inode_id);
        UPDATE inodes SET name=gen_random_uuid()::text WHERE tenant_id=t AND parent_id IS NOT NULL;
        INSERT INTO inodes SELECT (item).* FROM csi_inodes WHERE snapshot_id=src AND (item).tenant_id=t
          ON CONFLICT(tenant_id,inode_id) DO UPDATE SET
          parent_id=excluded.parent_id,name=excluded.name,mode=excluded.mode,uid=excluded.uid,
          gid=excluded.gid,size=excluded.size,atime=excluded.atime,mtime=excluded.mtime,ctime=excluded.ctime;
        INSERT INTO data_blocks SELECT (item).* FROM csi_blocks WHERE snapshot_id=src AND (item).tenant_id=t;
    END IF;
    INSERT INTO text_file_metadata(tenant_id,inode_id,layer_id,total_lines,encoding,line_ending,has_trailing_newline)
        SELECT t,(item).inode_id,dest,(item).total_lines,(item).encoding,(item).line_ending,(item).has_trailing_newline
        FROM csi_metadata WHERE snapshot_id=src AND (item).tenant_id=t;
    INSERT INTO text_line_map(tenant_id,inode_id,layer_id,line_number,block_id,block_line_offset)
        SELECT t,(item).inode_id,dest,(item).line_number,block_id,(item).block_line_offset
        FROM csi_lines WHERE snapshot_id=src AND (item).tenant_id=t;
END $$;

CREATE FUNCTION protect_historical_tree() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE t uuid;
BEGIN
    t:=coalesce(NEW.tenant_id,OLD.tenant_id);
    IF EXISTS(SELECT 1 FROM tenants WHERE tenant_id=t) THEN
        PERFORM 1 FROM tenant_current_layer WHERE tenant_id=t FOR SHARE;
        IF EXISTS(SELECT 1 FROM tenant_current_layer c JOIN layers l ON c.current_layer_id=l.layer_id
            WHERE c.tenant_id=t AND l.is_readonly)
        THEN RAISE EXCEPTION 'Read-only historical layer'; END IF;
    END IF;
    IF TG_OP='DELETE' THEN RETURN OLD; END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER protect_history BEFORE INSERT OR UPDATE OR DELETE ON inodes
FOR EACH ROW EXECUTE FUNCTION protect_historical_tree();

CREATE FUNCTION invalidate_layer_selection() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE inode_generations SET generation=gen_random_uuid() WHERE tenant_id=NEW.tenant_id;
    RETURN NEW;
END $$;
CREATE TRIGGER invalidate_selection AFTER INSERT OR UPDATE ON tenant_current_layer
FOR EACH ROW EXECUTE FUNCTION invalidate_layer_selection();

CREATE VIEW visible_inodes AS
    SELECT i.* FROM inodes i WHERE NOT EXISTS (
        SELECT 1 FROM tenant_current_layer c JOIN layer_checkpoints k ON k.layer_id=c.current_layer_id
        WHERE c.tenant_id=i.tenant_id AND k.tenant_id=i.tenant_id)
    UNION ALL
    SELECT (s.item).* FROM csi_inodes s JOIN layer_checkpoints k ON s.snapshot_id=k.layer_id
        JOIN tenant_current_layer c ON c.tenant_id=k.tenant_id AND c.current_layer_id=k.layer_id
        WHERE (s.item).tenant_id=c.tenant_id;
