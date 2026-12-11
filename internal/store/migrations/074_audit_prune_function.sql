-- 074_audit_prune_function.sql: audit retention runs through an owner-rights
-- function that can never delete events younger than the 180-day retention
-- window, so the serving role needs no UPDATE or DELETE on audit_log
-- (revoked by scripts/provision-database-roles.sql).

CREATE OR REPLACE FUNCTION public.noxa_prune_audit_log(cutoff timestamptz, batch integer)
RETURNS integer
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    removed integer;
BEGIN
    DELETE FROM public.audit_log WHERE (id, created_at) IN (
        SELECT id, created_at FROM public.audit_log
        WHERE created_at < LEAST(cutoff, pg_catalog.now() - interval '4320 hours')
        ORDER BY created_at, id LIMIT LEAST(GREATEST(batch, 0), 5000)
        FOR UPDATE SKIP LOCKED);
    GET DIAGNOSTICS removed = ROW_COUNT;
    RETURN removed;
END
$$;
REVOKE ALL ON FUNCTION public.noxa_prune_audit_log(timestamptz, integer) FROM PUBLIC;

-- Existing installs: apply the same split now. Fresh installs create
-- noxa_runtime later, in scripts/provision-database-roles.sql.
DO $$
DECLARE
    rel regclass;
BEGIN
    IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'noxa_runtime') THEN
        GRANT EXECUTE ON FUNCTION public.noxa_prune_audit_log(timestamptz, integer) TO noxa_runtime;
        FOR rel IN SELECT 'public.audit_log'::regclass
                   UNION ALL SELECT inhrelid::regclass FROM pg_catalog.pg_inherits
                   WHERE inhparent = 'public.audit_log'::regclass LOOP
            EXECUTE format('REVOKE UPDATE, DELETE, TRUNCATE ON %s FROM noxa_runtime', rel);
        END LOOP;
    END IF;
END
$$;
