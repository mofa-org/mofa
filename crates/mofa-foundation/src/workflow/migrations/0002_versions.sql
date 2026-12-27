-- Explicitly activated workflow definition versions.
--
-- A row is written when a caller activates a version through the version
-- management API. Runs started without an explicit version resolve the active
-- row first and fall back to the most recently updated definition when no row
-- exists (for example definitions saved before this migration).

CREATE TABLE IF NOT EXISTS mofa_workflow_active_versions (
    tenant_id UUID NOT NULL,
    workflow_id TEXT NOT NULL,
    version TEXT NOT NULL,
    activated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, workflow_id),
    CONSTRAINT mofa_workflow_active_versions_definition_fk
        FOREIGN KEY (tenant_id, workflow_id, version)
        REFERENCES mofa_workflow_definitions (tenant_id, workflow_id, version)
        ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_mofa_workflow_active_versions_version
    ON mofa_workflow_active_versions (tenant_id, workflow_id, version);
