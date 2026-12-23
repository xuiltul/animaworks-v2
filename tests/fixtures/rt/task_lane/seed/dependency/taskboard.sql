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
INSERT INTO "tasks" VALUES('hina','dep-task','{"task_id":"dep-task","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Use the prerequisite result.","assignee":"hina","status":"pending","summary":"Dependent task","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec"}}','{"task_id":"dep-task","title":"Dependent task","description":"Use the prerequisite result.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"hina"},"depends_on":["dep-prereq"]}',1,NULL,0);
INSERT INTO "tasks" VALUES('hina','dep-prereq','{"task_id":"dep-prereq","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Already finished prerequisite.","assignee":"hina","status":"done","summary":"Prerequisite summary.","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec","result_note":"Prerequisite result payload.","completed_by":"agent_declaration"}}','{"task_id":"dep-prereq","title":"Prerequisite task","description":"Already finished prerequisite.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"hina"}}',0,NULL,0);
INSERT INTO "tasks" VALUES('hina','sibling-task','{"task_id":"sibling-task","ts":"2026-12-20T10:00:00+09:00","source":"human","original_instruction":"Another task is running.","assignee":"hina","status":"in_progress","summary":"Sibling busy summary.","relay_chain":[],"updated_at":"2026-12-20T10:00:00+09:00","meta":{"executor":"taskexec"}}','{"task_id":"sibling-task","title":"Sibling task","description":"Another task is running.","task_type":"llm","submitted_by":"human","context":"Context body.","acceptance_criteria":["Acceptance criterion."],"constraints":["Constraint."],"file_paths":["notes.txt"],"working_directory":"<DATA>/animas/hina/work","reply_to":{"name":"hina"}}',1,NULL,0);
CREATE INDEX task_attempts_active ON task_attempts(anima, ended_at);
CREATE INDEX task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX task_waits_due ON task_waits(anima, kind, until);
COMMIT;
