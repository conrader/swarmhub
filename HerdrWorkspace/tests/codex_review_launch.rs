use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn review_exec_requires_exact_astra_selection_record_and_quota() {
    let root = tempfile::tempdir().unwrap();
    let journal = root.path().join("journal");
    let recorder = root.path().join("recorder");
    let args = root.path().join("args");
    fs::write(&recorder, "#!/bin/sh\nprintf '%s\\n' \"$@\" >> args\n").unwrap();
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700)).unwrap();
    let db = rusqlite::Connection::open(&journal).unwrap();
    let fixture = r#"CREATE TABLE journal(id INTEGER PRIMARY KEY, launch_key TEXT, state TEXT,
                                launch_template TEXT, launch_runtime TEXT);
           CREATE TABLE helpers(launch INTEGER, is_review INTEGER, template TEXT, model TEXT);
           CREATE TABLE bot_state(key TEXT, value TEXT);
           CREATE TABLE codex_quota(reading TEXT);
           CREATE TABLE IF NOT EXISTS structured_launches(launch_key TEXT,turn_transport TEXT);
           INSERT INTO bot_state VALUES
             ('review_helper:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','1'),
             ('review_check:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','fingerprint'),
             ('review_dir:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','/review');
           INSERT INTO journal VALUES(1,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','pending','codex',
             '{"harness":"Codex","model":"gpt-6.3-astra","model_id":"gpt-6.3-astra"}');
           INSERT INTO helpers VALUES(1,1,'codex','gpt-6.3-astra');"#;
    db.execute_batch(fixture).unwrap();
    let bridge = fs::canonicalize(env!("CARGO_BIN_EXE_swarmhub-herdr")).unwrap();
    let pinned = root.path().join("private-copy");
    fs::copy(&bridge, &pinned).unwrap();
    let run = |selection: Option<&str>, fixed: &[&str], expected: Option<&str>, publisher: Option<&std::path::Path>| {
        let mut cmd = Command::new(if publisher.is_some() { &pinned } else { &bridge });
        cmd.current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("PATH", "/usr/bin:/bin")
            .env("SWARMHUB_CODEX_BIN", &recorder)
            .env("SWARMHUB_CODEX_STREAM", "off")
            .env("SWARMHUB_EFFORT", "persistent")
            .env("SWARMHUB_JOURNAL", &journal)
            .env("SWARMHUB_LAUNCH_KEY", "a".repeat(32))
            .arg("run-codex");
        if let Some(path) = publisher {
            cmd.arg("--review-publisher").arg(path);
        }
        cmd.arg("--workspace-approvals")
            .args(fixed);
        if let Some(model) = selection {
            cmd.env("SWARMHUB_LAUNCH_MODEL", model);
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.success(), expected.is_some(), "{output:?}");
        if let Some(model) = expected {
            let recorded = fs::read_to_string(&args).unwrap();
            assert_eq!(recorded.lines().filter(|s| *s == "--model").count(), 1);
            assert_eq!(recorded.matches("model_reasoning_effort=").count(), 1);
            assert!(recorded.contains("-c\nmodel_reasoning_effort=\"persistent\"\n"));
            if model == "gpt-6.3-astra" {
                assert!(recorded.contains(bridge.to_str().unwrap()), "{recorded}");
                assert!(!recorded.contains(pinned.to_str().unwrap()));
            }
            assert!(recorded.ends_with(&format!("--model\n{model}\n")));
            fs::remove_file(&args).unwrap();
        } else {
            assert!(!args.exists(), "Codex was invoked for a blocked review");
        }
    };
    let launch = |selection, fixed: &[&str], expected| run(selection, fixed, expected, None);
    let astra = Some("codex:gpt-6.3-astra");
    run(astra, &[], Some("gpt-6.3-astra"), Some(&bridge));
    run(astra, &[], None, Some(&recorder));
    let sol = Some("codex:gpt-6.2-sol");
    launch(astra, &[], Some("gpt-6.3-astra"));
    db.execute_batch("UPDATE journal SET state='sent'").unwrap();
    launch(astra, &[], Some("gpt-6.3-astra"));
    launch(sol, &[], None);
    launch(None, &[], None);
    launch(None, &["--model", "gpt-6.3-astra"], None);
    launch(astra, &["-m", "gpt-6.2-sol"], None);
    for change in [
        "INSERT INTO bot_state VALUES('quota_out:Codex','9999999999999')",
        "DELETE FROM bot_state WHERE key LIKE 'review_%'",
        "UPDATE helpers SET model='gpt-6.2-sol'",
        "UPDATE journal SET launch_template='other'",
        "UPDATE journal SET launch_runtime=json_set(launch_runtime,'$.model_id','other')",
        "UPDATE journal SET launch_runtime='invalid'",
        "DROP TABLE codex_quota",
        "DROP TABLE helpers",
    ] {
        // The wrapper opens its own connection and must see committed changes.
        db.execute_batch(change).unwrap();
        launch(astra, &[], None);
        db.execute_batch(
            "DROP TABLE IF EXISTS helpers; DROP TABLE journal;
             DROP TABLE bot_state; DROP TABLE IF EXISTS codex_quota;",
        )
        .unwrap();
        db.execute_batch(fixture).unwrap();
    }
    db.execute_batch("DELETE FROM bot_state; UPDATE helpers SET is_review=0,model='gpt-6.2-sol'")
        .unwrap();
    launch(sol, &[], Some("gpt-6.2-sol"));
    db.execute_batch("DELETE FROM helpers").unwrap();
    launch(sol, &[], Some("gpt-6.2-sol"));
    assert!(!root.path().join(".codex/config.toml").exists());
}
