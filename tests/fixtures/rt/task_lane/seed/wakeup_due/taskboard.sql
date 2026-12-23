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
INSERT INTO "task_attempts" VALUES('00000000000000000000000000000000','hina','wake-completion',1,'{"pid":1234,"process_start_time":0}','2026-12-20T10:00:00+09:00','2026-12-20T10:00:00+09:00','completed','');
INSERT INTO "task_attempts" VALUES('00000000000000000000000000000001','hina','wake-self',1,'{"pid":1234,"process_start_time":0}','2026-12-20T10:00:00+09:00','2026-12-20T10:00:00+09:00','completed','');
INSERT INTO "task_attempts" VALUES('00000000000000000000000000000002','hina','wake-normal',1,'{"pid":1234,"process_start_time":0}','2026-12-20T10:00:00+09:00','2026-12-20T10:00:00+09:00','normal','');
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
INSERT INTO "task_wakeups" VALUES('hina','wake-completion','00000000000000000000000000000000','completion','2026-12-20T10:00:00+09:00',NULL);
INSERT INTO "task_wakeups" VALUES('hina','wake-self','00000000000000000000000000000001','completion','2026-12-20T10:00:00+09:00',NULL);
INSERT INTO "task_wakeups" VALUES('hina','wake-normal','00000000000000000000000000000002','normal','2026-12-20T10:00:00+09:00',NULL);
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
INSERT INTO "tasks" VALUES('hina','wake-completion','{"task_id":"wake-completion","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Deliver a completion wakeup.","assignee":"hina","status":"done","summary":"Completion summary.","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec","last_run_stop_kind":"completed","last_attempt_token":"00000000000000000000000000000000"}}','{"task_id":"wake-completion","title":"Wakeup completion task","description":"Deliver a completion wakeup.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"manager"}}',0,NULL,0);
INSERT INTO "tasks" VALUES('hina','wake-self','{"task_id":"wake-self","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Completion addressed back to the owner.","assignee":"hina","status":"done","summary":"Self completion summary.","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec","last_run_stop_kind":"completed","last_attempt_token":"00000000000000000000000000000001"}}','{"task_id":"wake-self","title":"Wakeup self completion task","description":"Completion addressed back to the owner.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"hina"}}',0,NULL,0);
INSERT INTO "tasks" VALUES('hina','wake-normal','{"task_id":"wake-normal","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Undeclared completion wakeup.","assignee":"hina","status":"pending","summary":"Undeclared summary.","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec","last_run_stop_kind":"normal","last_attempt_token":"00000000000000000000000000000002"}}','{"task_id":"wake-normal","title":"Wakeup undeclared task","description":"Undeclared completion wakeup.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"reviewer"}}',0,NULL,0);
CREATE INDEX task_attempts_active ON task_attempts(anima, ended_at);
CREATE INDEX task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX task_waits_due ON task_waits(anima, kind, until);
COMMIT;
