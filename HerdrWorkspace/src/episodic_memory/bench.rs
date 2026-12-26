use super::{SearchCommand, embed, ingest, search, tests::{insert_bot, temp_history}};
use crate::project_notes::embedder::{EmbedError, EmbedFuture, Embedder, encode_f16_le};
use rusqlite::params;
use std::time::{Duration, Instant};

struct OneSlot(tokio::sync::Mutex<()>);

impl Embedder for OneSlot {
    fn model(&self) -> &str { "fixture" }
    fn embed_batch<'a>(&'a self, texts: &'a [String], is_query: bool) -> EmbedFuture<'a> {
        Box::pin(async move {
            let cost = texts.iter().map(|t| if t.len() < 300 { 180 } else { 180 + t.len() as u64 / 4 }).sum();
            let limit = if is_query { embed::DEFAULT_QUERY_TIMEOUT } else { embed::EPISODIC_INDEX_EMBED_TIMEOUT };
            let work = async { let _slot = self.0.lock().await; tokio::time::sleep(Duration::from_millis(cost)).await; };
            tokio::time::timeout(limit, work).await.map_err(|_| EmbedError::Timeout)?;
            Ok(texts.iter().map(|_| vec![1.0 / 32.0; 1024]).collect())
        })
    }
}

pub(super) async fn run() {
    let (_dir, history) = temp_history();
    {
        let mut db = history.db().unwrap();
        insert_bot(&db, "bot-leon", "Leon", "leon-1");
        let tx = db.transaction().unwrap();
        let blob = encode_f16_le(&vec![1.0 / 32.0; 1024]);
        for n in 0..3900i64 {
            let body = format!("Request:\n{}\n\nReply:\nrelease {n}", format!("garden plan {} order ", n % 97).repeat(60));
            let id = ingest::insert_episode(&tx, "bot-leon", "turn_pair", None, None, Some("user"), n, None, &format!("row {n}"), &body, 1 << 30).unwrap().unwrap();
            if n < 3700 {
                tx.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
                for c in 0..2 {
                    tx.execute("INSERT INTO bot_episode_chunks VALUES(?1,'bot-leon',?2,0,9,'h','fixture',1024,?3)", params![id, c, blob]).unwrap();
                }
            }
        }
        tx.commit().unwrap();
    }
    let slot = std::sync::Arc::new(OneSlot(tokio::sync::Mutex::new(())));
    let (h, s) = (history.clone(), slot.clone());
    let worker = tokio::spawn(async move {
        loop {
            let done = embed::drain_one_batch(&h, &*s, embed::DEFAULT_BATCH_CHUNKS, 1 << 30).await.unwrap();
            tokio::time::sleep(Duration::from_millis(if done.yielded_to_foreground { 500 } else { 300 })).await;
        }
    });
    let cmd = SearchCommand::parse_mcp(&serde_json::json!({"query": "garden release order"})).unwrap();
    let (started, mut times, mut degraded, mut n) = (Instant::now(), Vec::new(), 0, 0u64);
    while started.elapsed() < Duration::from_secs(50) {
        tokio::time::sleep(Duration::from_millis(400 + n * 137 % 900)).await;
        n += 1;
        let at = Instant::now();
        let found = search::search_for_bot(&history, "bot-leon", &cmd, Some(&*slot), 10_000).await.unwrap();
        times.push((at.elapsed().as_millis() as u64, at.elapsed().as_millis() as u64 - found.meta.embed_latency_ms));
        degraded += usize::from(!found.meta.degraded.is_empty());
    }
    worker.abort();
    let part = |of: fn(&(u64, u64)) -> u64, p: usize| { let mut v: Vec<u64> = times.iter().map(of).collect(); v.sort_unstable(); v[(v.len() * p / 100).min(v.len() - 1)] };
    println!("searches {} degraded {degraded} total p50 {} p95 {} ms, beside embedding p50 {} p95 {} ms",
        times.len(), part(|t| t.0, 50), part(|t| t.0, 95), part(|t| t.1, 50), part(|t| t.1, 95));
}
