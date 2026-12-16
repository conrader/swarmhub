BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS project_transports (
    project TEXT PRIMARY KEY NOT NULL REFERENCES projects(id) ON DELETE CASCADE
        CHECK (project = CAST(CAST(project AS INTEGER) AS TEXT)),
    project_transport TEXT NOT NULL DEFAULT 'core' CHECK(project_transport IN ('core','local','node')),
    node_host TEXT,
    node_project_id TEXT,
    lease_class TEXT,
    updated_ms INTEGER NOT NULL,
    CHECK (CASE WHEN project_transport='node' THEN
        node_host IS NOT NULL AND length(node_host)>0 AND
        node_project_id IS NOT NULL AND length(node_project_id)>0
        ELSE node_host IS NULL AND node_project_id IS NULL AND lease_class IS NULL END)
);
PRAGMA user_version = 155;
COMMIT;
