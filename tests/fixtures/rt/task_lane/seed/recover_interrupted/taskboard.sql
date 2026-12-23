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
INSERT INTO "task_attempts" VALUES('00000000000000000000000000000000','hina','recover-pending',1,'{"pid":999999999,"process_start_time":0}','2026-12-20T10:00:00+09:00',NULL,NULL,NULL);
INSERT INTO "task_attempts" VALUES('00000000000000000000000000000001','hina','recover-done',1,'{"pid":999999999,"process_start_time":0}','2026-12-20T10:00:00+09:00',NULL,NULL,NULL);
INSERT INTO "task_attempts" VALUES('00000000000000000000000000000002','hina','recover-cancelled',1,'{"pid":999999999,"process_start_time":0}','2026-12-20T10:00:00+09:00',NULL,NULL,NULL);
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
INSERT INTO "tasks" VALUES('hina','recover-pending','{"task_id":"recover-pending","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Owner died while the task was in progress.","assignee":"hina","status":"in_progress","summary":"Recover pending task","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec"}}','{"task_id":"recover-pending","title":"Recover pending task","description":"Owner died while the task was in progress.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"hina"}}',0,'00000000000000000000000000000000',0);
INSERT INTO "tasks" VALUES('hina','recover-done','{"task_id":"recover-done","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Owner died after the task was marked done.","assignee":"hina","status":"done","summary":"Recovered done summary.","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec","result_note":"Recovered done result."}}','{"task_id":"recover-done","title":"Recover done task","description":"Owner died after the task was marked done.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"manager"}}',0,'00000000000000000000000000000001',0);
INSERT INTO "tasks" VALUES('hina','recover-cancelled','{"task_id":"recover-cancelled","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Owner died after the task was cancelled.","assignee":"hina","status":"cancelled","summary":"Recovered cancelled summary.","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec"}}','{"task_id":"recover-cancelled","title":"Recover cancelled task","description":"Owner died after the task was cancelled.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"manager"}}',0,'00000000000000000000000000000002',0);
CREATE INDEX task_attempts_active ON task_attempts(anima, ended_at);
CREATE INDEX task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX task_waits_due ON task_waits(anima, kind, until);
COMMIT;
