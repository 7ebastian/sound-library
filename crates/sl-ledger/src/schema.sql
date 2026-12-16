-- The durable ledger. One SQLite file per consumer project, kept in a
-- rollback journal so the file is complete on its own between writes.
--
-- The state of a comparison is the `decisions` row at `comparisons.revision`.
-- Decisions and notes are append only: a write adds a row and never edits one.

CREATE TABLE briefs (
    project_id TEXT NOT NULL,
    brief_id   TEXT NOT NULL,
    title      TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, brief_id)
) WITHOUT ROWID;

CREATE TABLE comparisons (
    id          TEXT PRIMARY KEY,
    project_id  TEXT NOT NULL,
    brief_id    TEXT NOT NULL,
    title       TEXT NOT NULL,
    round_label TEXT,
    question    TEXT,
    -- 'aligned': candidates share one timeline. 'restart': unrelated one-shots.
    switch_mode TEXT NOT NULL CHECK (switch_mode IN ('aligned', 'restart')),
    -- The revision token a write must present. Starts at 1.
    revision    INTEGER NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    FOREIGN KEY (project_id, brief_id) REFERENCES briefs (project_id, brief_id)
);
CREATE INDEX comparisons_by_brief ON comparisons (project_id, brief_id, created_at);

CREATE TABLE candidates (
    id            TEXT PRIMARY KEY,
    comparison_id TEXT NOT NULL REFERENCES comparisons (id),
    position      INTEGER NOT NULL,
    label         TEXT NOT NULL,
    title         TEXT NOT NULL,
    note          TEXT,
    -- What the candidate was cut or rendered from, when the agent names it.
    region_key    TEXT,
    recipe_id     TEXT,
    UNIQUE (comparison_id, label),
    UNIQUE (comparison_id, position)
);

-- One playable file per candidate and context. `id` is the opaque asset id
-- the review page asks for; the path never leaves this machine.
CREATE TABLE candidate_audio (
    id             TEXT PRIMARY KEY,
    candidate_id   TEXT NOT NULL REFERENCES candidates (id),
    variant        TEXT NOT NULL CHECK (variant IN ('solo', 'scene')),
    path           TEXT NOT NULL,
    duration_s     REAL NOT NULL,
    sample_rate    INTEGER NOT NULL,
    channels       INTEGER NOT NULL,
    -- Measured level and what it measures ('lufs_i' or 'rms'), when defined.
    loudness_basis TEXT,
    loudness_db    REAL,
    -- Preview-only offset that matches this file to the others of its variant.
    gain_db        REAL,
    -- Signed 8-bit (min, max) pairs across the file.
    peaks          BLOB NOT NULL,
    UNIQUE (candidate_id, variant)
);

-- The agent's pick. Never read as a choice.
CREATE TABLE recommendations (
    comparison_id TEXT PRIMARY KEY REFERENCES comparisons (id),
    candidate_id  TEXT NOT NULL REFERENCES candidates (id),
    reason        TEXT,
    created_at    INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE notes (
    id            INTEGER PRIMARY KEY,
    comparison_id TEXT NOT NULL REFERENCES comparisons (id),
    revision      INTEGER NOT NULL,
    actor         TEXT NOT NULL CHECK (actor IN ('human', 'agent')),
    text          TEXT NOT NULL,
    created_at    INTEGER NOT NULL
);

-- One row per revision, holding the whole state at that revision.
CREATE TABLE decisions (
    comparison_id       TEXT NOT NULL REFERENCES comparisons (id),
    revision            INTEGER NOT NULL,
    action              TEXT NOT NULL CHECK (action IN ('create', 'choose', 'reject_all', 'note', 'undo')),
    state               TEXT NOT NULL CHECK (state IN ('open', 'chosen', 'none')),
    chosen_candidate_id TEXT REFERENCES candidates (id),
    note_id             INTEGER REFERENCES notes (id),
    -- For an undo: the revision whose state this row restores.
    restores_revision   INTEGER,
    actor               TEXT NOT NULL CHECK (actor IN ('human', 'agent')),
    via                 TEXT NOT NULL CHECK (via IN ('page', 'cli')),
    created_at          INTEGER NOT NULL,
    PRIMARY KEY (comparison_id, revision),
    CHECK ((state = 'chosen') = (chosen_candidate_id IS NOT NULL))
) WITHOUT ROWID;

-- Candidates of comparisons whose current state is 'none', so the next search
-- for the same brief can leave them out. Maintained with every write.
CREATE TABLE rejected_candidates (
    project_id    TEXT NOT NULL,
    brief_id      TEXT NOT NULL,
    comparison_id TEXT NOT NULL REFERENCES comparisons (id),
    candidate_id  TEXT NOT NULL REFERENCES candidates (id),
    revision      INTEGER NOT NULL,
    rejected_at   INTEGER NOT NULL,
    PRIMARY KEY (comparison_id, candidate_id)
) WITHOUT ROWID;
CREATE INDEX rejected_by_brief ON rejected_candidates (project_id, brief_id);
