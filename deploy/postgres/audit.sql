-- Run as database administrator after tarbox init. Never grant membership
-- in this role. pgAudit uses its privileges to select objects for logging.
\set ON_ERROR_STOP on
BEGIN;
CREATE EXTENSION IF NOT EXISTS pgaudit;
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname='tarbox_audited') THEN
        CREATE ROLE tarbox_audited NOLOGIN NOINHERIT;
    ELSIF EXISTS (SELECT FROM pg_roles WHERE rolname='tarbox_audited' AND (rolcanlogin OR rolsuper))
       OR EXISTS (SELECT FROM pg_auth_members WHERE roleid='tarbox_audited'::regrole) THEN
        RAISE EXCEPTION 'tarbox_audited must be an isolated NOLOGIN audit selector';
    END IF;
END $$;
GRANT INSERT,UPDATE,DELETE ON public.tenants, public.layers, public.tenant_current_layer,
    public.inodes, public.layer_entries, public.mount_entries, public.published_mounts, public.audit_logs,
    public.mount_nodes, public.mount_lower, public.mount_lower_refs,
    public.record_policy, public.record_grants, public.record_publications,
    public.record_custodians, public.record_anchor_policy, public.record_anchor_receipts,
    public.record_clock_policy, public.record_clock_reviews, public.record_current,
    public.record_versions, public.record_heads, public.record_outbox, public.record_results,
    public.record_ingress, public.record_clock_samples, public.record_clock_faults, public.record_events TO tarbox_audited;
COMMIT;
