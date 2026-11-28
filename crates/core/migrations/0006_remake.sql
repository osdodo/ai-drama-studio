-- Character-swap format: segments cut from the reference video; consent of the people replaced and character likeness rights are both recorded.
CREATE TABLE segments (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  source_id INTEGER NOT NULL REFERENCES sources ON DELETE CASCADE,
  number INTEGER NOT NULL, in_ms INTEGER NOT NULL, out_ms INTEGER NOT NULL,
  persons INTEGER,
  mode TEXT NOT NULL DEFAULT 'replace',   -- replace|animate|keep
  character_id INTEGER REFERENCES characters ON DELETE SET NULL,
  target_json TEXT,
  prompt TEXT, locked INTEGER DEFAULT 0, created_at TEXT, updated_at TEXT,
  UNIQUE(project_id, number));
ALTER TABLE sources ADD COLUMN consent INTEGER DEFAULT 0;     -- the people replaced in the video have been informed and agreed
ALTER TABLE characters ADD COLUMN rights_ok INTEGER DEFAULT 0; -- original likeness, or authorized by the person
