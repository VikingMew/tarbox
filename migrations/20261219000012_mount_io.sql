-- Snapshot names are local to a chain. Keep the legacy namespace separate.
ALTER TABLE layers DROP CONSTRAINT layers_tenant_id_layer_name_key;
CREATE UNIQUE INDEX tenant_layer_names ON layers(tenant_id,layer_name) WHERE mount_entry_id IS NULL;
CREATE UNIQUE INDEX mount_layer_names ON layers(mount_entry_id,layer_name) WHERE mount_entry_id IS NOT NULL;
-- Store only changed paths. Whiteouts are retained across rotations.
CREATE TABLE mount_nodes (
 layer_id uuid NOT NULL REFERENCES layers ON DELETE CASCADE,
 path text NOT NULL,
 node_id uuid NOT NULL DEFAULT gen_random_uuid(),
 kind varchar(8) NOT NULL CHECK (kind IN ('file','dir','deleted')),
 mode integer NOT NULL, uid integer NOT NULL, gid integer NOT NULL,
 modified timestamptz NOT NULL DEFAULT clock_timestamp(),
 content bytea NOT NULL DEFAULT '',
 PRIMARY KEY(layer_id,path),
 CHECK(kind='file' OR octet_length(content)=0)
);
CREATE FUNCTION mount_tree(head uuid)
RETURNS SETOF mount_nodes LANGUAGE sql STABLE AS $$
 WITH RECURSIVE chain(id,mount,depth) AS (
  SELECT layer_id,mount_entry_id,0 FROM layers WHERE layer_id=head AND mount_entry_id IS NOT NULL
  UNION ALL
  SELECT l.parent_layer_id,c.mount,c.depth+1 FROM chain c
  JOIN layers l ON l.layer_id=c.id AND l.mount_entry_id=c.mount WHERE l.parent_layer_id IS NOT NULL
 )
 SELECT DISTINCT ON (n.path) n.* FROM chain c JOIN mount_nodes n ON n.layer_id=c.id
 ORDER BY n.path,c.depth
$$;

-- Serialize with writers, including during multi-mount rotations. Restoring
-- forks a new working head and preserves the previous one as a snapshot.
CREATE FUNCTION rotate_mount(mid uuid, label text, note text, restore_from uuid DEFAULT NULL)
RETURNS layers LANGUAGE plpgsql AS $$
DECLARE m mount_entries; fresh layers;
BEGIN
 SELECT * INTO STRICT m FROM mount_entries WHERE mount_entry_id=mid AND enabled FOR UPDATE;
 IF restore_from IS NOT NULL AND NOT EXISTS(
    SELECT FROM layers WHERE layer_id=restore_from AND mount_entry_id=mid AND NOT is_working
 ) THEN RAISE EXCEPTION 'Invalid restore layer'; END IF;
 UPDATE layers SET is_working=false,is_readonly=true,layer_name=label,description=note
 WHERE layer_id=m.current_layer_id AND mount_entry_id=mid AND is_working;
 IF NOT FOUND THEN RAISE EXCEPTION 'No working layer'; END IF;
 INSERT INTO layers(tenant_id,mount_entry_id,layer_name,parent_layer_id,is_working,created_by,total_size)
 VALUES(m.tenant_id,mid,'working-'||mid,coalesce(restore_from,m.current_layer_id),true,'system',(SELECT total_size FROM layers WHERE layer_id=coalesce(restore_from,m.current_layer_id)))
 RETURNING * INTO fresh;
 UPDATE mount_entries SET current_layer_id=fresh.layer_id,updated_at=clock_timestamp() WHERE mount_entry_id=mid;
 RETURN fresh;
END $$;
