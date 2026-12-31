use super::*;
use crate::{bots, history::History};
use axum::{Json, Router, extract::State, routing::post};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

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
            db.execute_batch(
                "INSERT INTO projects(id,name,machine,folder,created_ms) VALUES(1,'One','local','/one',0),(2,'Two','local','/two',0);
                 INSERT INTO bots(id,name,agent_name,projects,created_ms,updated_ms) VALUES('writer-id','Writer','writer','[1,2]',0,0);",
            )
            .unwrap();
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
        self.call_at(name, args, 1)
    }

    fn call_at(&self, name: &str, args: Value, now: i64) -> Result<Value, String> {
        bots::write(&self.history, |ctx| {
            let bots::Who::Bot(bot) = bots::of_launch(ctx.db, &self.key)? else {
                panic!("missing test bot");
            };
            bot_command(
                ctx.db,
                &self.key,
                &bot,
                Command::parse(name, &args).unwrap(),
                now,
            )
        })
        .unwrap()
        .map(|s| serde_json::from_str(&s).unwrap())
    }

    fn draft(&self, request: &str, title: &str, target: Option<(i64, i64)>) -> i64 {
        self.draft_body(request, title, title, target)
    }

    fn draft_body(
        &self,
        request: &str,
        title: &str,
        body: &str,
        target: Option<(i64, i64)>,
    ) -> i64 {
        let mut args = json!({"project":1,"key":request,"title":title,"body":body,"source":"Synthetic handbook §4"});
        if let Some((note, base)) = target {
            args["note"] = json!(note);
            args["base"] = json!(base);
        }
        self.call("note_propose", args).unwrap()["proposal"]
            .as_i64()
            .unwrap()
    }

    fn approve(&self, project: i64, id: i64) -> Result<Value, ReviewError> {
        self.approve_at(project, id, 2)
    }

    fn approve_at(&self, project: i64, id: i64, now: i64) -> Result<Value, ReviewError> {
        bots::write(&self.history, |ctx| review(ctx.db, project, id, true, now)).unwrap()
    }
}

/// Helper: inserts chunk vectors directly for a note using a deterministic embedding function.
fn seed_chunk_vectors(
    db: &Connection,
    project: i64,
    proposal: i64,
    model: &str,
    embed_fn: impl Fn(&str) -> Vec<f32>,
) {
    let prepared = embedder::prepare_revision_for_embed(db, project, proposal, model)
        .unwrap()
        .unwrap();
    let mut new_vecs = HashMap::new();
    for chunk in &prepared.chunks {
        let vec = embedder::l2_normalize(embed_fn(&chunk.embed_text)).unwrap();
        let dim = vec.len();
        new_vecs.insert(chunk.input_hash.clone(), (dim, embedder::encode_f32_le(&vec)));
    }
    embedder::commit_revision_vectors(db, &prepared, model, &new_vecs).unwrap();
}

#[test]
fn notes_cli_parses_mcp_arguments_and_documents_the_fallbacks() {
    for (subcommand, tool, args) in [
        ("search", "note_search", json!({"project":1,"query":"turbine","limit":5})),
        ("read", "note_get", json!({"project":1,"note":2,"revision":3})),
        ("propose", "note_propose", json!({
            "project":1,"note":2,"base":3,"key":"edit","title":"Title","body":"Body","source":"Wiki"
        })),
    ] {
        let input = std::ffi::OsString::from(args.to_string());
        assert_eq!(
            parse_note_cli_request(subcommand, std::iter::once(input.clone())).unwrap(),
            Command::parse(tool, &args).unwrap(),
        );
        assert!(parse_note_cli_request(subcommand, [input, "extra".into()].into_iter()).is_err());
        let missing = parse_note_cli_request(subcommand, std::iter::empty()).unwrap_err();
        assert!(missing.contains(&format!("notes {subcommand} '<json>'")));
        assert!(parse_note_cli_request(subcommand, ["[]".into()].into_iter()).is_err());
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
            .unwrap()["hits"],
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
        ("note_list", json!({"project":1})),
        ("note_delta", json!({"project":1,"since_ms":0})),
        ("note_context_pack", json!({"project":1,"query":"gasket"})),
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
            .unwrap()["hits"],
        json!([])
    );
}

#[test]
fn chunk_vectors_citations_and_restore() {
    let p = Notes::new();
    let id = p.draft("bike", "Bicycle maintenance", None);
    p.approve(1, id).unwrap();
    let bike_vec = vec![1.0_f32, 0.0, 0.0];
    let wrench_vec = vec![0.0_f32, 1.0, 0.0];
    {
        let db = p.history.db().unwrap();
        seed_chunk_vectors(&db, 1, id, "bge-m3", |_| bike_vec.clone());
        let qv = embedder::QueryVector::Vector {
            model: "bge-m3".into(),
            values: bike_vec.clone(),
        };
        for term in ["Service my cycling equipment", "Jak serwisować jednoślad"] {
            assert!(
                retrieval::search(&db, 1, term, retrieval::SearchOptions::default())
                    .unwrap()
                    .hits
                    .is_empty()
            );
            let res = retrieval::search_with_vector(
                &db,
                1,
                term,
                retrieval::SearchOptions::default(),
                &qv,
                None,
            )
            .unwrap();
            assert_eq!(res.hits[0].note, id);
            assert_eq!(res.hits[0].ranking.evidence, retrieval::Evidence::HighVectorMatch);
            assert_eq!(res.hits[0].ranking.create_safety, retrieval::CreateSafety::Exists);
            assert!(
                retrieval::search_with_vector(
                    &db,
                    2,
                    term,
                    retrieval::SearchOptions::default(),
                    &qv,
                    None,
                )
                .unwrap()
                .hits
                .is_empty()
            );
        }
        assert_eq!(
            retrieval::search(&db, 1, &format!("note:{id}"), retrieval::SearchOptions::default())
                .unwrap()
                .hits[0]
                .revision,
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
        // A delayed vector commit for superseded revision 1 must be ignored.
        let stale_prepared = embedder::PreparedRevision {
            project: 1,
            proposal: id,
            note: id,
            chunks: chunker::build_note_chunks("Bicycle maintenance", None, "Bicycle maintenance", "bge-m3").0,
            cached_vectors: HashMap::new(),
            skipped_secret_chunks: 0,
        };
        let committed =
            embedder::commit_revision_vectors(&db, &stale_prepared, "bge-m3", &HashMap::new())
                .unwrap();
        assert!(!committed);
        // Now index rev 2 (which prunes superseded rev 1 vectors).
        seed_chunk_vectors(&db, 1, edit, "bge-m3", |_| wrench_vec.clone());
        let rev1_count: i64 = db
            .query_row(
                "SELECT count(*) FROM note_chunk_vectors WHERE proposal=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev1_count, 0);

        // VACUUM INTO backup & restore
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
        retrieval::search(&restored, 1, "wrench", retrieval::SearchOptions::default())
            .unwrap()
            .hits[0]
            .revision,
        2
    );
    assert!(
        retrieval::search(&restored, 1, "bicycle", retrieval::SearchOptions::default())
            .unwrap()
            .hits
            .is_empty()
    );
    // Simulate index-free restore and rebuild FTS.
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
        retrieval::search(&restored, 1, "wrench", retrieval::SearchOptions::default())
            .unwrap()
            .hits[0]
            .note,
        id
    );
    prepare_search(&restored).unwrap();
    assert_eq!(
        retrieval::search(&restored, 1, "wrench", retrieval::SearchOptions::default())
            .unwrap()
            .hits[0]
            .note,
        id
    );
}

#[test]
fn foreign_notes_leave_lexical_candidates_and_fused_ranks_identical() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let seed = |project, index, title: &str, body: &str| {
        let id = db
            .query_row(
                "INSERT INTO note_proposals(project,author,author_name,launch,request_key,title,body,source,proposed_ms,state)
                 VALUES(?1,'writer-id','Writer',1,?2,?3,?4,'synthetic',1,'approved') RETURNING id",
                params![project, format!("fixture-{index}"), title, body],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms)
             SELECT id,project,id,1,title,body,source,author,author_name,proposed_ms,'operator',2
             FROM note_proposals WHERE id=?1",
            [id],
        )
        .unwrap();
        seed_chunk_vectors(&db, project, id, "bge-m3", |txt| {
            if txt.contains("gear") {
                vec![1.0, 0.0]
            } else {
                vec![0.0, 1.0]
            }
        });
    };
    for i in 0..45 {
        seed(1, i, if i % 2 == 0 { "gear" } else { "valve" }, "spare part");
    }
    let qv = embedder::QueryVector::Vector {
        model: "bge-m3".into(),
        values: embedder::l2_normalize(vec![1.0, 1.0]).unwrap(),
    };
    let opts = retrieval::SearchOptions {
        limit: 20,
        expand_links: false,
        ..Default::default()
    };
    let snapshot = || {
        let lexical = retrieval::lexical(&db, 1, "gear valve").unwrap();
        let fused =
            json!(retrieval::search_with_vector(&db, 1, "gear valve", opts.clone(), &qv, None).unwrap());
        assert_eq!(lexical.len(), 40);
        assert_eq!(fused["hits"].as_array().unwrap().len(), 20);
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
    let res = p
        .call("note_search", json!({"project":1,"query":format!("#{id}")}))
        .unwrap();
    let hit = &res["hits"][0];
    assert_eq!(hit["ranking"]["exact_id"], true);
    assert_eq!(hit["ranking"]["evidence"], "exact_lookup");
    assert_eq!(hit["ranking"]["create_safety"], "exists");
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
    for script in crate::history::migrations()
        .iter()
        .take_while(|s| crate::history::declared_version(s).unwrap() <= 120)
    {
        db.execute_batch(script).unwrap();
    }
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
                 (2,1,1,1,'bot','Bot',1,'k2','Zgłoszenia v2','Nowe hasło dla hosta vps-98fe3bb4 zobacz [[Infra]]','wiki',2,'approved'),
                 (3,1,NULL,NULL,'bot','Bot',1,'k3','Infra','Dokumentacja infrastruktury','wiki',3,'approved');
         INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms)
           VALUES(1,1,1,1,'Zgłoszenia v1','Stary tekst z vps-98fe3bb4','wiki','bot','Bot',1,'op',2),
                 (2,1,1,2,'Zgłoszenia v2','Nowe hasło dla hosta vps-98fe3bb4 zobacz [[Infra]]','wiki','bot','Bot',2,'op',3),
                 (3,1,3,1,'Infra','Dokumentacja infrastruktury','wiki','bot','Bot',3,'op',4);",
    )
    .unwrap();

    // Run full migration through latest version + prepare_search.
    crate::history::migrate(&db, None).unwrap();

    let version: usize = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, crate::history::latest_version());

    // Phase 2 tables & columns exist.
    let has_chunk_table: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='note_chunk_vectors')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let has_links_table: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='note_links')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(has_chunk_table && has_links_table);
    assert!(!is_auto_approve_enabled(&db, 1).unwrap());

    // Wikilink [[Infra]] was backfilled on migration!
    let resolved_to: Option<i64> = db
        .query_row(
            "SELECT to_note FROM note_links WHERE project=1 AND from_note=1 AND to_slug='infra'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(resolved_to, Some(3));

    // Only current revisions (rev 2 of note 1 + rev 1 of note 3) are indexed in note_fts_docsize.
    let doc_count: i64 = db
        .query_row("SELECT count(*) FROM note_fts_docsize", [], |r| r.get(0))
        .unwrap();
    assert_eq!(doc_count, 2);

    let res = retrieval::search(&db, 1, "zgloszenia haslo", retrieval::SearchOptions::default()).unwrap();
    assert_eq!(res.hits.len(), 1);
    assert_eq!(res.hits[0].note, 1);
    assert_eq!(res.hits[0].revision, 2);
    assert_eq!(res.hits[0].links, vec![3]);

    assert!(
        retrieval::search(&db, 1, "Stary", retrieval::SearchOptions::default())
            .unwrap()
            .hits
            .is_empty()
    );
}

#[test]
fn approved_edit_archives_history_and_publishes_only_the_new_head() {
    let p = Notes::new();
    let note = p.draft("revision-one", "Old turbine handbook", None);
    p.approve_at(1, note, 1000).unwrap();
    let edit = p.draft("revision-two", "New rotor handbook", Some((note, 1)));
    p.approve_at(1, edit, 2000).unwrap();

    assert_eq!(p.call("note_get", json!({"project":1,"note":note})).unwrap()["revision"], 2);
    assert_eq!(p.call("note_get", json!({"project":1,"note":note,"revision":1})).unwrap()["title"], "Old turbine handbook");
    let list = p.call("note_list", json!({"project":1})).unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["revision"], 2);
    let delta = p.call("note_delta", json!({"project":1,"since_ms":2000})).unwrap();
    assert_eq!(delta["items"].as_array().unwrap().len(), 1);
    assert_eq!(delta["items"][0]["status"], "updated");

    let db = p.history.db().unwrap();
    assert_eq!(get(&db, 1, note, Some(1), true).unwrap().unwrap()["archived_ms"], 2000);
    assert_eq!(get(&db, 1, note, Some(2), true).unwrap().unwrap()["archived_ms"], Value::Null);
    seed_chunk_vectors(&db, 1, edit, "bge-m3", |_| vec![1.0, 0.0]);
    let counts: (i64, i64) = db.query_row(
        "SELECT (SELECT count(*) FROM note_revisions WHERE project=1 AND archived_ms IS NULL),
                (SELECT count(DISTINCT proposal) FROM note_chunk_vectors)",
        [], |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    assert_eq!(counts, (1, 1));
    let export_dir = p._dir.path().join("export");
    assert_eq!(export_project_to_dir(&db, 1, &export_dir).unwrap(), 1);
    let file = std::fs::read_dir(export_dir).unwrap().next().unwrap().unwrap();
    let contents = std::fs::read_to_string(file.path()).unwrap();
    assert!(contents.contains("revision: 2\n"));
    assert!(!contents.contains("Old turbine handbook"));
    assert!(retrieval::search(&db, 1, "turbine", retrieval::SearchOptions::default()).unwrap().hits.is_empty());
}

#[test]
fn supersession_migration_backfills_only_unarchived_history() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    // Start immediately before supersession, without any later queue schema.
    for script in crate::history::migrations().iter().take(142) {
        db.execute_batch(script).unwrap();
    }
    assert_eq!(db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), 142);
    let note = 1;
    let archived_note = 3;
    db.execute_batch(
        "INSERT INTO projects(id,name,machine,folder,created_ms) VALUES(1,'One','local','/one',0);
         INSERT INTO note_proposals(id,project,note,base,author,author_name,launch,request_key,
                                    title,body,source,proposed_ms,state) VALUES
           (1,1,NULL,NULL,'writer','Writer',1,'legacy-one','Legacy handbook','body','source',1,'approved'),
           (2,1,1,1,'writer','Writer',1,'legacy-two','Current handbook','body','source',2,'approved'),
           (3,1,NULL,NULL,'writer','Writer',1,'archived','Archived handbook','body','source',1,'approved');
         INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,
                                    proposed_ms,approved_by,approved_ms,archived_ms)
         SELECT id,project,coalesce(note,id),coalesce(base,0)+1,title,body,source,author,author_name,
                proposed_ms,'reviewer',proposed_ms*1000,CASE WHEN id=3 THEN 3000 END
         FROM note_proposals ORDER BY id;",
    ).unwrap();

    for _ in 0..2 {
        crate::history::migrate(&db, None).unwrap();
        let indexes: usize = db.query_row(
            "SELECT count(*) FROM pragma_index_list('journal') WHERE partial=1 AND
             ((name='journal_client_message_id' AND [unique]=1) OR
              (name='journal_legacy_client' AND [unique]=0))",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(indexes, 2);
    }

    assert_eq!(get(&db, 1, note, Some(1), true).unwrap().unwrap()["archived_ms"], 2000);
    assert_eq!(get(&db, 1, note, Some(2), true).unwrap().unwrap()["archived_ms"], Value::Null);
    assert_eq!(get(&db, 1, archived_note, None, true).unwrap().unwrap()["archived_ms"], 3000);
    assert_eq!(get(&db, 1, note, None, false).unwrap().unwrap()["revision"], 2);
}

#[test]
fn soft_archive_hides_notes_clears_vectors_and_links_and_supports_unarchive() {
    let p = Notes::new();
    let target = p.draft("target", "SwarmHub", None);
    p.approve(1, target).unwrap();
    let id = p.draft_body("alpha", "Turbine archive test", "See [[SwarmHub]] for details.", None);
    p.approve(1, id).unwrap();
    let edit = p.draft_body(
        "alpha-v2",
        "Turbine revised",
        "Updated turbine doc linking [[SwarmHub]].",
        Some((id, 1)),
    );
    p.approve(1, edit).unwrap();

    {
        let db = p.history.db().unwrap();
        seed_chunk_vectors(&db, 1, edit, "bge-m3", |_| vec![1.0, 0.0]);
        let chunks_before: i64 = db
            .query_row(
                "SELECT count(*) FROM note_chunk_vectors WHERE proposal=?1",
                [edit],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chunks_before, 1);
        let links_before: i64 = db
            .query_row(
                "SELECT count(*) FROM note_links WHERE project=1 AND from_note=?1 AND to_note=?2",
                params![id, target],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(links_before, 1);

        // Archive the note.
        let archived = archive_note(&db, 1, id, true, 5000).unwrap().unwrap();
        assert_eq!(archived["archived"], true);
        assert_eq!(archived["archived_ms"], 5000);

        let chunks_after: i64 = db
            .query_row(
                "SELECT count(*) FROM note_chunk_vectors WHERE proposal=?1",
                [edit],
                |r| r.get(0),
            )
            .unwrap();
        let links_after: i64 = db
            .query_row(
                "SELECT count(*) FROM note_links WHERE project=1 AND from_note=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((chunks_after, links_after), (0, 0));

        assert!(
            retrieval::search(&db, 1, "Turbine", retrieval::SearchOptions::default())
                .unwrap()
                .hits
                .is_empty()
        );
        assert!(get(&db, 1, id, None, false).unwrap().is_none());
        let inspected = get(&db, 1, id, None, true).unwrap().unwrap();
        assert_eq!(inspected["archived_ms"], 5000);

        // Unarchive restores FTS and note_links.
        let restored = archive_note(&db, 1, id, false, 6000).unwrap().unwrap();
        assert_eq!(restored["archived"], false);
        assert!(get(&db, 1, id, Some(1), true).unwrap().unwrap()["archived_ms"].is_number());
        assert_eq!(get(&db, 1, id, None, false).unwrap().unwrap()["revision"], 2);
        let links_restored: i64 = db
            .query_row(
                "SELECT count(*) FROM note_links WHERE project=1 AND from_note=?1 AND to_note=?2",
                params![id, target],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(links_restored, 1);
        let hits = retrieval::search(&db, 1, "Turbine revised", retrieval::SearchOptions::default())
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].links, vec![target]);
    }
}

#[test]
fn secret_scan_rejects_propose_and_bulk_import_without_echoing_secrets() {
    let p = Notes::new();
    let secret_token = concat!("ghp_", "99887766554433221100aabbccddeeff");
    let secret_pw = "MyL1veProdPass!";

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
        assert!(err.contains("secret-shaped value"));
        assert!(!err.contains(leaked));
    }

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
    assert!(msg.contains("dirty-item"));
    assert!(!msg.contains(secret_pw));
    assert!(
        retrieval::search(&db, 1, "Clean note", retrieval::SearchOptions::default())
            .unwrap()
            .hits
            .is_empty()
    );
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
            body: "Private medical appointment regarding vps-98fe3bb4 travel [[private-ref]].".into(),
            source: "wiki/personal/health.md".into(),
            provenance: None,
        }];
        bulk_import(&db, 10, &shared_items, 10).unwrap().unwrap();
        let (_, p20_props) = bulk_import(&db, 20, &personal_items, 10).unwrap().unwrap();
        seed_chunk_vectors(&db, 20, p20_props[0], "bge-m3", |_| vec![1.0, 0.0]);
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

    let shared_res = run(&shared_key, "note_search", json!({"project":10,"query":"vps-98fe3bb4"})).unwrap();
    assert_eq!(shared_res["hits"].as_array().unwrap().len(), 1);
    assert_eq!(shared_res["hits"][0]["title"], "Infra deployment");
    assert_eq!(
        run(&shared_key, "note_search", json!({"project":20,"query":"vps-98fe3bb4"})).unwrap_err(),
        MISSING
    );

    let personal_res = run(&personal_key, "note_search", json!({"project":20,"query":"vps-98fe3bb4"})).unwrap();
    assert_eq!(personal_res["hits"].as_array().unwrap().len(), 1);
    assert_eq!(personal_res["hits"][0]["title"], "Personal checklist");

    // Delete project 20 cascades proposals, revisions, FTS, chunk vectors, and links cleanly.
    {
        let db = history.db().unwrap();
        db.execute("DELETE FROM projects WHERE id=20", []).unwrap();
        let p20_revs: i64 = db
            .query_row("SELECT count(*) FROM note_revisions WHERE project=20", [], |r| r.get(0))
            .unwrap();
        let p20_chunks: i64 = db
            .query_row("SELECT count(*) FROM note_chunk_vectors", [], |r| r.get(0))
            .unwrap();
        let p20_links: i64 = db
            .query_row("SELECT count(*) FROM note_links WHERE project=20", [], |r| r.get(0))
            .unwrap();
        assert_eq!((p20_revs, p20_chunks, p20_links), (0, 0, 0));
    }
}

// ============================================================================
// Phase 2A + #3621 Item 1: Chunker, HTTP Embedder, Content-Addressed Re-embed,
// Timeout/Unavailable Degraded Fallback, and In-Memory Matrix Cache (>128 notes)
// ============================================================================

#[test]
fn chunker_heading_aware_byte_offsets_code_fences_and_secret_filtering() {
    let long_para = "Żółć i gęślą jaźń — Polish UTF-8 telemetry entry for turbine overhaul. ".repeat(35);
    assert!(long_para.chars().count() > chunker::MAX_CHARS);
    let secret_line = format!("api_token = {}", concat!("ghp_", "00112233445566778899aabbccddeeff"));
    let body = format!(
        "# Main System\nIntro summary.\n\n## Alpha Section\nShort section one.\n```md\n## Not A Heading Inside Fence\n```\n### Sub Alpha\nNested details.\n\n## Long Polish Section\n{long_para}\n\n## Leaked Section\n{secret_line}\n"
    );

    let (chunks, skipped) = chunker::build_note_chunks(
        "Main System",
        Some("wiki/projects/main.md"),
        &body,
        "bge-m3",
    );
    assert_eq!(skipped, 1, "secret section must be skipped during chunking");
    assert!(chunks.len() >= 3, "expected multiple chunks, got {}", chunks.len());

    for (idx, c) in chunks.iter().enumerate() {
        assert_eq!(c.chunk_index, idx);
        assert!(body.is_char_boundary(c.byte_start));
        assert!(body.is_char_boundary(c.byte_end));
        assert!(c.byte_start < c.byte_end && c.byte_end <= body.len());
        assert_eq!(body[c.byte_start..c.byte_end].trim(), c.text);
        assert!(!c.heading.contains("Not A Heading Inside Fence"));
        assert!(!c.text.contains("ghp_"));
        assert!(c.embed_text.starts_with("Main System (wiki/projects/main.md) > "));
        assert_eq!(c.input_hash.len(), 64);
        assert_eq!(c.input_hash, chunker::chunk_input_hash("bge-m3", &c.embed_text));
        assert_ne!(c.input_hash, chunker::chunk_input_hash("other-model", &c.embed_text));
    }

    // Long section was split with overlap and each split stays near MAX_CHARS.
    let long_chunks: Vec<_> = chunks
        .iter()
        .filter(|c| c.heading.contains("Long Polish Section"))
        .collect();
    assert!(long_chunks.len() >= 2, "long section should split into >=2 overlapping chunks");
    assert!(
        long_chunks[1].byte_start < long_chunks[0].byte_end,
        "consecutive chunks from a split section must overlap"
    );
}

#[derive(Clone)]
struct MockOllamaState {
    calls: Arc<AtomicUsize>,
    embedded_inputs: Arc<Mutex<Vec<String>>>,
    delay: Duration,
}

async fn start_mock_ollama(delay: Duration) -> (String, MockOllamaState, tokio::task::JoinHandle<()>) {
    let state = MockOllamaState {
        calls: Arc::new(AtomicUsize::new(0)),
        embedded_inputs: Arc::new(Mutex::new(Vec::new())),
        delay,
    };
    async fn handle(
        State(st): State<MockOllamaState>,
        Json(req): Json<Value>,
    ) -> Json<Value> {
        if !st.delay.is_zero() {
            tokio::time::sleep(st.delay).await;
        }
        st.calls.fetch_add(1, Ordering::SeqCst);
        let inputs = req["input"].as_array().cloned().unwrap_or_default();
        let mut embeddings = Vec::with_capacity(inputs.len());
        let mut log = st.embedded_inputs.lock().unwrap();
        for item in inputs {
            let text = item.as_str().unwrap_or("").to_owned();
            log.push(text.clone());
            // Deterministic 4-dim vector derived from text keywords / hash.
            let v0 = if text.contains("Alpha") || text.contains("rower") { 1.0 } else { 0.1 };
            let v1 = if text.contains("Beta") { 1.0 } else { 0.1 };
            let v2 = if text.contains("Gamma") { 1.0 } else { 0.1 };
            let v3 = ((text.len() % 17) as f32 + 1.0) * 0.05;
            embeddings.push(vec![v0, v1, v2, v3]);
        }
        Json(json!({"embeddings": embeddings}))
    }

    let app = Router::new()
        .route("/api/embed", post(handle))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/api/embed"), state, handle)
}

#[tokio::test]
async fn content_addressed_incremental_reembed_reuses_unchanged_chunks_across_revisions() {
    let (url, mock, server) = start_mock_ollama(Duration::ZERO).await;
    let embedder = embedder::HttpEmbedder::new(
        url,
        "bge-m3",
        embedder::EmbedMode::Ollama,
        Duration::from_millis(1500),
        Duration::from_secs(10),
    )
    .unwrap();

    let p = Notes::new();
    let sec_a = format!("## Alpha\n{}", "Alpha steady state narrative. ".repeat(55));
    let sec_b_v1 = format!("## Beta\n{}", "Beta original version content. ".repeat(55));
    let sec_b_v2 = format!("## Beta\n{}", "Beta UPDATED version content!! ".repeat(55));
    let sec_c = format!("## Gamma\n{}", "Gamma unchanged archival log. ".repeat(55));

    let body_v1 = format!("{sec_a}\n\n{sec_b_v1}\n\n{sec_c}");
    let body_v2 = format!("{sec_a}\n\n{sec_b_v2}\n\n{sec_c}");

    let rev1 = p.draft_body("k-v1", "Multi Section Note", &body_v1, None);
    p.approve(1, rev1).unwrap();

    // First reindex: embeds all 3 chunks.
    let r1 = reindex_project(&p.history, 1, Some(&embedder), ReindexOptions::default())
        .await
        .unwrap();
    assert_eq!(r1["processed_notes"], 1);
    assert_eq!(r1["embedded_chunks"], 3);
    assert_eq!(r1["reused_chunks"], 0);
    assert_eq!(r1["vector_coverage"]["indexed"], 1);
    assert_eq!(r1["vector_coverage"]["total"], 1);
    let inputs_after_v1 = mock.embedded_inputs.lock().unwrap().len();
    assert_eq!(inputs_after_v1, 3);

    // Publish revision 2 changing ONLY section Beta.
    let rev2 = p.draft_body("k-v2", "Multi Section Note", &body_v2, Some((rev1, 1)));
    p.approve(1, rev2).unwrap();

    // Reindex revision 2: MUST reuse Alpha and Gamma from revision 1 and ONLY POST Beta!
    let r2 = reindex_project(&p.history, 1, Some(&embedder), ReindexOptions::default())
        .await
        .unwrap();
    assert_eq!(r2["processed_notes"], 1);
    assert_eq!(r2["embedded_chunks"], 1, "only the modified Beta chunk should be re-embedded: {r2}");
    assert_eq!(r2["reused_chunks"], 2, "Alpha and Gamma chunks must be reused from rev 1: {r2}");
    assert_eq!(mock.embedded_inputs.lock().unwrap().len(), 4, "total Ollama inputs should be 3 + 1");

    // Verify revision 1 chunk vectors were pruned AFTER reuse, and revision 2 has all 3 chunks.
    {
        let db = p.history.db().unwrap();
        let v1_rows: i64 = db
            .query_row("SELECT count(*) FROM note_chunk_vectors WHERE proposal=?1", [rev1], |r| r.get(0))
            .unwrap();
        let v2_rows: i64 = db
            .query_row("SELECT count(*) FROM note_chunk_vectors WHERE proposal=?1", [rev2], |r| r.get(0))
            .unwrap();
        assert_eq!((v1_rows, v2_rows), (0, 3));
    }

    // Running reindex again without force is an idempotent no-op.
    let r3 = reindex_project(&p.history, 1, Some(&embedder), ReindexOptions::default())
        .await
        .unwrap();
    assert_eq!(r3["processed_notes"], 0);
    assert_eq!(mock.embedded_inputs.lock().unwrap().len(), 4);

    server.abort();
}

#[tokio::test]
async fn embedder_timeout_and_unavailable_degrade_cleanly_without_failing_search() {
    let p = Notes::new();
    let id = p.draft_body("ops", "Turbine Runbook", "Check turbine oil pressure daily.", None);
    p.approve(1, id).unwrap();

    // 1. Timeout simulation: server delays 300 ms, embedder timeout is 80 ms.
    let (slow_url, _mock, slow_server) = start_mock_ollama(Duration::from_millis(300)).await;
    let slow_embedder = embedder::HttpEmbedder::new(
        slow_url,
        "bge-m3",
        embedder::EmbedMode::Ollama,
        Duration::from_millis(80),
        Duration::from_millis(80),
    )
    .unwrap();
    let qv_timeout = embedder::embed_query(Some(&slow_embedder), "turbine pressure").await;
    {
        let db = p.history.db().unwrap();
        let res = retrieval::search_with_vector(
            &db,
            1,
            "turbine pressure",
            retrieval::SearchOptions::default(),
            &qv_timeout,
            Some(p.history.note_vectors()),
        )
        .unwrap();
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].note, id);
        assert_eq!(res.meta.degraded, vec!["embed_timeout"]);
    }
    slow_server.abort();

    // 2. Unreachable embedder (closed port).
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let dead_embedder = embedder::HttpEmbedder::new(
        format!("http://{dead_addr}/api/embed"),
        "bge-m3",
        embedder::EmbedMode::Ollama,
        Duration::from_millis(500),
        Duration::from_millis(500),
    )
    .unwrap();
    let qv_unavail = embedder::embed_query(Some(&dead_embedder), "turbine pressure").await;
    {
        let db = p.history.db().unwrap();
        let res = retrieval::search_with_vector(
            &db,
            1,
            "turbine pressure",
            retrieval::SearchOptions::default(),
            &qv_unavail,
            Some(p.history.note_vectors()),
        )
        .unwrap();
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].note, id);
        assert_eq!(res.meta.degraded, vec!["embed_unavailable"]);
    }
}

#[test]
fn in_memory_vector_cache_scans_beyond_128_notes_and_tracks_o1_coverage() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let mut target_note = 0;
    for i in 1..=160_i64 {
        let prop: i64 = db
            .query_row(
                "INSERT INTO note_proposals(project,author,author_name,launch,request_key,title,body,source,proposed_ms,state)
                 VALUES(1,'writer-id','Writer',1,?1,?2,?3,'wiki',?4,'approved') RETURNING id",
                params![format!("bulk-{i}"), format!("Entry {i}"), format!("Ordinary body {i}"), i],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms)
             SELECT id,project,id,1,title,body,source,author,author_name,proposed_ms,'op',?2 FROM note_proposals WHERE id=?1",
            params![prop, i],
        )
        .unwrap();
        // Index 150 out of 160 notes (leaving 10 unindexed to verify `vectors_backfilling` + coverage).
        if i <= 150 {
            let v = if i == 150 {
                target_note = prop;
                vec![0.0, 1.0, 0.0]
            } else {
                vec![1.0, 0.0, 0.0]
            };
            seed_chunk_vectors(&db, 1, prop, "bge-m3", |_| v.clone());
        }
    }

    let cache = p.history.note_vectors();
    let qv = embedder::QueryVector::Vector {
        model: "bge-m3".into(),
        values: vec![0.0, 1.0, 0.0],
    };
    let res = retrieval::search_with_vector(
        &db,
        1,
        "paraphrase without keyword",
        retrieval::SearchOptions::default(),
        &qv,
        Some(cache),
    )
    .unwrap();
    assert_eq!(res.hits[0].note, target_note, "note #150 past old LIMIT 128 cap must rank #1");
    assert_eq!(res.meta.vector_coverage.indexed, 150);
    assert_eq!(res.meta.vector_coverage.total, 160);
    assert!(res.meta.degraded.contains(&"vectors_backfilling".to_owned()));
    assert_eq!(cache.cached_coverage(1, "bge-m3"), Some((150, 160)));
}

// ============================================================================
// Phase 2B + #3621 Items 2, 3, 4: Structural Exact-Lookup & Identifier Probe,
// Evidence/CreateSafety/CRAG Confidence, Vector-Only Boost Gate, Hub Dampening
// ============================================================================

#[test]
fn structural_exact_lookup_slug_title_phrase_and_identifier_probes() {
    // Unit checks for `parse_identifier` across all 6 structured identifier families.
    assert_eq!(
        retrieval::parse_identifier("ops@example.com").map(|i| i.kind),
        Some(retrieval::IdentifierKind::Email)
    );
    assert_eq!(
        retrieval::parse_identifier("https://docs.swarmhub.dev/guide").map(|i| i.kind),
        Some(retrieval::IdentifierKind::Url)
    );
    assert_eq!(
        retrieval::parse_identifier("+48 600 123 456").map(|i| i.kind),
        Some(retrieval::IdentifierKind::Phone)
    );
    assert_eq!(
        retrieval::parse_identifier("20260417").map(|i| i.kind),
        Some(retrieval::IdentifierKind::Digits)
    );
    assert_eq!(
        retrieval::parse_identifier("98fe3bb4").map(|i| i.kind),
        Some(retrieval::IdentifierKind::Hex)
    );
    assert_eq!(
        retrieval::parse_identifier("INV-2026-00417").map(|i| i.kind),
        Some(retrieval::IdentifierKind::Code)
    );
    // Pure alpha hex word or digitless hyphenated word must NOT be misclassified.
    assert!(retrieval::parse_identifier("deadbeef").is_none());
    assert!(retrieval::parse_identifier("plain-words").is_none());

    // Unit checks for token-boundary `is_title_phrase_match`.
    assert!(!retrieval::is_title_phrase_match("art", "Bartholomew"));
    assert!(!retrieval::is_title_phrase_match("turbine", "Turbine Overhaul Plan"));
    assert!(retrieval::is_title_phrase_match("Turbine Overhaul Plan", "Turbine Overhaul Plan"));
    assert!(retrieval::is_title_phrase_match(
        "quarterly turbine overhaul",
        "2026 Turbine Overhaul Checklist"
    ));

    let p = Notes::new();
    let db = p.history.db().unwrap();
    let items = vec![
        BulkImportItem {
            key: "slug-note".into(),
            title: "SwarmHub Project Overview".into(),
            body: "Main hub architecture and deployment notes.".into(),
            source: "wiki/projects/swarmhub.md".into(),
            provenance: Some(Provenance {
                system: "sb".into(),
                record_id: "wiki/projects/swarmhub.md".into(),
                source_project: None,
                revision: None,
                created_ms: None,
                updated_ms: None,
                links: vec![],
                attachment_sha256: vec![],
            }),
        },
        BulkImportItem {
            key: "invoice-real".into(),
            title: "Accounting Q1".into(),
            body: "Paid invoice INV-2026-00417 via wire transfer to billing@vendor.io.".into(),
            source: "wiki/accounting.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "invoice-near".into(),
            title: "Accounting Noise".into(),
            body: "Reference XINV-2026-004179 is a different document entirely.".into(),
            source: "wiki/noise.md".into(),
            provenance: None,
        },
    ];
    let (_, props) = bulk_import(&db, 1, &items, 100).unwrap().unwrap();
    let slug_note = props[0];
    let inv_note = props[1];

    // 1. Slug probe against provenance.record_id
    for q in ["wiki/projects/swarmhub.md", "wiki/projects/swarmhub", "projects/swarmhub"] {
        let res = retrieval::search(&db, 1, q, retrieval::SearchOptions::default()).unwrap();
        assert_eq!(res.hits[0].note, slug_note, "slug probe failed for {q}");
        assert_eq!(res.hits[0].ranking.evidence, retrieval::Evidence::ExactLookup);
        assert_eq!(res.hits[0].ranking.create_safety, retrieval::CreateSafety::Exists);
        assert_eq!(res.meta.confidence, retrieval::Confidence::Strong);
    }

    // 2. Exact normalized title match
    let title_res = retrieval::search(
        &db,
        1,
        "swarmhub project overview",
        retrieval::SearchOptions::default(),
    )
    .unwrap();
    assert_eq!(title_res.hits[0].note, slug_note);
    assert_eq!(title_res.hits[0].ranking.evidence, retrieval::Evidence::ExactTitleMatch);
    assert_eq!(title_res.hits[0].ranking.create_safety, retrieval::CreateSafety::Exists);
    assert_eq!(title_res.meta.confidence, retrieval::Confidence::Strong);

    // 3. Structured identifier probe with literal word-boundary verification
    let inv_res = retrieval::search(&db, 1, "INV-2026-00417", retrieval::SearchOptions::default()).unwrap();
    assert_eq!(inv_res.hits[0].note, inv_note);
    assert_eq!(inv_res.hits[0].ranking.evidence, retrieval::Evidence::ExactLookup);
    assert_eq!(inv_res.hits[0].ranking.create_safety, retrieval::CreateSafety::Exists);

    let email_res = retrieval::search(&db, 1, "billing@vendor.io", retrieval::SearchOptions::default()).unwrap();
    assert_eq!(email_res.hits[0].note, inv_note);
    assert_eq!(email_res.hits[0].ranking.evidence, retrieval::Evidence::ExactLookup);
}

#[test]
fn rrf_raw_cosine_evidence_create_safety_and_crag_confidence() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let items = vec![
        BulkImportItem {
            key: "n1".into(),
            title: "Solar Inverter Guide".into(),
            body: "Maintenance schedule for photovoltaic inverter firmware.".into(),
            source: "wiki/solar.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "n2".into(),
            title: "Battery Sizing".into(),
            body: "Lithium pack sizing for home energy storage.".into(),
            source: "wiki/battery.md".into(),
            provenance: None,
        },
    ];
    let (_, props) = bulk_import(&db, 1, &items, 10).unwrap().unwrap();
    // n1 vector = [1, 0], n2 vector = [0.75, 0.6614] (cos with [1,0] is 0.75 < 0.80)
    seed_chunk_vectors(&db, 1, props[0], "bge-m3", |_| vec![1.0, 0.0]);
    seed_chunk_vectors(&db, 1, props[1], "bge-m3", |_| vec![0.75, 0.6614378]);

    // Raw cosine 0.75 (< 0.80) must NEVER get `high_vector_match` even if it's rank #1!
    let q_sub80 = embedder::QueryVector::Vector {
        model: "bge-m3".into(),
        values: vec![0.0, 1.0], // dot with n2 = 0.6614 (< 0.80), dot with n1 = 0.0
    };
    let res_sub = retrieval::search_with_vector(
        &db,
        1,
        "unrelated paraphrase",
        retrieval::SearchOptions::default(),
        &q_sub80,
        None,
    )
    .unwrap();
    assert_eq!(res_sub.hits[0].note, props[1]);
    assert_eq!(res_sub.hits[0].ranking.evidence, retrieval::Evidence::WeakSemantic);
    assert_eq!(res_sub.hits[0].ranking.create_safety, retrieval::CreateSafety::Unknown);
    assert_eq!(res_sub.meta.confidence, retrieval::Confidence::Moderate);

    // Raw cosine >= 0.80 -> `high_vector_match` + `exists` + `strong`
    let q_high = embedder::QueryVector::Vector {
        model: "bge-m3".into(),
        values: vec![1.0, 0.0],
    };
    let res_high = retrieval::search_with_vector(
        &db,
        1,
        "unrelated paraphrase",
        retrieval::SearchOptions::default(),
        &q_high,
        None,
    )
    .unwrap();
    assert_eq!(res_high.hits[0].note, props[0]);
    assert!(res_high.hits[0].ranking.cosine.unwrap() >= 0.80);
    assert_eq!(res_high.hits[0].ranking.evidence, retrieval::Evidence::HighVectorMatch);
    assert_eq!(res_high.hits[0].ranking.create_safety, retrieval::CreateSafety::Exists);
    assert_eq!(res_high.meta.confidence, retrieval::Confidence::Strong);

    // Strict AND FTS5 -> `keyword_exact` + `probable`
    let res_and = retrieval::search(
        &db,
        1,
        "photovoltaic firmware",
        retrieval::SearchOptions::default(),
    )
    .unwrap();
    assert_eq!(res_and.hits[0].ranking.evidence, retrieval::Evidence::KeywordExact);
    assert_eq!(res_and.hits[0].ranking.create_safety, retrieval::CreateSafety::Probable);

    // OR-fallback with <=1 non-name missing term -> `weak_semantic` + `unknown` + at most `moderate`
    let res_or_ok = retrieval::search(
        &db,
        1,
        "photovoltaic firmware missingword",
        retrieval::SearchOptions::default(),
    )
    .unwrap();
    assert_eq!(res_or_ok.hits[0].ranking.evidence, retrieval::Evidence::WeakSemantic);
    assert_eq!(res_or_ok.hits[0].ranking.create_safety, retrieval::CreateSafety::Unknown);
    assert_eq!(res_or_ok.meta.confidence, retrieval::Confidence::Moderate);

    // OR-fallback missing a proper name OR >=2 terms -> `weak`
    let res_or_name = retrieval::search(
        &db,
        1,
        "photovoltaic firmware Konrad",
        retrieval::SearchOptions::default(),
    )
    .unwrap();
    assert_eq!(res_or_name.meta.confidence, retrieval::Confidence::Weak);

    let res_or_many = retrieval::search(
        &db,
        1,
        "photovoltaic alpha beta",
        retrieval::SearchOptions::default(),
    )
    .unwrap();
    assert_eq!(res_or_many.meta.confidence, retrieval::Confidence::Weak);
}

#[test]
fn hub_dampening_wikilink_expansion_and_vector_only_boost_gate() {
    // Verify hub_weight(deg) formula
    assert!((links::hub_weight(1) - 1.0).abs() < 1e-9);
    assert!((links::hub_weight(26) - 0.5).abs() < 1e-9);
    assert!(links::hub_weight(100) < 0.07);
    assert!(links::hub_weight(2) > links::hub_weight(50));

    let p = Notes::new();
    let db = p.history.db().unwrap();

    // Build a graph:
    // - 3 primary hits matching "turbine" that all link to BOTH `mega-hub` and `focused-neighbor`.
    // - 35 other satellite notes all linking to `mega-hub` (giving mega-hub degree ~38).
    // - `focused-neighbor` has degree 3 (only linked by the 3 primary hits).
    // - Plus a 4th weaker "turbine" note so limit=4 must choose between overflow vs 1-hop graph slot!
    let mut items = vec![
        BulkImportItem {
            key: "hub".into(),
            title: "Mega Hub".into(),
            body: "Central index page for everything.".into(),
            source: "wiki/mega-hub.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "focused".into(),
            title: "Focused Neighbor".into(),
            body: "Deep bearing tolerances and rotor specs.".into(),
            source: "wiki/focused-neighbor.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "p1".into(),
            title: "Turbine Alpha".into(),
            body: "Turbine turbine overview linking [[Mega Hub]] and [[Focused Neighbor]].".into(),
            source: "wiki/p1.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "p2".into(),
            title: "Turbine Beta".into(),
            body: "Turbine turbine notes linking [[Mega Hub]] and [[Focused Neighbor]].".into(),
            source: "wiki/p2.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "p3".into(),
            title: "Turbine Gamma".into(),
            body: "Turbine turbine summary linking [[Mega Hub]] and [[Focused Neighbor]].".into(),
            source: "wiki/p3.md".into(),
            provenance: None,
        },
        BulkImportItem {
            key: "p4".into(),
            title: "Minor Mention".into(),
            body: "Briefly mentions turbine once.".into(),
            source: "wiki/p4.md".into(),
            provenance: None,
        },
    ];
    for i in 0..35 {
        items.push(BulkImportItem {
            key: format!("sat-{i}"),
            title: format!("Satellite {i}"),
            body: "Unrelated note pointing to [[Mega Hub]].".into(),
            source: format!("wiki/sat-{i}.md"),
            provenance: None,
        });
    }
    let (_, props) = bulk_import(&db, 1, &items, 100).unwrap().unwrap();
    let hub_note = props[0];
    let focused_note = props[1];
    let p1 = props[2];
    let p2 = props[3];
    let p3 = props[4];

    // With expand_links=true and limit=4, focused-neighbor MUST beat Mega Hub due to hub_weight(deg)!
    let res = retrieval::search(
        &db,
        1,
        "turbine",
        retrieval::SearchOptions {
            limit: 4,
            expand_links: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(res.hits.len(), 4);
    let expanded = res.hits.iter().find(|h| h.via_link.is_some()).expect("expected 1 expanded graph hit");
    assert_eq!(
        expanded.note, focused_note,
        "hub dampening must pick focused neighbor over mega-hub ({hub_note})"
    );
    assert!([p1, p2, p3].contains(&expanded.via_link.unwrap()));
    assert!(!res.hits[0].links.is_empty());

    // With expand_links=false, NO via_link hit is inserted.
    let no_exp = retrieval::search(
        &db,
        1,
        "turbine",
        retrieval::SearchOptions {
            limit: 4,
            expand_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(no_exp.hits.iter().all(|h| h.via_link.is_none()));

    // Vector-only boost gate (`strict_lexical_voted == false`):
    // Assign cosine scores to 4 notes; query has zero lexical matches.
    // Pure bge-m3 cosine order MUST stand without graph expansion evicting the 4th semantic hit!
    seed_chunk_vectors(&db, 1, p1, "bge-m3", |_| vec![0.95, 0.3122]);
    seed_chunk_vectors(&db, 1, p2, "bge-m3", |_| vec![0.90, 0.4359]);
    seed_chunk_vectors(&db, 1, p3, "bge-m3", |_| vec![0.85, 0.5268]);
    seed_chunk_vectors(&db, 1, props[5], "bge-m3", |_| vec![0.82, 0.5724]); // p4
    seed_chunk_vectors(&db, 1, focused_note, "bge-m3", |_| vec![0.10, 0.9950]);

    let q_paraphrase = embedder::QueryVector::Vector {
        model: "bge-m3".into(),
        values: vec![1.0, 0.0],
    };
    let res_vec_only = retrieval::search_with_vector(
        &db,
        1,
        "zapytanie po polsku bez slow kluczowych",
        retrieval::SearchOptions {
            limit: 4,
            expand_links: true,
            ..Default::default()
        },
        &q_paraphrase,
        None,
    )
    .unwrap();
    let order: Vec<i64> = res_vec_only.hits.iter().map(|h| h.note).collect();
    assert_eq!(
        order,
        vec![p1, p2, p3, props[5]],
        "when strict_lexical_voted=false, pure bge-m3 cosine order must stand untouched"
    );
}

// ============================================================================
// Phase 2C + #3621 Item 5: note_list, note_delta, note_context_pack (H4)
// ============================================================================

#[test]
fn note_list_note_delta_and_note_context_pack_enclosing_section_with_floor() {
    let p = Notes::new();

    // Create 3 rich multi-section notes.
    let body1 = format!(
        "# Deployment Guide\n\n## Architecture\nHigh-level overview of cluster topology.\n\n## Rollback Procedure\n{}\nCritical caveat: always drain queues before rolling back the database.\n\n## Appendix\nMiscellaneous links to [[Database Ops]].",
        "Step by step rollback instructions for turbine cluster. ".repeat(14)
    );
    let body2 = format!(
        "# Database Ops\n\n## Backups\n{}\n\n## Failover\nSecondary replica promotion runbook for turbine.",
        "Daily WAL backup verification notes for turbine cluster. ".repeat(14)
    );
    let body3 = format!(
        "{}\n\n{}\n\n{}",
        "Unheaded paragraph one about turbine maintenance history. ".repeat(24),
        "Unheaded paragraph two with critical turbine torque values 45Nm. ".repeat(24),
        "Unheaded paragraph three closing checklist. ".repeat(24)
    );

    let n1 = p
        .call_at(
            "note_propose",
            json!({
                "project": 1, "key": "k1", "title": "Deployment Guide", "body": body1,
                "source": "wiki/ops/deploy.md",
                "provenance": {"system": "sb", "record_id": "wiki/ops/deploy.md"}
            }),
            1000,
        )
        .unwrap()["proposal"]
        .as_i64()
        .unwrap();
    p.approve_at(1, n1, 1001).unwrap();

    let n2 = p
        .call_at(
            "note_propose",
            json!({
                "project": 1, "key": "k2", "title": "Database Ops", "body": body2,
                "source": "wiki/ops/db.md",
                "provenance": {"system": "sb", "record_id": "wiki/ops/db.md"}
            }),
            2000,
        )
        .unwrap()["proposal"]
        .as_i64()
        .unwrap();
    p.approve_at(1, n2, 2001).unwrap();

    let n3 = p
        .call_at(
            "note_propose",
            json!({
                "project": 1, "key": "k3", "title": "Torque Spec", "body": body3,
                "source": "wiki/specs/torque.md",
                "provenance": {"system": "sb", "record_id": "wiki/specs/torque.md"}
            }),
            3000,
        )
        .unwrap()["proposal"]
        .as_i64()
        .unwrap();
    p.approve_at(1, n3, 3001).unwrap();

    // Edit n2 -> rev 2, and archive a 4th note for note_delta testing.
    let n2_v2 = p
        .call_at(
            "note_propose",
            json!({
                "project": 1, "note": n2, "base": 1, "key": "k2-v2",
                "title": "Database Ops", "body": body2, "source": "wiki/ops/db.md"
            }),
            4000,
        )
        .unwrap()["proposal"]
        .as_i64()
        .unwrap();
    p.approve_at(1, n2_v2, 4001).unwrap();

    let n4 = p.draft("k4", "Obsolete Note", None);
    p.approve_at(1, n4, 4500).unwrap();
    {
        let db = p.history.db().unwrap();
        archive_note(&db, 1, n4, true, 5000).unwrap();
    }

    // 1. note_list: prefix filter + pagination + excludes archived n4.
    let listed_all = p.call("note_list", json!({"project":1})).unwrap();
    assert_eq!(listed_all["total"], 3);
    assert_eq!(listed_all["items"].as_array().unwrap().len(), 3);

    let listed_ops = p
        .call("note_list", json!({"project":1,"prefix":"wiki/ops/","limit":1,"offset":0}))
        .unwrap();
    assert_eq!(listed_ops["total"], 2);
    assert_eq!(listed_ops["items"].as_array().unwrap().len(), 1);

    // 2. note_delta: since_ms=3500 catches updated n2 (4001) and archived n4 (5000).
    let delta_ts = p
        .call("note_delta", json!({"project":1,"since_ms":3500}))
        .unwrap();
    let delta_items = delta_ts["items"].as_array().unwrap();
    assert_eq!(delta_items.len(), 2);
    assert_eq!(delta_items[0]["note"], n4);
    assert_eq!(delta_items[0]["status"], "archived");
    assert_eq!(delta_items[1]["note"], n2);
    assert_eq!(delta_items[1]["status"], "updated");

    // note_delta by since_revision (proposal watermark)
    let delta_rev = p
        .call("note_delta", json!({"project":1,"since_revision":n3}))
        .unwrap();
    assert_eq!(delta_rev["count"], 2);

    // 3. note_context_pack: H4 enclosing ATX `##` section expansion
    let pack = p
        .call(
            "note_context_pack",
            json!({"project":1,"query":"rollback drain queues","max_chars":8000}),
        )
        .unwrap();
    let pack_items = pack["items"].as_array().unwrap();
    assert_eq!(pack_items[0]["note"], n1);
    let content = pack_items[0]["content"].as_str().unwrap();
    assert!(
        content.contains("## Rollback Procedure"),
        "must expand to enclosing ## section heading: {content}"
    );
    assert!(
        content.contains("Critical caveat: always drain queues"),
        "must include full enclosing ## section body: {content}"
    );
    assert!(
        !content.contains("## Architecture"),
        "must not leak unrelated sibling ## section: {content}"
    );
    assert_eq!(pack_items[0]["linked_notes"][0]["title"], "Database Ops");
    assert!(pack["meta"]["confidence"].is_string());

    // 4. note_context_pack: unheaded note falls back to ±1 neighbor chunks
    let unheaded_pack = p
        .call(
            "note_context_pack",
            json!({"project":1,"query":"torque values 45Nm","max_chars":8000}),
        )
        .unwrap();
    let unheaded_content = unheaded_pack["items"][0]["content"].as_str().unwrap();
    assert!(unheaded_content.contains("45Nm"));
    assert!(
        unheaded_content.contains("paragraph one") || unheaded_content.contains("paragraph three"),
        "unheaded note should fall back to +/-1 neighbor chunk"
    );

    // 5. note_context_pack: tight `max_chars` enforces per-note minimum floor so all 3 hits appear!
    let tight_pack = p
        .call(
            "note_context_pack",
            json!({"project":1,"query":"turbine","max_chars":1000,"limit":3,"expand_links":false}),
        )
        .unwrap();
    let tight_items = tight_pack["items"].as_array().unwrap();
    assert_eq!(tight_items.len(), 3, "per-note floor must keep all 3 ranked hits visible");
    assert!(tight_pack["total_chars"].as_u64().unwrap() <= 1000);
    for item in tight_items {
        assert!(
            item["chars"].as_u64().unwrap() >= 120,
            "every hit must get at least per-note floor chars: {item}"
        );
    }
}

// ============================================================================
// note_context_pack order: archived and superseded pages yield, a newer page wins a near tie
// ============================================================================

const BELT_QUERY: &str = "conveyor belt tension limit";
/// Repeats the query words, so search alone ranks it above `BELT_WEAK`.
const BELT_STRONG: &str =
    "Conveyor belt tension limit: 40 newtons. Conveyor belt tension limit checked twice.";
const BELT_WEAK: &str = "After the rebuild the conveyor belt tension limit is 55 newtons. Operators read the gauge at the start of every shift and write the value in the shared log.";

/// Publishes the two pages among unrelated ones and returns `(first, second, search order, pack order)`.
fn belt_orders(first: (&str, &str), second: (&str, &str)) -> (i64, i64, Vec<i64>, Vec<i64>) {
    let p = Notes::new();
    let publish = |key: &str, title: &str, body: &str| {
        let note = p.draft_body(key, title, body, None);
        p.approve(1, note).unwrap();
        note
    };
    for i in 0..4 {
        publish(
            &format!("other-{i}"),
            &format!("Canteen menu {i}"),
            &format!("Day {i}: soup, bread and fruit."),
        );
    }
    let first = publish("first", first.0, first.1);
    let second = publish("second", second.0, second.1);
    let order = |tool: &str, list: &str| -> Vec<i64> {
        p.call(tool, json!({"project":1,"query":BELT_QUERY})).unwrap()[list]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["note"].as_i64().unwrap())
            .collect()
    };
    let searched = order("note_search", "hits");
    let packed = order("note_context_pack", "items");
    (first, second, searched, packed)
}

#[test]
fn context_pack_ranks_archived_and_superseded_pages_below_current_ones() {
    for (title, before_text, yields) in [
        ("Line four notes", "---\nstatus: archived\n---\n", true),
        ("Line four notes", "---\nstatus: superseded\n---\n# Line four\n\n## Settings\n", true),
        ("Line four notes", "---\nstatus: active\nsuperseded_by: handbook\n---\n", true),
        ("Line four notes (archive)", "", true),
        ("Archiwum: line four", "", true),
        ("Superseded line four notes", "", true),
        ("Line four notes", "# Line four\n\n## Archiwum: before the rebuild\n", true),
        ("Line four notes", "# Line four\n\n## 2. Archive\n", true),
        ("Line four notes", "# Line four\n\n## Settings in May (superseded)\n", true),
        // Current pages: an archived neighbour section, and pages about archives.
        ("Line four notes", "# Line four\n\n## Archive\nOld.\n\n## Settings\n", false),
        ("Archive server notes", "# Line four\n\n## Copy to archive-1\n", false),
        ("Line four notes", "---\nstatus: active\nsupersedes: old-notes\n---\n", false),
    ] {
        let body = format!("{before_text}{BELT_STRONG}");
        let (marked, current, searched, packed) =
            belt_orders((title, &body), ("Line four handbook", BELT_WEAK));
        assert_eq!(searched, [marked, current], "search order for {title:?} {before_text:?}");
        // A page that yields stays in the pack.
        let expected = if yields { [current, marked] } else { [marked, current] };
        assert_eq!(packed, expected, "pack order for {title:?} {before_text:?}");
    }
}

#[test]
fn context_pack_prefers_the_newer_updated_date_when_scores_are_close() {
    for (strong_front_matter, weak_front_matter, newer_first) in [
        ("updated: 2026-05-01", "updated: 2026-11-20", true),
        ("updated: 2026-05-01", "updated: \"2026-11-20T08:00:00Z\"", true),
        ("updated: 2026-11-20", "updated: 2026-05-01", false),
        ("updated: 2026-11-20", "updated: 2026-11-20", false),
        // Without two dates there is nothing to compare.
        ("owner: line-four", "updated: 2026-11-20", false),
        ("updated: 2026-05-01", "updated: last week", false),
        // The day a page was archived does not make it current.
        ("updated: 2026-05-01", "status: archived\nupdated: 2026-11-20", false),
    ] {
        let strong = format!("---\n{strong_front_matter}\n---\n{BELT_STRONG}");
        let weak = format!("---\n{weak_front_matter}\n---\n{BELT_WEAK}");
        let (first, second, searched, packed) =
            belt_orders(("Line four notes", &strong), ("Line four handbook", &weak));
        let case = format!("{strong_front_matter:?} against {weak_front_matter:?}");
        assert_eq!(searched, [first, second], "search order for {case}");
        let expected = if newer_first { [second, first] } else { [first, second] };
        assert_eq!(packed, expected, "pack order for {case}");
    }
}

#[test]
fn context_pack_order_keeps_clearly_better_and_exactly_named_hits_first() {
    let hit = |score: f64, exactness: u8, outdated: bool, updated: &str| Freshness {
        score,
        exactness,
        outdated,
        updated: (!updated.is_empty()).then(|| updated.to_owned()),
    };
    for (case, above, below, overtakes) in [
        ("outdated, near score", hit(0.036, 0, true, ""), hit(0.030, 0, false, ""), true),
        ("outdated, far better score", hit(0.036, 0, true, ""), hit(0.020, 0, false, ""), false),
        ("outdated, named exactly", hit(1.0, 2, true, ""), hit(0.9, 0, false, ""), false),
        ("both have the exact title", hit(0.5, 1, true, ""), hit(0.5, 1, false, ""), true),
        ("newer, near score", hit(0.036, 0, false, "2026-05-01"), hit(0.035, 0, false, "2026-11-20"), true),
        ("newer, lower score", hit(0.036, 0, false, "2026-05-01"), hit(0.032, 0, false, "2026-11-20"), false),
        ("both outdated, newer", hit(0.036, 0, true, "2026-05-01"), hit(0.035, 0, true, "2026-11-20"), true),
        ("current above outdated", hit(0.030, 0, false, "2026-05-01"), hit(0.030, 0, true, "2026-11-20"), false),
    ] {
        assert_eq!(below.overtakes(&above), overtakes, "{case}");
    }

    // One pass moves a current hit past every outdated one, and leaves the rest in search order.
    let hits = vec![
        ("old a", hit(0.036, 0, true, "")),
        ("old b", hit(0.035, 0, true, "")),
        ("current a", hit(0.034, 0, false, "")),
        ("current b", hit(0.033, 0, false, "")),
        ("weak", hit(0.010, 0, false, "")),
    ];
    let order: Vec<&str> = rank_current_first(hits, |(_, freshness)| freshness)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(order, ["current a", "current b", "old a", "old b", "weak"]);
}

// ============================================================================
// Phase 2D: Per-Project `auto_approve_trusted_bots` Policy & Markdown Export
// ============================================================================

#[test]
fn auto_approve_trusted_bots_policy_and_markdown_export() {
    let p = Notes::new();

    // Default policy is FALSE (manual review, e.g. second-brain-personal).
    let manual = p
        .call(
            "note_propose",
            json!({"project":1,"key":"manual-1","title":"Manual Note","body":"Needs review.","source":"wiki"}),
        )
        .unwrap();
    assert_eq!(manual["state"], "pending");

    // Enable auto_approve_trusted_bots on project 1.
    {
        let db = p.history.db().unwrap();
        let pol = set_auto_approve_policy(&db, 1, true).unwrap().unwrap();
        assert_eq!(pol["auto_approve_trusted_bots"], true);
    }

    // Safe proposal auto-publishes immediately with `approved_by = "policy:auto"`.
    let auto = p
        .call(
            "note_propose",
            json!({
                "project": 1, "key": "auto-1", "title": "Auto Published",
                "body": "Curated wiki note about [[Manual Note]].",
                "source": "wiki/auto.md",
                "provenance": {"system": "sb", "record_id": "wiki/auto.md"}
            }),
        )
        .unwrap();
    assert_eq!(auto["state"], "approved");
    assert_eq!(auto["approved_by"], "policy:auto");
    let note_id = auto["note"].as_i64().unwrap();
    assert_eq!(auto["revision"], 1);

    // Retry with identical key + content returns approved receipt idempotently.
    let retry = p
        .call(
            "note_propose",
            json!({
                "project": 1, "key": "auto-1", "title": "Auto Published",
                "body": "Curated wiki note about [[Manual Note]].",
                "source": "wiki/auto.md",
                "provenance": {"system": "sb", "record_id": "wiki/auto.md"}
            }),
        )
        .unwrap();
    assert_eq!(retry["state"], "approved");
    assert_eq!(retry["note"], note_id);

    // Immediately readable & searchable with approved_by = 'policy:auto'.
    let fetched = p.call("note_get", json!({"project":1,"note":note_id})).unwrap();
    assert_eq!(fetched["approved_by"], "policy:auto");

    // Edit with matching base auto-publishes rev 2; stale edit is still rejected!
    let rev2 = p
        .call(
            "note_propose",
            json!({
                "project": 1, "note": note_id, "base": 1, "key": "auto-2",
                "title": "Auto Published v2", "body": "Updated curated body.",
                "source": "wiki/auto.md"
            }),
        )
        .unwrap();
    assert_eq!(rev2["state"], "approved");
    assert_eq!(rev2["revision"], 2);
    assert_eq!(
        p.call(
            "note_propose",
            json!({
                "project": 1, "note": note_id, "base": 1, "key": "auto-stale",
                "title": "Stale", "body": "Stale", "source": "wiki/auto.md"
            }),
        )
        .unwrap_err(),
        STALE
    );

    // Secret-scan STILL blocks auto-approved projects!
    let secret = concat!("sk-", "live1234567890abcdef12345678");
    let sec_err = p
        .call(
            "note_propose",
            json!({
                "project": 1, "key": "auto-sec", "title": "Leaked",
                "body": format!("token: {secret}"), "source": "wiki/leaked.md"
            }),
        )
        .unwrap_err();
    assert!(sec_err.contains("secret-shaped value"));
    assert!(!sec_err.contains(secret));

    // Markdown export to directory writes YAML frontmatter + body for active notes only.
    let export_dir = p._dir.path().join("export");
    {
        let db = p.history.db().unwrap();
        assert_eq!(get(&db, 1, note_id, Some(1), true).unwrap().unwrap()["archived_ms"], 1);
        assert_eq!(get(&db, 1, note_id, Some(2), true).unwrap().unwrap()["archived_ms"], Value::Null);
        let count = export_project_to_dir(&db, 1, &export_dir).unwrap();
        assert_eq!(count, 1, "only the approved active note should be exported");
    }
    let exported = std::fs::read_to_string(export_dir.join("wiki/auto.md")).unwrap();
    assert!(exported.starts_with("---\n"));
    assert!(exported.contains(&format!("note: {note_id}\n")));
    assert!(exported.contains("revision: 2\n"));
    assert!(exported.contains("approved_by: \"policy:auto\"\n"));
    assert!(exported.contains("Updated curated body.\n"));
}

fn test_prov(record_id: &str) -> Provenance {
    Provenance {
        system: "sb".into(),
        record_id: record_id.into(),
        source_project: None,
        revision: None,
        created_ms: None,
        updated_ms: None,
        links: vec![],
        attachment_sha256: vec![],
    }
}

#[test]
fn exact_id_stem_match_beats_newer_body_mentions() {
    let p = Notes::new();
    let db = p.history.db().unwrap();

    // Insert T-910.md with an older approved_ms (100), followed by newer body-mention notes (approved_ms 200, 300).
    let older_items = vec![BulkImportItem {
        key: "t910".into(),
        title: "T-910: Phase 2 parity task".into(),
        body: "Track exact lookup tie-breaking for T-910.".into(),
        source: "wiki/tasks/T-910.md".into(),
        provenance: Some(test_prov("wiki/tasks/T-910.md")),
    }];
    let (_, t910_props) = bulk_import(&db, 1, &older_items, 100).unwrap().unwrap();
    let t910_prop = t910_props[0];

    let newer_items = vec![
        BulkImportItem {
            key: "sb".into(),
            title: "Second Brain Overview".into(),
            body: "See T-910 for ranking details and T-910 benchmarks.".into(),
            source: "wiki/sb.md".into(),
            provenance: Some(test_prov("wiki/sb.md")),
        },
        BulkImportItem {
            key: "board".into(),
            title: "Task Board".into(),
            body: "Active items: T-910, T-911, T-912.".into(),
            source: "wiki/task-board.md".into(),
            provenance: Some(test_prov("wiki/task-board.md")),
        },
    ];
    bulk_import(&db, 1, &newer_items, 300).unwrap().unwrap();

    let res = retrieval::search(&db, 1, "T-910", retrieval::SearchOptions::default()).unwrap();
    assert!(res.hits.len() >= 3);
    assert_eq!(res.hits[0].proposal, t910_prop);
    assert_eq!(res.hits[0].source_id.as_deref(), Some("wiki/tasks/T-910.md"));
    assert!(res.hits[0].ranking.exact_id, "T-910.md must set exact_id=true");
    assert_eq!(res.hits[0].ranking.evidence, retrieval::Evidence::ExactLookup);
    assert!(!res.hits[1].ranking.exact_id, "body mention must have exact_id=false");
    assert!(!res.hits[2].ranking.exact_id, "body mention must have exact_id=false");
}

#[test]
fn canonical_hub_and_long_75kb_doc_rank_first_for_d_euga_and_pz7w068() {
    let p = Notes::new();
    let db = p.history.db().unwrap();

    // 1. Long 75KB canonical case hub for D-EUGA with 45 shorter notes mentioning D-EUGA
    //    (exceeds FTS5 LIMIT 40 so BM25 length normalization alone would drop the 75KB doc).
    let long_body = format!(
        "D-EUGA — Ubezpieczenie samochodu.\n\n{}",
        "Szczegoly polisy komunikacyjnej i dokumentacja pojazdu. ".repeat(1400)
    );
    assert!(long_body.len() > 75_000);

    let mut items = vec![BulkImportItem {
        key: "d-euga".into(),
        title: "D-EUGA — Ubezpieczenie".into(),
        body: long_body,
        source: "wiki/cases/d-euga-ubezpieczenie.md".into(),
        provenance: Some(test_prov("wiki/cases/d-euga-ubezpieczenie.md")),
    }];
    for i in 1..=45 {
        items.push(BulkImportItem {
            key: format!("short-{i}"),
            title: format!("Short Note {i}"),
            body: format!("D-EUGA D-EUGA D-EUGA mention in short note {i} with [[d-euga-ubezpieczenie]]."),
            source: format!("wiki/notes/short-{i}.md"),
            provenance: Some(test_prov(&format!("wiki/notes/short-{i}.md"))),
        });
    }
    // 2. Canonical hub for PZ7W068 vs a single task mention (T-202.md).
    items.push(BulkImportItem {
        key: "t202".into(),
        title: "T-202: Check PZ7W068".into(),
        body: "PZ7W068 PZ7W068 task reminder.".into(),
        source: "wiki/tasks/T-202.md".into(),
        provenance: Some(test_prov("wiki/tasks/T-202.md")),
    });
    items.push(BulkImportItem {
        key: "pz-hub".into(),
        title: "PZ7W068 — Vehicle Case".into(),
        body: "Canonical case hub for vehicle registration PZ7W068.".into(),
        source: "wiki/cases/pz7w068-vehicle.md".into(),
        provenance: Some(test_prov("wiki/cases/pz7w068-vehicle.md")),
    });
    for i in 1..=5 {
        items.push(BulkImportItem {
            key: format!("pz-ref-{i}"),
            title: format!("Ref {i}"),
            body: "Linked to [[pz7w068-vehicle]].".into(),
            source: format!("wiki/notes/pz-ref-{i}.md"),
            provenance: Some(test_prov(&format!("wiki/notes/pz-ref-{i}.md"))),
        });
    }

    let (_, props) = bulk_import(&db, 1, &items, 100).unwrap().unwrap();
    let d_euga_prop = props[0];
    let pz_hub_prop = props[47];

    let d_euga_res =
        retrieval::search(&db, 1, "D-EUGA", retrieval::SearchOptions::default()).unwrap();
    assert_eq!(
        d_euga_res.hits[0].proposal, d_euga_prop,
        "75KB canonical hub must rank #1 for D-EUGA"
    );

    let pz_res =
        retrieval::search(&db, 1, "PZ7W068", retrieval::SearchOptions::default()).unwrap();
    assert_eq!(
        pz_res.hits[0].proposal, pz_hub_prop,
        "canonical case hub must outrank T-202.md for PZ7W068"
    );
}

#[test]
fn f16_vector_roundtrip_legacy_f32_decode_and_storage_trim() {
    // 1. f16 round-trip cosine accuracy (< 1e-3 error vs f32).
    let raw: Vec<f32> = (0..1024)
        .map(|i| ((i as f32 * 0.037).sin()) * 0.5 + ((i as f32 * 0.011).cos()) * 0.25)
        .collect();
    let norm: f32 = raw.iter().map(|x| x * x).sum::<f32>().sqrt();
    let unit: Vec<f32> = raw.iter().map(|x| x / norm).collect();

    let f16_blob = embedder::encode_f16_le(&unit);
    assert_eq!(f16_blob.len(), 1024 * 2);
    let decoded_f16 = embedder::decode_vector_le(&f16_blob, 1024).unwrap();
    let cos_f16: f32 = unit.iter().zip(decoded_f16.iter()).map(|(a, b)| a * b).sum();
    assert!(
        (1.0 - cos_f16).abs() < 1e-3,
        "f16 cosine drift too large: {cos_f16}"
    );

    // 1b. f16 subnormal midpoint rounding (2^-25 -> 0, next f32 above 2^-25 -> 2^-24).
    let midpoint = f32::from_bits(((-25i32 + 127) as u32) << 23); // 2^-25
    let above_midpoint = f32::from_bits(((((-25i32 + 127) as u32) << 23)) + 1);
    assert_eq!(embedder::f32_to_f16(midpoint), 0x0000);
    assert_eq!(embedder::f32_to_f16(above_midpoint), 0x0001);

    // 2. Backward-compatible decode of legacy f32 blobs.
    let f32_blob = embedder::encode_f32_le(&unit);
    assert_eq!(f32_blob.len(), 1024 * 4);
    let decoded_f32 = embedder::decode_vector_le(&f32_blob, 1024).unwrap();
    assert_eq!(decoded_f32, unit);

    // 3. Migration/compaction trims duplicated text and compacts legacy f32 blobs to f16.
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let (_, props) = bulk_import(
        &db,
        1,
        &[BulkImportItem {
            key: "n1".into(),
            title: "Vector Trim Note".into(),
            body: "Alpha beta gamma delta epsilon.".into(),
            source: "wiki/trim.md".into(),
            provenance: None,
        }],
        10,
    )
    .unwrap()
    .unwrap();
    let prop = props[0];
    db.execute(
        "INSERT INTO note_chunk_vectors
         (proposal, chunk_index, heading, text, byte_start, byte_end, input_hash, model, dim, vector)
         VALUES (?1, 0, 'H', 'Duplicated text payload', 0, 31, 'h1', 'bge-m3', 1024, ?2)",
        params![prop, f32_blob],
    )
    .unwrap();

    let compacted = embedder::compact_legacy_f32_vectors(&db).unwrap();
    assert_eq!(compacted, 1);
    db.execute("UPDATE note_chunk_vectors SET text = '' WHERE text <> ''", [])
        .unwrap();

    let (stored_text, stored_len): (String, i64) = db
        .query_row(
            "SELECT text, length(vector) FROM note_chunk_vectors WHERE proposal = ?1",
            [prop],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored_text, "");
    assert_eq!(stored_len, 2048);

    // ProjectMatrix::load still decodes and slices body via byte_start..byte_end.
    let matrix = embedder::ProjectMatrix::load(&db, 1, "bge-m3").unwrap();
    assert_eq!(matrix.chunks.len(), 1);
    let qv = embedder::QueryVector::Vector {
        model: "bge-m3".into(),
        values: unit,
    };
    let res = retrieval::search_with_vector(
        &db,
        1,
        "gamma",
        retrieval::SearchOptions::default(),
        &qv,
        None,
    )
    .unwrap();
    assert_eq!(res.hits[0].proposal, prop);
    assert!(res.hits[0].snippet.contains("gamma"));
}

#[tokio::test]
async fn ollama_keep_alive_payload_and_exact_id_short_circuit() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Ollama payload omits keep_alive by default so server OLLAMA_KEEP_ALIVE remains authoritative,
    //    and includes keep_alive only when explicitly configured.
    let emb = embedder::HttpEmbedder::new(
        "http://127.0.0.1:11434/api/embed",
        "bge-m3",
        embedder::EmbedMode::Ollama,
        embedder::QUERY_EMBED_TIMEOUT,
        embedder::INDEX_EMBED_TIMEOUT,
    )
    .unwrap();
    let payload = emb.build_embed_payload(&["hello".to_owned()], true);
    assert_eq!(payload["model"], "bge-m3");
    assert!(
        payload.get("keep_alive").is_none(),
        "default Ollama payload should omit keep_alive"
    );
    let payload_override = emb
        .with_keep_alive(Some("20m".to_owned()))
        .build_embed_payload(&["hello".to_owned()], true);
    assert_eq!(payload_override["keep_alive"], "20m");

    // 2. Exact-ID short-circuit skips embedder call when authoritative exact match exists,
    //    but calls embedder for non-matching IDs or natural language queries.
    struct CountingEmbedder(AtomicUsize);
    impl embedder::Embedder for CountingEmbedder {
        fn model(&self) -> &str {
            "bge-m3"
        }
        fn embed_batch<'a>(
            &'a self,
            texts: &'a [String],
            _is_query: bool,
        ) -> embedder::EmbedFuture<'a> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let n = texts.len();
            Box::pin(async move { Ok(vec![vec![1.0, 0.0, 0.0, 0.0]; n]) })
        }
    }

    let p = Notes::new();
    let db = p.history.db().unwrap();
    bulk_import(
        &db,
        1,
        &[BulkImportItem {
            key: "t910".into(),
            title: "T-910: Exact ID".into(),
            body: "Body".into(),
            source: "wiki/tasks/T-910.md".into(),
            provenance: Some(test_prov("wiki/tasks/T-910.md")),
        }],
        10,
    )
    .unwrap()
    .unwrap();

    let counter = CountingEmbedder(AtomicUsize::new(0));
    let qv_exact = embedder::embed_query_with_exact_id_skip(Some(&db), 1, Some(&counter), "T-910").await;
    assert!(matches!(qv_exact, embedder::QueryVector::Disabled));
    assert_eq!(counter.0.load(Ordering::SeqCst), 0, "must skip embedder for exact-ID match");

    let qv_miss = embedder::embed_query_with_exact_id_skip(Some(&db), 1, Some(&counter), "T-999").await;
    assert!(matches!(qv_miss, embedder::QueryVector::Vector { .. }));
    assert_eq!(counter.0.load(Ordering::SeqCst), 1, "must call embedder when no exact-ID match");

    let qv_nl = embedder::embed_query_with_exact_id_skip(Some(&db), 1, Some(&counter), "how does T-910 work").await;
    assert!(matches!(qv_nl, embedder::QueryVector::Vector { .. }));
    assert_eq!(counter.0.load(Ordering::SeqCst), 2, "must call embedder for multi-word queries");
}


#[test]
fn compact_archived_notes_purges_only_archived_and_protects_active() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let (receipt, _) = bulk_import(
        &db,
        1,
        &[
            BulkImportItem {
                key: "cmp-active".into(),
                title: "Active keep".into(),
                body: "Active body stays".into(),
                source: "wiki/keep.md".into(),
                provenance: Some(test_prov("wiki/keep.md")),
            },
            BulkImportItem {
                key: "cmp-old-arch".into(),
                title: "Old archived duplicate".into(),
                body: "x".repeat(4000),
                source: "wiki/old.md".into(),
                provenance: Some(test_prov("wiki/old.md")),
            },
            BulkImportItem {
                key: "cmp-recent-arch".into(),
                title: "Recent archived duplicate".into(),
                body: "y".repeat(4000),
                source: "wiki/recent.md".into(),
                provenance: Some(test_prov("wiki/recent.md")),
            },
        ],
        100,
    )
    .unwrap()
    .unwrap();
    let active_note = receipt["items"][0]["note"].as_i64().unwrap();
    let old_arch_note = receipt["items"][1]["note"].as_i64().unwrap();
    let recent_arch_note = receipt["items"][2]["note"].as_i64().unwrap();

    archive_note(&db, 1, old_arch_note, true, 1_000).unwrap();
    archive_note(&db, 1, recent_arch_note, true, 9_000).unwrap();

    // Direct deletion of an active revision must still be blocked by trigger.
    let active_del = db.execute("DELETE FROM note_revisions WHERE note = ?1", [active_note]);
    assert!(active_del.is_err(), "active revision must remain protected by trigger");

    // Cutoff at 5_000 purges only old_arch_note, leaves recent_arch_note and active_note intact.
    let c1 = compact_archived_notes(&db, 1, Some(5_000), true).unwrap();
    assert_eq!(c1["purged_notes"], 1);
    assert_eq!(c1["purged_revisions"], 1);
    assert_eq!(c1["purged_proposals"], 1);
    assert_eq!(c1["fts_optimized"], true);
    assert_eq!(c1["remaining_archived_revisions"], 1);

    // Full compaction purges remaining archived note while keeping active note searchable.
    let c2 = compact_archived_notes(&db, 1, None, true).unwrap();
    assert_eq!(c2["purged_notes"], 1);
    assert_eq!(c2["purged_revisions"], 1);
    assert_eq!(c2["purged_proposals"], 1);
    assert_eq!(c2["remaining_archived_revisions"], 0);

    let active_cnt: i64 = db
        .query_row("SELECT count(*) FROM current_project_notes WHERE project = 1", [], |r| r.get(0))
        .unwrap();
    let total_props: i64 = db
        .query_row("SELECT count(*) FROM note_proposals WHERE project = 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(active_cnt, 1);
    assert_eq!(total_props, 1);
}

#[test]
fn multi_word_query_prefers_exact_lex_match_over_high_in_degree_hub() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let mut items = vec![
        BulkImportItem {
            key: "mw-exact".into(),
            title: "Send-as contact@example.com pending approval".into(),
            body: "Studio email send-as status: DNS verified, awaiting operator approval.".into(),
            source: "wiki/queries/sendas-contact-pending.md".into(),
            provenance: Some(test_prov("wiki/queries/sendas-contact-pending.md")),
        },
        BulkImportItem {
            key: "mw-hub".into(),
            title: "Studio launch review".into(),
            body: "Studio general launch readiness checklist. Email setup mentioned briefly; status TBD.".into(),
            source: "wiki/projects/studio-hub.md".into(),
            provenance: Some(test_prov("wiki/projects/studio-hub.md")),
        },
    ];
    for i in 0..14 {
        items.push(BulkImportItem {
            key: format!("mw-ref-{i}"),
            title: format!("Ref {i}"),
            body: "See [[studio-hub]] for project overview.".into(),
            source: format!("wiki/notes/mw-ref-{i}.md"),
            provenance: Some(test_prov(&format!("wiki/notes/mw-ref-{i}.md"))),
        });
    }
    bulk_import(&db, 1, &items, 100).unwrap().unwrap();
    links::rebuild_project_links(&db, 1).unwrap();

    let resp = retrieval::search_with_vector(
        &db,
        1,
        "Studio email send-as status",
        retrieval::SearchOptions::default(),
        &embedder::QueryVector::Disabled,
        None,
    )
    .unwrap();
    assert!(!resp.hits.is_empty());
    assert_eq!(
        resp.hits[0].source_id.as_deref(),
        Some("wiki/queries/sendas-contact-pending.md"),
        "exact multi-word match must beat higher in-degree hub"
    );
}

#[test]
fn note_events_logging_redaction_and_utf8_truncation() {
    let p = Notes::new();
    let now_ms = 1_700_000_000_000i64;
    let prop_id = p.draft_body(
        "ev-note-1",
        "Deployment Checklist",
        "## Overview\nSteps to deploy the staging build safely.",
        None,
    );
    p.approve_at(1, prop_id, now_ms + 10).unwrap();

    // Bot search, context pack, and read should all record telemetry with actor_name = "Writer".
    let search_res = p
        .call_at(
            "note_search",
            json!({"project": 1, "query": "Deployment Checklist"}),
            now_ms + 20,
        )
        .unwrap();
    assert!(!search_res["hits"].as_array().unwrap().is_empty());

    let _pack = p
        .call_at(
            "note_context_pack",
            json!({"project": 1, "query": "staging build"}),
            now_ms + 30,
        )
        .unwrap();

    let _note = p
        .call_at(
            "note_get",
            json!({"project": 1, "note": prop_id}),
            now_ms + 40,
        )
        .unwrap();

    // Secret in search query MUST be redacted before persisting into note_events.
    let fake_token = concat!("sk-", "proj1234567890abcdef123456");
    let secret_query = format!("check api_key=TopSecret9876 and {fake_token}");
    let _ = p
        .call_at(
            "note_search",
            json!({"project": 1, "query": secret_query}),
            now_ms + 50,
        )
        .unwrap();

    // UTF-8 safe truncation to <= 256 chars with multibyte Polish + emoji characters.
    let long_utf8 = "zażółć gęślą jaźń 🚀 ".repeat(30);
    assert!(long_utf8.chars().count() > 256);
    let sanitized = stats::sanitize_query_text(&long_utf8).unwrap();
    assert_eq!(sanitized.chars().count(), 256);
    assert!(sanitized.starts_with("zażółć gęślą jaźń 🚀"));

    let db = p.history.db().unwrap();
    let events: Vec<(String, String, Option<i64>, Option<String>, Option<String>, Option<i64>)> = {
        let mut stmt = db
            .prepare(
                "SELECT event_type, actor_name, note_id, query_text, confidence, hit_count
                 FROM note_events WHERE project = 1 ORDER BY id ASC",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };

    // Expect: bot write (proposal), operator write (approval), search, context_pack, read, secret search.
    assert_eq!(events.len(), 6, "events: {events:?}");
    assert_eq!(events[0].0, "write");
    assert_eq!(events[0].1, "Writer");
    assert_eq!(events[0].2, Some(prop_id));

    assert_eq!(events[1].0, "write");
    assert_eq!(events[1].1, "operator");
    assert_eq!(events[1].2, Some(prop_id));

    assert_eq!(events[2].0, "search");
    assert_eq!(events[2].1, "Writer");
    assert_eq!(events[2].3.as_deref(), Some("Deployment Checklist"));
    assert!(events[2].4.is_some());
    assert!(events[2].5.unwrap_or(0) >= 1);

    assert_eq!(events[3].0, "context_pack");
    assert_eq!(events[3].1, "Writer");
    assert_eq!(events[3].3.as_deref(), Some("staging build"));

    assert_eq!(events[4].0, "read");
    assert_eq!(events[4].1, "Writer");
    assert_eq!(events[4].2, Some(prop_id));

    let logged_secret_query = events[5].3.as_deref().unwrap_or("");
    assert!(
        logged_secret_query.contains("[REDACTED]"),
        "expected [REDACTED] in logged query: {logged_secret_query}"
    );
    assert!(
        !logged_secret_query.contains("TopSecret9876"),
        "kv secret leaked into note_events: {logged_secret_query}"
    );
    assert!(
        !logged_secret_query.contains(fake_token),
        "vendor token leaked into note_events: {logged_secret_query}"
    );
}

#[test]
fn note_events_pruning_30d_and_row_cap_and_compact() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let now_ms = history::now();
    let old_ms = now_ms - (35 * 86_400_000);

    // Seed old and fresh events across project 1 and project 2.
    for i in 0..4 {
        stats::record_event(
            &db,
            &stats::OwnedNoteEvent {
                project: 1,
                event_type: "search",
                actor_name: "Writer".into(),
                note_id: None,
                query_text: Some(format!("old query {i}")),
                confidence: Some("weak".into()),
                hit_count: Some(0),
                latency_ms: Some(5),
                degraded: None,
                vector_ms: None,
                created_ms: old_ms + i,
            },
        )
        .unwrap();
    }
    for i in 0..10 {
        stats::record_event(
            &db,
            &stats::OwnedNoteEvent {
                project: 1,
                event_type: "read",
                actor_name: "Writer".into(),
                note_id: Some(1),
                query_text: None,
                confidence: None,
                hit_count: None,
                latency_ms: Some(2),
                degraded: None,
                vector_ms: None,
                created_ms: now_ms - 10_000 + i * 100,
            },
        )
        .unwrap();
    }
    stats::record_event(
        &db,
        &stats::OwnedNoteEvent {
            project: 2,
            event_type: "read",
            actor_name: "OtherBot".into(),
            note_id: Some(99),
            query_text: None,
            confidence: None,
            hit_count: None,
            latency_ms: Some(1),
            degraded: None,
            vector_ms: None,
            created_ms: old_ms,
        },
    )
    .unwrap();

    // Compact on project 1 prunes project 1's >30d events without touching project 2.
    let compact_receipt = compact_archived_notes(&db, 1, None, false).unwrap();
    assert_eq!(compact_receipt["pruned_events"], 4);

    let p1_count: i64 = db
        .query_row("SELECT count(*) FROM note_events WHERE project = 1", [], |r| r.get(0))
        .unwrap();
    let p2_count: i64 = db
        .query_row("SELECT count(*) FROM note_events WHERE project = 2", [], |r| r.get(0))
        .unwrap();
    assert_eq!(p1_count, 10);
    assert_eq!(p2_count, 1, "pruning project 1 must never delete project 2 events");

    // Row-cap pruning keeps only the newest 4 rows for project 1.
    let capped = stats::prune_events(&db, 1, now_ms, stats::EVENT_RETENTION_MS, 4).unwrap();
    assert_eq!(capped, 6);
    let remaining: Vec<i64> = {
        let mut stmt = db
            .prepare("SELECT created_ms FROM note_events WHERE project = 1 ORDER BY created_ms ASC")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(remaining.len(), 4);
    assert_eq!(remaining[0], now_ms - 10_000 + 600);
    assert_eq!(remaining[3], now_ms - 10_000 + 900);
}

#[test]
fn note_stats_kpis_activity_weak_queries_hubs_graph_and_project_isolation() {
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let personal_project_id: i64 = 900_000_001;
    db.execute(
        "INSERT INTO projects(id,name,machine,folder,created_ms) VALUES(?1,'Personal','local','/personal',0)",
        [personal_project_id],
    )
    .unwrap();

    let now_ms = 1_750_000_000_000i64;
    let day_ms = 86_400_000i64;

    // Seed project 1 with 3 active notes (with wikilinks) + 1 archived note.
    let items = vec![
        BulkImportItem {
            key: "hub".into(),
            title: "Architecture Hub".into(),
            body: "Overview linking to [[Service Alpha]] and [[Service Beta]].".into(),
            source: "wiki/projects/hub.md".into(),
            provenance: Some(test_prov("wiki/projects/hub.md")),
        },
        BulkImportItem {
            key: "alpha".into(),
            title: "Service Alpha".into(),
            body: "Depends on [[Architecture Hub]].".into(),
            source: "wiki/services/alpha.md".into(),
            provenance: Some(test_prov("wiki/services/alpha.md")),
        },
        BulkImportItem {
            key: "beta".into(),
            title: "Service Beta".into(),
            body: "Reports back to [[Architecture Hub]].".into(),
            source: "wiki/services/beta.md".into(),
            provenance: Some(test_prov("wiki/services/beta.md")),
        },
        BulkImportItem {
            key: "retired".into(),
            title: "Retired Spec".into(),
            body: "Legacy spec.".into(),
            source: "wiki/archive/retired.md".into(),
            provenance: Some(test_prov("wiki/archive/retired.md")),
        },
    ];
    let (_, p1_props) = bulk_import(&db, 1, &items, now_ms - 2 * day_ms)
        .unwrap()
        .unwrap();
    let hub_id = p1_props[0];
    let alpha_id = p1_props[1];
    let retired_id = p1_props[3];
    archive_note(&db, 1, retired_id, true, now_ms - day_ms)
        .unwrap()
        .unwrap();
    links::rebuild_project_links(&db, 1).unwrap();

    // Embed 2 of the 3 active notes in project 1 with the configured model.
    let model = embedder::configured_model_name();
    seed_chunk_vectors(&db, 1, hub_id, &model, |_| vec![1.0, 0.0, 0.0, 0.0]);
    seed_chunk_vectors(&db, 1, alpha_id, &model, |_| vec![0.0, 1.0, 0.0, 0.0]);

    // Seed project 1 events across 24h and 3-day window.
    let p1_events = [
        ("write", "BotA", Some(hub_id), None, None, None, 12, now_ms - 1_000),
        ("read", "BotA", Some(hub_id), None, None, None, 4, now_ms - 2_000),
        ("read", "BotB", Some(hub_id), None, None, None, 5, now_ms - 3_000),
        ("read", "BotB", Some(alpha_id), None, None, None, 6, now_ms - 3 * day_ms),
        ("search", "BotA", None, Some("architecture"), Some("strong"), Some(3), 18, now_ms - 4_000),
        ("search", "BotB", None, Some("missing topic"), Some("weak"), Some(0), 22, now_ms - 5_000),
        ("context_pack", "BotB", None, Some("another miss"), Some("weak"), Some(0), 30, now_ms - 2 * day_ms),
        // Empty browse query must not appear in weak_queries.
        ("search", "operator", None, Some(""), Some("weak"), Some(0), 3, now_ms - 6_000),
    ];
    for (et, actor, nid, q, conf, hits, lat, ts) in p1_events {
        stats::record_event(
            &db,
            &stats::OwnedNoteEvent {
                project: 1,
                event_type: et,
                actor_name: actor.into(),
                note_id: nid,
                query_text: q.map(str::to_owned),
                confidence: conf.map(str::to_owned),
                hit_count: hits,
                latency_ms: Some(lat),
                degraded: None,
                vector_ms: None,
                created_ms: ts,
            },
        )
        .unwrap();
    }

    // Seed isolated high-ID personal project with its own note & event.
    let (_, personal_props) = bulk_import(
        &db,
        personal_project_id,
        &[BulkImportItem {
            key: "priv".into(),
            title: "Private Journal".into(),
            body: "Strictly personal note.".into(),
            source: "private/journal.md".into(),
            provenance: Some(test_prov("private/journal.md")),
        }],
        now_ms - 1_000,
    )
    .unwrap()
    .unwrap();
    stats::record_event(
        &db,
        &stats::OwnedNoteEvent {
            project: personal_project_id,
            event_type: "search",
            actor_name: "PersonalActor".into(),
            note_id: None,
            query_text: Some("private secret query".into()),
            confidence: Some("weak".into()),
            hit_count: Some(0),
            latency_ms: Some(7),
            degraded: None,
            vector_ms: None,
            created_ms: now_ms - 500,
        },
    )
    .unwrap();
    stats::record_event(
        &db,
        &stats::OwnedNoteEvent {
            project: personal_project_id,
            event_type: "read",
            actor_name: "PersonalActor".into(),
            note_id: Some(personal_props[0]),
            query_text: None,
            confidence: None,
            hit_count: None,
            latency_ms: Some(2),
            degraded: None,
            vector_ms: None,
            created_ms: now_ms - 400,
        },
    )
    .unwrap();

    // Verify project 1 stats.
    let s1 = stats::project_stats(&db, 1, 7, now_ms).unwrap();
    assert_eq!(s1["project_id"], 1);
    assert_eq!(s1["days"], 7);
    assert_eq!(s1["active_notes"], 3);
    assert_eq!(s1["archived_notes"], 1);
    assert_eq!(s1["total_notes"], 4);
    assert_eq!(s1["embedded_notes"], 2);
    assert!(s1["embedded_chunks"].as_i64().unwrap() >= 2);
    assert_eq!(s1["bge_m3_coverage_pct"], 66.7);
    assert_eq!(s1["vector_coverage_pct"], 66.7);
    assert!(s1["dbstat_total_mib"].as_f64().unwrap() >= 0.0);
    assert!(s1["dbstat_tables"].is_array());

    assert_eq!(s1["writes_24h"], 1);
    assert_eq!(s1["reads_24h"], 2);
    assert_eq!(s1["searches_24h"], 3); // architecture + missing topic + empty browse
    assert_eq!(s1["writes_window"], 1);
    assert_eq!(s1["reads_window"], 3);
    assert_eq!(s1["searches_window"], 4);

    // Top read notes: Architecture Hub (2 reads) before Service Alpha (1 read).
    let top_reads = s1["top_read_notes"].as_array().unwrap();
    assert_eq!(top_reads.len(), 2);
    assert_eq!(top_reads[0]["note_id"], hub_id);
    assert_eq!(top_reads[0]["title"], "Architecture Hub");
    assert_eq!(top_reads[0]["read_count"], 2);
    assert_eq!(top_reads[1]["note_id"], alpha_id);
    assert_eq!(top_reads[1]["read_count"], 1);

    // Weak queries: exactly the 2 non-empty weak/0-hit queries (never personal project's query!).
    let weak = s1["weak_queries"].as_array().unwrap();
    assert_eq!(weak.len(), 2);
    assert_eq!(weak[0]["query_text"], "missing topic");
    assert_eq!(weak[1]["query_text"], "another miss");

    // Wikilink hubs & graph: Architecture Hub has 2 inbound + 2 outbound = degree 4.
    let hubs = s1["top_hubs"].as_array().unwrap();
    assert_eq!(hubs[0]["note_id"], hub_id);
    assert_eq!(hubs[0]["title"], "Architecture Hub");
    assert_eq!(hubs[0]["inbound_links"], 2);
    assert_eq!(hubs[0]["outbound_links"], 2);
    assert_eq!(hubs[0]["total_degree"], 4);

    let g_nodes = s1["graph"]["nodes"].as_array().unwrap();
    let g_edges = s1["graph"]["edges"].as_array().unwrap();
    assert_eq!(g_nodes.len(), 3);
    assert_eq!(g_edges.len(), 4);
    assert_eq!(g_nodes[0]["folder"], "wiki/projects");

    // Strict isolation: project 1 must contain ZERO personal project data.
    let s1_str = s1.to_string();
    assert!(!s1_str.contains("PersonalActor"));
    assert!(!s1_str.contains("Private Journal"));
    assert!(!s1_str.contains("private secret query"));

    // Personal project sees ONLY its own counts and events, and zero project 1 data.
    let sp = stats::project_stats(&db, personal_project_id, 7, now_ms).unwrap();
    assert_eq!(sp["project_id"], personal_project_id);
    assert_eq!(sp["active_notes"], 1);
    assert_eq!(sp["reads_24h"], 1);
    assert_eq!(sp["searches_24h"], 1);
    assert_eq!(sp["writes_24h"], 0);
    let sp_str = sp.to_string();
    assert!(!sp_str.contains("Architecture Hub"));
    assert!(!sp_str.contains("BotA"));
    assert!(!sp_str.contains("missing topic"));

    // Days clamping (1..=90).
    assert_eq!(stats::project_stats(&db, 1, 0, now_ms).unwrap()["days"], 1);
    assert_eq!(stats::project_stats(&db, 1, 999, now_ms).unwrap()["days"], 90);
}

fn attach_helper(history: &History, parent_key: &str, helper_key: &str) {
    let db = history.db().unwrap();
    db.execute(
        "INSERT INTO journal (launch_key,core_id,agent,kind,state,text,at_ms)
         VALUES (?1,'core','helper-1-writer','task','sent','Read notes',1)",
        [helper_key],
    )
    .unwrap();
    db.execute(
        "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
         SELECT id,?1,'helper-1','easy','fixture','small' FROM journal WHERE launch_key=?2",
        params![parent_key, helper_key],
    )
    .unwrap();
    assert_eq!(bots::of_launch(&db, helper_key).unwrap(), bots::Who::Helper);
}

#[tokio::test]
async fn helper_read_only_notes_inherit_parent_grants_and_deny_writes() {
    let p = Notes::new();
    // Seed a third ungranted project (`exec`) that neither the bot nor its launch has access to.
    {
        let db = p.history.db().unwrap();
        db.execute(
            "INSERT INTO projects(id,name,machine,folder,created_ms) VALUES(3,'dmt-brain-exec','local','/exec',0)",
            [],
        )
        .unwrap();
    }
    let prop_id = p.draft_body(
        "helper-note-1",
        "Operations Runbook",
        "## Escalation\nFollow the standard escalation path for billing outages.",
        None,
    );
    p.approve_at(1, prop_id, 100).unwrap();

    // Also seed a note in project 3 (ungranted exec) so we verify denial is authorization, not empty project.
    {
        let db = p.history.db().unwrap();
        bulk_import(
            &db,
            3,
            &[BulkImportItem {
                key: "exec-secret".into(),
                title: "Executive Compensation".into(),
                body: "Confidential executive plan.".into(),
                source: "00-exec/comp.md".into(),
                provenance: Some(test_prov("00-exec/comp.md")),
            }],
            100,
        )
        .unwrap()
        .unwrap();
    }

    let helper_key = "helper-ro-key-1";
    attach_helper(&p.history, &p.key, helper_key);

    // 1. Helper succeeds on ALL 5 read-only commands on parent's granted project 1.
    let search_raw = bot_command_async_with_embedder(
        &p.history,
        helper_key,
        Command::parse(
            "note_search",
            &json!({"project": 1, "query": "billing outages", "limit": 5, "expand_links": true}),
        )
        .unwrap(),
        None,
    )
    .await
    .unwrap();
    let search_json: Value = serde_json::from_str(&search_raw).unwrap();
    assert_eq!(search_json["hits"].as_array().unwrap().len(), 1);

    let get_raw = bot_command_async_with_embedder(
        &p.history,
        helper_key,
        Command::NoteGet {
            project: 1,
            note: prop_id,
            revision: None,
        },
        None,
    )
    .await
    .unwrap();
    let get_json: Value = serde_json::from_str(&get_raw).unwrap();
    assert_eq!(get_json["title"], "Operations Runbook");

    let list_raw = bot_command_async_with_embedder(
        &p.history,
        helper_key,
        Command::parse("note_list", &json!({"project": 1, "limit": 10, "offset": 0})).unwrap(),
        None,
    )
    .await
    .unwrap();
    let list_json: Value = serde_json::from_str(&list_raw).unwrap();
    assert_eq!(list_json["total"], 1);

    let delta_raw = bot_command_async_with_embedder(
        &p.history,
        helper_key,
        Command::NoteDelta {
            project: 1,
            since_ms: Some(0),
            since_revision: None,
            limit: Some(10),
        },
        None,
    )
    .await
    .unwrap();
    let delta_json: Value = serde_json::from_str(&delta_raw).unwrap();
    assert_eq!(delta_json["count"], 1);

    let pack_raw = bot_command_async_with_embedder(
        &p.history,
        helper_key,
        Command::parse(
            "note_context_pack",
            &json!({"project": 1, "query": "escalation path", "max_chars": 2000, "limit": 4, "expand_links": true}),
        )
        .unwrap(),
        None,
    )
    .await
    .unwrap();
    let pack_json: Value = serde_json::from_str(&pack_raw).unwrap();
    assert_eq!(pack_json["items"].as_array().unwrap().len(), 1);

    // 2. Helper is denied on project 2 (not in parent's agent_projects) AND project 3 (exec).
    for denied_project in [2, 3] {
        let err = bot_command_async_with_embedder(
            &p.history,
            helper_key,
            Command::parse(
                "note_search",
                &json!({"project": denied_project, "query": "plan", "limit": 5}),
            )
            .unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err, MISSING, "project {denied_project} must be denied to helper");

        let err_list = bot_command_async_with_embedder(
            &p.history,
            helper_key,
            Command::parse("note_list", &json!({"project": denied_project})).unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err_list, MISSING);
    }

    // 3. Helper is STRICTLY DENIED on NotePropose even on parent's granted project 1.
    let write_err = bot_command_async_with_embedder(
        &p.history,
        helper_key,
        Command::NotePropose {
            project: 1,
            note: None,
            base: None,
            key: "helper-write-attempt".into(),
            title: "Should Not Persist".into(),
            body: "Helpers may not propose notes.".into(),
            source: "test".into(),
            provenance: None,
        },
        None,
    )
    .await
    .unwrap_err();
    assert!(
        write_err.contains("helper may not"),
        "expected helper write denial, got: {write_err}"
    );
    let db = p.history.db().unwrap();
    let proposal_count: i64 = db
        .query_row(
            "SELECT count(*) FROM note_proposals WHERE request_key = 'helper-write-attempt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(proposal_count, 0, "denied helper propose must never write rows");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bot_read_only_commands_use_read_snapshot_without_write_lock_and_degrade_telemetry() {
    let p = Notes::new();
    let prop_id = p.draft_body(
        "nonblock-1",
        "Warehouse Dispatch Guide",
        "## Picking\nScan barcodes before sealing outbound parcels.",
        None,
    );
    p.approve_at(1, prop_id, 500).unwrap();

    // Hold the workspace's single writer mutex AND an active BEGIN IMMEDIATE SQLite write lock.
    // Any code path attempting `bots::write` or `history.db()` synchronously would deadlock!
    {
        let writer_guard = p.history.db().unwrap();
        writer_guard.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let search_raw = tokio::time::timeout(
            Duration::from_secs(3),
            bot_command_async_with_embedder(
                &p.history,
                &p.key,
                Command::parse(
                    "note_search",
                    &json!({"project": 1, "query": "outbound parcels", "limit": 5, "expand_links": true}),
                )
                .unwrap(),
                None,
            ),
        )
        .await
        .expect("NoteSearch must not block on writer lock")
        .unwrap();
        let search_json: Value = serde_json::from_str(&search_raw).unwrap();
        assert_eq!(search_json["hits"].as_array().unwrap().len(), 1);

        let pack_raw = tokio::time::timeout(
            Duration::from_secs(3),
            bot_command_async_with_embedder(
                &p.history,
                &p.key,
                Command::parse(
                    "note_context_pack",
                    &json!({"project": 1, "query": "Scan barcodes", "max_chars": 2000, "limit": 4, "expand_links": true}),
                )
                .unwrap(),
                None,
            ),
        )
        .await
        .expect("NoteContextPack must not block on writer lock")
        .unwrap();
        let pack_json: Value = serde_json::from_str(&pack_raw).unwrap();
        assert_eq!(pack_json["items"].as_array().unwrap().len(), 1);

        let get_raw = tokio::time::timeout(
            Duration::from_secs(3),
            bot_command_async_with_embedder(
                &p.history,
                &p.key,
                Command::NoteGet {
                    project: 1,
                    note: prop_id,
                    revision: None,
                },
                None,
            ),
        )
        .await
        .expect("NoteGet must not block on writer lock")
        .unwrap();
        assert!(get_raw.contains("Warehouse Dispatch Guide"));

        let list_raw = tokio::time::timeout(
            Duration::from_secs(3),
            bot_command_async_with_embedder(
                &p.history,
                &p.key,
                Command::parse("note_list", &json!({"project": 1, "limit": 10, "offset": 0}))
                    .unwrap(),
                None,
            ),
        )
        .await
        .expect("NoteList must not block on writer lock")
        .unwrap();
        assert!(list_raw.contains("Warehouse Dispatch Guide"));

        let delta_raw = tokio::time::timeout(
            Duration::from_secs(3),
            bot_command_async_with_embedder(
                &p.history,
                &p.key,
                Command::NoteDelta {
                    project: 1,
                    since_ms: Some(0),
                    since_revision: None,
                    limit: Some(10),
                },
                None,
            ),
        )
        .await
        .expect("NoteDelta must not block on writer lock")
        .unwrap();
        assert!(delta_raw.contains("Warehouse Dispatch Guide"));

        writer_guard.execute_batch("ROLLBACK;").unwrap();
    }

    // Once the writer lock is released, subsequent searches record telemetry cleanly.
    bot_command_async_with_embedder(
        &p.history,
        &p.key,
        Command::parse(
            "note_search",
            &json!({"project": 1, "query": "post-unlock-telemetry", "limit": 5}),
        )
        .unwrap(),
        None,
    )
    .await
    .unwrap();
    let db = p.history.db().unwrap();
    let recorded: i64 = db
        .query_row(
            "SELECT count(*) FROM note_events WHERE project = 1 AND query_text = 'post-unlock-telemetry'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 1);
}

#[test]
fn markdown_relative_links_frontmatter_and_icm_hubs() {
    let body = r#"---
title: "Q4 Finance Budget"
domain: "02-finance"
consumes: ["01-people/roles.md", "../00-exec/CONTEXT.md#goals"]
produces:
  - ./summary.md#totals
  - 06-sops/invoicing.md
  - "[[billing-policy]]"
---
# Budget

See [Sibling Ledger](ledger.md), [Nested](./sub/rates.md#eur),
[Exec Hub](../00-exec/CONTEXT.md#strategy), and [[legacy-wiki]].

External links must be ignored:
[Site](https://example.com/docs/a.md)
[Http](http://internal.test/b.md)
[Email](mailto:finance@example.com)
[AnchorOnly](#budget)
![Logo](assets/logo.png)
[Script](../_tools/index.py)

Inline code `[Ignored](ignored-inline.md)` and fenced blocks must be ignored:
```markdown
[IgnoredFence](../00-exec/fenced.md)
```
"#;

    let extracted = links::extract_links(body, Some("02-finance/budget.md"));
    for expected in [
        "01-people/roles",
        "00-exec/context",
        "02-finance/summary",
        "06-sops/invoicing",
        "billing-policy",
        "02-finance/ledger",
        "02-finance/sub/rates",
        "legacy-wiki",
    ] {
        assert!(
            extracted.iter().any(|s| s == expected),
            "missing expected slug `{expected}` in {extracted:?}"
        );
    }
    for forbidden in [
        "ignored-inline",
        "02-finance/ignored-inline",
        "00-exec/fenced",
        "https://example.com/docs/a",
        "http://internal.test/b",
        "mailto:finance@example.com",
        "assets/logo",
        "_tools/index",
    ] {
        assert!(
            !extracted.iter().any(|s| s.contains(forbidden)),
            "unexpected slug `{forbidden}` in {extracted:?}"
        );
    }

    // End-to-end DB graph resolution: nested CONTEXT.md files resolve by full path without stem collision.
    let p = Notes::new();
    let db = p.history.db().unwrap();
    let (_, props) = bulk_import(
        &db,
        1,
        &[
            BulkImportItem {
                key: "exec-ctx".into(),
                title: "Exec Context".into(),
                body: "# Exec Context\nTop hub.".into(),
                source: "00-exec/CONTEXT.md".into(),
                provenance: Some(test_prov("00-exec/CONTEXT.md")),
            },
            BulkImportItem {
                key: "people-ctx".into(),
                title: "People Context".into(),
                body: "# People Context\nTeam hub.".into(),
                source: "01-people/CONTEXT.md".into(),
                provenance: Some(test_prov("01-people/CONTEXT.md")),
            },
            BulkImportItem {
                key: "budget".into(),
                title: "Budget".into(),
                body: "---\nconsumes: [\"01-people/CONTEXT.md\"]\n---\nSee [Exec](../00-exec/CONTEXT.md#q4) and [Missing](../99-missing/CONTEXT.md).".into(),
                source: "02-finance/budget.md".into(),
                provenance: Some(test_prov("02-finance/budget.md")),
            },
        ],
        100,
    )
    .unwrap()
    .unwrap();
    links::rebuild_project_links(&db, 1).unwrap();
    let exec_id = props[0];
    let people_id = props[1];
    let budget_id = props[2];

    let graph = links::ProjectGraph::load(&db, 1).unwrap();
    let neighbors = graph.neighbors_of(budget_id);
    assert!(neighbors.contains(&exec_id), "expected link to 00-exec/CONTEXT.md: {neighbors:?}");
    assert!(neighbors.contains(&people_id), "expected frontmatter consumes link to 01-people/CONTEXT.md: {neighbors:?}");

    // Dangling `99-missing/context` must remain unresolved (NULL) instead of colliding on stem `context`.
    let dangling_target: Option<i64> = db
        .query_row(
            "SELECT to_note FROM note_links WHERE project = 1 AND from_note = ?1 AND to_slug = '99-missing/context'",
            [budget_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dangling_target, None);

    // ICM canonical hubs in retrieval::is_canonical_hub.
    for hub in [
        "CONTEXT.md",
        "context.md",
        "./CONTEXT.md",
        "00-exec/CONTEXT.md",
        "02-finance/context.md",
        "00-exec/charter.md",
        "06-sops/invoicing.md",
        "wiki/projects/alpha.md",
    ] {
        assert!(
            retrieval::is_canonical_hub(Some(hub)),
            "expected canonical hub: {hub}"
        );
    }
    for non_hub in [
        "02-finance/invoicing.md",
        "02-finance/my-context.md",
        "01-people/roles.md",
    ] {
        assert!(
            !retrieval::is_canonical_hub(Some(non_hub)),
            "did not expect canonical hub: {non_hub}"
        );
    }
    assert!(!retrieval::is_canonical_hub(None));
}

struct MockEmbedder {
    model: &'static str,
    outcome: MockEmbedOutcome,
}

enum MockEmbedOutcome {
    Timeout,
    Unavailable,
    Vector(Vec<f32>),
}

impl embedder::Embedder for MockEmbedder {
    fn model(&self) -> &str {
        self.model
    }
    fn embed_batch<'a>(
        &'a self,
        texts: &'a [String],
        _is_query: bool,
    ) -> embedder::EmbedFuture<'a> {
        let count = texts.len();
        Box::pin(async move {
            match &self.outcome {
                MockEmbedOutcome::Timeout => Err(embedder::EmbedError::Timeout),
                MockEmbedOutcome::Unavailable => {
                    Err(embedder::EmbedError::Unavailable("connection refused".into()))
                }
                MockEmbedOutcome::Vector(v) => Ok((0..count).map(|_| v.clone()).collect()),
            }
        })
    }
}

#[tokio::test]
async fn note_events_records_degraded_flags_and_vector_ms_and_mcp_guides_context_pack_first() {
    let p = Notes::new();
    let prop1 = p.draft_body(
        "tel-1",
        "Stripe Billing Policy",
        "## Overview\nHandling monthly invoicing and Stripe payouts.",
        None,
    );
    p.approve_at(1, prop1, 100).unwrap();
    let prop2 = p.draft_body(
        "tel-2",
        "Apilo Sync Guide",
        "## Overview\nInventory sync schedule.",
        None,
    );
    p.approve_at(1, prop2, 110).unwrap();

    // Seed vector for only 1 of 2 notes to trigger `vectors_backfilling` on healthy vector queries.
    {
        let db = p.history.db().unwrap();
        seed_chunk_vectors(&db, 1, prop1, "mock-bge", |_| vec![1.0, 0.0, 0.0, 0.0]);
    }

    let timeout_emb = MockEmbedder {
        model: "mock-bge",
        outcome: MockEmbedOutcome::Timeout,
    };
    bot_command_async_with_embedder(
        &p.history,
        &p.key,
        Command::parse("note_search", &json!({"project": 1, "query": "Stripe payouts", "limit": 5}))
            .unwrap(),
        Some(&timeout_emb),
    )
    .await
    .unwrap();

    let unavail_emb = MockEmbedder {
        model: "mock-bge",
        outcome: MockEmbedOutcome::Unavailable,
    };
    bot_command_async_with_embedder(
        &p.history,
        &p.key,
        Command::parse(
            "note_context_pack",
            &json!({"project": 1, "query": "monthly invoicing", "max_chars": 2000, "limit": 4}),
        )
        .unwrap(),
        Some(&unavail_emb),
    )
    .await
    .unwrap();

    let ok_emb = MockEmbedder {
        model: "mock-bge",
        outcome: MockEmbedOutcome::Vector(vec![1.0, 0.0, 0.0, 0.0]),
    };
    bot_command_async_with_embedder(
        &p.history,
        &p.key,
        Command::parse("note_search", &json!({"project": 1, "query": "payouts vector", "limit": 5}))
            .unwrap(),
        Some(&ok_emb),
    )
    .await
    .unwrap();

    let db = p.history.db().unwrap();
    let rows: Vec<(String, Option<String>, Option<String>, Option<i64>)> = {
        let mut stmt = db
            .prepare(
                "SELECT event_type, query_text, degraded, vector_ms
                 FROM note_events
                 WHERE project = 1 AND event_type IN ('search', 'context_pack')
                 ORDER BY id ASC",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(rows.len(), 3, "rows: {rows:?}");
    assert_eq!(rows[0].0, "search");
    assert_eq!(rows[0].2.as_deref(), Some("[\"embed_timeout\"]"));
    assert!(rows[0].3.is_some(), "expected vector_ms on timed-out embed search");

    assert_eq!(rows[1].0, "context_pack");
    assert_eq!(rows[1].2.as_deref(), Some("[\"embed_unavailable\"]"));
    assert!(rows[1].3.is_some(), "expected vector_ms on unavailable embed context_pack");

    assert_eq!(rows[2].0, "search");
    assert_eq!(rows[2].2.as_deref(), Some("[\"vectors_backfilling\"]"));
    assert!(rows[2].3.is_some(), "expected vector_ms on vector search");

    // Verify stats endpoint surfaces degraded flags + vector_ms cleanly.
    let stats_json = stats::project_stats(&db, 1, 7, history::now() + 1000).unwrap();
    let recent = stats_json["recent_events"].as_array().unwrap();
    let latest_search = recent
        .iter()
        .find(|ev| ev["query_text"] == "Stripe payouts")
        .expect("Stripe payouts event in stats");
    assert_eq!(latest_search["degraded"], json!(["embed_timeout"]));
    assert!(latest_search["vector_ms"].is_i64());

    // Item 8: MCP tool descriptions guide `note_context_pack` first.
    let defs = definitions();
    for tool_name in ["note_context_pack", "note_search", "note_get", "note_list"] {
        let desc = defs
            .iter()
            .find(|d| d["name"] == tool_name)
            .and_then(|d| d["description"].as_str())
            .unwrap_or("");
        assert!(
            desc.contains("note_context_pack") || desc.contains("PREFERRED FIRST CALL"),
            "tool {tool_name} description should guide note_context_pack first: {desc}"
        );
    }
}

#[test]
fn phase2_item5_polish_fts_frontmatter_and_archive_sync_end_to_end() {
    let p = Notes::new();
    let body = "---\n\
domain: księgowość\n\
type: procedura\n\
truth_layer: canonical\n\
access_tier: internal\n\
owner: [\"Małgorzata\"]\n\
tags: [faktury, wypłaty]\n\
aliases: [\"rozliczenie płac\"]\n\
---\n\
## Obsługa zaległości\n\
Sprawdzenie umowy oraz terminu wypłaty w Łodzi.\n";
    let provenance = json!({
        "system": "vault",
        "record_id": "06-sops/placowka-lodz.md"
    });
    let proposal = p
        .call(
            "note_propose",
            json!({
                "project": 1,
                "key": "item5-pl",
                "title": "Wypłata i faktura",
                "body": body,
                "source": "vault",
                "provenance": provenance,
            }),
        )
        .unwrap()["proposal"]
        .as_i64()
        .unwrap();
    p.approve(1, proposal).unwrap();

    // Polish ł->l, inflections, frontmatter metadata, and source_id all match via bot note_search.
    for query in [
        "lodz",
        "Łodzi",
        "faktur",
        "zaleglosc",
        "umowa",
        "malgorzata",
        "rozliczenie plac",
        "06-sops/placowka-lodz.md",
    ] {
        let res = p
            .call("note_search", json!({"project": 1, "query": query}))
            .unwrap();
        let hits = res["hits"].as_array().unwrap();
        assert!(
            !hits.is_empty() && hits[0]["note"] == proposal,
            "note_search '{query}' expected note {proposal}, got: {res}"
        );
    }

    // Raw YAML key noise stripped by sync_fts_row on approve.
    let key_noise = p
        .call("note_search", json!({"project": 1, "query": "access_tier"}))
        .unwrap();
    assert!(key_noise["hits"].as_array().unwrap().is_empty());

    // Archive removes from FTS; unarchive re-syncs clean frontmatter FTS row.
    {
        let db = p.history.db().unwrap();
        archive_note(&db, 1, proposal, true, 5000).unwrap();
        assert!(
            retrieval::search(&db, 1, "malgorzata", retrieval::SearchOptions::default())
                .unwrap()
                .hits
                .is_empty()
        );
        archive_note(&db, 1, proposal, false, 6000).unwrap();
        let unarchived =
            retrieval::search(&db, 1, "malgorzata", retrieval::SearchOptions::default()).unwrap();
        assert_eq!(unarchived.hits.len(), 1);
        assert_eq!(unarchived.hits[0].note, proposal);
        assert!(
            retrieval::search(&db, 1, "truth_layer", retrieval::SearchOptions::default())
                .unwrap()
                .hits
                .is_empty()
        );
    }
}

#[tokio::test]
async fn phase2_item6_cross_project_search_enforces_ops_exec_isolation_for_bots_and_helpers() {
    let p = Notes::new();
    // Create 4 realistic Company Brain projects:
    // 101: dmt-brain-ops (granted)
    // 102: reactor-brain-ops (granted)
    // 103: dmt-brain-exec (UNGRANTED — strictly isolated)
    // 104: reactor-brain-exec (in bot.projects ONLY, NOT in launch agent_projects — must still be denied!)
    {
        let db = p.history.db().unwrap();
        db.execute_batch(
            "INSERT INTO projects(id,name,machine,folder,created_ms) VALUES
                (101,'dmt-brain-ops','local','/dmt-ops',0),
                (102,'reactor-brain-ops','local','/reactor-ops',0),
                (103,'dmt-brain-exec','local','/dmt-exec',0),
                (104,'reactor-brain-exec','local','/reactor-exec',0);
             UPDATE bots SET projects='[1,101,102,104]' WHERE id='writer-id';",
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_projects(launch_key,project) VALUES(?1,101),(?1,102)",
            [&p.key],
        )
        .unwrap();

        let seed_one = |proj: i64, key: &str, title: &str, body: &str, path: &str, ts: i64| {
            bulk_import(
                &db,
                proj,
                &[BulkImportItem {
                    key: key.into(),
                    title: title.into(),
                    body: body.into(),
                    source: path.into(),
                    provenance: Some(test_prov(path)),
                }],
                ts,
            )
            .unwrap()
            .unwrap();
        };

        seed_one(
            101,
            "dmt-ops-inv",
            "DMT Invoicing Workflow",
            "---\ndomain: 02-finance\ntype: sop\nstatus: active\nowner: leon\naccess_tier: internal-ops\nupdated: \"2026-12-18\"\ntags: [\"billing\", \"ksef\"]\n---\n## Settlement\nQuarterly settlement reconciliation for DMT ops.",
            "06-sops/invoicing.md",
            1000,
        );
        seed_one(
            102,
            "reactor-ops-inv",
            "Reactor Settlement Guide",
            "---\ndomain: 03-finance-collections\ntype: sop\nstatus: active\nowner: oskar\naccess_tier: internal-ops\nupdated: \"2026-12-17\"\ntags: [\"billing\", \"stripe\"]\n---\n## Settlement\nQuarterly settlement reconciliation for Reactor fleet ops.",
            "06-sops/settlement.md",
            1100,
        );
        seed_one(
            103,
            "dmt-exec-secret",
            "DMT Exec Settlement Compensation",
            "---\ndomain: 00-exec\ntype: policy\nstatus: active\nowner: konrad\naccess_tier: konrad-only\nupdated: \"2026-12-18\"\ntags: [\"billing\", \"exec\"]\n---\n## Settlement\nQuarterly settlement reconciliation confidential executive bonus pool.",
            "00-exec/settlement-comp.md",
            1200,
        );
        seed_one(
            104,
            "reactor-exec-secret",
            "Reactor Exec Settlement Bonus",
            "---\ndomain: 00-exec\ntype: policy\nstatus: active\nowner: konrad\naccess_tier: konrad-only\nupdated: \"2026-12-18\"\ntags: [\"billing\", \"exec\"]\n---\n## Settlement\nQuarterly settlement reconciliation confidential founder payout.",
            "00-exec/founder-payout.md",
            1300,
        );
    }

    let helper_key = "helper-cross-project-1";
    attach_helper(&p.history, &p.key, helper_key);

    // Verify for BOTH parent bot AND Who::Helper:
    for (label, caller_key) in [("parent_bot", p.key.as_str()), ("helper", helper_key)] {
        // 1. project: "all" searches ONLY granted projects (1, 101, 102) and NEVER leaks 103 or 104!
        let search_all: Value = serde_json::from_str(
            &bot_command_async_with_embedder(
                &p.history,
                caller_key,
                Command::parse(
                    "note_search",
                    &json!({"project": "all", "query": "Quarterly settlement reconciliation"}),
                )
                .unwrap(),
                None,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let hits = search_all["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2, "{label}: expected 2 granted ops hits, got {search_all}");
        let hit_projects: HashSet<i64> = hits
            .iter()
            .map(|h| h["project_id"].as_i64().unwrap())
            .collect();
        assert_eq!(hit_projects, HashSet::from([101, 102]), "{label}: leaked ungranted exec project!");
        assert!(!hit_projects.contains(&103) && !hit_projects.contains(&104));
        for hit in hits {
            let pid = hit["project_id"].as_i64().unwrap();
            let pname = hit["project_name"].as_str().unwrap();
            assert_eq!(hit["project"].as_i64().unwrap(), pid);
            assert!(
                (pid == 101 && pname == "dmt-brain-ops")
                    || (pid == 102 && pname == "reactor-brain-ops"),
                "{label}: unexpected project_id/project_name: {pid}/{pname}"
            );
        }

        // note_context_pack with project: "all" carries project_id + project_name and excludes exec.
        let pack_all: Value = serde_json::from_str(
            &bot_command_async_with_embedder(
                &p.history,
                caller_key,
                Command::parse(
                    "note_context_pack",
                    &json!({"project": "all", "query": "Quarterly settlement reconciliation", "max_chars": 4000}),
                )
                .unwrap(),
                None,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let pack_items = pack_all["items"].as_array().unwrap();
        assert_eq!(pack_items.len(), 2, "{label}: pack_all={pack_all}");
        let pack_projects: HashSet<i64> = pack_items
            .iter()
            .map(|i| i["project_id"].as_i64().unwrap())
            .collect();
        assert_eq!(pack_projects, HashSet::from([101, 102]));
        assert!(pack_items.iter().all(|i| i["project_name"].is_string()));

        // note_list with project: "all" lists ONLY granted projects and carries project_id + project_name.
        let list_all: Value = serde_json::from_str(
            &bot_command_async_with_embedder(
                &p.history,
                caller_key,
                Command::parse("note_list", &json!({"project": "all"})).unwrap(),
                None,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(list_all["total"], 2, "{label}: list_all={list_all}");
        let list_items = list_all["items"].as_array().unwrap();
        assert_eq!(list_items[0]["project_id"], 102);
        assert_eq!(list_items[0]["project_name"], "reactor-brain-ops");
        assert_eq!(list_items[1]["project_id"], 101);
        assert_eq!(list_items[1]["project_name"], "dmt-brain-ops");

        // 2. Explicit projects: [101, 102] succeeds across granted projects on search, pack, and list.
        let explicit_ok: Value = serde_json::from_str(
            &bot_command_async_with_embedder(
                &p.history,
                caller_key,
                Command::parse(
                    "note_search",
                    &json!({"projects": [101, 102], "query": "Quarterly settlement reconciliation"}),
                )
                .unwrap(),
                None,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(explicit_ok["hits"].as_array().unwrap().len(), 2);

        let explicit_pack: Value = serde_json::from_str(
            &bot_command_async_with_embedder(
                &p.history,
                caller_key,
                Command::parse(
                    "note_context_pack",
                    &json!({"projects": [101, 102], "query": "Quarterly settlement reconciliation", "max_chars": 4000}),
                )
                .unwrap(),
                None,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(explicit_pack["items"].as_array().unwrap().len(), 2);

        let explicit_list: Value = serde_json::from_str(
            &bot_command_async_with_embedder(
                &p.history,
                caller_key,
                Command::parse("note_list", &json!({"projects": [101, 102]})).unwrap(),
                None,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(explicit_list["total"], 2);

        // 3. Explicit projects: [granted, ungranted] MUST FAIL CLOSED on search, context_pack, and list!
        for forbidden in [103, 104, 999] {
            for (tool, args) in [
                (
                    "note_search",
                    json!({"projects": [101, forbidden], "query": "settlement"}),
                ),
                (
                    "note_context_pack",
                    json!({"projects": [101, forbidden], "query": "settlement"}),
                ),
                ("note_list", json!({"projects": [101, forbidden]})),
            ] {
                let err = bot_command_async_with_embedder(
                    &p.history,
                    caller_key,
                    Command::parse(tool, &args).unwrap(),
                    None,
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err, MISSING,
                    "{label}: {tool} with ungranted project {forbidden} must fail closed"
                );
            }
        }
    }
}

#[tokio::test]
async fn phase2_item6_metadata_filters_and_mcp_schemas_work_across_search_pack_and_list() {
    let p = Notes::new();
    {
        let db = p.history.db().unwrap();
        bulk_import(
            &db,
            1,
            &[
                BulkImportItem {
                    key: "f-active-policy".into(),
                    title: "Invoice Policy Active".into(),
                    body: "---\ndomain: 02-finance\ntype: policy\nstatus: active\nowner: [\"leon\", \"magda\"]\naccess_tier: internal-ops\nupdated: \"2026-12-18\"\ntags: [\"vat\", \"ksef\", \"billing\"]\n---\n## Rules\nInvoice workflow rules referencing [[Invoice Draft Archived]] and standard VAT handling.".into(),
                    source: "02-finance/invoice-policy.md".into(),
                    provenance: Some(test_prov("02-finance/invoice-policy.md")),
                },
                BulkImportItem {
                    key: "f-draft-sop".into(),
                    title: "Invoice Draft Archived".into(),
                    body: "---\ndomain: 02-finance\ntype: sop\nstatus: draft\nowner: igor\naccess_tier: konrad-only\nupdated: \"2026-10-01\"\ntags: [\"vat\"]\n---\n## Draft\nInvoice workflow draft restricted note.".into(),
                    source: "02-finance/invoice-draft.md".into(),
                    provenance: Some(test_prov("02-finance/invoice-draft.md")),
                },
                BulkImportItem {
                    key: "f-ops-sop".into(),
                    title: "Invoice Ops Checklist".into(),
                    body: "---\ndomain: 06-sops\ntype: sop\nstatus: active\nowner: oskar\naccess_tier: internal-ops\nupdated: \"2026-12-10\"\ntags: [\"billing\", \"ops\"]\n---\n## Steps\nInvoice workflow checklist for daily ops.".into(),
                    source: "06-sops/invoice-ops.md".into(),
                    provenance: Some(test_prov("06-sops/invoice-ops.md")),
                },
            ],
            1000,
        )
        .unwrap()
        .unwrap();
        links::rebuild_project_links(&db, 1).unwrap();
    }

    // Backward-compatible single integer project returns all 3 matching notes unfiltered.
    let all_hits = p
        .call("note_search", json!({"project": 1, "query": "Invoice workflow"}))
        .unwrap();
    assert_eq!(all_hits["hits"].as_array().unwrap().len(), 3);
    assert_eq!(all_hits["hits"][0]["project"], 1);
    assert_eq!(all_hits["hits"][0]["project_id"], 1);
    assert_eq!(all_hits["hits"][0]["project_name"], "One");

    // Test every single metadata filter across note_search, note_context_pack, and note_list!
    let cases: Vec<(&str, Value, Vec<&str>)> = vec![
        ("domain", json!({"domain": "06-sops"}), vec!["Invoice Ops Checklist"]),
        ("type", json!({"type": "policy"}), vec!["Invoice Policy Active"]),
        ("status", json!({"status": "draft"}), vec!["Invoice Draft Archived"]),
        ("owner_list_member", json!({"owner": "MAGDA"}), vec!["Invoice Policy Active"]),
        ("tags_single", json!({"tags": "ksef"}), vec!["Invoice Policy Active"]),
        (
            "tags_array_all_required",
            json!({"tags": ["vat", "billing"]}),
            vec!["Invoice Policy Active"],
        ),
        (
            "updated_after",
            json!({"updated_after": "2026-12-01"}),
            vec!["Invoice Policy Active", "Invoice Ops Checklist"],
        ),
        (
            "access_tier_internal_ops_excludes_konrad_only_even_with_wikilink",
            json!({"access_tier": "internal-ops"}),
            vec!["Invoice Policy Active", "Invoice Ops Checklist"],
        ),
        (
            "combined_filters",
            json!({
                "domain": "02-finance",
                "type": "policy",
                "status": "active",
                "owner": "leon",
                "tags": ["VAT", "KSEF"],
                "updated_after": "2026-12-15",
                "access_tier": "internal-ops"
            }),
            vec!["Invoice Policy Active"],
        ),
    ];

    for (case_name, filter_obj, expected_titles) in cases {
        let expected_set: HashSet<&str> = expected_titles.into_iter().collect();

        // 1. note_search (with expand_links=true to ensure wikilinks never bypass filters!)
        let mut s_args = filter_obj.as_object().unwrap().clone();
        s_args.insert("project".into(), json!(1));
        s_args.insert("query".into(), json!("Invoice workflow"));
        s_args.insert("limit".into(), json!(10));
        s_args.insert("expand_links".into(), json!(true));
        let s_res = p.call("note_search", Value::Object(s_args)).unwrap();
        let s_titles: HashSet<&str> = s_res["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["title"].as_str().unwrap())
            .collect();
        assert_eq!(s_titles, expected_set, "note_search filter `{case_name}` failed: {s_res}");

        // 2. note_context_pack
        let mut p_args = filter_obj.as_object().unwrap().clone();
        p_args.insert("project".into(), json!(1));
        p_args.insert("query".into(), json!("Invoice workflow"));
        p_args.insert("max_chars".into(), json!(4000));
        let p_res = p.call("note_context_pack", Value::Object(p_args)).unwrap();
        let p_titles: HashSet<&str> = p_res["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["title"].as_str().unwrap())
            .collect();
        assert_eq!(p_titles, expected_set, "note_context_pack filter `{case_name}` failed: {p_res}");

        // 3. note_list
        let mut l_args = filter_obj.as_object().unwrap().clone();
        l_args.insert("project".into(), json!(1));
        let l_res = p.call("note_list", Value::Object(l_args)).unwrap();
        let l_titles: HashSet<&str> = l_res["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["title"].as_str().unwrap())
            .collect();
        assert_eq!(l_titles, expected_set, "note_list filter `{case_name}` failed: {l_res}");
        assert_eq!(l_res["total"].as_u64().unwrap() as usize, expected_set.len());
    }

    // Verify MCP tool schemas expose project (int | "all"), projects ([int]), and all 7 filters.
    let defs = definitions();
    for tool_name in ["note_search", "note_list", "note_context_pack"] {
        let def = defs.iter().find(|d| d["name"] == tool_name).unwrap();
        let props = &def["inputSchema"]["properties"];
        assert!(props["project"]["anyOf"].is_array(), "{tool_name} project anyOf");
        assert_eq!(props["projects"]["type"], "array", "{tool_name} projects array");
        for filter_key in [
            "domain",
            "type",
            "status",
            "owner",
            "tags",
            "updated_after",
            "access_tier",
        ] {
            assert!(
                !props[filter_key].is_null(),
                "{tool_name} missing schema property `{filter_key}`"
            );
        }
        let req = def["inputSchema"]["required"].as_array().unwrap();
        assert!(
            !req.iter().any(|r| r == "project"),
            "{tool_name} must not require `project` when `projects` is allowed"
        );
    }

    // Reject ambiguous or malformed selectors cleanly.
    assert!(Command::parse("note_search", &json!({"project": 1, "projects": [1], "query": "x"})).is_err());
    assert!(Command::parse("note_search", &json!({"query": "x"})).is_err());
    assert!(Command::parse("note_search", &json!({"project": "other", "query": "x"})).is_err());
    assert!(Command::parse("note_search", &json!({"projects": [], "query": "x"})).is_err());
    assert!(Command::parse("note_search", &json!({"project": 1, "query": "x", "updated_after": "nope"})).is_err());
}

fn write_md(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[test]
fn git_sync_first_pass_filters_ignored_dirs_index_exclude_prefix_and_symlinks() {
    let p = Notes::new();
    let repo = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_md(outside.path(), "escape.md", "# Outside\nMust never be synced.");

    // Ignored directories & files
    write_md(repo.path(), ".git/HEAD.md", "# Git internal");
    write_md(repo.path(), ".hidden/secret.md", "# Hidden dir");
    write_md(repo.path(), ".dotfile.md", "# Hidden file");
    write_md(repo.path(), "_tools/index.md", "# Tool doc");
    write_md(repo.path(), "_templates/domain-note.md", "# Template doc");
    write_md(repo.path(), "_meta/schema.md", "# Meta schema");
    write_md(repo.path(), "01-people/_index.md", "# Auto-generated index");
    write_md(repo.path(), "01-people/notes.txt", "Not markdown");
    write_md(repo.path(), "snapshots/2026-12/old.md", "# Excluded snapshot");

    // Symlink escaping root must be skipped
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outside.path().join("escape.md"),
        repo.path().join("01-people/escape-link.md"),
    )
    .unwrap();

    // Valid notes (frontmatter title, H1 fallback, and relative markdown link)
    write_md(
        repo.path(),
        "01-people/team.md",
        "---\ntitle: \"Zespół operacyjny\"\ndomain: \"01-people\"\naccess_tier: \"internal-ops\"\ntags: [\"team\"]\n---\nSee [SOP](../06-sops/dispatch.md).\n",
    );
    write_md(
        repo.path(),
        "06-sops/dispatch.md",
        "# Dispatch Procedure\nStep 1: confirm vehicle readiness.\n",
    );

    let opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: None,
        exclude_prefixes: vec!["snapshots/".into()],
        include_index: false,
        dry_run: false,
    };

    let outcome = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &opts, 1_000).unwrap();
        tx.commit().unwrap();
        out
    };

    assert!(outcome.mutated);
    assert_eq!(outcome.report.inserted, 2);
    assert_eq!(outcome.report.updated, 0);
    assert_eq!(outcome.report.unchanged, 0);
    assert_eq!(outcome.report.archived, 0);
    assert_eq!(outcome.report.skipped_tier, 0);
    assert_eq!(outcome.report.rejected_secret, 0);
    assert_eq!(
        outcome.report.inserted_paths,
        vec!["01-people/team.md", "06-sops/dispatch.md"]
    );
    assert_eq!(outcome.changed_proposals.len(), 2);

    // Verify Provenance deserializes cleanly via note_get and FTS + links are indexed.
    {
        let db = p.history.db().unwrap();
        let team_note_id: i64 = db
            .query_row(
                "SELECT note FROM current_project_notes WHERE project = 1 AND json_extract(provenance, '$.record_id') = '01-people/team.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let got = get(&db, 1, team_note_id, None, false).unwrap().unwrap();
        assert_eq!(got["title"], "Zespół operacyjny");
        assert_eq!(got["source"], "git-sync");
        assert_eq!(got["provenance"]["system"], "git_sync");
        assert_eq!(got["provenance"]["record_id"], "01-people/team.md");
        assert_eq!(got["provenance"]["revision"].as_str().unwrap().len(), 64);

        let link_count: i64 = db
            .query_row(
                "SELECT count(*) FROM note_links WHERE project = 1 AND from_note = ?1 AND to_note IS NOT NULL",
                [team_note_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(link_count, 1, "relative markdown link should resolve during sync");
    }

    // Opting in with --include-index picks up _index.md while keeping the first two unchanged.
    let opts_with_index = sync::SyncOptions {
        include_index: true,
        ..opts
    };
    let out2 = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &opts_with_index, 2_000).unwrap();
        tx.commit().unwrap();
        out
    };
    assert_eq!(out2.report.inserted, 1);
    assert_eq!(out2.report.unchanged, 2);
    assert_eq!(out2.report.inserted_paths, vec!["01-people/_index.md"]);
}

#[test]
fn git_sync_second_identical_pass_is_strictly_idempotent() {
    let p = Notes::new();
    let repo = tempfile::tempdir().unwrap();
    write_md(
        repo.path(),
        "01-people/roster.md",
        "---\ntitle: \"Roster\"\naccess_tier: \"internal-ops\"\n---\nTeam roster details.\n",
    );
    write_md(
        repo.path(),
        "06-sops/closing.md",
        "---\ntitle: \"Closing SOP\"\naccess_tier: \"internal-ops\"\n---\nEnd of day checklist.\n",
    );

    let opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: Some("internal-ops".into()),
        exclude_prefixes: vec![],
        include_index: false,
        dry_run: false,
    };

    let first = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &opts, 1_000).unwrap();
        tx.commit().unwrap();
        out
    };
    assert_eq!(first.report.inserted, 2);
    assert_eq!(first.changed_proposals.len(), 2);

    let second = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &opts, 2_000).unwrap();
        tx.commit().unwrap();
        out
    };
    assert!(!second.mutated);
    assert_eq!(second.report.inserted, 0);
    assert_eq!(second.report.updated, 0);
    assert_eq!(second.report.unchanged, 2);
    assert_eq!(second.report.archived, 0);
    assert!(second.changed_proposals.is_empty());

    let db = p.history.db().unwrap();
    let max_rev: i64 = db
        .query_row("SELECT max(revision) FROM note_revisions WHERE project = 1", [], |r| r.get(0))
        .unwrap();
    let total_revs: i64 = db
        .query_row("SELECT count(*) FROM note_revisions WHERE project = 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(max_rev, 1);
    assert_eq!(total_revs, 2);
}

#[test]
fn git_sync_updates_archives_restores_and_preserves_manual_notes() {
    let p = Notes::new();
    // Create a manual (non-sync) note in project 1; sync must NEVER archive or alter it.
    let manual_prop = p.draft_body("manual-1", "Manual Ops Note", "Handwritten note body.", None);
    p.approve(1, manual_prop).unwrap();

    let repo = tempfile::tempdir().unwrap();
    write_md(
        repo.path(),
        "06-sops/alpha.md",
        "---\ntitle: \"Alpha SOP\"\naccess_tier: \"internal-ops\"\n---\nVersion 1.\n",
    );
    write_md(
        repo.path(),
        "06-sops/beta.md",
        "---\ntitle: \"Beta SOP\"\naccess_tier: \"internal-ops\"\n---\nBeta body.\n",
    );

    let opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: Some("internal-ops".into()),
        exclude_prefixes: vec![],
        include_index: false,
        dry_run: false,
    };

    let run = |ts: i64| {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &opts, ts).unwrap();
        tx.commit().unwrap();
        out
    };

    let r1 = run(1_000);
    assert_eq!(r1.report.inserted, 2);

    // Edit alpha.md and delete beta.md
    write_md(
        repo.path(),
        "06-sops/alpha.md",
        "---\ntitle: \"Alpha SOP\"\naccess_tier: \"internal-ops\"\n---\nVersion 2 updated.\n",
    );
    std::fs::remove_file(repo.path().join("06-sops/beta.md")).unwrap();

    let r2 = run(2_000);
    assert!(r2.mutated);
    assert_eq!(r2.report.inserted, 0);
    assert_eq!(r2.report.updated, 1);
    assert_eq!(r2.report.updated_paths, vec!["06-sops/alpha.md"]);
    assert_eq!(r2.report.archived, 1);
    assert_eq!(r2.report.archived_paths, vec!["06-sops/beta.md"]);
    assert_eq!(r2.changed_proposals.len(), 1);

    {
        let db = p.history.db().unwrap();
        let alpha_rev: i64 = db
            .query_row(
                "SELECT revision FROM current_project_notes WHERE project = 1 AND json_extract(provenance, '$.record_id') = '06-sops/alpha.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alpha_rev, 2);

        let beta_active: i64 = db
            .query_row(
                "SELECT count(*) FROM current_project_notes WHERE project = 1 AND json_extract(provenance, '$.record_id') = '06-sops/beta.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(beta_active, 0);

        let manual_active: i64 = db
            .query_row(
                "SELECT count(*) FROM current_project_notes WHERE project = 1 AND note = ?1",
                [manual_prop],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(manual_active, 1, "manual non-sync note must remain active and untouched");
    }

    // Bring beta.md back on disk -> should create Revision 2 and restore it to current_project_notes!
    write_md(
        repo.path(),
        "06-sops/beta.md",
        "---\ntitle: \"Beta SOP\"\naccess_tier: \"internal-ops\"\n---\nBeta body restored.\n",
    );
    let r3 = run(3_000);
    assert_eq!(r3.report.inserted, 0);
    assert_eq!(r3.report.updated, 1);
    assert_eq!(r3.report.unchanged, 1);
    assert_eq!(r3.report.archived, 0);
    assert_eq!(r3.report.updated_paths, vec!["06-sops/beta.md"]);

    let db = p.history.db().unwrap();
    let beta_rev: i64 = db
        .query_row(
            "SELECT revision FROM current_project_notes WHERE project = 1 AND json_extract(provenance, '$.record_id') = '06-sops/beta.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(beta_rev, 2);
}

#[test]
fn git_sync_enforces_strict_access_tier_isolation_and_fail_closed_untiered() {
    let p = Notes::new();
    let repo = tempfile::tempdir().unwrap();

    write_md(
        repo.path(),
        "00-exec/CONTEXT.md",
        "# Exec Hub\nUntiered exec hub must fail closed for internal-ops!\n",
    );
    write_md(
        repo.path(),
        "00-exec/compensation.md",
        "---\ntitle: \"Compensation\"\naccess_tier: \"konrad-only\"\n---\nConfidential payroll.\n",
    );
    write_md(
        repo.path(),
        "01-people/CONTEXT.md",
        "---\ntitle: \"People Hub\"\naccess_tier: \"internal-ops\"\n---\nTeam operational hub.\n",
    );
    write_md(
        repo.path(),
        "06-sops/shipping.md",
        "---\ntitle: \"Shipping SOP\"\naccess_tier: \"internal-ops\"\n---\nOperational shipping steps.\n",
    );
    write_md(
        repo.path(),
        "04-commerce/untiered.md",
        "---\ntitle: \"Untiered Doc\"\ndomain: \"04-commerce\"\n---\nMissing access_tier must fail closed.\n",
    );

    let ops_opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: Some("internal-ops".into()),
        exclude_prefixes: vec![],
        include_index: false,
        dry_run: false,
    };
    let exec_opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: Some("konrad-only".into()),
        exclude_prefixes: vec![],
        include_index: false,
        dry_run: false,
    };

    // Sync internal-ops into project 1, konrad-only into project 2
    let (ops_out, exec_out) = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let o = sync::sync_directory(&tx, 1, &ops_opts, 1_000).unwrap();
        let e = sync::sync_directory(&tx, 2, &exec_opts, 1_000).unwrap();
        tx.commit().unwrap();
        (o, e)
    };

    assert_eq!(ops_out.report.inserted, 2);
    assert_eq!(
        ops_out.report.inserted_paths,
        vec!["01-people/CONTEXT.md", "06-sops/shipping.md"]
    );
    assert_eq!(ops_out.report.skipped_tier, 3);
    assert_eq!(
        ops_out.report.skipped_tier_paths,
        vec![
            "00-exec/CONTEXT.md",
            "00-exec/compensation.md",
            "04-commerce/untiered.md"
        ]
    );

    assert_eq!(exec_out.report.inserted, 1);
    assert_eq!(exec_out.report.inserted_paths, vec!["00-exec/compensation.md"]);
    assert_eq!(exec_out.report.skipped_tier, 4);

    // Reclassify 06-sops/shipping.md from internal-ops -> konrad-only:
    // Next internal-ops sync MUST archive it from project 1, and exec sync inserts it into project 2.
    write_md(
        repo.path(),
        "06-sops/shipping.md",
        "---\ntitle: \"Shipping SOP\"\naccess_tier: \"konrad-only\"\n---\nNow restricted.\n",
    );
    let (ops_out2, exec_out2) = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let o = sync::sync_directory(&tx, 1, &ops_opts, 2_000).unwrap();
        let e = sync::sync_directory(&tx, 2, &exec_opts, 2_000).unwrap();
        tx.commit().unwrap();
        (o, e)
    };

    assert_eq!(ops_out2.report.archived, 1);
    assert_eq!(ops_out2.report.archived_paths, vec!["06-sops/shipping.md"]);
    assert_eq!(ops_out2.report.unchanged, 1);
    assert_eq!(exec_out2.report.inserted, 1);
    assert_eq!(exec_out2.report.inserted_paths, vec!["06-sops/shipping.md"]);
}

#[test]
fn git_sync_rejects_secrets_without_writing_or_archiving_clean_head() {
    let p = Notes::new();
    let repo = tempfile::tempdir().unwrap();
    // Split literal so the release privacy gate does not flag this synthetic test fixture.
    let fake_secret = concat!("ghp_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789");

    write_md(
        repo.path(),
        "06-sops/clean.md",
        "---\ntitle: \"Clean SOP\"\naccess_tier: \"internal-ops\"\n---\nSafe instructions.\n",
    );
    write_md(
        repo.path(),
        "06-sops/leaked.md",
        &format!("---\ntitle: \"Leaked\"\naccess_tier: \"internal-ops\"\n---\nToken: {fake_secret}\n"),
    );

    let opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: Some("internal-ops".into()),
        exclude_prefixes: vec![],
        include_index: false,
        dry_run: false,
    };

    let out1 = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &opts, 1_000).unwrap();
        tx.commit().unwrap();
        out
    };

    assert_eq!(out1.report.inserted, 1);
    assert_eq!(out1.report.inserted_paths, vec!["06-sops/clean.md"]);
    assert_eq!(out1.report.rejected_secret, 1);
    assert_eq!(out1.report.rejected_secrets.len(), 1);
    assert_eq!(out1.report.rejected_secrets[0].path, "06-sops/leaked.md");
    assert!(
        !out1.report.rejected_secrets[0].reason.contains(fake_secret),
        "secret rejection message must never echo the secret value"
    );

    {
        let db = p.history.db().unwrap();
        let leaked_rows: i64 = db
            .query_row(
                "SELECT count(*) FROM note_proposals WHERE project = 1 AND json_extract(provenance, '$.record_id') = '06-sops/leaked.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked_rows, 0, "rejected secret file must never be written to SQLite");
    }

    // Accidentally add a secret to clean.md: sync rejects the dirty edit and keeps Revision 1 active.
    write_md(
        repo.path(),
        "06-sops/clean.md",
        &format!("---\ntitle: \"Clean SOP\"\naccess_tier: \"internal-ops\"\n---\napi_key = {fake_secret}\n"),
    );
    let out2 = {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &opts, 2_000).unwrap();
        tx.commit().unwrap();
        out
    };
    assert!(!out2.mutated);
    assert_eq!(out2.report.rejected_secret, 2);
    assert_eq!(out2.report.archived, 0);

    let db = p.history.db().unwrap();
    let (rev, body): (i64, String) = db
        .query_row(
            "SELECT revision, body FROM current_project_notes WHERE project = 1 AND json_extract(provenance, '$.record_id') = '06-sops/clean.md'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rev, 1);
    assert!(!body.contains(fake_secret));
}

#[test]
fn git_sync_dry_run_reports_exact_counts_with_zero_db_mutations_and_cli_parses_flags() {
    let p = Notes::new();
    let repo = tempfile::tempdir().unwrap();
    write_md(
        repo.path(),
        "01-people/a.md",
        "---\ntitle: \"A\"\naccess_tier: \"internal-ops\"\n---\nBody A.\n",
    );
    write_md(
        repo.path(),
        "01-people/b.md",
        "---\ntitle: \"B\"\naccess_tier: \"internal-ops\"\n---\nBody B.\n",
    );

    // 1. Dry run on empty DB: reports 2 inserts, writes 0 rows.
    let dry_opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: Some("internal-ops".into()),
        exclude_prefixes: vec![],
        include_index: false,
        dry_run: true,
    };
    let dry1 = {
        let db = p.history.db().unwrap();
        sync::sync_directory(&db, 1, &dry_opts, 1_000).unwrap()
    };
    assert!(!dry1.mutated);
    assert!(dry1.report.dry_run);
    assert_eq!(dry1.report.inserted, 2);
    assert!(dry1.changed_proposals.is_empty());
    {
        let db = p.history.db().unwrap();
        let rows: i64 = db
            .query_row("SELECT count(*) FROM note_proposals WHERE project = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "dry-run must perform zero writes");
    }

    // Real sync seeds A and B.
    let live_opts = sync::SyncOptions { dry_run: false, ..dry_opts.clone() };
    {
        let mut db = p.history.db().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let out = sync::sync_directory(&tx, 1, &live_opts, 2_000).unwrap();
        tx.commit().unwrap();
        assert_eq!(out.report.inserted, 2);
    }

    // Mutate workspace: update A, delete B, add C -> dry-run reports 1 insert, 1 update, 1 archive with zero DB changes.
    write_md(
        repo.path(),
        "01-people/a.md",
        "---\ntitle: \"A\"\naccess_tier: \"internal-ops\"\n---\nBody A v2.\n",
    );
    std::fs::remove_file(repo.path().join("01-people/b.md")).unwrap();
    write_md(
        repo.path(),
        "01-people/c.md",
        "---\ntitle: \"C\"\naccess_tier: \"internal-ops\"\n---\nBody C.\n",
    );
    let dry2 = {
        let db = p.history.db().unwrap();
        sync::sync_directory(&db, 1, &dry_opts, 3_000).unwrap()
    };
    assert!(!dry2.mutated);
    assert_eq!(dry2.report.inserted, 1);
    assert_eq!(dry2.report.updated, 1);
    assert_eq!(dry2.report.unchanged, 0);
    assert_eq!(dry2.report.archived, 1);
    assert_eq!(dry2.report.inserted_paths, vec!["01-people/c.md"]);
    assert_eq!(dry2.report.updated_paths, vec!["01-people/a.md"]);
    assert_eq!(dry2.report.archived_paths, vec!["01-people/b.md"]);
    {
        let db = p.history.db().unwrap();
        let active: i64 = db
            .query_row("SELECT count(*) FROM current_project_notes WHERE project = 1", [], |r| r.get(0))
            .unwrap();
        let max_rev: i64 = db
            .query_row("SELECT max(revision) FROM note_revisions WHERE project = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(active, 2);
        assert_eq!(max_rev, 1);
    }

    // 2. CLI parser verification
    let parsed = sync::parse_cli_args(
        [
            "--project",
            "dmt-brain-ops",
            "--dir",
            "/tmp/brain",
            "--access-tier",
            "internal-ops",
            "--exclude-prefix",
            "snapshots/",
            "--exclude-prefix",
            "drafts/",
            "--include-index",
            "--dry-run",
            "--json",
            "--db",
            "/tmp/test.sqlite",
        ]
        .into_iter()
        .map(std::ffi::OsString::from),
    )
    .unwrap();
    assert_eq!(parsed.project, "dmt-brain-ops");
    assert_eq!(parsed.dir, PathBuf::from("/tmp/brain"));
    assert_eq!(parsed.access_tier.as_deref(), Some("internal-ops"));
    assert_eq!(parsed.exclude_prefixes, vec!["snapshots/", "drafts/"]);
    assert!(parsed.include_index);
    assert!(parsed.dry_run);
    assert!(parsed.json);
    assert_eq!(parsed.db_path, Some(PathBuf::from("/tmp/test.sqlite")));

    assert!(sync::parse_cli_args(["--dir", "/tmp/brain"].into_iter().map(std::ffi::OsString::from)).is_err());
    assert!(sync::parse_cli_args(["--project", "1"].into_iter().map(std::ffi::OsString::from)).is_err());
    assert!(sync::parse_cli_args(["--project", "1", "--dir", "/tmp", "--bogus"].into_iter().map(std::ffi::OsString::from)).is_err());
}

#[test]
fn filtered_fts_search_finds_candidate_ranked_past_40() {
    let p = Notes::new();
    // Seed 50 high-BM25 notes in domain 02-finance that mention "widget" repeatedly.
    for i in 1..=50 {
        let title = format!("Widget widget report {i}");
        let body = format!(
            "---\ntitle: \"{title}\"\ndomain: \"02-finance\"\n---\nwidget widget widget widget finance note {i}."
        );
        let prop = p.draft_body(&format!("fin-{i}"), &title, &body, None);
        p.approve(1, prop).unwrap();
    }
    // Seed note 51 in domain 06-sops with a single mention of "widget" in a long body so it ranks > 40 in FTS.
    let filler = "operational logistics warehouse dispatch checklist ".repeat(30);
    let target_prop = p.draft_body(
        "sops-target",
        "Warehouse Dispatch SOP",
        &format!(
            "---\ntitle: \"Warehouse Dispatch SOP\"\ndomain: \"06-sops\"\n---\n{filler} widget end."
        ),
        None,
    );
    p.approve(1, target_prop).unwrap();

    // Seed note 52 in domain 06-sops matching only the second OR term "sprocket" (not "widget"),
    // to verify `arm_threshold` is raised to 200 when metadata filters are active so later lexical
    // arms still run even when exact-AND already has > 40 raw matches.
    let or_target_prop = p.draft_body(
        "sops-sprocket",
        "Sprocket Calibration SOP",
        "---\ntitle: \"Sprocket Calibration SOP\"\ndomain: \"06-sops\"\n---\nCalibrate the sprocket assembly weekly.",
        None,
    );
    p.approve(1, or_target_prop).unwrap();

    let db = p.history.db().unwrap();
    let unfiltered_lex = retrieval::lexical(&db, 1, "widget").unwrap();
    assert_eq!(unfiltered_lex.len(), 40);
    assert!(
        !unfiltered_lex.contains(&target_prop),
        "target note should rank past 40 in unfiltered FTS"
    );

    let mut filters = frontmatter::MetadataFilter::default();
    filters.domain = Some("06-sops".into());
    let (res, _) = retrieval::search_projects_with_vector(
        &db,
        &[(1, "One".into())],
        "widget",
        retrieval::SearchOptions {
            limit: 10,
            expand_links: false,
            filters: filters.clone(),
        },
        &embedder::QueryVector::Disabled,
        None,
    )
    .unwrap();
    assert!(
        res.hits.iter().any(|h| h.note == target_prop),
        "filtered search must retain FTS candidates 41..=200; got {:?}",
        res.hits.iter().map(|h| h.note).collect::<Vec<_>>()
    );

    // Query with 50 exact hits on "widget" (all in 02-finance) + "sprocket" (only in 06-sops).
    // With arm_threshold raised to 200 when filtered, OR fallback runs and finds `or_target_prop`.
    let (or_res, _) = retrieval::search_projects_with_vector(
        &db,
        &[(1, "One".into())],
        "widget sprocket",
        retrieval::SearchOptions {
            limit: 10,
            expand_links: false,
            filters,
        },
        &embedder::QueryVector::Disabled,
        None,
    )
    .unwrap();
    assert!(
        or_res.hits.iter().any(|h| h.note == or_target_prop),
        "filtered multi-term search must run later lexical arms when raw matches < 200; got {:?}",
        or_res.hits.iter().map(|h| h.note).collect::<Vec<_>>()
    );
}

#[test]
fn git_sync_survives_manual_bot_edit_without_duplicates_or_unique_conflict() {
    let p = Notes::new();
    let repo = tempfile::tempdir().unwrap();
    let v1_body = "---\ntitle: \"Alpha SOP\"\naccess_tier: \"internal-ops\"\n---\nDisk version 1.\n";
    write_md(repo.path(), "06-sops/alpha.md", v1_body);

    let opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: Some("internal-ops".into()),
        exclude_prefixes: vec![],
        include_index: false,
        dry_run: false,
    };

    let run_sync = |ts: i64| {
        let mut db = p.history.db().unwrap();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let out = sync::sync_directory(&tx, 1, &opts, ts).unwrap();
        tx.commit().unwrap();
        out
    };

    let r1 = run_sync(1_000);
    assert_eq!(r1.report.inserted, 1);
    let note_id = r1.changed_proposals[0];

    // Bot edits the synced note via `note_propose` (creating revision 2 with NO git_sync provenance).
    let bot_rev2_prop = p.draft_body(
        "bot-edit-r2",
        "Alpha SOP",
        "---\ntitle: \"Alpha SOP\"\naccess_tier: \"internal-ops\"\n---\nManual bot edit rev 2.\n",
        Some((note_id, 1)),
    );
    p.approve_at(1, bot_rev2_prop, 2_000).unwrap();

    // Case A: Disk still has v1 (differs from manual rev 2).
    // Next sync MUST NOT fail with UNIQUE(project, author, request_key) or create a duplicate note;
    // it must advance the existing note cleanly to Revision 3.
    let r2 = run_sync(3_000);
    assert!(r2.mutated);
    assert_eq!(r2.report.inserted, 0);
    assert_eq!(r2.report.updated, 1);
    assert_eq!(r2.report.updated_paths, vec!["06-sops/alpha.md"]);
    {
        let db = p.history.db().unwrap();
        let distinct_notes: i64 = db
            .query_row(
                "SELECT count(DISTINCT note) FROM note_revisions WHERE project = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let head_rev: i64 = db
            .query_row(
                "SELECT revision FROM current_project_notes WHERE project = 1 AND note = ?1",
                [note_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(distinct_notes, 1, "sync must never create a duplicate note");
        assert_eq!(head_rev, 3, "sync must advance existing note to revision 3");
    }

    // Case B: Bot edits to rev 4, and disk is ALSO updated to exact matching content.
    // Next sync MUST recognize head matches disk and skip cleanly (unchanged == 1, stays at rev 4).
    let v4_body = "---\ntitle: \"Alpha SOP\"\naccess_tier: \"internal-ops\"\n---\nSynced & bot-aligned version 4.\n";
    let bot_rev4_prop = p.draft_body("bot-edit-r4", "Alpha SOP", v4_body, Some((note_id, 3)));
    p.approve_at(1, bot_rev4_prop, 4_000).unwrap();
    write_md(repo.path(), "06-sops/alpha.md", v4_body);

    let r3 = run_sync(5_000);
    assert!(!r3.mutated);
    assert_eq!(r3.report.inserted, 0);
    assert_eq!(r3.report.updated, 0);
    assert_eq!(r3.report.unchanged, 1);
    {
        let db = p.history.db().unwrap();
        let head_rev: i64 = db
            .query_row(
                "SELECT revision FROM current_project_notes WHERE project = 1 AND note = ?1",
                [note_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(head_rev, 4, "matching head content must skip without bumping revision");
    }

    // Case C: File removed from disk while current head is a non-git_sync revision -> still archived.
    std::fs::remove_file(repo.path().join("06-sops/alpha.md")).unwrap();
    let r4 = run_sync(6_000);
    assert!(r4.mutated);
    assert_eq!(r4.report.archived, 1);
    assert_eq!(r4.report.archived_paths, vec!["06-sops/alpha.md"]);
}

struct CountingEmbedder {
    calls: AtomicUsize,
}

impl embedder::Embedder for CountingEmbedder {
    fn model(&self) -> &str {
        "counting-test"
    }
    fn embed_batch<'a>(
        &'a self,
        texts: &'a [String],
        _is_query: bool,
    ) -> embedder::EmbedFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let count = texts.len();
        Box::pin(async move { Ok((0..count).map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect()) })
    }
}

#[tokio::test]
async fn filtered_http_search_skips_embedder_for_empty_queries() {
    let p = Notes::new();
    let prop = p.draft_body(
        "filter-only-1",
        "Ops Runbook",
        "---\ntitle: \"Ops Runbook\"\ndomain: \"06-sops\"\n---\nRunbook content.",
        None,
    );
    p.approve(1, prop).unwrap();

    let emb = CountingEmbedder {
        calls: AtomicUsize::new(0),
    };
    let mut filters = frontmatter::MetadataFilter::default();
    filters.domain = Some("06-sops".into());

    // Empty and whitespace-only queries with non-empty filters MUST NOT invoke the embedder.
    let (res_empty, embed_ms_empty) = web::run_http_search_with_embedder(
        &p.history,
        1,
        "".into(),
        Some(10),
        Some(false),
        filters.clone(),
        Some(&emb),
    )
    .await
    .unwrap();
    assert_eq!(res_empty.hits.len(), 1);
    assert_eq!(embed_ms_empty, None);
    assert_eq!(emb.calls.load(Ordering::SeqCst), 0);

    let (res_ws, embed_ms_ws) = web::run_http_search_with_embedder(
        &p.history,
        1,
        "   \t ".into(),
        Some(10),
        Some(false),
        filters.clone(),
        Some(&emb),
    )
    .await
    .unwrap();
    assert_eq!(res_ws.hits.len(), 1);
    assert_eq!(embed_ms_ws, None);
    assert_eq!(emb.calls.load(Ordering::SeqCst), 0);

    // Non-empty query with filters still invokes the embedder normally.
    let (res_q, _) = web::run_http_search_with_embedder(
        &p.history,
        1,
        "Runbook".into(),
        Some(10),
        Some(false),
        filters,
        Some(&emb),
    )
    .await
    .unwrap();
    assert_eq!(res_q.hits.len(), 1);
    assert_eq!(emb.calls.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn git_sync_blocks_in_repo_symlinks_to_ignored_and_excluded_targets() {
    use std::os::unix::fs::symlink;

    let p = Notes::new();
    let repo = tempfile::tempdir().unwrap();

    write_md(
        repo.path(),
        ".git/leak.md",
        "---\ntitle: \"Git Leak\"\n---\nShould never be synced.\n",
    );
    write_md(
        repo.path(),
        "_tools/helper.md",
        "---\ntitle: \"Tool Doc\"\n---\nShould never be synced.\n",
    );
    write_md(
        repo.path(),
        "snapshots/archive.md",
        "---\ntitle: \"Snapshot\"\n---\nExcluded prefix doc.\n",
    );
    write_md(
        repo.path(),
        "_index.md",
        "---\ntitle: \"Index\"\n---\nIgnored index.\n",
    );
    write_md(
        repo.path(),
        "06-sops/valid.md",
        "---\ntitle: \"Valid SOP\"\n---\nAllowed note.\n",
    );

    let people_dir = repo.path().join("01-people");
    std::fs::create_dir_all(&people_dir).unwrap();
    symlink(repo.path().join(".git"), people_dir.join("git-dir-link")).unwrap();
    symlink(repo.path().join("_tools"), people_dir.join("tools-dir-link")).unwrap();
    symlink(repo.path().join("snapshots"), people_dir.join("snap-dir-link")).unwrap();
    symlink(
        repo.path().join("snapshots/archive.md"),
        people_dir.join("snap-file-link.md"),
    )
    .unwrap();
    symlink(
        repo.path().join(".git/leak.md"),
        people_dir.join("git-file-link.md"),
    )
    .unwrap();
    symlink(
        repo.path().join("_index.md"),
        people_dir.join("index-file-link.md"),
    )
    .unwrap();
    symlink(
        repo.path().join("06-sops/valid.md"),
        people_dir.join("good-link.md"),
    )
    .unwrap();

    let opts = sync::SyncOptions {
        dir: repo.path().to_path_buf(),
        access_tier: None,
        exclude_prefixes: vec!["snapshots/".into()],
        include_index: false,
        dry_run: false,
    };

    let mut db = p.history.db().unwrap();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let out = sync::sync_directory(&tx, 1, &opts, 1_000).unwrap();
    tx.commit().unwrap();

    assert_eq!(
        out.report.inserted_paths,
        vec!["01-people/good-link.md", "06-sops/valid.md"],
        "symlinks pointing to .git/, _tools/, snapshots/, or _index.md must be ignored"
    );
}

#[test]
fn git_sync_enforces_bounded_depth_file_count_and_byte_caps() {
    // 1. Depth cap
    let depth_repo = tempfile::tempdir().unwrap();
    let mut nested = depth_repo.path().to_path_buf();
    for i in 0..4 {
        nested = nested.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("deep.md"), "# Deep\nBody.\n").unwrap();
    let depth_opts = sync::SyncOptions {
        dir: depth_repo.path().to_path_buf(),
        ..Default::default()
    };
    let err = sync::scan_directory_with_limits(
        &depth_opts,
        sync::ScanLimits {
            max_depth: 2,
            ..sync::ScanLimits::DEFAULT
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("maximum nesting depth"),
        "expected depth cap error, got: {err}"
    );

    // 2. File count cap
    let count_repo = tempfile::tempdir().unwrap();
    for i in 0..4 {
        write_md(count_repo.path(), &format!("f{i}.md"), "# Note\nBody.\n");
    }
    let count_opts = sync::SyncOptions {
        dir: count_repo.path().to_path_buf(),
        ..Default::default()
    };
    let err = sync::scan_directory_with_limits(
        &count_opts,
        sync::ScanLimits {
            max_files: 3,
            ..sync::ScanLimits::DEFAULT
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("maximum markdown file count"),
        "expected file count cap error, got: {err}"
    );

    // 3. Total scanned bytes cap
    let bytes_repo = tempfile::tempdir().unwrap();
    write_md(bytes_repo.path(), "a.md", &"x".repeat(600));
    write_md(bytes_repo.path(), "b.md", &"y".repeat(600));
    let bytes_opts = sync::SyncOptions {
        dir: bytes_repo.path().to_path_buf(),
        ..Default::default()
    };
    let err = sync::scan_directory_with_limits(
        &bytes_opts,
        sync::ScanLimits {
            max_total_bytes: 1_000,
            ..sync::ScanLimits::DEFAULT
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("maximum total scanned size"),
        "expected byte cap error, got: {err}"
    );
}

#[tokio::test]
async fn cross_project_telemetry_batches_in_single_tx_and_bounded_under_writer_lock() {
    let p = Notes::new();
    {
        let db = p.history.db().unwrap();
        db.execute_batch(
            "INSERT INTO projects(id,name,machine,folder,created_ms)
             VALUES(3,'Three','local','/three',0),(4,'Four','local','/four',0),(5,'Five','local','/five',0);
             UPDATE bots SET projects='[1,2,3,4,5]' WHERE id='writer-id';",
        )
        .unwrap();
        for pid in 2..=5 {
            db.execute("INSERT INTO agent_projects VALUES(?1,?2)", params![&p.key, pid])
                .unwrap();
        }
    }

    // 1. Batched telemetry writes all 5 projects in a single call.
    bot_command_async_with_embedder(
        &p.history,
        &p.key,
        Command::parse(
            "note_search",
            &json!({"projects": [1, 2, 3, 4, 5], "query": "batched-telemetry", "limit": 5}),
        )
        .unwrap(),
        None,
    )
    .await
    .unwrap();
    {
        let db = p.history.db().unwrap();
        let count: i64 = db
            .query_row(
                "SELECT count(DISTINCT project) FROM note_events WHERE query_text = 'batched-telemetry'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 5, "all 5 project events must be persisted in one batch");
    }

    // 2. While the SQLite writer lock is held, a 5-project search incurs at most ONE 100ms
    // best-effort telemetry timeout (NOT 5 sequential 100ms timeouts = >= 500ms).
    {
        let writer_guard = p.history.db().unwrap();
        writer_guard.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let started = std::time::Instant::now();
        bot_command_async_with_embedder(
            &p.history,
            &p.key,
            Command::parse(
                "note_search",
                &json!({"projects": [1, 2, 3, 4, 5], "query": "locked-batch", "limit": 5}),
            )
            .unwrap(),
            None,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(400),
            "5-project search under writer lock must not wait sequentially per project (elapsed {elapsed:?})"
        );

        writer_guard.execute_batch("ROLLBACK;").unwrap();
    }
}

#[tokio::test]
async fn note_projects_list_does_not_block_on_writer_lock() {
    let p = Notes::new();
    let writer_guard = p.history.db().unwrap();
    writer_guard.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let items = tokio::time::timeout(
        Duration::from_secs(3),
        web::load_project_list(&p.history),
    )
    .await
    .expect("/api/library/note-projects must not block on writer lock")
    .unwrap();
    assert!(!items.is_empty(), "expected at least the test project");

    writer_guard.execute_batch("ROLLBACK;").unwrap();
}
