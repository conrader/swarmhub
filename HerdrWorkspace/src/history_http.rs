//! Storage errors whose HTTP meaning is known at a specific chat boundary.
use crate::history::{History, StoreError};
use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, ErrorCode};
use serde_json::json;
use std::time::Duration;

#[derive(Debug)]
pub(crate) enum Error {
    AdmissionBusy,
    AdmissionReadersFull,
    ReadBusy,
    ReadersFull,
    WriteBusy,
    Locked,
    Storage(StoreError),
}

impl Error {
    fn sqlite(error: rusqlite::Error, busy: Self) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy) => busy,
            Some(ErrorCode::DatabaseLocked) => {
                eprintln!("SwarmHub history access error: {:?}", error.sqlite_error());
                Self::Locked
            }
            _ => Self::Storage(error.into()),
        }
    }

    pub(super) fn writing(error: rusqlite::Error) -> Self {
        Self::sqlite(error, Self::WriteBusy)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (kind, message) = match self {
            Self::AdmissionBusy | Self::AdmissionReadersFull => {
                let kind = if matches!(self, Self::AdmissionBusy) {
                    "history_busy"
                } else {
                    "history_read_capacity"
                };
                return (StatusCode::CONFLICT, Json(json!({
                "kind":kind, "outcome":"not_sent",
                "error":"Workspace history is temporarily busy. Your message was not sent. Try again in a moment."
                }))).into_response();
            }
            Self::ReadBusy | Self::ReadersFull => {
                let kind = if matches!(self, Self::ReadBusy) {
                    "history_busy"
                } else {
                    "history_read_capacity"
                };
                return (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "1")], Json(json!({
                    "kind":kind, "error":"Workspace history is temporarily busy. Try refreshing in a moment."
                }))).into_response();
            }
            // BUSY outside admission is never permission to replay the transaction.
            Self::WriteBusy => (
                "history_busy",
                "Workspace history was busy while saving the task. Check the conversation before trying again.",
            ),
            Self::Locked => (
                "history_locked",
                "The workspace encountered an internal history lock. Check the workspace server.",
            ),
            Self::Storage(_) => ("storage", crate::HISTORY_ERROR),
        };
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"kind":kind,"error":message})),
        )
            .into_response()
    }
}

/// Only for single-statement reads before staging or dispatch. Queue fairly behind
/// other senders, then retry SQLITE_BUSY with a fresh lease and no open snapshot.
pub(super) async fn before_message<T: Send + 'static>(
    history: &History,
    work: impl Fn(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, crate::ApiError> {
    use crate::ApiError::Journal;
    use tokio::time::{Instant, sleep_until, timeout_at};

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut work = work;
    loop {
        let permit = timeout_at(deadline, history.admission_slot())
            .await
            .map_err(|_| Journal(Error::AdmissionReadersFull))?;
        let history = history.clone();
        let attempt = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let result = history.reader().and_then(|db| work(&db));
            (work, result)
        });
        let (next, result) = timeout_at(deadline, attempt)
            .await
            .map_err(|_| Journal(Error::AdmissionBusy))?
            .map_err(|_| Journal(Error::Storage(StoreError)))?;
        match result {
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                sleep_until(deadline.min(Instant::now() + Duration::from_millis(40))).await;
                if Instant::now() >= deadline {
                    return Err(Journal(Error::AdmissionBusy));
                }
                work = next;
            }
            other => return other.map_err(|error| Journal(Error::sqlite(error, Error::AdmissionBusy))),
        }
    }
}

/// A short read-only snapshot on a blocking worker. Pollers may back off when all
/// readers are occupied. They never queue behind the server's shared write mutex.
pub(super) async fn read<T: Send + 'static>(
    history: &History,
    work: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, Error> {
    let permit = history.reader_slot().ok_or(Error::ReadersFull)?;
    let history = history.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        history.read_snapshot(work)
    })
    .await
    .map_err(|_| Error::Storage(StoreError))?
    .map_err(|error| Error::sqlite(error, Error::ReadBusy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn busy_after_begin_never_authorizes_replay() {
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None,
        );
        let response = Error::writing(error).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 2048).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["kind"], "history_busy");
        assert!(body.get("outcome").is_none());
    }

    #[tokio::test]
    async fn sqlite_locked_is_distinct_from_a_competing_database_writer() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(1),(2)")
            .unwrap();
        let mut select = db.prepare("SELECT x FROM t").unwrap();
        let mut rows = select.query([]).unwrap();
        assert!(rows.next().unwrap().is_some());
        let error = db.execute_batch("DROP TABLE t").unwrap_err();
        assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseLocked));
        let response = Error::sqlite(error, Error::ReadBusy).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.headers().get(header::RETRY_AFTER).is_none());
        let bytes = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["kind"], "history_locked");
        assert!(body.get("outcome").is_none());
    }
}
