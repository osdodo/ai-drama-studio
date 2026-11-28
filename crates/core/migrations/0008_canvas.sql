-- Short-film canvas: freely wired nodes. A node's outputs are generations (owner_kind = 'node', slot = 'out').
CREATE TABLE nodes (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  kind TEXT NOT NULL,          -- text|image|video|audio|merge
  title TEXT, x REAL NOT NULL DEFAULT 0, y REAL NOT NULL DEFAULT 0,
  text TEXT,                   -- text node content; a generation node's own prompt
  params_json TEXT,            -- {"model","duration_s","aspect"}
  created_at TEXT, updated_at TEXT);
CREATE TABLE edges (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  from_id INTEGER NOT NULL REFERENCES nodes ON DELETE CASCADE,
  to_id INTEGER NOT NULL REFERENCES nodes ON DELETE CASCADE,
  created_at TEXT, UNIQUE(from_id, to_id));
