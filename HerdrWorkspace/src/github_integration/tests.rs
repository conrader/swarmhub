use super::*;
use crate::bots::{admin, testing};
use axum::{http::{HeaderMap, StatusCode, Uri}, response::IntoResponse};

const TOKEN: &str = "github_pat_canary";

/// GitHub with acme/api (11), acme/web (12), a renamed repository and an account named octo-example (7).
async fn github() -> GitHubApi {
    async fn answer(uri: Uri, headers: HeaderMap) -> axum::response::Response {
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer github_pat_canary") {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        match uri.path() {
            "/user" => Json(json!({"id": 7, "login": "octo-example"})).into_response(),
            "/repos/acme/api" => Json(json!({"id": 11, "full_name": "acme/api", "private": true})).into_response(),
            "/repos/acme/web" => Json(json!({"id": 12, "full_name": "acme/web"})).into_response(),
            "/repos/acme/old" => (StatusCode::MOVED_PERMANENTLY, [("location", "/repos/acme/api")]).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app: Router = Router::new().fallback(answer);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    GitHubApi::for_test(&origin)
}

fn pat(token: &str, account_id: Option<&str>) -> PatBody {
    PatBody { label: Some("Work".into()), token: token.into(), account_id: account_id.map(str::to_owned) }
}

fn grants(raw: Value) -> GrantsBody {
    serde_json::from_value(raw).unwrap()
}

fn who(history: &History, name: &str) -> Who {
    Who::Bot(Box::new(testing::bot(history, name)))
}

async fn connected() -> (tempfile::TempDir, History, Vault, GitHubApi, String) {
    let (dir, history) = testing::journal(&["Jarvis", "Shop"]);
    let (vault, api) = (Vault::fixture(), github().await);
    let id = save_pat(&history, &vault, &api, pat(TOKEN, None)).await.unwrap_or_else(|_| panic!("connects"));
    (dir, history, vault, api, id)
}

#[tokio::test]
async fn a_token_is_checked_kept_in_the_vault_and_removed_with_its_account() {
    let (_dir, history, vault, api, id) = connected().await;
    for refused in ["ghp_canary", "github_pat_unknown"] {
        assert!(matches!(
            save_pat(&history, &vault, &api, pat(refused, None)).await,
            Err(ApiError::Core(Failure::Input(why))) if !why.contains("canary")
        ));
    }
    assert_eq!(save_pat(&history, &vault, &api, pat(TOKEN, Some(&id))).await.ok(), Some(id.clone()));
    let Json(view) = shown(&history, &id).unwrap_or_else(|_| panic!("shown"));
    assert_eq!((&view["login"], &view["status"]), (&json!("octo-example"), &json!("connected")));
    assert!(!view.to_string().contains("canary") && !view.to_string().contains(github_auth::VAULT_PREFIX));
    let key = github_auth::vault_token_key(&id);
    assert!(vault.lookup(&history, &key).ok().flatten().unwrap().contains(TOKEN));
    save_grants(&history, Some(&vault), &api, &id, grants(json!({"grants": {"Shop": {"access": "read", "repos": ["*"]}}})))
        .await
        .unwrap_or_else(|_| panic!("granted"));
    remove_account(&history, Some(&vault), &id).await.unwrap_or_else(|_| panic!("removed"));
    assert!(vault.lookup(&history, &key).ok().flatten().is_none());
    let left: i64 =
        history.db().unwrap().query_row("SELECT count(*) FROM github_bot_grants", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn authorize_checks_the_tier_the_list_and_the_repository_number() {
    let (_dir, history, vault, api, id) = connected().await;
    let shop = who(&history, "Shop");
    let check = async |repo: &str, need: Need| {
        authorize_with(&api, &history, Some(&vault), &shop, repo, need, None).await.map(|found| found.repo.id)
    };
    let set = |sql: &str| history.db().unwrap().execute(sql, []).unwrap();
    assert_eq!(check("acme/api", Need::Read).await, Err(AccessError::NoAccount));

    // An empty list is no repositories, never all of them.
    save_grants(&history, Some(&vault), &api, &id, grants(json!({"grants": {"shop": {"access": "read", "repos": []}}})))
        .await
        .unwrap_or_else(|_| panic!("granted"));
    assert_eq!(check("acme/api", Need::Read).await, Err(AccessError::NotAllowed));

    save_grants(&history, Some(&vault), &api, &id, grants(json!({"grants": {"Shop": {"access": "read", "repos": ["acme/api"]}}})))
        .await
        .unwrap_or_else(|_| panic!("granted"));
    // Not listed, missing, moved and malformed all read the same.
    assert_eq!(check("Acme/web", Need::Read).await, Err(AccessError::NotAllowed));
    for repo in ["acme/web", "acme/missing", "acme/old", "../user", "acme/api/x"] {
        assert_eq!(check(repo, Need::Read).await, Err(AccessError::NotAllowed), "{repo}");
    }
    for (access, need, allowed) in [
        ("read", Need::Read, true), ("read", Need::Comment, false), ("read", Need::Write, false),
        ("comment", Need::Read, true), ("comment", Need::Comment, true), ("comment", Need::Write, false),
        ("write", Need::Read, true), ("write", Need::Comment, true), ("write", Need::Write, true),
    ] {
        // Changing only the tier keeps the list.
        save_grants(&history, None, &api, &id, grants(json!({"grants": {"Shop": {"access": access}}})))
            .await
            .unwrap_or_else(|_| panic!("granted"));
        let got = check("acme/api", need).await;
        assert_eq!(got.is_ok(), allowed, "{access} {need:?}: {got:?}");
        assert!(allowed || matches!(got, Err(AccessError::Tier { .. })), "{got:?}");
    }

    for helper in [Who::Helper, Who::Nobody] {
        let refused = authorize_with(&api, &history, Some(&vault), &helper, "acme/api", Need::Read, None).await;
        assert_eq!(refused.err(), Some(AccessError::NotABot));
    }
    // The name now belongs to another repository.
    set(r#"UPDATE github_bot_grants SET repo_allowlist='[{"id":99,"full_name":"acme/api"}]'"#);
    assert_eq!(check("acme/api", Need::Read).await, Err(AccessError::NotAllowed));
    set("UPDATE github_bot_grants SET repo_scope='all'");
    assert_eq!(check("acme/web", Need::Read).await, Ok(12));
    assert_eq!(check("acme/missing", Need::Read).await, Err(AccessError::NotAllowed));
    set("UPDATE github_accounts SET enabled=0");
    assert_eq!(check("acme/api", Need::Read).await, Err(AccessError::Disabled));
    set("UPDATE github_accounts SET enabled=1,status='needs_reconnect'");
    assert_eq!(check("acme/api", Need::Read).await, Err(AccessError::Auth(AuthError::NeedsReconnect)));
}

#[tokio::test]
async fn a_revoked_token_is_shown_on_the_account() {
    let (_dir, history, vault, api, id) = connected().await;
    assert_eq!(check_account(&history, &vault, &api, &id).await.ok(), Some(Ok(())));
    github_auth::save_bundle(&history, &vault, &id, &TokenBundle::pat("github_pat_revoked"))
        .unwrap_or_else(|_| panic!("saved"));
    assert_eq!(check_account(&history, &vault, &api, &id).await.ok(), Some(Err(AuthError::NeedsReconnect)));
    let Json(view) = shown(&history, &id).unwrap_or_else(|_| panic!("shown"));
    assert_eq!(view["status"], "needs_reconnect");
    assert!(view["last_error"].as_str().unwrap().contains("reconnected"));
}

#[tokio::test]
async fn bulk_grants_are_all_or_nothing_and_reject_unknown_fields() {
    let (_dir, history, vault, api, id) = connected().await;
    for bad in [
        json!({"grants": {"Shop": {"access": "read", "allow_groups": true}}}),
        json!({"grants": {"Shop": {"access": "read_write"}}}),
        json!({"grants": {"Shop": "read"}}),
    ] {
        assert!(serde_json::from_value::<GrantsBody>(bad).is_err());
    }
    // Shop's first grant names no repositories, so Jarvis gets nothing either.
    let body = grants(json!({"grants": {"Jarvis": {"access": "read", "repos": ["*"]}, "Shop": {"access": "read"}}}));
    assert!(save_grants(&history, Some(&vault), &api, &id, body).await.is_err());
    let missing = grants(json!({"grants": {"Shop": {"access": "read", "repos": ["acme/missing"]}}}));
    assert!(save_grants(&history, Some(&vault), &api, &id, missing).await.is_err());
    let count: i64 =
        history.db().unwrap().query_row("SELECT count(*) FROM github_bot_grants", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn rights_commands_look_repositories_up_and_only_github_takes_them() {
    let (_dir, history, vault, api, id) = connected().await;
    let change = |provider: &str, access: &str, repos: Option<&[&str]>| Ask::RightsSet {
        provider: provider.into(),
        bot: "Shop".into(),
        access: access.into(),
        account: None,
        allow_groups: None,
        repos: repos.map(|names| RepoChoice::new(names.iter().map(|name| (*name).to_owned()).collect())),
    };
    let apply = |ask: Ask| {
        let Ask::RightsSet { provider, bot, access, account, allow_groups, repos } = ask else { panic!("rights") };
        crate::bots::write(&history, |ctx| {
            admin::change_rights(ctx, None, admin::RightsChange {
                provider: &provider,
                bot: &bot,
                access: &access,
                account: account.as_deref(),
                allow_groups,
                repos: repos.as_ref(),
            })
        })
        .unwrap()
    };
    assert!(apply(change("gcal", "read", Some(&["*"]))).unwrap_err().contains("github"));
    assert!(apply(change("github", "read", None)).unwrap_err().contains("first GitHub access"));
    assert!(apply(change("github", "admin", None)).unwrap_err().contains("'comment'"));
    // Names that were never looked up are not saved.
    assert!(apply(change("github", "read", Some(&["acme/api"]))).is_err());

    let looked_up =
        look_up_repos_with(&api, &history, Some(&vault), None, change("github", "comment", Some(&["acme/api"])))
            .await
            .unwrap();
    // The change is for the account that was asked, whatever is connected before it is applied.
    assert!(matches!(&looked_up, Ask::RightsSet { account: Some(account), .. } if *account == id));
    let done: Value = serde_json::from_str(&apply(looked_up).unwrap()).unwrap();
    assert_eq!(done["updated"][0]["repos"], json!([{"id": 11, "full_name": "acme/api"}]));
    let missing = change("github", "read", Some(&["acme/missing"]));
    assert!(look_up_repos_with(&api, &history, Some(&vault), None, missing).await.is_err());
    // A caller that is not the main bot learns nothing: its names are not looked up.
    let probe = change("github", "read", Some(&["acme/missing"]));
    assert!(look_up_repos_with(&api, &history, Some(&vault), Some("no-such-launch"), probe).await.is_ok());

    apply(change("github", "write", None)).unwrap();
    let rights = list_rights(&history.db().unwrap(), Some("shop")).unwrap();
    assert_eq!(rights[0]["grants"][0]["access"], "write");
    assert_eq!(rights[0]["grants"][0]["repos"][0]["id"], 11);
    apply(change("github", "none", None)).unwrap();
    assert_eq!(list_rights(&history.db().unwrap(), Some("Shop")).unwrap()[0]["grants"], json!([]));
}

#[tokio::test]
async fn a_replaced_token_does_not_bring_back_a_disconnected_account() {
    let (_dir, history, vault, _api, id) = connected().await;
    remove_account(&history, Some(&vault), &id).await.unwrap_or_else(|_| panic!("removed"));
    // GitHub was still answering about the new token when the account was disconnected.
    let late =
        save_account(&history, &vault, &TokenBundle::pat(TOKEN), 7, "octo-example", None, Some(&id), "connected").await;
    assert!(matches!(late, Err(ApiError::NotFound)));
    assert!(vault.lookup(&history, &github_auth::vault_token_key(&id)).ok().flatten().is_none());
    assert!(Account::all(&history.db().unwrap()).unwrap().is_empty());
}

#[tokio::test]
async fn disconnecting_and_replacing_wait_for_a_refresh_under_way() {
    let (_dir, history, vault, api, id) = connected().await;
    let wait = std::time::Duration::from_millis(50);
    let lock = github_auth::refresh_lock(&id);
    let refreshing = lock.lock().await;
    assert!(tokio::time::timeout(wait, remove_account(&history, Some(&vault), &id)).await.is_err());
    assert!(tokio::time::timeout(wait, save_pat(&history, &vault, &api, pat(TOKEN, Some(&id)))).await.is_err());
    assert!(vault.lookup(&history, &github_auth::vault_token_key(&id)).ok().flatten().is_some());
    drop(refreshing);
    assert!(remove_account(&history, Some(&vault), &id).await.is_ok());
}

#[tokio::test]
async fn accounts_with_the_same_login_are_told_apart_by_id() {
    let (_dir, history, vault, api, first) = connected().await;
    let second = save_pat(&history, &vault, &api, pat(TOKEN, None)).await.unwrap_or_else(|_| panic!("connects"));
    for id in [&first, &second] {
        let all = grants(json!({"grants": {"Shop": {"access": "read", "repos": ["*"]}}}));
        save_grants(&history, Some(&vault), &api, id, all).await.unwrap_or_else(|_| panic!("granted"));
    }
    let db = history.db().unwrap();
    let Err(AccessError::Ambiguous(names)) = permitted(&db, "Shop", "acme/api", Need::Read, None) else {
        panic!("ambiguous")
    };
    for id in [&first, &second] {
        assert!(names.contains(&format!("octo-example ({id})")), "{names:?}");
        assert_eq!(permitted(&db, "Shop", "acme/api", Need::Read, Some(id)).unwrap().0.id, *id);
    }
}

#[tokio::test]
async fn a_test_that_cannot_read_the_vault_is_an_error_not_an_answer() {
    let (_dir, history, vault, api, id) = connected().await;
    history.db().unwrap().execute_batch("ALTER TABLE vault_secrets RENAME TO vault_secrets_away").unwrap();
    assert!(matches!(check_account(&history, &vault, &api, &id).await, Err(ApiError::Storage(_))));
}
