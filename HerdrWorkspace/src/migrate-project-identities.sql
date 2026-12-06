BEGIN IMMEDIATE;
-- Keep existing project IDs and the foreign keys that cite them. Reserve known missing
-- IDs before removing their stale grants. A retired ID cannot be assigned again.
CREATE TABLE IF NOT EXISTS retired_project_ids (
  id INTEGER PRIMARY KEY,
  was_project INTEGER NOT NULL DEFAULT 0 CHECK(was_project IN (0,1))
);
INSERT OR IGNORE INTO retired_project_ids(id)
  SELECT project FROM agent_projects WHERE NOT EXISTS (SELECT 1 FROM projects WHERE id=project)
  UNION
  SELECT grant.value FROM bots, json_each(CASE WHEN json_valid(bots.projects) THEN bots.projects ELSE '[]' END) AS grant
  WHERE grant.type='integer' AND NOT EXISTS (SELECT 1 FROM projects WHERE id=grant.value);

DELETE FROM agent_projects WHERE project IN (SELECT id FROM retired_project_ids);
UPDATE bots SET projects='[]'
  WHERE CASE WHEN json_valid(projects) THEN json_type(projects) <> 'array' ELSE true END;
UPDATE bots SET projects=(
    SELECT json_group_array(grant.value) FROM json_each(bots.projects) AS grant
    JOIN projects p ON p.id=grant.value AND grant.type='integer'
    WHERE p.created_ms<=bots.updated_ms
  )
  WHERE EXISTS (
    SELECT 1 FROM json_each(bots.projects) AS grant WHERE grant.type<>'integer'
    OR NOT EXISTS (SELECT 1 FROM projects WHERE id=grant.value AND created_ms<=bots.updated_ms)
  );

CREATE TRIGGER IF NOT EXISTS project_id_not_retired AFTER INSERT ON projects
WHEN EXISTS (SELECT 1 FROM retired_project_ids WHERE id=NEW.id) BEGIN
  SELECT RAISE(ABORT,'This project ID was retired');
END;
CREATE TRIGGER IF NOT EXISTS project_id_immutable BEFORE UPDATE ON projects
WHEN OLD.id<>NEW.id BEGIN
  SELECT RAISE(ABORT,'Project IDs are immutable');
END;
CREATE TRIGGER IF NOT EXISTS project_retire_id AFTER DELETE ON projects BEGIN
  INSERT INTO retired_project_ids(id,was_project) VALUES(OLD.id,1);
  UPDATE bots SET projects=(
    SELECT json_group_array(grant.value) FROM json_each(bots.projects) AS grant WHERE grant.value<>OLD.id
  )
  WHERE EXISTS (SELECT 1 FROM json_each(bots.projects) AS grant WHERE grant.value=OLD.id);
END;
PRAGMA user_version = 118;
COMMIT;
