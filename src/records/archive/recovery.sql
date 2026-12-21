SELECT jsonb_build_object(
    'publications',(SELECT jsonb_agg(p ORDER BY generation) FROM record_publications p WHERE tenant_id=$1),
    'ingress',(SELECT jsonb_agg(i ORDER BY ingress_id,phase) FROM record_ingress i WHERE tenant_id=$1),
    'policy',(SELECT to_jsonb(p) FROM record_policy p WHERE tenant_id=$1),
    'clock_policy',(SELECT to_jsonb(p) FROM record_clock_policy p WHERE tenant_id=$1),
    'clock_faults',(SELECT jsonb_agg(f ORDER BY attempt_id) FROM record_clock_faults f WHERE tenant_id=$1),
    'clock_reviews',(SELECT jsonb_agg(r ORDER BY sample) FROM record_clock_reviews r WHERE tenant_id=$1),
    'clock_samples',(SELECT jsonb_agg(s ORDER BY sample) FROM record_clock_samples s WHERE tenant_id=$1),
    'anchor_policy',(SELECT to_jsonb(p) FROM record_anchor_policy p WHERE tenant_id=$1),
    'grants',(SELECT jsonb_agg(c ORDER BY grant_id) FROM record_grants c WHERE tenant_id=$1),
    'custodians',(SELECT jsonb_agg(c ORDER BY principal_id) FROM record_custodians c WHERE tenant_id=$1),
    'preservation',(SELECT jsonb_agg(p ORDER BY seq) FROM record_preservation p WHERE tenant_id=$1),
    'holds',(SELECT jsonb_agg(h ORDER BY seq) FROM record_active_holds h WHERE tenant_id=$1),
    'migrations',(SELECT jsonb_agg(jsonb_build_array(version,success,checksum) ORDER BY version) FROM _sqlx_migrations)
)::text
