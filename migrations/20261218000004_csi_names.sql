CREATE UNIQUE INDEX csi_snapshot_name ON layers(layer_name) WHERE snapshot_bytes IS NOT NULL;
