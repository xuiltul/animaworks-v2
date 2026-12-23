// No provider, network account or external scheduler is needed for this test.
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::{
    fs,
    process::{Child, Command},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::Barrier,
    time::{sleep, timeout},
};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn concurrent_agents_and_native_ledger() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let state = root.join("state");
    let data = root.join("data");
    let barrier = Arc::new(Barrier::new(2));
    let api=Router::new().route("/chat/completions",post(move|Json(request):Json<Value>|{
        let barrier=barrier.clone();
        async move {
            assert_eq!(request["model"],"mock");
            timeout(Duration::from_secs(5),barrier.wait()).await.expect("agents were serialized");
            Json(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    for name in ["alpha", "beta"] {
        let p = data.join("animas").join(name);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("IDENTITY.md"), "Respond briefly").unwrap();
        fs::write(
            p.join("status.json"),
            r#"{"model":"openai/mock","enabled":true}"#,
        )
        .unwrap();
        fs::write(
            p.join("cron.md"),
            "## scheduled\nschedule: * * * * *\ntype: llm\nReply ok",
        )
        .unwrap();
    }
    let bin = env!("CARGO_BIN_EXE_animaworks-v2");
    let start = || {
        Server(
            Command::new(bin)
                .arg(&data)
                .arg(&state)
                .arg("0")
                .env_clear()
                .env("AW_V2_AUTO", "alpha,beta")
                .env("AW_V2_OPENAI_BASE", format!("http://{address}"))
                .env("AW_V2_PARALLEL", "2")
                .spawn()
                .unwrap(),
        )
    };
    let _server = start();
    timeout(Duration::from_secs(10), async {
        loop {
            sleep(Duration::from_millis(100)).await;
            let db_path = data.join("run/cron-v2/dispatch.sqlite3");
            if !db_path.exists() {
                continue;
            }
            let db = rusqlite::Connection::open(db_path).unwrap();
            // The server creates the file before its tables: not ready yet.
            let Ok(completed) = db.query_row(
                "SELECT count(DISTINCT owner) FROM runs WHERE status='done'",
                [],
                |r| r.get::<_, i64>(0),
            ) else {
                continue;
            };
            if completed == 2
                && rusqlite::Connection::open(state.join("events.sqlite3"))
                    .unwrap()
                    .query_row(
                        "SELECT COUNT(DISTINCT name) FROM events WHERE status='done'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0)
                    == 2
            {
                break;
            }
        }
    })
    .await
    .expect("two independent schedules must complete");
    let db = rusqlite::Connection::open(state.join("events.sqlite3")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(DISTINCT name) FROM events WHERE status='done' AND reply='ok'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    let result = Command::new(bin)
        .args(["bridge", "reconcile"])
        .arg(&data)
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["matched"],
        2
    );
    task.abort();
}

#[tokio::test]
async fn task_dependencies_and_inbox_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let state = root.join("state");
    let data = root.join("data");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let api=Router::new().route("/chat/completions",post(||async{
        Json(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"verified\nTASK_DONE"}}]}))
    }));
    let task = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    for name in ["example", "manager"] {
        let p = data.join("animas").join(name);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("IDENTITY.md"), "Test").unwrap();
        fs::write(p.join("status.json"), r#"{"model":"openai/mock"}"#).unwrap();
    }
    let inbox = data.join("shared/inbox/example");
    fs::create_dir_all(&inbox).unwrap();
    fs::write(inbox.join("msg1.json"),json!({"id":"msg1","to_person":"example","from_person":"manager","source":"anima","type":"message","thread_id":"thread","content":"hello"}).to_string()).unwrap();
    let db = rusqlite::Connection::open(data.join("shared/taskboard.sqlite3")).unwrap();
    db.execute_batch(include_str!("fixtures/taskboard.sql"))
        .unwrap();
    for (id, ready, deps) in [
        ("first", 1, json!([])),
        ("second", 1, json!(["first"])),
        ("hold", 0, json!([])),
    ] {
        let payload =
            json!({"task_type":"llm","description":"Test","depends_on":deps,"reply_to":"manager"});
        db.execute("INSERT INTO tasks(anima,task_id,entry_json,input_json,ready) VALUES('example',?1,'{\"status\":\"pending\",\"meta\":{}}',?2,?3)",rusqlite::params![id,payload.to_string(),ready]).unwrap();
    }
    let _server = Server(
        Command::new(env!("CARGO_BIN_EXE_animaworks-v2"))
            .arg(&data)
            .arg(&state)
            .arg("0")
            .env_clear()
            .env("AW_V2_AUTO", "example")
            .env("AW_V2_OPENAI_BASE", format!("http://{address}"))
            .env("AW_V2_LEGACY_WRITES", "1")
            .spawn()
            .unwrap(),
    );
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    timeout(Duration::from_secs(32),async{
        loop {
            sleep(Duration::from_millis(100)).await;
            if inbox.join("processed/msg1.json").exists() && count("SELECT COUNT(*) FROM task_attempts WHERE ended_at IS NOT NULL AND stop_kind='completed'")==2{break;}
        }
    }).await.expect("dependent legacy task was not resolved");
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM tasks WHERE task_id='hold' AND ready=0 AND json_extract(entry_json,'$.status')='pending'"
        ),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM task_wakeups WHERE reason='completion'"),
        2
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM task_attempts a JOIN task_attempts b ON a.task_id='first' AND b.task_id='second' AND a.ended_at<=b.started_at"
        ),
        1
    );
    assert!(!inbox.join("msg1.json").exists());
    task.abort();
}
