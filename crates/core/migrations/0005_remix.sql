-- Remix format: footage, samples, the main track and its beats, arranged clips. Positions are stored in beats, so changing the BPM realigns the whole arrangement.
CREATE TABLE sources (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  media TEXT NOT NULL,            -- video|audio|image
  origin TEXT NOT NULL,           -- upload|generated|library
  role TEXT NOT NULL DEFAULT 'material', -- material|bgm
  name TEXT, file TEXT, duration_ms INTEGER, generation_id INTEGER,
  rights_note TEXT,
  created_at TEXT);

CREATE TABLE samples (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  source_id INTEGER NOT NULL REFERENCES sources ON DELETE CASCADE,
  in_ms INTEGER NOT NULL, out_ms INTEGER NOT NULL,
  kind TEXT NOT NULL,             -- word|phrase|action|reaction|sfx|loop
  label TEXT, text TEXT, tags_json TEXT,
  base_pitch_hz REAL,
  created_at TEXT);

CREATE TABLE music (project_id INTEGER PRIMARY KEY REFERENCES projects ON DELETE CASCADE,
  source_id INTEGER REFERENCES sources ON DELETE SET NULL, bpm REAL, offset_ms REAL, meter TEXT DEFAULT '4/4',
  beats_json TEXT, sections_json TEXT, melody_json TEXT, lyrics_json TEXT);

CREATE TABLE cues (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  track TEXT NOT NULL,            -- video|voice|sfx|text
  at_beat REAL NOT NULL, len_beats REAL NOT NULL,
  sample_id INTEGER REFERENCES samples ON DELETE SET NULL,
  pitch TEXT, speed REAL DEFAULT 1, reverse INTEGER DEFAULT 0,
  effects_json TEXT, text TEXT, locked INTEGER DEFAULT 0, created_at TEXT, updated_at TEXT);
CREATE INDEX cues_time ON cues(project_id, track, at_beat);
