-- Run under the tenant head lock after checking the event hashes. Reconstruct
-- live pointers from the event order, independently of the mutable index.
WITH events AS (
    SELECT event_id, seq, body FROM record_events WHERE tenant_id=$1
), versions AS (
    SELECT v.*, e.seq, e.body FROM record_versions v JOIN events e USING(event_id)
    WHERE v.tenant_id=$1
), ordered AS (
    SELECT *, lag(version_id) OVER (PARTITION BY record_id ORDER BY seq) AS prior
    FROM versions
), latest AS (
    SELECT DISTINCT ON (record_id) record_id, version_id,
           CASE WHEN kind <> 'tombstone' THEN path END AS live_path
    FROM versions ORDER BY record_id, seq DESC
), pointers AS (
    SELECT record_id,version_id,live_path FROM record_current WHERE tenant_id=$1
), results AS (
    SELECT * FROM record_results WHERE tenant_id=$1
)
SELECT
    (SELECT count(*) FROM events) = h.seq
    AND (SELECT count(*) FROM record_outbox WHERE tenant_id=$1) = h.seq*2
    AND (SELECT count(*) FROM versions) = (SELECT count(*) FROM events WHERE body->>'outcome'='success')
    AND (SELECT count(*) FROM results) = (SELECT count(*) FROM versions)
    AND (SELECT coalesce(sum(octet_length(content)),0) FROM versions) = h.retained_bytes
    AND NOT EXISTS (
        SELECT 1 FROM ordered v
        LEFT JOIN results r ON r.version_id=v.version_id
        LEFT JOIN events a ON a.event_id::text=v.body->>'attempt_id'
        WHERE v.prior IS DISTINCT FROM v.parent_id
           OR v.body->>'outcome' IS DISTINCT FROM 'success'
           OR v.body#>>'{details,version_id}' IS DISTINCT FROM v.version_id::text
           OR v.body#>>'{details,record_id}' IS DISTINCT FROM v.record_id::text
           OR v.body->>'request_id' IS DISTINCT FROM r.request_id::text
           OR v.body#>>'{actor,principal_id}' IS DISTINCT FROM r.principal_id::text
           OR a.body#>>'{details,request_digest}' IS DISTINCT FROM encode(r.request_digest,'hex')
    )
    AND NOT EXISTS (
        SELECT 1 FROM latest l FULL JOIN pointers p USING(record_id)
        WHERE l.version_id IS DISTINCT FROM p.version_id
           OR l.live_path IS DISTINCT FROM p.live_path
    )
FROM record_heads h WHERE h.tenant_id=$1
