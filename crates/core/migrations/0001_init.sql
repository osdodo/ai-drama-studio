CREATE TABLE projects (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
  format TEXT NOT NULL DEFAULT 'drama',   -- drama|remix; logline/genre/world_json below are for dramas only
  logline TEXT, genre TEXT,
  style_key TEXT, style_custom TEXT, aspect_ratio TEXT NOT NULL DEFAULT '9:16', prompt_lang TEXT DEFAULT 'zh',
  world_json TEXT,                 -- era and world (context for QA continuity checks)
  policy_json TEXT NOT NULL DEFAULT '{}', -- routing preset, budget, QA strictness, allowed models, rollout templates
  folder TEXT NOT NULL, metadata_json TEXT DEFAULT '{}', created_at TEXT, updated_at TEXT);

CREATE TABLE story_steps (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  step TEXT NOT NULL, version INTEGER NOT NULL, status TEXT NOT NULL, output_json TEXT,
  job_id INTEGER, confirmed_at TEXT, created_at TEXT, UNIQUE(project_id, step, version));

CREATE TABLE episodes (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  number INTEGER NOT NULL, title TEXT, outline_json TEXT, script TEXT, status TEXT DEFAULT 'draft',
  confirmed_at TEXT, created_at TEXT, updated_at TEXT, UNIQUE(project_id, number));

-- Scenes (dramatic scenes), not the location assets in locations
CREATE TABLE scenes (id INTEGER PRIMARY KEY, episode_id INTEGER NOT NULL REFERENCES episodes ON DELETE CASCADE,
  number INTEGER NOT NULL, location_id INTEGER REFERENCES locations, time_of_day TEXT, interior TEXT,
  summary TEXT, cast_json TEXT, beats_json TEXT, continuity_json TEXT, locked INTEGER DEFAULT 0,
  created_at TEXT, updated_at TEXT, UNIQUE(episode_id, number));

CREATE TABLE shots (id INTEGER PRIMARY KEY, scene_id INTEGER NOT NULL REFERENCES scenes ON DELETE CASCADE,
  number INTEGER NOT NULL, spec_json TEXT NOT NULL, dialogue_json TEXT, narration TEXT,
  model_pin TEXT, pipeline_pin TEXT, skip_json TEXT,   -- pinned template; skipped nodes
  locked INTEGER DEFAULT 0, created_at TEXT, updated_at TEXT, UNIQUE(scene_id, number));

CREATE TABLE characters (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  name TEXT NOT NULL, role_type TEXT, profile_json TEXT,   -- gender / age / personality / appearance
  anchors_json TEXT,                                        -- identity anchors / style words / palette
  voice_json TEXT, sort INTEGER DEFAULT 0, created_at TEXT, updated_at TEXT);
CREATE TABLE costumes (id INTEGER PRIMARY KEY, character_id INTEGER NOT NULL REFERENCES characters ON DELETE CASCADE,
  name TEXT NOT NULL, description TEXT, from_episode INTEGER, to_episode INTEGER, created_at TEXT);
CREATE TABLE locations (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  name TEXT NOT NULL, description TEXT, variants_json TEXT, created_at TEXT, updated_at TEXT);
CREATE TABLE props (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  name TEXT NOT NULL, description TEXT, created_at TEXT, updated_at TEXT);
CREATE TABLE provider_bindings (id INTEGER PRIMARY KEY, owner_kind TEXT NOT NULL, owner_id INTEGER NOT NULL,
  account_id INTEGER NOT NULL REFERENCES accounts ON DELETE CASCADE,
  kind TEXT NOT NULL,              -- subject|voice|lora
  remote_id TEXT, file TEXT, meta_json TEXT, status TEXT NOT NULL, created_at TEXT);

-- Version snapshots of every editable entity (undo, audit, human-intervention stats)
CREATE TABLE revisions (id INTEGER PRIMARY KEY, entity_kind TEXT NOT NULL, entity_id INTEGER NOT NULL,
  version INTEGER NOT NULL, snapshot_json TEXT NOT NULL, actor TEXT NOT NULL, reason TEXT, created_at TEXT,
  UNIQUE(entity_kind, entity_id, version));

-- Generated outputs
CREATE TABLE generations (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  owner_kind TEXT NOT NULL, owner_id INTEGER NOT NULL,   -- character|costume|location|prop|shot|scene|episode
  media TEXT NOT NULL,                                   -- image|video|audio
  slot TEXT NOT NULL,       -- ref_sheet|expr_sheet|first|last|grid|grid_tile_N|video|lipsync|dialogue|sfx|bgm|voice_sample|merged
  input_hash TEXT NOT NULL, template_key TEXT, template_version INTEGER,
  prompt TEXT, params_json TEXT, refs_json TEXT, account_id INTEGER, model TEXT, seed INTEGER,
  job_id INTEGER, parent_id INTEGER, attempt INTEGER DEFAULT 0,
  reason TEXT NOT NULL,     -- initial|stale|manual|qa_rework|degraded
  status TEXT NOT NULL, file TEXT, width INTEGER, height INTEGER, duration_ms INTEGER, error TEXT,
  selected INTEGER DEFAULT 0, created_at TEXT);
CREATE INDEX gen_owner ON generations(owner_kind, owner_id, media, slot);

CREATE TABLE qa_reports (id INTEGER PRIMARY KEY, generation_id INTEGER NOT NULL REFERENCES generations ON DELETE CASCADE,
  stage TEXT NOT NULL,      -- deterministic|vlm
  verdict TEXT NOT NULL, score REAL, issues_json TEXT, model TEXT, created_at TEXT);
CREATE TABLE reviews (id INTEGER PRIMARY KEY, generation_id INTEGER NOT NULL REFERENCES generations ON DELETE CASCADE,
  status TEXT NOT NULL,     -- pending|approved|rejected
  reason_tags TEXT, note TEXT, created_at TEXT, resolved_at TEXT);

-- Engine
CREATE TABLE plans (id INTEGER PRIMARY KEY, project_id INTEGER, origin TEXT NOT NULL, scope_json TEXT,
  items_json TEXT NOT NULL, estimate_json TEXT NOT NULL, status TEXT NOT NULL, expires_at TEXT, created_at TEXT);
CREATE TABLE runs (id INTEGER PRIMARY KEY, project_id INTEGER, plan_id INTEGER, origin TEXT NOT NULL,
  scope_json TEXT, policy_json TEXT, priority INTEGER DEFAULT 50, budget REAL, status TEXT NOT NULL,
  pause_reason TEXT, created_at TEXT, started_at TEXT, finished_at TEXT);
CREATE TABLE jobs (id INTEGER PRIMARY KEY, run_id INTEGER REFERENCES runs ON DELETE CASCADE, project_id INTEGER,
  kind TEXT NOT NULL, lane TEXT NOT NULL, target_kind TEXT, target_id INTEGER, priority INTEGER NOT NULL,
  depends_on_json TEXT, idempotency_key TEXT, input_hash TEXT, payload_json TEXT, result_json TEXT,
  route_json TEXT, account_id INTEGER, model TEXT, external_task_id TEXT,
  status TEXT NOT NULL, error_kind TEXT, error TEXT, attempts INTEGER DEFAULT 0, cancel_requested INTEGER DEFAULT 0,
  queued_at TEXT, started_at TEXT, external_done_at TEXT, finished_at TEXT);
CREATE INDEX jobs_ready ON jobs(status, lane, priority);
CREATE INDEX jobs_idem ON jobs(idempotency_key);
CREATE TABLE job_events (id INTEGER PRIMARY KEY, job_id INTEGER NOT NULL REFERENCES jobs ON DELETE CASCADE,
  event TEXT NOT NULL, message TEXT, data_json TEXT, created_at TEXT);
CREATE TABLE costs (id INTEGER PRIMARY KEY, job_id INTEGER, run_id INTEGER, project_id INTEGER, episode_id INTEGER,
  account_id INTEGER, model TEXT, unit TEXT, units REAL, unit_price REAL, amount REAL NOT NULL,
  estimated INTEGER NOT NULL, created_at TEXT);
CREATE TABLE runner_lease (id INTEGER PRIMARY KEY CHECK (id = 1), holder TEXT, heartbeat_at TEXT);

-- Accounts, role models, templates, stats
CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT NOT NULL, protocol TEXT NOT NULL, base_url TEXT,
  key_ref TEXT, models_json TEXT,  -- model ids this account can use, with price overrides
  max_concurrency INTEGER DEFAULT 2, rpm INTEGER, daily_budget REAL, upload_endpoint TEXT,
  enabled INTEGER DEFAULT 1, created_at TEXT);
CREATE TABLE role_models (key TEXT PRIMARY KEY, account_id INTEGER REFERENCES accounts ON DELETE SET NULL, model TEXT);
CREATE TABLE pipelines (key TEXT, version INTEGER, graph_json TEXT NOT NULL, applies_to_json TEXT,
  status TEXT NOT NULL, created_at TEXT, PRIMARY KEY(key, version));   -- user-saved pipeline templates
CREATE TABLE prompt_templates (key TEXT, family TEXT, lang TEXT, version INTEGER, content TEXT NOT NULL,
  status TEXT NOT NULL,            -- active|candidate|retired
  rollout REAL DEFAULT 0, created_at TEXT, PRIMARY KEY(key, family, lang, version));
CREATE TABLE model_stats (model TEXT, shot_class TEXT, n INTEGER, pass INTEGER, avg_cost REAL,
  p50_latency_ms INTEGER, updated_at TEXT, PRIMARY KEY(model, shot_class));

CREATE TABLE library_items (id INTEGER PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, data_json TEXT,
  files_json TEXT, tags TEXT, source_project_id INTEGER, created_at TEXT);
CREATE TABLE agent_messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects ON DELETE CASCADE,
  role TEXT NOT NULL, content_json TEXT NOT NULL, created_at TEXT);
CREATE TABLE pending_actions (id INTEGER PRIMARY KEY, project_id INTEGER, origin TEXT NOT NULL, tool TEXT NOT NULL,
  args_json TEXT NOT NULL, summary TEXT, status TEXT NOT NULL, created_at TEXT);
