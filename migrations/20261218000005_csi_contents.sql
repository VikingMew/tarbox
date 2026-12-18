-- CSI snapshots must survive subsequent overwrites and inode deletion.
-- Keep the source row types, but use independent snapshot lifetimes.
CREATE TABLE csi_inodes (
    snapshot_id uuid REFERENCES layers(layer_id) ON DELETE CASCADE,
    item inodes NOT NULL
);
CREATE TABLE csi_blocks (
    snapshot_id uuid REFERENCES layers(layer_id) ON DELETE CASCADE,
    item data_blocks NOT NULL
);
CREATE TABLE csi_metadata (
    snapshot_id uuid REFERENCES layers(layer_id) ON DELETE CASCADE,
    item text_file_metadata NOT NULL
);
CREATE TABLE csi_lines (
    snapshot_id uuid REFERENCES layers(layer_id) ON DELETE CASCADE,
    item text_line_map NOT NULL,
    block_id uuid NOT NULL REFERENCES text_blocks(block_id)
);
CREATE INDEX ON csi_inodes(snapshot_id);
CREATE INDEX ON csi_blocks(snapshot_id);
CREATE INDEX ON csi_metadata(snapshot_id);
CREATE INDEX ON csi_lines(snapshot_id);
CREATE TRIGGER csi_refcount AFTER INSERT OR DELETE ON csi_lines
    FOR EACH ROW EXECUTE FUNCTION manage_text_block_refcount();

CREATE FUNCTION capture_csi_contents() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO csi_inodes SELECT NEW.layer_id, i FROM inodes i WHERE tenant_id=NEW.tenant_id;
    INSERT INTO csi_blocks SELECT NEW.layer_id, b FROM data_blocks b WHERE tenant_id=NEW.tenant_id;
    INSERT INTO csi_metadata SELECT NEW.layer_id, m FROM text_file_metadata m
      WHERE tenant_id=NEW.tenant_id AND layer_id=NEW.parent_layer_id;
    INSERT INTO csi_lines SELECT NEW.layer_id, l, l.block_id FROM text_line_map l
      WHERE tenant_id=NEW.tenant_id AND layer_id=NEW.parent_layer_id;
    RETURN NEW;
END;
$$;
CREATE TRIGGER capture_snapshot AFTER INSERT ON layers
    FOR EACH ROW WHEN (NEW.snapshot_bytes IS NOT NULL) EXECUTE FUNCTION capture_csi_contents();

ALTER TABLE tenants ADD COLUMN csi_source uuid;
CREATE FUNCTION clone_csi_contents(src uuid, dest uuid, dest_layer uuid) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    owner_id uuid;
    src_root bigint;
BEGIN
    SELECT tenant_id INTO STRICT owner_id FROM layers WHERE layer_id=src AND snapshot_bytes IS NOT NULL;
    SELECT (item).inode_id INTO STRICT src_root FROM csi_inodes
      WHERE snapshot_id=src AND (item).tenant_id=owner_id AND (item).parent_id IS NULL;
    -- Only a freshly provisioned destination can receive a copy.
    IF NOT EXISTS(SELECT 1 FROM layers WHERE tenant_id=dest AND layer_id=dest_layer)
       OR EXISTS(SELECT 1 FROM inodes WHERE tenant_id=dest AND parent_id IS NOT NULL)
       OR NOT EXISTS(SELECT 1 FROM tenants WHERE tenant_id=dest AND quota_bytes >=
          (SELECT snapshot_bytes FROM layers WHERE tenant_id=owner_id AND layer_id=src)) THEN
        RAISE EXCEPTION 'Invalid clone destination or insufficient capacity';
    END IF;
    DELETE FROM inodes WHERE tenant_id=dest AND parent_id IS NULL;
    INSERT INTO inodes(inode_id,tenant_id,parent_id,name,inode_type,mode,uid,gid,size,atime,mtime,ctime)
      SELECT (item).inode_id,dest,(item).parent_id,(item).name,(item).inode_type,(item).mode,
             (item).uid,(item).gid,(item).size,(item).atime,(item).mtime,(item).ctime
      FROM csi_inodes WHERE snapshot_id=src AND (item).tenant_id=owner_id;
    UPDATE tenants SET root_inode_id=src_root WHERE tenant_id=dest;
    INSERT INTO data_blocks(tenant_id,inode_id,block_index,data,size,content_hash)
      SELECT dest,(item).inode_id,(item).block_index,(item).data,(item).size,(item).content_hash
      FROM csi_blocks WHERE snapshot_id=src AND (item).tenant_id=owner_id;
    INSERT INTO text_file_metadata(tenant_id,inode_id,layer_id,total_lines,encoding,line_ending,has_trailing_newline)
      SELECT dest,(item).inode_id,dest_layer,(item).total_lines,(item).encoding,(item).line_ending,(item).has_trailing_newline
      FROM csi_metadata WHERE snapshot_id=src AND (item).tenant_id=owner_id;
    INSERT INTO text_line_map(tenant_id,inode_id,layer_id,line_number,block_id,block_line_offset)
      SELECT dest,(item).inode_id,dest_layer,(item).line_number,block_id,(item).block_line_offset
      FROM csi_lines WHERE snapshot_id=src AND (item).tenant_id=owner_id;
END;
$$;
