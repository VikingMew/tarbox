-- Archive by detaching complete, expired tenant-exclusive months. Never DELETE
-- evidence or detach a shared month as a side effect of a tenant operation.
DROP FUNCTION cleanup_old_audit_partitions(integer);
CREATE FUNCTION archive_audit_months(owner_id uuid, cutoff timestamptz, preview boolean)
RETURNS TABLE(month_name text, archived_rows bigint)
LANGUAGE plpgsql SECURITY INVOKER SET search_path=pg_catalog,public AS $$
DECLARE part text;
BEGIN
    IF cutoff > clock_timestamp() OR owner_id IS NULL OR preview IS NULL THEN
        RAISE EXCEPTION 'Invalid audit retention parameters';
    END IF;
    IF NOT preview THEN
        LOCK TABLE public.audit_logs IN ACCESS EXCLUSIVE MODE;
    END IF;
    FOR part IN SELECT c.relname FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid
        WHERE i.inhparent='public.audit_logs'::regclass AND c.relnamespace='public'::regnamespace
          AND c.relname ~ '^audit_logs_[0-9]{4}_[0-9]{2}$' ORDER BY 1
    LOOP
        IF (to_date(right(part,7),'YYYY_MM') + interval '1 month') AT TIME ZONE 'UTC' > cutoff THEN
            CONTINUE;
        END IF;
        EXECUTE format('SELECT count(*) FROM public.%I HAVING bool_and(tenant_id=$1 AND created_at<$2)',part)
            INTO archived_rows USING owner_id,cutoff;
        IF archived_rows IS NULL OR archived_rows=0 THEN CONTINUE; END IF;
        month_name:=part;
        IF NOT preview THEN
            EXECUTE format('ALTER TABLE public.audit_logs DETACH PARTITION public.%I',part);
            EXECUTE format('CREATE TRIGGER sealed_archive BEFORE INSERT OR UPDATE OR DELETE OR TRUNCATE ON public.%I FOR EACH STATEMENT EXECUTE FUNCTION public.reject_audit_mutation()',part);
        END IF;
        RETURN NEXT;
    END LOOP;
END $$;
