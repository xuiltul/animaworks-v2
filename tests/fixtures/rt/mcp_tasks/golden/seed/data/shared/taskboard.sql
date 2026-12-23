BEGIN TRANSACTION;
CREATE TABLE task_aliases (
    viewer TEXT NOT NULL,
    alias TEXT NOT NULL,
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    PRIMARY KEY(viewer, alias)
);
CREATE TABLE task_attempts (
    token TEXT PRIMARY KEY,
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    number INTEGER NOT NULL,
    identity_json TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    stop_kind TEXT,
    result_ref TEXT,
    UNIQUE(anima, task_id, number)
);
CREATE TABLE task_claim_control (
    anima TEXT PRIMARY KEY,
    paused INTEGER NOT NULL CHECK(paused IN (0,1))
);
CREATE TABLE task_delegation_keys (
    delegator TEXT NOT NULL,
    recipient TEXT NOT NULL,
    subject TEXT NOT NULL,
    version TEXT NOT NULL,
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(delegator, recipient, subject, version)
);
CREATE TABLE task_imports (
    anima TEXT PRIMARY KEY,
    imported_at TEXT NOT NULL,
    source_path TEXT NOT NULL,
    report_json TEXT NOT NULL
);
CREATE TABLE task_leases (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    holder TEXT NOT NULL,
    acquired_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    PRIMARY KEY(anima, task_id)
);
CREATE TABLE task_waits (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    ref_anima TEXT,
    ref_task_id TEXT,
    until TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY(anima, task_id)
);
CREATE TABLE task_wakeups (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    attempt_token TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL,
    acknowledged_at TEXT,
    PRIMARY KEY(anima, task_id, attempt_token)
);
CREATE TABLE tasks (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    entry_json TEXT NOT NULL,
    input_json TEXT,
    ready INTEGER NOT NULL DEFAULT 0 CHECK(ready IN (0,1)),
    current_attempt TEXT,
    archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)),
    PRIMARY KEY(anima, task_id)
);
INSERT INTO "tasks" VALUES('alice','t-own','{"task_id":"t-own","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"Do the owned task","assignee":"alice","status":"pending","summary":"Own pending task","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"executor":"taskexec","batch_id":"seedbatch","model":""}}','{"task_type":"llm","task_id":"t-own","title":"Own pending task","description":"Do the owned task","context":"","acceptance_criteria":[],"constraints":[],"file_paths":[],"submitted_by":"alice","submitted_at":"2026-01-02T03:04:05.123456+09:00","reply_to":"alice","source":"anima","working_directory":"","model":"","subject":"","version":""}',1,NULL,0);
INSERT INTO "tasks" VALUES('alice','t-other','{"task_id":"t-other","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"Another owned task","assignee":"alice","status":"pending","summary":"Second pending task","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"executor":"taskexec","batch_id":"seedbatch","model":"","depends_on":["t-own"]}}','{"task_type":"llm","task_id":"t-other","title":"Second pending task","description":"Another owned task","context":"","acceptance_criteria":[],"constraints":[],"file_paths":[],"submitted_by":"alice","submitted_at":"2026-01-02T03:04:05.123456+09:00","reply_to":"alice","source":"anima","working_directory":"","model":"","subject":"","version":"","depends_on":["t-own"]}',1,NULL,0);
INSERT INTO "tasks" VALUES('bob','t-bob','{"task_id":"t-bob","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"Bob does this","assignee":"bob","status":"pending","summary":"Bob pending task","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"executor":"taskexec","model":""}}','{"task_type":"llm","task_id":"t-bob","title":"Bob pending task","description":"Bob does this","context":"","acceptance_criteria":[],"constraints":[],"file_paths":[],"submitted_by":"alice","submitted_at":"2026-01-02T03:04:05.123456+09:00","reply_to":"alice","source":"anima","working_directory":"","model":"","subject":"","version":""}',1,NULL,0);
CREATE INDEX task_attempts_active ON task_attempts(anima, ended_at);
CREATE INDEX task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX task_waits_due ON task_waits(anima, kind, until);
COMMIT;
