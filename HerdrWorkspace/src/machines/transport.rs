//! Called only after project binding, review and argument checks in projects.rs.
use crate::core::{Core, Failure, FileLines, Program, Ran, Written};

pub(crate) trait ProjectTransport {
    async fn project_run(
        &self,
        on: Option<&str>,
        cwd: &str,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<Ran, Failure>;
    async fn project_read(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileLines, Failure>;
    async fn project_write(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        text: &str,
    ) -> Result<Written, Failure>;
    async fn project_edit(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        edits: &[(String, String)],
    ) -> Result<Written, Failure>;
}

impl ProjectTransport for Core {
    async fn project_run(
        &self,
        on: Option<&str>,
        cwd: &str,
        program: Program<'_>,
        seconds: u64,
    ) -> Result<Ran, Failure> {
        self.run_on(on, cwd, program, seconds).await
    }
    async fn project_read(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileLines, Failure> {
        self.read_on(on, cwd, path, offset, limit).await
    }
    async fn project_write(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        text: &str,
    ) -> Result<Written, Failure> {
        self.write_on(on, cwd, path, text).await
    }
    async fn project_edit(
        &self,
        on: Option<&str>,
        cwd: &str,
        path: &str,
        edits: &[(String, String)],
    ) -> Result<Written, Failure> {
        self.edit_on(on, cwd, path, edits).await
    }
}
