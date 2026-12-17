-- KYO-1027: server-owned marker for datasources Kyomi itself provisions.
-- NULL is a customer datasource. Only the onboarding sample datasource and
-- analytics-site provisioning set this; a customer datasource on Kyomi Cloud
-- may never reach private addresses, even the same ClickHouse host and port.
-- SQLite does not support analytics sites. Legacy sample rows are reconciled
-- at startup only when they match the server's configured sample ClickHouse
-- target; their old is_sample key was user-writable and cannot be trusted.
ALTER TABLE datasource_configs
    ADD COLUMN managed_datasource TEXT
    CHECK (managed_datasource IS NULL OR managed_datasource IN ('sample_data', 'analytics_site'));
