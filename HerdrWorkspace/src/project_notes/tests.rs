use super::*;
use crate::{bots, history::History};

struct Notes {
    _dir: tempfile::TempDir,
    history: History,
    key: String,
}

impl Notes {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        let (_, key) = history
            .start_launch("core", "writer", "Start", None, "{}", "")
            .unwrap()
            .unwrap();
        {
            let db = history.db().unwrap();
            db.execute_batch("INSERT INTO projects(id,name,machine,folder,created_ms) VALUES(1,'One','local','/one',0),(2,'Two','local','/two',0);
                INSERT INTO bots(id,name,agent_name,projects,created_ms,updated_ms) VALUES('writer-id','Writer','writer','[1,2]',0,0);").unwrap();
            db.execute("INSERT INTO agent_projects VALUES(?1,1)", [&key])
                .unwrap();
        }
        Self {
            _dir: dir,
            history,
            key,
        }
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        bots::write(&self.history, |ctx| {
            let bots::Who::Bot(bot) = bots::of_launch(ctx.db, &self.key)? else {
                panic!("missing test bot");
            };
            bot_command(
                ctx.db,
                &self.key,
                &bot,
                Command::parse(name, &args).unwrap(),
                1,
            )
        })
        .unwrap()
        .map(|s| serde_json::from_str(&s).unwrap())
    }

    fn draft(&self, request: &str, title: &str, target: Option<(i64, i64)>) -> i64 {
        let mut args = json!({"project":1,"key":request,"title":title,"body":title,"source":"Synthetic handbook §4"});
        if let Some((note, base)) = target {
            args["note"] = json!(note);
            args["base"] = json!(base);
        }
        self.call("note_propose", args).unwrap()["proposal"]
            .as_i64()
            .unwrap()
    }

    fn approve(&self, project: i64, id: i64) -> Result<Value, ReviewError> {
        bots::write(&self.history, |ctx| review(ctx.db, project, id, true, 2)).unwrap()
    }
}

#[test]
fn drafts_retries_stale_heads_and_revocation() {
    let p = Notes::new();
    let a = p.draft("new", "valve", None);
    assert_eq!(a, p.draft("new", "valve", None));
    assert!(
        p.call(
            "note_propose",
            json!({"project":1,"key":"new","title":"changed","body":"changed","source":"Elsewhere"})
        )
        .is_err()
    );
    assert_eq!(
        p.call("note_search", json!({"project":1,"query":"valve"}))
            .unwrap(),
        json!([])
    );
    assert!(p.call("note_get", json!({"project":1,"note":a})).is_err());
    assert!(p.approve(2, a).is_err());
    let receipt = p.approve(1, a).unwrap();
    assert_eq!(p.approve(1, a).unwrap(), receipt);
    assert_eq!(a, p.draft("new", "valve", None));
    let current = p
        .call("note_get", json!({"project":1,"note":a,"revision":1}))
        .unwrap();
    assert_eq!(current["author"], "writer-id");
    assert_eq!(current["source"], "Synthetic handbook §4");
    let edit = p.draft("edit", "gasket", Some((a, 1)));
    let stale = p.draft("stale", "hose", Some((a, 1)));
    p.approve(1, edit).unwrap();
    assert_eq!(p.approve(1, stale), Err(ReviewError::Conflict(STALE)));
    assert_eq!(
        p.call("note_get", json!({"project":1,"note":a,"revision":1}))
            .unwrap(),
        current
    );
    let queued = p.draft("queued", "elbow", Some((a, 2)));
    p.history
        .db()
        .unwrap()
        .execute("DELETE FROM agent_projects WHERE launch_key=?1", [&p.key])
        .unwrap();
    for (name, args) in [
        ("note_search", json!({"project":1,"query":"gasket"})),
        ("note_search", json!({"project":1,"query":format!("#{a}")})),
        ("note_get", json!({"project":1,"note":a,"revision":1})),
        (
            "note_propose",
            json!({"project":1,"key":"again","title":"x","body":"x","source":"x"}),
        ),
    ] {
        assert_eq!(p.call(name, args).unwrap_err(), MISSING);
    }
    assert!(p.approve(1, queued).is_err());
    let db = p.history.db().unwrap();
    db.execute("INSERT INTO agent_projects VALUES(?1,2)", [&p.key])
        .unwrap();
    drop(db);
    assert!(
        p.call("note_get", json!({"project":2,"note":a,"revision":2}))
            .is_err()
    );
    assert!(
        p.call(
            "note_propose",
            json!({"project":2,"note":a,"base":2,"key":"edit","title":"x","body":"x","source":"x"})
        )
        .is_err()
    );
    assert_eq!(
        p.call("note_search", json!({"project":2,"query":"gasket"}))
            .unwrap(),
        json!([])
    );
}

#[test]
fn local_vectors_citations_and_restore() {
    let p = Notes::new();
    let model = retrieval::Model::from_bytes(
        r#"{"bicycle":[1,0],"rower":[1,0],"cycling":[1,0],"jednoślad":[1,0],"wrench":[0,1]}"#
            .as_bytes(),
    )
    .unwrap();
    let id = p.draft("bike", "Bicycle maintenance", None);
    p.approve(1, id).unwrap();
    {
        let db = p.history.db().unwrap();
        retrieval::index_revision(&db, 1, id, Some(&model)).unwrap();
        for term in ["Service my cycling equipment", "Jak serwisować jednoślad"] {
            assert!(retrieval::search(&db, 1, term, None).unwrap().is_empty());
            assert_eq!(
                retrieval::search(&db, 1, term, Some(&model)).unwrap()[0].note,
                id
            );
            assert!(
                retrieval::search(&db, 2, term, Some(&model))
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(
            retrieval::search(&db, 1, &format!("note:{id}"), None).unwrap()[0].revision,
            1
        );
        assert!(
            db.execute("DELETE FROM note_revisions WHERE proposal=?1", [id])
                .is_err()
        );
        assert!(
            db.execute("UPDATE note_revisions SET body='replacement'", [])
                .is_err()
        );
    }
    let edit = p.draft("tool", "wrench", Some((id, 1)));
    p.approve(1, edit).unwrap();
    let copy = p._dir.path().join("backup.sqlite3");
    {
        let db = p.history.db().unwrap();
        // A delayed vector result arrives after the new revision was approved.
        retrieval::store_current_vector(&db, 1, id, &model, &[1., 0.]).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM note_vectors WHERE proposal=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        assert!(
            retrieval::search(&db, 1, "cycling", Some(&model))
                .unwrap()
                .is_empty()
        );
        // This is the same snapshot operation used by the workspace updater.
        db.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
    }
    let restored = Connection::open(copy).unwrap();
    crate::history::migrate(&restored, None).unwrap();
    assert_eq!(
        get(&restored, 1, id, Some(1), false).unwrap().unwrap()["title"],
        "Bicycle maintenance"
    );
    assert_eq!(
        retrieval::search(&restored, 1, "wrench", None).unwrap()[0].revision,
        2
    );
    assert!(
        retrieval::search(&restored, 1, "bicycle", None)
            .unwrap()
            .is_empty()
    );
    assert!(
        retrieval::search(&restored, 1, "cycling", Some(&model))
            .unwrap()
            .is_empty()
    );
    // Simulate an index-free restore. The fallback stays scoped and the FTS index can be rebuilt.
    restored
        .execute_batch(
            "DROP TRIGGER IF EXISTS note_fts_insert;
             DROP TRIGGER IF EXISTS note_fts_archive;
             DROP TRIGGER IF EXISTS note_fts_unarchive;
             DROP TRIGGER IF EXISTS note_fts_project_delete;
             DROP TABLE IF EXISTS note_fts;",
        )
        .unwrap();
    assert_eq!(
        retrieval::search(&restored, 1, "wrench", None).unwrap()[0].note,
        id
    );
    prepare_search(&restored).unwrap();
    assert_eq!(
        retrieval::search(&restored, 1, "wrench", None).unwrap()[0].note,
        id
    );
}

#[test]
fn foreign_notes_leave_lexical_candidates_and_fused_ranks_identical() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let seed = |project, index, title, body| {
        let id = db.query_row(
            "INSERT INTO note_proposals(project,author,author_name,launch,request_key,title,body,source,proposed_ms,state)
             VALUES(?1,'writer-id','Writer',1,?2,?3,?4,'synthetic',1,'approved') RETURNING id",
            params![project, format!("fixture-{index}"), title, body],
            |r| r.get::<_, i64>(0),
        ).unwrap();
        db.execute(
            "INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms)
             SELECT id,project,id,1,title,body,source,author,author_name,proposed_ms,'operator',2
             FROM note_proposals WHERE id=?1", [id],
        ).unwrap();
    };
    for i in 0..45 {
        seed(1, i, if i % 2 == 0 { "gear" } else { "valve" }, "spare part");
    }
    let model = retrieval::Model::from_bytes(br#"{"gear":[1,0],"valve":[0,1]}"#).unwrap();
    let snapshot = || {
        let lexical = retrieval::lexical(&db, 1, "gear valve").unwrap();
        let fused = json!(retrieval::search(&db, 1, "gear valve", Some(&model)).unwrap());
        assert_eq!(lexical.len(), 40);
        assert_eq!(fused.as_array().unwrap().len(), 20);
        (lexical, fused)
    };
    let before = snapshot();
    for i in 0..46 {
        seed(2, i, "gear gear gear", "gear gear gear gear gear");
    }
    assert_eq!(snapshot(), before);
    db.execute("DELETE FROM projects WHERE id=2", []).unwrap();
    assert_eq!(snapshot(), before);
}

#[test]
fn export_provenance_survives_edits_and_is_joinable_from_hits() {
    let p = Notes::new();
    let digest = "b".repeat(64);
    let provenance = json!({"system":"synthetic-vault","source_project":"demo-team","record_id":"entry/450","revision":"v7",
        "created_ms":100,"updated_ms":200,"links":["entry/451","local#chapter"],
        "attachment_sha256":[digest]});
    let args = json!({"project":1,"key":"import-reference","title":"Bicycle","body":"Chain guide",
        "source":"Synthetic manual","provenance":provenance});
    let id = p.call("note_propose", args).unwrap()["proposal"]
        .as_i64()
        .unwrap();
    p.approve(1, id).unwrap();
    let edit = p.draft("reword", "Crank guide", Some((id, 1)));
    p.approve(1, edit).unwrap();
    let hit = &p
        .call("note_search", json!({"project":1,"query":format!("#{id}")}))
        .unwrap()[0];
    assert_eq!(hit["ranking"]["exact_id"], true);
    assert_eq!(hit["source_id"], "entry/450");
    let current = p
        .call(
            "note_get",
            json!({"project":1,"note":id,"revision":hit["revision"]}),
        )
        .unwrap();
    assert_eq!(current["provenance"], provenance);
}

#[test]
fn migration_from_legacy_content_duplicating_fts_preserves_and_reindexes_notes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("legacy-v120.sqlite3");
    let db = Connection::open(&file).unwrap();
    db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    // Run migrations up through v120 (before Phase 1).
    for script in crate::history::migrations()
        .iter()
        .take_while(|s| crate::history::declared_version(s).unwrap() <= 120)
    {
        db.execute_batch(script).unwrap();
    }
    // Install the legacy content-duplicating FTS5 schema & triggers.
    db.execute_batch(
        "CREATE VIRTUAL TABLE note_fts USING fts5(scope,title,body);
         CREATE TRIGGER note_fts_insert AFTER INSERT ON note_revisions BEGIN
           DELETE FROM note_fts WHERE rowid IN (SELECT proposal FROM note_revisions
             WHERE project=NEW.project AND note=NEW.note AND revision=NEW.revision-1);
           INSERT INTO note_fts(rowid,scope,title,body) VALUES(NEW.proposal,'p'||NEW.project,NEW.title,NEW.body);
         END;
         CREATE TRIGGER note_fts_delete AFTER DELETE ON note_revisions BEGIN
           DELETE FROM note_fts WHERE rowid=OLD.proposal;
         END;
         INSERT INTO projects(id,name,machine,folder,created_ms) VALUES(1,'second-brain','local','/sb',0);
         INSERT INTO note_proposals(id,project,note,base,author,author_name,launch,request_key,title,body,source,proposed_ms,state)
           VALUES(1,1,NULL,NULL,'bot','Bot',1,'k1','Zgłoszenia v1','Stary tekst z vps-98fe3bb4','wiki',1,'approved'),
                 (2,1,1,1,'bot','Bot',1,'k2','Zgłoszenia v2','Nowe hasło dla hosta vps-98fe3bb4','wiki',2,'approved');
         INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms)
           VALUES(1,1,1,1,'Zgłoszenia v1','Stary tekst z vps-98fe3bb4','wiki','bot','Bot',1,'op',2),
                 (2,1,1,2,'Zgłoszenia v2','Nowe hasło dla hosta vps-98fe3bb4','wiki','bot','Bot',2,'op',3);",
    )
    .unwrap();
    // Verify legacy DB did have note_fts_content shadow table.
    let had_content_shadow: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='note_fts_content')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(had_content_shadow);

    // Run full migration to Phase 1 (v121 + prepare_search).
    crate::history::migrate(&db, None).unwrap();

    // Legacy content shadow table must be gone; external-content schema installed.
    let has_content_shadow: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='note_fts_content')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!has_content_shadow);

    // sqlite_stat1 must have stats for note_revisions after ANALYZE.
    let has_stats: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_stat1 WHERE tbl='note_revisions')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(has_stats);

    // Only current revision (rev 2) is indexed in note_fts_docsize.
    let doc_count: i64 = db
        .query_row("SELECT count(*) FROM note_fts_docsize", [], |r| r.get(0))
        .unwrap();
    assert_eq!(doc_count, 1);

    // Polish diacritic query & compound ID query find rev 2; superseded rev 1 text does not match.
    let hits = retrieval::search(&db, 1, "zgloszenia haslo", None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].note, 1);
    assert_eq!(hits[0].revision, 2);

    let id_hits = retrieval::search(&db, 1, "98fe3bb4", None).unwrap();
    assert_eq!(id_hits.len(), 1);
    assert_eq!(id_hits[0].revision, 2);

    assert!(retrieval::search(&db, 1, "Stary", None).unwrap().is_empty());
}

#[test]
fn soft_archive_hides_notes_preserves_immutability_and_supports_unarchive() {
    let p = Notes::new();
    let id = p.draft("alpha", "Turbine archive test", None);
    p.approve(1, id).unwrap();
    let edit = p.draft("alpha-v2", "Turbine revised", Some((id, 1)));
    p.approve(1, edit).unwrap();

    let model = retrieval::Model::from_bytes(br#"{"turbine":[1,0]}"#).unwrap();
    {
        let db = p.history.db().unwrap();
        retrieval::index_revision(&db, 1, edit, Some(&model)).unwrap();
        let docs: i64 = db
            .query_row("SELECT count(*) FROM note_fts_docsize", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs, 1);
        let vecs: i64 = db
            .query_row("SELECT count(*) FROM note_vectors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(vecs, 1);

        // Archive the note.
        let archived = archive_note(&db, 1, id, true, 5000).unwrap().unwrap();
        assert_eq!(archived["archived"], true);
        assert_eq!(archived["archived_ms"], 5000);

        // FTS index and vectors are cleaned; immutable rows stay in note_revisions.
        let docs_after: i64 = db
            .query_row("SELECT count(*) FROM note_fts_docsize", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs_after, 0);
        let vecs_after: i64 = db
            .query_row("SELECT count(*) FROM note_vectors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(vecs_after, 0);
        let rev_count: i64 = db
            .query_row(
                "SELECT count(*) FROM note_revisions WHERE project=1 AND note=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev_count, 2);

        // Content columns remain strictly immutable even after archived_ms support.
        assert!(
            db.execute("UPDATE note_revisions SET body='tampered' WHERE proposal=?1", [edit])
                .is_err()
        );

        // Default retrieval (FTS, exact ID, empty query, semantic) and default get hide archived notes.
        assert!(retrieval::search(&db, 1, "Turbine", Some(&model)).unwrap().is_empty());
        assert!(retrieval::search(&db, 1, &format!("#{id}"), None).unwrap().is_empty());
        assert!(retrieval::search(&db, 1, "", None).unwrap().is_empty());
        assert!(get(&db, 1, id, None, false).unwrap().is_none());
        assert!(get(&db, 1, id, Some(1), false).unwrap().is_none());

        // Operator with include_archived=true can still inspect the immutable record.
        let inspected = get(&db, 1, id, None, true).unwrap().unwrap();
        assert_eq!(inspected["revision"], 2);
        assert_eq!(inspected["archived_ms"], 5000);
    }

    // Bots cannot propose edits against an archived note.
    assert_eq!(
        p.call(
            "note_propose",
            json!({"project":1,"note":id,"base":2,"key":"post-archive","title":"x","body":"x","source":"x"})
        )
        .unwrap_err(),
        MISSING
    );

    // Unarchiving restores the latest revision to FTS and default retrieval.
    {
        let db = p.history.db().unwrap();
        let restored = archive_note(&db, 1, id, false, 6000).unwrap().unwrap();
        assert_eq!(restored["archived"], false);
        assert!(restored["archived_ms"].is_null());

        let docs_restored: i64 = db
            .query_row("SELECT count(*) FROM note_fts_docsize", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs_restored, 1);
        let hits = retrieval::search(&db, 1, "Turbine revised", None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].revision, 2);
        assert!(get(&db, 1, id, None, false).unwrap().is_some());
    }
}

#[test]
fn secret_scan_rejects_propose_and_bulk_import_without_echoing_secrets() {
    let p = Notes::new();
    let secret_token = concat!("ghp_", "99887766554433221100aabbccddeeff");
    let secret_pw = "MyL1veProdPass!";

    // Bot note_propose rejected for vendor token & kv secret; error NEVER echoes the secret.
    for (key, body, leaked) in [
        ("sec-1", format!("Deploy token: {secret_token}"), secret_token),
        ("sec-2", format!("db_password: {secret_pw}"), secret_pw),
        (
            "sec-3",
            format!("credentials user ops / password {secret_pw}"),
            secret_pw,
        ),
        ("sec-4", format!("hasło {secret_pw}"), secret_pw),
    ] {
        let err = p
            .call(
                "note_propose",
                json!({"project":1,"key":key,"title":"Runbook","body":body,"source":"wiki"}),
            )
            .unwrap_err();
        assert!(
            err.contains("secret-shaped value"),
            "expected secret rejection message, got: {err}"
        );
        assert!(
            !err.contains(leaked),
            "error MUST NEVER echo secret '{leaked}': {err}"
        );
    }

    // Benign prose & placeholders succeed.
    let ok = p
        .call(
            "note_propose",
            json!({
                "project": 1,
                "key": "benign-1",
                "title": "Token limits",
                "body": "max_tokens: 4096\napi_key: <stored-in-vault>\npassword: redacted\nHasło: kampania letnia",
                "source": "wiki/ops.md"
            }),
        )
        .unwrap();
    assert_eq!(ok["state"], "pending");

    // Bulk import rejects atomically if ANY item contains a secret, without echoing it.
    let db = p.history.db().unwrap();
    let items = vec![
        BulkImportItem {
            key: "clean-item".into(),
            title: "Clean note".into(),
            body: "Safe curated documentation.".into(),
            source: "wiki/clean.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "dirty-item".into(),
            title: "Leaked note".into(),
            body: format!("stripe_secret_key = {secret_pw}"),
            source: "wiki/dirty.md".into(),
            provenance: None,
        },
    ];
    let err = bulk_import(&db, 1, &items, 100).unwrap().unwrap_err();
    let ImportError::Input(msg) = err else {
        panic!("expected ImportError::Input, got {err:?}");
    };
    assert!(msg.contains("dirty-item"), "expected safe item key: {msg}");
    assert!(msg.contains("stripe_secret_key"), "expected safe keyword: {msg}");
    assert!(!msg.contains(secret_pw), "bulk import error MUST NEVER echo secret: {msg}");
    // Because validation runs before writes, clean-item was NOT inserted either.
    assert!(retrieval::search(&db, 1, "Clean note", None).unwrap().is_empty());
}

#[test]
fn body_limit_accepts_128000_chars_and_rejects_128001() {
    let defs = definitions();
    let propose_def = defs.iter().find(|d| d["name"] == "note_propose").unwrap();
    assert_eq!(
        propose_def["inputSchema"]["properties"]["body"]["maxLength"],
        json!(128_000)
    );

    let p = Notes::new();
    let max_body = "a".repeat(128_000);
    let ok = p
        .call(
            "note_propose",
            json!({"project":1,"key":"big-ok","title":"Long curated report","body":max_body,"source":"wiki/report.md"}),
        )
        .unwrap();
    let id = ok["proposal"].as_i64().unwrap();
    p.approve(1, id).unwrap();
    let fetched = p.call("note_get", json!({"project":1,"note":id})).unwrap();
    assert_eq!(fetched["body"].as_str().unwrap().chars().count(), 128_000);

    let too_big = "a".repeat(128_001);
    assert!(
        p.call(
            "note_propose",
            json!({"project":1,"key":"big-err","title":"Too long","body":too_big,"source":"wiki/report.md"})
        )
        .is_err()
    );
}

#[test]
fn second_brain_and_personal_projects_stay_isolated_and_cascade_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let history = History::open_at(&dir.path().join("workspace")).unwrap();
    let (_, shared_key) = history
        .start_launch("core", "shared-bot", "Start", None, "{}", "")
        .unwrap()
        .unwrap();
    let (_, personal_key) = history
        .start_launch("core", "personal-bot", "Start", None, "{}", "")
        .unwrap()
        .unwrap();
    {
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO projects(id,name,machine,folder,created_ms)
               VALUES(10,'second-brain','local','/sb',0),
                     (20,'second-brain-personal','local','/sb-personal',0);
             INSERT INTO bots(id,name,agent_name,projects,created_ms,updated_ms)
               VALUES('shared-id','Shared','shared-bot','[10]',0,0),
                     ('personal-id','Personal','personal-bot','[10,20]',0,0);",
        )
        .unwrap();
        db.execute("INSERT INTO agent_projects VALUES(?1,10)", [&shared_key])
            .unwrap();
        db.execute("INSERT INTO agent_projects VALUES(?1,10),(?1,20)", [&personal_key])
            .unwrap();

        let shared_items = vec![BulkImportItem {
            key: "wiki/infra.md".into(),
            title: "Infra deployment".into(),
            body: "Shared server architecture on vps-98fe3bb4.".into(),
            source: "wiki/infra.md".into(),
            provenance: None,
        }];
        let personal_items = vec![BulkImportItem {
            key: "wiki/personal/health.md".into(),
            title: "Personal checklist".into(),
            body: "Private medical appointment regarding vps-98fe3bb4 travel.".into(),
            source: "wiki/personal/health.md".into(),
            provenance: None,
        }];
        bulk_import(&db, 10, &shared_items, 10).unwrap().unwrap();
        bulk_import(&db, 20, &personal_items, 10).unwrap().unwrap();
    }

    let run = |key: &str, name: &str, args: Value| -> Result<Value, String> {
        bots::write(&history, |ctx| {
            let bots::Who::Bot(bot) = bots::of_launch(ctx.db, key)? else {
                panic!("missing bot");
            };
            bot_command(ctx.db, key, &bot, Command::parse(name, &args).unwrap(), 11)
        })
        .unwrap()
        .map(|s| serde_json::from_str(&s).unwrap())
    };

    // Shared bot searches second-brain and sees ONLY shared note; denied access to personal project.
    let shared_hits = run(&shared_key, "note_search", json!({"project":10,"query":"vps-98fe3bb4"})).unwrap();
    assert_eq!(shared_hits.as_array().unwrap().len(), 1);
    assert_eq!(shared_hits[0]["title"], "Infra deployment");
    assert_eq!(
        run(&shared_key, "note_search", json!({"project":20,"query":"vps-98fe3bb4"})).unwrap_err(),
        MISSING
    );

    // Personal bot searches second-brain-personal and sees ONLY personal note (zero cross-leakage).
    let personal_hits = run(&personal_key, "note_search", json!({"project":20,"query":"vps-98fe3bb4"})).unwrap();
    assert_eq!(personal_hits.as_array().unwrap().len(), 1);
    assert_eq!(personal_hits[0]["title"], "Personal checklist");

    // Delete + recreate second-brain-personal cascades proposals, revisions, FTS, and vectors cleanly.
    {
        let db = history.db().unwrap();
        let model = retrieval::Model::from_bytes(br#"{"personal":[1,0],"infra":[0,1]}"#).unwrap();
        let personal_prop: i64 = db
            .query_row("SELECT proposal FROM note_revisions WHERE project=20", [], |r| r.get(0))
            .unwrap();
        retrieval::index_revision(&db, 20, personal_prop, Some(&model)).unwrap();

        db.execute("DELETE FROM projects WHERE id=20", []).unwrap();

        let p20_revs: i64 = db
            .query_row("SELECT count(*) FROM note_revisions WHERE project=20", [], |r| r.get(0))
            .unwrap();
        let p20_props: i64 = db
            .query_row("SELECT count(*) FROM note_proposals WHERE project=20", [], |r| r.get(0))
            .unwrap();
        let p20_vecs: i64 = db
            .query_row("SELECT count(*) FROM note_vectors WHERE proposal=?1", [personal_prop], |r| r.get(0))
            .unwrap();
        let fts_docs: i64 = db
            .query_row("SELECT count(*) FROM note_fts_docsize", [], |r| r.get(0))
            .unwrap();
        assert_eq!((p20_revs, p20_props, p20_vecs, fts_docs), (0, 0, 0, 1));

        // Recreate second-brain-personal with a fresh ID (removed IDs are retired) and verify
        // shared project 10 is completely unaffected.
        let recreated: i64 = db
            .query_row(
                "INSERT INTO projects(name,machine,folder,created_ms)
                 VALUES('second-brain-personal','local','/sb-personal',1) RETURNING id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(recreated, 20);
        assert!(
            retrieval::search(&db, recreated, "vps-98fe3bb4", None)
                .unwrap()
                .is_empty()
        );
        let still_shared = retrieval::search(&db, 10, "vps-98fe3bb4", None).unwrap();
        assert_eq!(still_shared.len(), 1);
        assert_eq!(still_shared[0].title, "Infra deployment");
    }
}
