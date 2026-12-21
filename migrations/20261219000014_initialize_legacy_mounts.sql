-- Early experimental clients created mounts and layer chains in separate calls.
-- Reconnect existing working heads first. Only bootstrap completely empty chains.
UPDATE mount_entries m SET current_layer_id = l.layer_id
FROM layers l
WHERE m.mount_entry_id = l.mount_entry_id AND l.is_working AND m.current_layer_id IS NULL;

WITH bases AS (
    INSERT INTO layers (tenant_id, mount_entry_id, layer_name, created_by, is_readonly)
    SELECT tenant_id, mount_entry_id, 'base-' || mount_entry_id, 'system', true
    FROM mount_entries m
    WHERE current_layer_id IS NULL AND (source_type = 'working_layer' OR mode = 'cow')
      AND NOT EXISTS (SELECT FROM layers l WHERE l.mount_entry_id = m.mount_entry_id)
    RETURNING tenant_id, mount_entry_id, layer_id
), heads AS (
    INSERT INTO layers (tenant_id, mount_entry_id, layer_name, parent_layer_id, created_by, is_working)
    SELECT tenant_id, mount_entry_id, 'working-' || mount_entry_id, layer_id, 'system', true
    FROM bases
    RETURNING mount_entry_id, layer_id
)
UPDATE mount_entries m SET current_layer_id = h.layer_id
FROM heads h WHERE m.mount_entry_id = h.mount_entry_id;
