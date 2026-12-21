-- Keep the directions separate. Traversing up and then down would incorrectly
-- include siblings in a report's impact set.
WITH RECURSIVE edges AS (
    SELECT version_id AS child, unnest(ARRAY[parent_id,source_id]) AS parent
    FROM record_versions WHERE tenant_id=$1
), upstream(id) AS (
    SELECT $2::uuid UNION
    SELECT parent FROM edges JOIN upstream ON child=id WHERE parent IS NOT NULL
), downstream(id) AS (
    SELECT $2::uuid UNION
    SELECT child FROM edges JOIN downstream ON parent=id
), nodes AS (
    SELECT id FROM upstream UNION SELECT id FROM downstream
)
SELECT jsonb_build_object(
    'relation',CASE WHEN n.id=$2 THEN 'self'
                    WHEN n.id IN (SELECT id FROM upstream) THEN 'ancestor' ELSE 'descendant' END,
    'event_id',e.event_id,'sequence',e.seq::text,'change',e.body->'details',
    'receipt_hash',(SELECT receipt_hash FROM record_anchor_receipts
        WHERE tenant_id=$1 AND e.seq BETWEEN first_seq AND last_seq),
    'snapshots',ARRAY(SELECT event_id FROM record_events s
        WHERE s.tenant_id=$1 AND s.body->>'outcome'='sealed'
          AND s.body#>'{details,members}' @> jsonb_build_array(jsonb_build_object('version_id',n.id))
        ORDER BY seq)
)
FROM nodes n JOIN record_versions v ON v.version_id=n.id AND v.tenant_id=$1
JOIN record_events e ON e.tenant_id=v.tenant_id AND e.event_id=v.event_id
ORDER BY e.seq
