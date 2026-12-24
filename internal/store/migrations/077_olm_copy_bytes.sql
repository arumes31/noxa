-- 077_olm_copy_bytes.sql: store pending copy byte lengths via a generated
-- column so global, sender, recipient, and device budget sums use index-only
-- scans instead of visiting heap/TOAST pages under the global admission lock.

ALTER TABLE public.olm_deliveries
    ADD COLUMN IF NOT EXISTS copy_bytes INTEGER GENERATED ALWAYS AS (octet_length(copy)) STORED;

CREATE INDEX IF NOT EXISTS idx_olm_deliveries_pending_bytes
    ON public.olm_deliveries (id) INCLUDE (copy_bytes)
    WHERE state = 'pending';

CREATE INDEX IF NOT EXISTS idx_olm_deliveries_pending_sender_bytes
    ON public.olm_deliveries (sender, control) INCLUDE (copy_bytes)
    WHERE state = 'pending';

CREATE INDEX IF NOT EXISTS idx_olm_deliveries_pending_recipient_bytes
    ON public.olm_deliveries (principal, control) INCLUDE (copy_bytes)
    WHERE state = 'pending';

CREATE INDEX IF NOT EXISTS idx_olm_deliveries_pending_device_bytes
    ON public.olm_deliveries (device_id) INCLUDE (copy_bytes)
    WHERE state = 'pending';

CREATE INDEX IF NOT EXISTS idx_olm_deliveries_pending_control
    ON public.olm_deliveries (id)
    WHERE state = 'pending' AND control;

CREATE INDEX IF NOT EXISTS idx_olm_directory_keys_purgeable
    ON public.olm_directory_keys (device_id)
    WHERE lifecycle IN ('closed', 'received') AND octet_length(bundle) > 0;
