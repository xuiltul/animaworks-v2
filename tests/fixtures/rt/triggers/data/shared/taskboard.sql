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
INSERT INTO "tasks" VALUES('hana','a1b2c3d4e5f6','{"task_id":"a1b2c3d4e5f6","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"請求データを集計する","assignee":"hana","status":"pending","summary":"請求データの集計","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"executor":"taskexec"}}',NULL,0,NULL,0);
INSERT INTO "tasks" VALUES('hana','111111111111','{"task_id":"111111111111","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"返信を待つ（スレッド一致）","assignee":"hana","status":"pending","summary":"スレッド一致の待ちタスク","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"waiting_for":{"kind":"message","ref":"thread:thr-hana-1"}}}',NULL,0,NULL,0);
INSERT INTO "tasks" VALUES('hana','222222222222','{"task_id":"222222222222","ts":"2026-01-02T03:04:05.123456+09:00","source":"anima","original_instruction":"返信を待つ（相手名一致）","assignee":"hana","status":"pending","summary":"相手名一致の待ちタスク","relay_chain":[],"updated_at":"2026-01-02T03:04:05.123456+09:00","meta":{"waiting_for":{"kind":"message","ref":"sora"}}}',NULL,0,NULL,0);
CREATE INDEX task_attempts_active ON task_attempts(anima, ended_at);
CREATE INDEX task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX task_waits_due ON task_waits(anima, kind, until);
COMMIT;
