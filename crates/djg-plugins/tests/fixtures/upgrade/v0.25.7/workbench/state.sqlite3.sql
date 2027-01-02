BEGIN TRANSACTION;
CREATE TABLE budget_alerts (
    budget_id TEXT NOT NULL,
    window    TEXT NOT NULL,
    threshold INTEGER NOT NULL,
    at        INTEGER NOT NULL,
    PRIMARY KEY (budget_id, window, threshold)
);
CREATE TABLE comparisons (
    comparison_id TEXT PRIMARY KEY,
    session_id    TEXT NOT NULL,
    question_seq  INTEGER NOT NULL,
    created_at    INTEGER NOT NULL,
    body          TEXT NOT NULL
);
CREATE TABLE context_exclusions (
    exclusion_id TEXT PRIMARY KEY,
    project_id   TEXT NOT NULL REFERENCES projects(project_id),
    kind         TEXT NOT NULL,
    pattern      TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    UNIQUE (project_id, kind, pattern)
);
CREATE TABLE context_pins (
    pin_id     TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    path       TEXT NOT NULL,
    start_line INTEGER NOT NULL DEFAULT 0,
    end_line   INTEGER NOT NULL DEFAULT 0,
    digest     TEXT NOT NULL,
    pinned_at  INTEGER NOT NULL,
    expires_at INTEGER,
    UNIQUE (project_id, path, start_line, end_line)
);
CREATE TABLE context_rules_rev (id INTEGER PRIMARY KEY CHECK (id = 1), rev INTEGER NOT NULL);
INSERT INTO "context_rules_rev" VALUES(1,1);
CREATE TABLE global_preferences (
    memory_id TEXT PRIMARY KEY,
    text TEXT NOT NULL UNIQUE,
    position INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE memory_drafts (
    draft_id       TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL REFERENCES projects(project_id),
    kind           TEXT NOT NULL,
    text           TEXT NOT NULL,
    source_session TEXT,
    source_event   INTEGER,
    created_at     INTEGER NOT NULL
);
CREATE TABLE memory_revisions (
    memory_id  TEXT NOT NULL REFERENCES project_memories(memory_id),
    revision   INTEGER NOT NULL,
    kind       TEXT NOT NULL,
    text       TEXT NOT NULL,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (memory_id, revision)
);
CREATE TABLE model_requests (
    request_id         TEXT PRIMARY KEY,
    owner              TEXT NOT NULL,
    state              TEXT NOT NULL,
    purpose            TEXT NOT NULL,
    attempt            INTEGER NOT NULL DEFAULT 1,
    provider_id        TEXT NOT NULL,
    model_id           TEXT NOT NULL,
    recipient          TEXT NOT NULL,
    project_id         TEXT,
    session_id         TEXT,
    root_session_id    TEXT,
    run_id             TEXT,
    task_id            TEXT,
    group_id           TEXT,
    origin             TEXT NOT NULL DEFAULT 'manual',
    started_at         INTEGER NOT NULL,
    settled_at         INTEGER,
    price_id           INTEGER REFERENCES price_versions(price_id),
    currency           TEXT,
    has_images         INTEGER NOT NULL DEFAULT 0,
    reserved           INTEGER,
    amount             INTEGER,
    input_tokens       INTEGER,
    cache_read_tokens  INTEGER,
    cache_write_tokens INTEGER,
    output_tokens      INTEGER,
    reasoning_tokens   INTEGER,
    cache_reported     INTEGER,
    complete           INTEGER NOT NULL DEFAULT 0,
    anomaly            TEXT
, comparison_id TEXT, ttft_ms INTEGER, gen_ms INTEGER, duration_ms INTEGER, cache_miss_reason TEXT);
INSERT INTO "model_requests" VALUES('01a2d551adb6749b8399cb005ba2ebab','db67f9f96b334cdf93eb1fca1083c928','settled','chat',1,'upgrade-mock','mock-0257-model','4135d5e38b0180cd4d2219a3f559dbc3ab427f68ae1dfcdbb166c0fa98b14a16','01a2d551-ad7c-718a-a75c-f5ec94c75fe7','01a2d551ad7d772a886a7a88a128815e','01a2d551ad7d772a886a7a88a128815e','01a2d551-ad93-7176-a04a-96984b30caeb',NULL,NULL,'manual',1798875229622,1798875229643,NULL,NULL,0,NULL,NULL,64,0,0,16,0,0,1,NULL,NULL,14,0,15,NULL);
INSERT INTO "model_requests" VALUES('01a2d551ade870b5aafb14c6a54f0318','db67f9f96b334cdf93eb1fca1083c928','uncertain','title',1,'upgrade-mock','mock-0257-model','4135d5e38b0180cd4d2219a3f559dbc3ab427f68ae1dfcdbb166c0fa98b14a16','01a2d551-ad7c-718a-a75c-f5ec94c75fe7','01a2d551ad7d772a886a7a88a128815e','01a2d551ad7d772a886a7a88a128815e',NULL,NULL,NULL,'manual',1798875229672,1798875229674,NULL,NULL,0,NULL,NULL,0,0,0,0,0,0,0,'no_usage',NULL,NULL,NULL,1,NULL);
INSERT INTO "model_requests" VALUES('01a2d551aed2752da6d0c25b7a930b33','78d454bf809c4c4982f89105a516847c','settled','chat',1,'upgrade-mock','mock-0257-model','4135d5e38b0180cd4d2219a3f559dbc3ab427f68ae1dfcdbb166c0fa98b14a16','01a2d551-ad7c-718a-a75c-f5ec94c75fe7','01a2d551ad7d772a886a7a88a128815e','01a2d551ad7d772a886a7a88a128815e','01a2d551-ae35-719e-baf1-0eba974492b9',NULL,NULL,'manual',1798875229906,1798875229932,NULL,NULL,0,NULL,NULL,64,0,0,16,0,0,1,NULL,NULL,14,0,14,NULL);
INSERT INTO "model_requests" VALUES('01a2d551af1773c797573d91a6b96a45','78d454bf809c4c4982f89105a516847c','uncertain','title',1,'upgrade-mock','mock-0257-model','4135d5e38b0180cd4d2219a3f559dbc3ab427f68ae1dfcdbb166c0fa98b14a16','01a2d551-ad7c-718a-a75c-f5ec94c75fe7','01a2d551ad7d772a886a7a88a128815e','01a2d551ad7d772a886a7a88a128815e',NULL,NULL,NULL,'manual',1798875229975,1798875229976,NULL,NULL,0,NULL,NULL,0,0,0,0,0,0,0,'no_usage',NULL,NULL,NULL,0,NULL);
CREATE TABLE notifications (
    notification_id TEXT PRIMARY KEY,
    dedupe_key      TEXT NOT NULL UNIQUE,
    kind            TEXT NOT NULL,
    reason_code     TEXT,
    run_id          TEXT,
    session_id      TEXT,
    project_id      TEXT,
    target_seq      INTEGER,
    title           TEXT NOT NULL,
    body            TEXT NOT NULL DEFAULT '',
    created_at      INTEGER NOT NULL,
    read_at         INTEGER
);
CREATE TABLE price_versions (
    price_id       INTEGER PRIMARY KEY,
    provider_id    TEXT NOT NULL,
    model_id       TEXT NOT NULL,
    currency       TEXT NOT NULL,
    input          INTEGER NOT NULL,
    cache_read     INTEGER NOT NULL,
    cache_write    INTEGER NOT NULL,
    output         INTEGER NOT NULL,
    images_as_input INTEGER NOT NULL DEFAULT 0,
    effective_from INTEGER NOT NULL,
    confirmed_on   TEXT,
    source         TEXT NOT NULL DEFAULT 'user',
    UNIQUE (provider_id, model_id, currency, input, cache_read, cache_write, output, images_as_input)
);
CREATE TABLE project_aliases (
    path       TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id)
, fs_dev INTEGER, fs_ino INTEGER);
CREATE TABLE project_memories (
    memory_id      TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL REFERENCES projects(project_id),
    kind           TEXT NOT NULL,
    text           TEXT NOT NULL,
    revision       INTEGER NOT NULL DEFAULT 1,
    enabled        INTEGER NOT NULL DEFAULT 1,
    source_session TEXT,
    source_event   INTEGER,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    expires_at     INTEGER
, preferred INTEGER NOT NULL DEFAULT 0);
CREATE TABLE project_models (
    project_id       TEXT PRIMARY KEY REFERENCES projects(project_id),
    provider_id      TEXT NOT NULL,
    model_id         TEXT NOT NULL,
    reasoning_effort TEXT,
    context_limit    INTEGER,
    recipient        TEXT NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE TABLE projects (
    project_id        TEXT PRIMARY KEY,
    path              TEXT NOT NULL UNIQUE,
    fs_dev            INTEGER,
    fs_ino            INTEGER,
    name              TEXT NOT NULL,
    created_at        INTEGER NOT NULL,
    last_seen_at      INTEGER NOT NULL,
    parent_project_id TEXT
);
INSERT INTO "projects" VALUES('01a2d551-ad7c-718a-a75c-f5ec94c75fe7','/private/tmp/djg-v0257-data/workspace',16777232,287761686,'workspace',1798875229564,1798875229564,NULL);
CREATE TABLE retry_actions (
    original_run TEXT NOT NULL,
    action_id    TEXT NOT NULL,
    session_id   TEXT,
    new_run      TEXT,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (original_run, action_id)
);
CREATE TABLE runs (
    run_id          TEXT PRIMARY KEY,
    project_id      TEXT,
    session_id      TEXT NOT NULL,
    root_session_id TEXT NOT NULL,
    origin          TEXT NOT NULL,
    task_id         TEXT,
    scheduled_for   INTEGER,
    retry_of        TEXT,
    started_at      INTEGER NOT NULL,
    finished_at     INTEGER,
    status          TEXT,
    failure         TEXT,
    summary         TEXT
);
INSERT INTO "runs" VALUES('01a2d551-ad93-7176-a04a-96984b30caeb','01a2d551-ad7c-718a-a75c-f5ec94c75fe7','01a2d551ad7d772a886a7a88a128815e','01a2d551ad7d772a886a7a88a128815e','manual',NULL,NULL,NULL,1798875229587,1798875229648,'done',NULL,'Offline assistant reply to: V0257_OLD_TURN 1: introduce legacy upgrade fixture');
INSERT INTO "runs" VALUES('01a2d551-ae35-719e-baf1-0eba974492b9','01a2d551-ad7c-718a-a75c-f5ec94c75fe7','01a2d551ad7d772a886a7a88a128815e','01a2d551ad7d772a886a7a88a128815e','manual',NULL,NULL,NULL,1798875229881,1798875229943,'done',NULL,'Offline assistant reply to: V0257_OLD_TURN 2: second legacy message');
CREATE TABLE session_fts (
    session_id TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    body       TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
) WITHOUT ROWID;
INSERT INTO "session_fts" VALUES('01a2d551ad7d772a886a7a88a128815e',3,'V0257_OLD_TURN 1: introduce legacy upgrade fixture');
INSERT INTO "session_fts" VALUES('01a2d551ad7d772a886a7a88a128815e',4,'Offline assistant reply to: V0257_OLD_TURN 1: introduce legacy upgrade fixture');
INSERT INTO "session_fts" VALUES('01a2d551ad7d772a886a7a88a128815e',6,'V0257_OLD_TURN 2: second legacy message');
INSERT INTO "session_fts" VALUES('01a2d551ad7d772a886a7a88a128815e',7,'Offline assistant reply to: V0257_OLD_TURN 2: second legacy message');
CREATE TABLE workspaces (
    project_id TEXT PRIMARY KEY REFERENCES projects(project_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    folders TEXT NOT NULL,
    revision INTEGER NOT NULL
, independent INTEGER NOT NULL DEFAULT 0 CHECK (independent IN (0, 1)));
CREATE TABLE worktrees (
    worktree_id  TEXT PRIMARY KEY,
    project_id   TEXT NOT NULL,
    repo_id      TEXT NOT NULL,
    repo_root    TEXT NOT NULL,
    common_dir   TEXT NOT NULL,
    admin_dir    TEXT NOT NULL,
    base_oid     TEXT NOT NULL,
    base_branch  TEXT,
    branch       TEXT NOT NULL,
    path         TEXT NOT NULL UNIQUE,
    subdir       TEXT NOT NULL DEFAULT '',
    session_id   TEXT,
    run_id       TEXT,
    owner_marker TEXT NOT NULL,
    state        TEXT NOT NULL DEFAULT 'active',
    merged_oid   TEXT,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    origin_dir   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX projects_fs ON projects(fs_dev, fs_ino);
CREATE INDEX runs_started ON runs(started_at DESC);
CREATE INDEX runs_task ON runs(task_id, started_at DESC);
CREATE INDEX runs_project ON runs(project_id, started_at DESC);
CREATE INDEX runs_root ON runs(root_session_id);
CREATE INDEX requests_started ON model_requests(started_at DESC, request_id);
CREATE INDEX requests_project ON model_requests(project_id, started_at DESC);
CREATE INDEX requests_run ON model_requests(run_id);
CREATE INDEX requests_root ON model_requests(root_session_id);
CREATE INDEX requests_task ON model_requests(task_id, started_at DESC);
CREATE INDEX requests_group ON model_requests(group_id, started_at DESC);
CREATE INDEX requests_open ON model_requests(state) WHERE state IN ('reserved', 'dispatched', 'uncertain');
CREATE INDEX project_aliases_project ON project_aliases(project_id);
CREATE INDEX notifications_created ON notifications(created_at DESC);
CREATE INDEX notifications_session ON notifications(session_id);
CREATE INDEX context_pins_project ON context_pins(project_id, pinned_at);
CREATE INDEX context_exclusions_project ON context_exclusions(project_id, created_at);
CREATE INDEX project_memories_project ON project_memories(project_id, created_at);
CREATE INDEX memory_drafts_project ON memory_drafts(project_id, created_at);
CREATE INDEX requests_comparison ON model_requests(comparison_id) WHERE comparison_id IS NOT NULL;
CREATE INDEX comparisons_session ON comparisons(session_id, created_at DESC);
CREATE INDEX worktrees_project ON worktrees(project_id, created_at DESC);
CREATE INDEX worktrees_session ON worktrees(session_id) WHERE session_id IS NOT NULL;
COMMIT;
