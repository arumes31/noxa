-- voicx:no-transaction
-- 075_olm_staging_index.sql: every new private-message attempt counts and
-- expires staging attempts across all devices (state='staging', ordered by
-- deadline). The only index started with device_id, so each send scanned all
-- retained attempts, up to 10,000 per device.

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_olm_attempts_staging
    ON public.olm_attempts (deadline, device_id) WHERE state = 'staging';
