-- Existing writers used Utc::now(). Match SQLx DateTime<Utc> on reads too.
ALTER TABLE mount_entries
    ALTER COLUMN created_at TYPE timestamptz USING created_at AT TIME ZONE 'UTC',
    ALTER COLUMN updated_at TYPE timestamptz USING updated_at AT TIME ZONE 'UTC',
    ADD UNIQUE (tenant_id, mount_entry_id);
ALTER TABLE published_mounts
    ALTER COLUMN created_at TYPE timestamptz USING created_at AT TIME ZONE 'UTC',
    ALTER COLUMN updated_at TYPE timestamptz USING updated_at AT TIME ZONE 'UTC',
    ADD FOREIGN KEY (tenant_id, mount_entry_id) REFERENCES mount_entries(tenant_id, mount_entry_id) ON DELETE CASCADE;
ALTER TABLE layers
    ADD FOREIGN KEY (tenant_id, mount_entry_id) REFERENCES mount_entries(tenant_id, mount_entry_id) ON DELETE CASCADE,
    ADD UNIQUE (mount_entry_id, layer_id);
ALTER TABLE published_mounts ADD FOREIGN KEY (mount_entry_id, layer_id) REFERENCES layers(mount_entry_id, layer_id);
ALTER TABLE mount_entries
    ADD FOREIGN KEY (source_mount_id, source_layer_id) REFERENCES layers(mount_entry_id, layer_id),
    ADD FOREIGN KEY (mount_entry_id, current_layer_id) REFERENCES layers(mount_entry_id, layer_id);
UPDATE mount_entries m SET current_layer_id = l.layer_id FROM layers l
WHERE m.tenant_id=l.tenant_id AND m.mount_entry_id=l.mount_entry_id AND l.is_working;
ALTER TABLE published_mounts DROP CONSTRAINT published_mounts_tenant_id_fkey,
    ADD FOREIGN KEY (tenant_id) REFERENCES tenants(tenant_id) ON DELETE CASCADE;
