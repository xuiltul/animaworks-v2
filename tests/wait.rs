use std::{fs, process::Command, time::Duration};
#[test]
fn detached_result_is_local_and_literal() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path();
    fs::create_dir(home.join("run")).unwrap();
    let exe = home.join("run/aw-wait");
    fs::copy(env!("CARGO_BIN_EXE_aw-wait"), &exe).unwrap();
    for (cmd, args, code) in [
        ("/bin/echo", vec!["$HOME ; *"], "0\n"),
        ("/usr/bin/false", vec![], "1\n"),
        ("/no/such/executable", vec![], "127\n"),
    ] {
        let out = Command::new(&exe).arg(cmd).args(args).output().unwrap();
        assert!(out.status.success());
        let wait: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(wait["kind"], "external");
        let until = chrono::DateTime::parse_from_rfc3339(wait["until"].as_str().unwrap()).unwrap();
        assert!((21590..=21600).contains(&(until.to_utc() - chrono::Utc::now()).num_seconds()));
        let id = wait["ref"].as_str().unwrap().strip_prefix("job:").unwrap();
        assert_eq!(id.len(), 32);
        let dir = home.join("state/jobs").join(id);
        for _ in 0..200 {
            if dir.join("exit").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(dir.join("exit")).unwrap(), code);
        if cmd == "/bin/echo" {
            assert_eq!(
                fs::read_to_string(dir.join("output")).unwrap(),
                "$HOME ; *\n"
            );
        }
    }
    fs::rename(home.join("state"), home.join("moved")).unwrap();
    std::os::unix::fs::symlink(home.join("moved"), home.join("state")).unwrap();
    assert!(
        !Command::new(exe)
            .arg("/bin/true")
            .output()
            .unwrap()
            .status
            .success()
    );
}
