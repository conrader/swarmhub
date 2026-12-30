use super::*;
use axum::{Json, Router, http::Uri};
use serde_json::{Value, json};

/// GitHub with `count` installations of the App, each on one repository of the same number.
async fn github(count: usize) -> GitHubApi {
    let answer = move |uri: Uri| async move {
        let page: usize = uri
            .query()
            .unwrap_or_default()
            .split('&')
            .find_map(|pair| pair.strip_prefix("page="))
            .map_or(1, |page| page.parse().unwrap());
        if uri.path() == "/user/installations" {
            let ids = (1..=count).skip((page - 1) * PER_PAGE).take(PER_PAGE);
            return Json(json!({"installations": ids.map(|id| json!({"id": id})).collect::<Vec<Value>>()}));
        }
        let id: i64 = uri.path().split('/').nth(3).unwrap().parse().unwrap();
        Json(json!({"repositories": [{"id": id, "full_name": format!("acme/r{id}")}]}))
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app: Router = Router::new().fallback(answer);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    GitHubApi::for_test(&origin)
}

#[tokio::test]
async fn installations_are_read_page_by_page_and_a_cut_list_says_so() {
    for (count, read, more) in [(0, 0, false), (99, 99, false), (100, 100, false), (250, 250, false), (1_001, 1_000, true)] {
        let (found, truncated) = github(count).await.all_installations("token").await.unwrap();
        assert_eq!((found.len(), truncated), (read, more), "{count}");
    }
    let few = github(3).await.app_repos("token").await.unwrap();
    assert_eq!((few.repos.len(), few.truncated), (3, false));
    let many = github(250).await.app_repos("token").await.unwrap();
    assert_eq!((many.repos.len(), many.truncated), (MAX_PAGES, true));
    assert!(github(1).await.installed("token").await.unwrap());
    assert!(!github(0).await.installed("token").await.unwrap());
}
