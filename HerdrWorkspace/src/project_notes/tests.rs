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

    fn approve(&self, project: i64, id: i64) -> Result<Value, &'static str> {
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
    assert_eq!(p.approve(1, stale), Err(STALE));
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
        get(&restored, 1, id, Some(1)).unwrap().unwrap()["title"],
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
            "DROP TRIGGER note_fts_insert; DROP TRIGGER note_fts_delete; DROP TABLE note_fts;",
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
