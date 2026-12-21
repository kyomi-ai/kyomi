-- KYO-1029: see the PostgreSQL migration 20261221000000.
ALTER TABLE workspaces
    ADD COLUMN setup_state TEXT NOT NULL DEFAULT '{}';

DROP INDEX IF EXISTS idx_workspaces_catalog_onboarding;

ALTER TABLE workspaces DROP COLUMN catalog_onboarding_completed;
