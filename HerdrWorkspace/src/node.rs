//! Independent node entry point. Never initialize workspace state, Core or provider credentials.
mod api;
mod auth;
pub(crate) mod client;
mod jobs;
mod leases;
mod projects;
mod telemetry;
#[cfg(test)]
mod tests;
mod updater;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_rustls::rustls::pki_types::{CertificateDer, pem::PemObject};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn private(path: &Path) -> Result<()> {
    let m = path.symlink_metadata()?;
    if !m.is_dir() || m.mode() & 0o077 != 0 || m.uid() != unsafe { libc::geteuid() } {
        return Err("node state must be an owned private directory (0700)".into());
    }
    Ok(())
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file()
        || m.mode() & 0o077 != 0
        || m.uid() != unsafe { libc::geteuid() }
        || m.nlink() != 1
    {
        return Err("expected an owned private node file (0600)".into());
    }
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err("node file too large".into());
    }
    Ok(bytes)
}

fn signing_key(dir: &Path) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_pkcs8(&read(&dir.join("signing.der"))?)
        .map_err(|_| "invalid telemetry key".into())
}

fn init(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    private(dir)?;
    let path = dir.join("signing.der");
    if !path.try_exists()? {
        let der = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .map_err(|_| "key generation failed")?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(der.as_ref())?;
        file.sync_all()?;
        let mut sequence = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("sequence"))?;
        sequence.write_all(b"0")?;
        sequence.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
    } else {
        telemetry::last_sequence(dir)?;
    }
    println!(
        "{}",
        STANDARD.encode(signing_key(dir)?.public_key().as_ref())
    );
    Ok(())
}

pub(crate) fn cli() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(2).collect();
    if args.as_slice() == ["_supervise"] {
        return jobs::supervise().map_err(|e| e as Box<dyn std::error::Error>);
    }
    let home = PathBuf::from(env::var_os("HOME").ok_or("node needs HOME")?);
    if !home.is_absolute() {
        return Err("node needs absolute HOME".into());
    }
    let dir = home.join(".local/state/swarmhub-herdr-node");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(command(
            &args,
            &dir,
            &home.join(".local/bin/swarmhub-herdr-node"),
        ))
        .map_err(|e| e as Box<dyn std::error::Error>)
}

async fn command(args: &[String], dir: &Path, exe: &Path) -> Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["init"]=>init(dir),
        ["pin",pem]=>{println!("{}",digest(CertificateDer::from_pem_file(pem)?.as_ref()));Ok(())}
        ["update",manifest,sig,binary]=>updater::apply(dir,exe,manifest,sig,binary).await,
        ["probe",copy]=>probe(Path::new(copy)).await,
        ["check"]=>probe(dir).await,
        [] | ["run"]=>{
            let node=auth::Node::load(dir).await?;
            node.local().await?;
            let listener=tokio::net::TcpListener::bind((node.policy.bind,9443)).await?;
            api::serve(listener,node).await
        }
        _=>Err("usage: swarmhub-herdr node [init | pin CERT.pem | check | run | update MANIFEST SIGNATURE BINARY]".into())
    }
}

async fn probe(dir: &Path) -> Result<()> {
    let node = auth::Node::load(dir).await?;
    node.local().await?;
    let node = std::sync::Arc::new(node);
    node.sample().await?;
    println!("{}", node.hello());
    Ok(())
}
