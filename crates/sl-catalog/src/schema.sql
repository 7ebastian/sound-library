-- Rebuildable catalog (KTD1, KTD2). Everything here can be regenerated from
-- the library folders, so nothing durable (choices, recipes) lives in it.
-- Timestamps are Unix seconds. Text from recordings and spreadsheets is
-- untrusted data and only ever enters through bound parameters.

CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS libraries (
  id                  TEXT PRIMARY KEY,
  name                TEXT NOT NULL,
  sheet_hash          TEXT,
  sheet_rows          INTEGER NOT NULL DEFAULT 0,
  last_scan_started   INTEGER,
  last_scan_completed INTEGER
) WITHOUT ROWID;

-- One row per catalogued entry: a file on disk, or a spreadsheet row with no
-- file (state 'listed'). The row id is the entry's identity: a moved file
-- keeps its row, a file whose bytes change keeps its row and is flagged.
--
-- Lifecycle: listed -> present -> hashed -> analyzed -> embedded.
-- 'failed' is a file on disk that did not validate or decode.
-- 'missing' is a file that was catalogued and is no longer on disk.
CREATE TABLE IF NOT EXISTS files (
  id               INTEGER PRIMARY KEY,
  library_id       TEXT NOT NULL REFERENCES libraries(id),
  filename         TEXT NOT NULL,
  rel_path         TEXT,              -- relative to the library root, NULL when listed only
  state            TEXT NOT NULL CHECK (state IN
                     ('listed','present','hashed','analyzed','embedded','failed','missing')),
  content_hash     TEXT,              -- BLAKE3 of the file bytes, hex
  previous_hash    TEXT,              -- hash before the last byte change
  changed_at       INTEGER,           -- when a byte change was last seen
  size_bytes       INTEGER,
  mtime_ns         INTEGER,
  format           TEXT,              -- wav_pcm, wav_float
  sample_rate      INTEGER,
  channels         INTEGER,
  bits_per_sample  INTEGER,
  frames           INTEGER,
  duration_s       REAL,
  cue_frames       TEXT,              -- JSON array of explicit cue points
  sheet_row_id     INTEGER,           -- unique spreadsheet match, if any
  -- Preferred value per field, resolved from file_fields by source priority.
  cat_id           TEXT,
  category         TEXT,
  sub_category     TEXT,
  fx_name          TEXT,
  keywords         TEXT,
  description      TEXT,
  failure          TEXT,              -- cause when state = 'failed'
  analysis_version INTEGER,           -- sl_dsp::ANALYSIS_VERSION that produced the regions
  seen_scan        INTEGER,           -- last scan job that saw the file
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS files_path ON files(library_id, rel_path) WHERE rel_path IS NOT NULL;
CREATE INDEX IF NOT EXISTS files_hash ON files(content_hash);
CREATE INDEX IF NOT EXISTS files_name ON files(library_id, filename);
CREATE INDEX IF NOT EXISTS files_state ON files(state);
CREATE INDEX IF NOT EXISTS files_sheet ON files(sheet_row_id);

-- Every value each source gave for a field, kept with its provenance so
-- competing values stay visible. Sources in priority order: ixml_user,
-- ixml_steinberg, xmp, bext, info, sheet, filename, folder.
CREATE TABLE IF NOT EXISTS file_fields (
  file_id  INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  field    TEXT NOT NULL,
  source   TEXT NOT NULL,
  priority INTEGER NOT NULL,
  value    TEXT NOT NULL,
  PRIMARY KEY (file_id, field, source, value)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS sheet_rows (
  id          INTEGER PRIMARY KEY,
  library_id  TEXT NOT NULL REFERENCES libraries(id),
  row_index   INTEGER NOT NULL,
  filename    TEXT NOT NULL,
  fields      TEXT NOT NULL,          -- JSON object: column header -> cell text
  match_state TEXT NOT NULL DEFAULT 'unmatched'
                CHECK (match_state IN ('unmatched','matched','listed_only','ambiguous')),
  UNIQUE (library_id, row_index)
);
CREATE INDEX IF NOT EXISTS sheet_rows_name ON sheet_rows(library_id, filename);

-- What happened to a file: moved, changed, missing, restored, failed.
CREATE TABLE IF NOT EXISTS file_events (
  id      INTEGER PRIMARY KEY,
  file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  kind    TEXT NOT NULL,
  detail  TEXT,
  at      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS file_events_file ON file_events(file_id);

-- Scan and analysis jobs, for progress, failures and what remains (R4).
CREATE TABLE IF NOT EXISTS jobs (
  id          INTEGER PRIMARY KEY,
  kind        TEXT NOT NULL,          -- scan, analyze, embed
  library_id  TEXT,
  state       TEXT NOT NULL CHECK (state IN ('running','completed','interrupted','failed')),
  total       INTEGER NOT NULL DEFAULT 0,
  done        INTEGER NOT NULL DEFAULT 0,
  failed      INTEGER NOT NULL DEFAULT 0,
  skipped     INTEGER NOT NULL DEFAULT 0,
  started_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL,
  finished_at INTEGER,
  detail      TEXT
);

-- Lexical index over every entry, playable or listed only. rowid = files.id.
CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5(
  filename, fx_name, category, sub_category, cat_id, keywords, description, folder, other,
  tokenize = 'porter unicode61 remove_diacritics 2'
);

-- Regions are the unit of search (KTD3). Boundaries are source sample frames,
-- half open. `key` is stable across catalog rebuilds because it derives from
-- the content hash: "<hash16>:<kind letter>:<start>-<end>".
CREATE TABLE IF NOT EXISTS regions (
  id             INTEGER PRIMARY KEY,
  key            TEXT NOT NULL UNIQUE,
  file_id        INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  content_hash   TEXT NOT NULL,
  kind           TEXT NOT NULL CHECK (kind IN ('window','event','gesture','loop')),
  start_frame    INTEGER NOT NULL,
  end_frame      INTEGER NOT NULL,
  sample_rate    INTEGER NOT NULL,
  channels       INTEGER NOT NULL,
  duration_s     REAL NOT NULL,
  stale          INTEGER NOT NULL DEFAULT 0,  -- 1 once the file bytes changed
  hints          TEXT,                        -- JSON, see sl_dsp::RegionHints
  -- Measurements. NULL means undefined, never an invented level.
  lufs_i         REAL,
  true_peak_db   REAL,
  sample_peak_db REAL,
  rms_db         REAL,
  energy_db      REAL,
  crest_db       REAL,
  centroid_hz    REAL,
  band_db        TEXT,                        -- JSON array, one level per band
  attack_ms      REAL,
  decay_ms       REAL,
  onset_count    INTEGER NOT NULL DEFAULT 0,
  onsets         TEXT,                        -- JSON array of frames from region start
  loop_seam      REAL,
  channel_rms_db TEXT,                        -- JSON array
  width          REAL,
  mono_compat    REAL
);
CREATE INDEX IF NOT EXISTS regions_file ON regions(file_id);
CREATE INDEX IF NOT EXISTS regions_kind ON regions(kind, stale);

-- Per-file analysis: loudness, the fixed-grid band energy map and waveform peaks.
CREATE TABLE IF NOT EXISTS file_analysis (
  file_id          INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
  content_hash     TEXT NOT NULL,
  analysis_version INTEGER NOT NULL,
  analyzed_at      INTEGER NOT NULL,
  lufs_i           REAL,
  true_peak_db     REAL,
  sample_peak_db   REAL,
  onset_count      INTEGER NOT NULL DEFAULT 0,
  grid_hop_frames  INTEGER NOT NULL,
  grid_bands       INTEGER NOT NULL,
  grid_band_edges  TEXT NOT NULL,             -- JSON array of band edges in Hz
  grid_cells       INTEGER NOT NULL,
  grid             BLOB NOT NULL              -- see sl_dsp::Grid::to_bytes
);

-- Waveform minima and maxima at several zoom levels (0 is finest).
CREATE TABLE IF NOT EXISTS file_peaks (
  file_id        INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  level          INTEGER NOT NULL,
  frames_per_bin INTEGER NOT NULL,
  channels       INTEGER NOT NULL,
  data           BLOB NOT NULL,               -- see sl_dsp::PeakLevel
  PRIMARY KEY (file_id, level)
) WITHOUT ROWID;
