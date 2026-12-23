BEGIN TRANSACTION;
CREATE TABLE task_aliases (
    viewer TEXT NOT NULL,
    alias TEXT NOT NULL,
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    PRIMARY KEY(viewer, alias)
);
INSERT INTO "task_aliases" VALUES('alice','d00000000001','bob','bobs-task');
INSERT INTO "task_aliases" VALUES('bob','foreign-1','alice','t-own');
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
INSERT INTO "task_delegation_keys" VALUES('alice','bob','seed-subject','v1','bob','bobs-task','2026-01-02T03:04:05.123456+09:00');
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
INSERT INTO "tasks" VALUES('alice','t-own','{"task_id":"t-own","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"Owned task body","assignee":"alice","status":"pending","summary":"Owned task","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"executor":"taskexec","model":""}}','{"task_type":"llm","task_id":"t-own","title":"Owned task","description":"Owned task body","context":"","acceptance_criteria":[],"constraints":[],"file_paths":[],"submitted_by":"alice","submitted_at":"2026-01-02T03:04:05.123456+09:00","reply_to":"alice","source":"anima","working_directory":"","model":"","subject":"","version":""}',1,NULL,0);
INSERT INTO "tasks" VALUES('alice','t-other','{"task_id":"t-other","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"Other task body","assignee":"alice","status":"pending","summary":"Other task","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"executor":"taskexec","model":""}}','{"task_type":"llm","task_id":"t-other","title":"Other task","description":"Other task body","context":"","acceptance_criteria":[],"constraints":[],"file_paths":[],"submitted_by":"alice","submitted_at":"2026-01-02T03:04:05.123456+09:00","reply_to":"alice","source":"anima","working_directory":"","model":"","subject":"","version":""}',1,NULL,0);
INSERT INTO "tasks" VALUES('bob','bobs-task','{"task_id":"bobs-task","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"Delegated body","assignee":"bob","status":"pending","summary":"Delegated work","relay_chain":["alice"],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"executor":"taskexec","model":""}}','{"task_type":"llm","task_id":"bobs-task","title":"Delegated work","description":"Delegated body","context":"","acceptance_criteria":[],"constraints":[],"file_paths":[],"submitted_by":"alice","submitted_at":"2026-01-02T03:04:05.123456+09:00","reply_to":"alice","source":"delegation","working_directory":"","model":"","subject":"seed-subject","version":"v1","relay_chain":["alice"]}',1,NULL,0);
CREATE INDEX task_attempts_active ON task_attempts(anima, ended_at);
CREATE INDEX task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX task_waits_due ON task_waits(anima, kind, until);
COMMIT;
