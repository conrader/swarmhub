use super::*;
use serde::Deserialize;
use serde_json::Value;
use std::{
    ffi::OsStr,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        RootCertStore, ServerConfig,
        client::{WebPkiServerVerifier, danger::ServerCertVerifier},
        pki_types::{PrivateKeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime},
        server::{ParsedCertificate, WebPkiClientVerifier},
    },
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    pub bind: IpAddr,
    pub node_id: String,
    pub server_sha256: String,
    pub expires_at: u64,
    #[serde(default)]
    pub projects: std::collections::BTreeMap<String, projects::Project>,
    #[serde(default)]
    pub lease_limits: std::collections::BTreeMap<String, u32>,
    coordinator: Peer,
    rsi: Option<Peer>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Peer {
    node_id: String,
    sha256: String,
    previous: Option<Previous>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Previous {
    sha256: String,
    until: u64,
}

pub(super) fn tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => u32::from(v) >> 22 == 0x191,
        IpAddr::V6(v) => v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl Policy {
    fn validate(&self) -> Result<()> {
        if !(tailnet(self.bind) || cfg!(test) && self.bind.is_loopback())
            || !valid_id(&self.node_id)
            || self.expires_at <= now()
        {
            return Err("invalid or expired Tailscale enrollment".into());
        }
        // All roles share one uniqueness check, including both rotation slots.
        let mut role_pins = std::collections::HashSet::from([&self.server_sha256]);
        for peer in std::iter::once(&self.coordinator).chain(&self.rsi) {
            if !valid_id(&peer.node_id) {
                return Err("invalid node identity".into());
            }
            if let Some(old) = &peer.previous
                && old.until > now() + 86400
            {
                return Err("rotation overlap exceeds one day".into());
            }
            for pin in std::iter::once(&peer.sha256).chain(peer.previous.iter().map(|p| &p.sha256))
            {
                if pin.len() != 64
                    || !pin
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    || !role_pins.insert(pin)
                {
                    return Err("invalid or duplicate node certificate pin".into());
                }
            }
        }
        Ok(())
    }

    pub(super) fn verify_local(&self, status: &Value) -> Result<()> {
        if status["BackendState"] != "Running"
            || status["Self"]["ID"] != self.node_id
            || !status["Self"]["TailscaleIPs"]
                .as_array()
                .is_some_and(|ips| ips.iter().any(|ip| ip == &self.bind.to_string()))
        {
            return Err("local Tailscale ownership mismatch".into());
        }
        Ok(())
    }

    fn peer(&self, pin: &str) -> Option<(&'static str, &str)> {
        [
            ("coordinator", Some(&self.coordinator)),
            ("rsi", self.rsi.as_ref()),
        ]
        .into_iter()
        .find_map(|(role, p)| {
            let p = p?;
            (p.sha256 == pin
                || p.previous
                    .as_ref()
                    .is_some_and(|old| old.sha256 == pin && now() < old.until))
            .then_some((role, p.node_id.as_str()))
        })
    }
}

pub(super) struct Node {
    pub dir: PathBuf,
    pub policy: Policy,
    pub revision: String,
    pub boot: String,
    pub signing: Ed25519KeyPair,
    pub tls: TlsAcceptor,
    pub ledger: Option<jobs::Ledger>,
    pub counters: super::telemetry::Counters,
    server_spki: SubjectPublicKeyInfoDer<'static>,
    files_digest: String,
}

pub(super) const FILES: [&str; 5] = [
    "policy.json",
    "ca.pem",
    "server.pem",
    "server.key",
    "signing.der",
];
fn snapshot(dir: &Path) -> Result<String> {
    private(dir)?;
    let mut hash = Sha256::new();
    for file in FILES {
        hash.update(Sha256::digest(read(&dir.join(file))?))
    }
    Ok(format!("{:x}", hash.finalize()))
}

impl Node {
    pub async fn load(dir: &Path) -> Result<Self> {
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || Self::load_blocking(&dir)).await?
    }

    fn load_blocking(dir: &Path) -> Result<Self> {
        super::telemetry::last_sequence(dir)?;
        let files_digest = snapshot(dir)?;
        let bytes = read(&dir.join("policy.json"))?;
        let mut policy: Policy = serde_json::from_slice(&bytes)?;
        policy.validate()?;
        let mut paths: Vec<&Path> = Vec::new();
        for (id, project) in &mut policy.projects {
            if !valid_id(id) || id.contains('/') {
                return Err("invalid project id".into());
            }
            let path = project.pin(dir)?;
            if paths
                .iter()
                .any(|other| path.starts_with(other) || other.starts_with(path))
            {
                return Err("overlapping project roots".into());
            }
            paths.push(path);
        }
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&read(&dir.join("ca.pem"))?) {
            roots.add(cert?)?;
        }
        let roots = Arc::new(roots);
        let verifier = WebPkiClientVerifier::builder(roots.clone()).build()?;
        let chain = CertificateDer::pem_slice_iter(&read(&dir.join("server.pem"))?)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let leaf = chain.first().ok_or("missing server certificate")?;
        if digest(leaf.as_ref()) != policy.server_sha256 {
            return Err("server certificate pin mismatch".into());
        }
        WebPkiServerVerifier::builder(roots)
            .build()?
            .verify_server_cert(
                leaf,
                &chain[1..],
                &ServerName::from(policy.bind),
                &[],
                UnixTime::now(),
            )?;
        let server_spki = ParsedCertificate::try_from(leaf)?.subject_public_key_info();
        let key = PrivateKeyDer::from_pem_slice(&read(&dir.join("server.key"))?)?;
        let mut config =
            ServerConfig::builder_with_protocol_versions(&[&tokio_rustls::rustls::version::TLS13])
                .with_client_cert_verifier(verifier)
                .with_single_cert(chain, key)?;
        config.send_tls13_tickets = 0;
        let node = Self {
            dir: dir.into(),
            policy,
            revision: digest(&bytes),
            boot: super::telemetry::boot_id()?,
            signing: signing_key(dir)?,
            tls: TlsAcceptor::from(Arc::new(config)),
            ledger: None,
            counters: Default::default(),
            server_spki,
            files_digest,
        };
        node.current()?;
        Ok(node)
    }

    pub fn client_pin(&self, leaf: &CertificateDer<'_>) -> Result<String> {
        // A second certificate can have a different pin but reuse the server key.
        if ParsedCertificate::try_from(leaf)?.subject_public_key_info() == self.server_spki {
            return Err("client reused server key".into());
        }
        Ok(digest(leaf.as_ref()))
    }

    pub fn current(&self) -> Result<()> {
        if self.policy.expires_at <= now() || snapshot(&self.dir)? != self.files_digest {
            return Err("enrollment changed or expired".into());
        }
        Ok(())
    }

    pub async fn local(&self) -> Result<()> {
        self.current()?;
        #[cfg(test)]
        if self.policy.bind.is_loopback() {
            return Ok(());
        }
        let status = tailscale(&["status", "--json", "--peers=false"]).await?;
        self.policy.verify_local(&status)
    }

    pub async fn authorize(&self, addr: SocketAddr, pin: &str) -> Result<&'static str> {
        let (role, id) = self.policy.peer(pin).ok_or("unrecognized client")?;
        self.local().await?;
        if !(tailnet(addr.ip()) || cfg!(test) && addr.ip().is_loopback()) {
            return Err("non-Tailscale peer".into());
        }
        // Local traffic need not traverse tailscaled. local() just verified
        // the bound IP and stable ID against the running daemon's Self record.
        let matches = if addr.ip() == self.policy.bind {
            id == self.policy.node_id
        } else {
            let who = tailscale(&["whois", "--json", &addr.to_string()]).await?;
            who["Node"]["StableID"] == id
        };
        if !matches {
            return Err("peer identity mismatch".into());
        }
        self.current()?;
        Ok(role)
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn trusted_owner_and_mode(uid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o022 == 0
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn first_executable(paths: &[&str]) -> Option<PathBuf> {
    use rustix::fs::{Access, access};
    paths.iter().find_map(|path| {
        let path = Path::new(path);
        if !path.is_absolute() {
            return None;
        }
        // Check and execute the same resolved path, including its containing directory.
        let resolved = path.canonicalize().ok()?;
        let file = resolved.metadata().ok()?;
        let parent = resolved.parent()?.metadata().ok()?;
        (file.is_file()
            && trusted_owner_and_mode(file.uid(), file.mode())
            && trusted_owner_and_mode(parent.uid(), parent.mode())
            && access(&resolved, Access::EXEC_OK).is_ok())
        .then_some(resolved)
    })
}

pub(super) fn tailscale_command_for(
    cli: impl AsRef<OsStr>,
    args: &[&str],
    is_macos: bool,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(cli);
    cmd.env_clear();
    if is_macos {
        // Tailscale.app can launch its GUI without this explicit CLI switch.
        cmd.env("TAILSCALE_BE_CLI", "1");
    }
    cmd.args(args).kill_on_drop(true);
    cmd
}

async fn tailscale(args: &[&str]) -> Result<Value> {
    #[cfg(target_os = "macos")]
    let cli = first_executable(&[
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/usr/local/bin/tailscale",
    ])
    .ok_or("no executable Tailscale CLI in trusted locations")?;
    #[cfg(not(target_os = "macos"))]
    let cli = "/usr/bin/tailscale";
    let out = tokio::time::timeout(
        Duration::from_secs(3),
        tailscale_command_for(cli, args, cfg!(target_os = "macos")).output(),
    )
    .await??;
    if !out.status.success() {
        return Err("Tailscale lookup failed".into());
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}
