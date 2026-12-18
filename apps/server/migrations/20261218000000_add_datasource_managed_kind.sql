-- KYO-1027: server-owned marker for datasources Kyomi itself provisions.
-- NULL is a customer datasource. Only the onboarding sample datasource and
-- analytics-site provisioning set this; a customer datasource on Kyomi Cloud
-- may never reach private addresses, even the same ClickHouse host and port.
ALTER TABLE public.datasource_configs
    ADD COLUMN managed_datasource TEXT;

ALTER TABLE public.datasource_configs
    ADD CONSTRAINT datasource_configs_managed_datasource_check
    CHECK (managed_datasource IS NULL OR managed_datasource IN ('sample_data', 'analytics_site'));

-- Backfill existing Kyomi-provisioned analytics-site rows, which are linked
-- by the server-owned analytics_sites.datasource_id relation. Legacy sample
-- rows are reconciled at startup only when they match the server's configured
-- sample ClickHouse target; their old is_sample connection_config key was
-- user-writable and cannot be trusted as a marker.
UPDATE public.datasource_configs
SET managed_datasource = 'analytics_site'
WHERE id IN (
    SELECT datasource_id FROM public.analytics_sites WHERE datasource_id IS NOT NULL
);
