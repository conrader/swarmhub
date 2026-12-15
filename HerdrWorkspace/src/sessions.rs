//! Compatibility boundary. Address and creation time always travel together.
use crate::core::{Core, Failure, LaunchEnv, LaunchSource, Output, StagedFile, Terminal};
use tokio::{io::BufReader, net::UnixStream};

pub(crate) trait SessionBackend {
    type Attachment;
    async fn list(&self) -> Result<Vec<Terminal>, Failure>;
    async fn get(&self, id: &str, created: u64) -> Result<Terminal, Failure>;
    async fn launch_session(
        &self,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure>;
    async fn attach(
        &self,
        id: &str,
        created: u64,
        cols: u16,
        rows: u16,
        observe: bool,
    ) -> std::io::Result<Self::Attachment>;
    async fn stage(
        &self,
        agent: &Terminal,
        name: &str,
        bytes: &[u8],
    ) -> Result<StagedFile, Failure>;
    async fn observe(&self, agent: &Terminal) -> Result<Output, Failure>;
    async fn end_session(&self, agent: &Terminal) -> Result<Terminal, Failure>;
}

impl SessionBackend for Core {
    type Attachment = (BufReader<UnixStream>, u32);
    async fn list(&self) -> Result<Vec<Terminal>, Failure> {
        self.agents().await
    }
    async fn get(&self, id: &str, created: u64) -> Result<Terminal, Failure> {
        self.agent(id, created).await
    }
    async fn launch_session(
        &self,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure> {
        self.launch(name, source, env).await
    }
    async fn attach(
        &self,
        id: &str,
        created: u64,
        cols: u16,
        rows: u16,
        observe: bool,
    ) -> std::io::Result<Self::Attachment> {
        crate::terminal::attach(&self.0, id, created, cols, rows, observe).await
    }
    async fn stage(
        &self,
        agent: &Terminal,
        name: &str,
        bytes: &[u8],
    ) -> Result<StagedFile, Failure> {
        self.stage_file(agent, name, bytes).await
    }
    async fn observe(&self, agent: &Terminal) -> Result<Output, Failure> {
        self.output(agent).await
    }
    async fn end_session(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        self.end(agent).await
    }
}
