-- NULL preserves unlimited storage for existing non-CSI tenants.
ALTER TABLE tenants ADD COLUMN quota_bytes bigint CHECK (quota_bytes > 0);

-- Distinguish existing CSI snapshots from base layers and user checkpoints.
ALTER TABLE layers ADD COLUMN snapshot_bytes bigint CHECK (snapshot_bytes >= 0);
UPDATE layers SET snapshot_bytes=GREATEST(total_size,0)
WHERE created_by='csi-driver' AND parent_layer_id IS NOT NULL
  AND description='Snapshot: ' || layer_name AND mount_entry_id IS NULL;
