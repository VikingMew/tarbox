-- Only an independently provisioned personal reviewer may administer holds.
CREATE TABLE record_custodians (
    tenant_id uuid NOT NULL REFERENCES record_policy,
    principal_id uuid NOT NULL,
    issuer text NOT NULL,
    subject text NOT NULL,
    PRIMARY KEY (tenant_id,principal_id),
    UNIQUE (tenant_id,issuer,subject)
);

-- The event stream is authoritative. There is no mutable "held" flag.
CREATE UNIQUE INDEX preservation_request ON record_events
    (tenant_id,(body#>>'{actor,principal_id}'),(body->>'request_id'))
    WHERE body->>'outcome'='preserved';
CREATE UNIQUE INDEX one_release_per_hold ON record_events
    (tenant_id,(body#>>'{details,hold_id}'))
    WHERE body->>'operation'='release_hold' AND body->>'outcome'='preserved';
CREATE INDEX preservation_by_record ON record_events
    (tenant_id,(body#>>'{details,record_id}'),seq)
    WHERE body->>'outcome'='preserved';

CREATE VIEW record_preservation AS
SELECT tenant_id, event_id, seq, body->>'operation' AS operation,
       (body#>>'{details,record_id}')::uuid AS record_id,
       (body#>>'{details,hold_id}')::uuid AS hold_id,
       (body#>>'{details,until}')::timestamptz AS retain_until,
       body->'actor' AS actor, body->'details' AS details
FROM record_events WHERE body->>'outcome'='preserved';

CREATE VIEW record_active_holds AS
SELECT h.* FROM record_preservation h WHERE h.operation='place_hold'
AND NOT EXISTS (
    SELECT 1 FROM record_preservation r
    WHERE r.tenant_id=h.tenant_id AND r.operation='release_hold'
    AND r.record_id=h.record_id AND r.hold_id=h.event_id AND r.seq>h.seq
);

-- Keep the guard effective for direct INSERTs by the application role too.
CREATE FUNCTION guard_preserved_record() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM record_heads WHERE tenant_id=NEW.tenant_id FOR UPDATE;
    IF EXISTS (SELECT 1 FROM record_active_holds
               WHERE tenant_id=NEW.tenant_id AND record_id=NEW.record_id)
       OR EXISTS (SELECT 1 FROM record_preservation WHERE tenant_id=NEW.tenant_id
               AND record_id=NEW.record_id AND retain_until>clock_timestamp()) THEN
        RAISE EXCEPTION 'preserved record may not be tombstoned';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER block_preserved_tombstone BEFORE INSERT ON record_versions
FOR EACH ROW WHEN (NEW.kind='tombstone') EXECUTE FUNCTION guard_preserved_record();
