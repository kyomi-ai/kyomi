-- KYO-1029: guided desktop setup state. Only the completed and dismissed flags
-- are stored; checklist item status is derived from real state on every load.
-- The old catalog_onboarding_completed column had no live writer and is removed.
ALTER TABLE workspaces
    ADD COLUMN setup_state JSONB NOT NULL DEFAULT '{}'::jsonb;

DROP INDEX IF EXISTS idx_workspaces_catalog_onboarding;

ALTER TABLE workspaces DROP COLUMN IF EXISTS catalog_onboarding_completed;
