//! Independent upgrade-surviving session holder (`swarmhub-herdr holder ...`).
//!
//! Runs as a small, separately supervised process (launchd agent / systemd user unit)
//! with zero workspace database, zero HTTP/network listener, and zero Core dependency.
//! Owns child PTY masters and private stdio pipes across `swarmhub-herdr` upgrades
//! and rollbacks.

// Stage A ships the standalone holder module, CLI, and client; Stage B wires
// `SessionBackend` canary routing and the 20-upgrade/5-rollback soak harness.
#![allow(dead_code)]

pub(crate) mod auth;
pub(crate) mod client;
pub(crate) mod process;
pub(crate) mod protocol;
pub(crate) mod ring;
pub(crate) mod server;

#[cfg(test)]
mod tests;

use auth::bind_private_socket;
use client::HolderClient;
use serde_json::json;
use server::{HolderConfig, HolderServer};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::watch;

pub(crate) const DEFAULT_LAUNCHD_LABEL: &str = "com.swarmhub.herdr.holder";
pub(crate) const SOCKET_ENV: &str = "SWARMHUB_HOLDER_SOCKET";
pub(crate) const STATE_DIR_ENV: &str = "SWARMHUB_HOLDER_STATE_DIR";
/// The logs of the holder under launchd. systemd keeps them in its journal.
pub(crate) const STDOUT_LOG: &str = "holder-stdout.log";
pub(crate) const STDERR_LOG: &str = "holder-stderr.log";

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

/// Resolve the default holder state directory (`0700`):
/// `$SWARMHUB_HOLDER_STATE_DIR`, else `$XDG_STATE_HOME/swarmhub-herdr-holder`,
/// else `$HOME/.local/state/swarmhub-herdr-holder`.
pub(crate) fn default_state_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(dir) = env::var_os(STATE_DIR_ENV) {
        let path = PathBuf::from(dir);
        if !path.is_absolute() {
            return Err(format!("{STATE_DIR_ENV} must be an absolute path").into());
        }
        return Ok(path);
    }
    if let Some(xdg) = env::var_os("XDG_STATE_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Ok(path.join("swarmhub-herdr-holder"));
        }
    }
    let home = PathBuf::from(env::var_os("HOME").ok_or("holder requires HOME")?);
    if !home.is_absolute() {
        return Err("holder requires absolute HOME".into());
    }
    Ok(home.join(".local/state/swarmhub-herdr-holder"))
}

/// Resolve the default holder Unix domain socket path:
/// `$SWARMHUB_HOLDER_SOCKET`, else `<state_dir>/holder.sock`.
pub(crate) fn default_socket_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(sock) = env::var_os(SOCKET_ENV) {
        let path = PathBuf::from(sock);
        if !path.is_absolute() {
            return Err(format!("{SOCKET_ENV} must be an absolute path").into());
        }
        return Ok(path);
    }
    Ok(default_state_dir()?.join("holder.sock"))
}

/// Render a standalone launchd agent plist for independent supervision of the holder. Its logs go next to the socket,
/// into the private state directory. launchd creates the files, but not the directory.
pub(crate) fn render_launchd_plist(label: &str, bin: &Path, socket: &Path) -> String {
    let bin_s = xml_escape(&bin.to_string_lossy());
    let sock_s = xml_escape(&socket.to_string_lossy());
    let label_s = xml_escape(label);
    let stdout_s = xml_escape(&socket.with_file_name(STDOUT_LOG).to_string_lossy());
    let stderr_s = xml_escape(&socket.with_file_name(STDERR_LOG).to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label_s}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin_s}</string>
    <string>holder</string>
    <string>run</string>
    <string>--socket</string>
    <string>{sock_s}</string>
  </array>
  <key>KeepAlive</key>
  <true/>
  <key>RunAtLoad</key>
  <true/>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>{stdout_s}</string>
  <key>StandardErrorPath</key>
  <string>{stderr_s}</string>
</dict>
</plist>
"#
    )
}

/// Render a standalone systemd user unit for independent supervision of the holder.
pub(crate) fn render_systemd_unit(bin: &Path, socket: &Path) -> String {
    format!(
        r#"[Unit]
Description=SwarmHub Herdr Upgrade-Surviving Session Holder
After=default.target

[Service]
Type=simple
ExecStart={bin} holder run --socket {sock}
Restart=always
RestartSec=2
UMask=0077
KillMode=process

[Install]
WantedBy=default.target
"#,
        bin = systemd_quote(&bin.to_string_lossy()),
        sock = systemd_quote(&socket.to_string_lossy()),
    )
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn systemd_quote(input: &str) -> String {
    if input
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        input.to_owned()
    } else {
        format!("\"{}\"", input.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

const USAGE: &str = "Usage:
  swarmhub-herdr holder run [--socket PATH]
  swarmhub-herdr holder status [--socket PATH]
  swarmhub-herdr holder print-unit [--platform macos|linux] [--label LABEL] [--socket PATH] [--bin PATH]";

/// Independent CLI entrypoint for `swarmhub-herdr holder ...`.
/// Invoked before workspace/Core initialization using a single-threaded Tokio runtime
/// for minimal RSS footprint.
pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(2).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }

    match args[0].as_str() {
        "run" => {
            let socket = parse_opt(&args[1..], "--socket")?
                .map(PathBuf::from)
                .map_or_else(default_socket_path, Ok)?;
            run_server(&socket)
        }
        "status" => {
            let socket = parse_opt(&args[1..], "--socket")?
                .map(PathBuf::from)
                .map_or_else(default_socket_path, Ok)?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let mut client = HolderClient::connect(&socket, "holder-cli-status", None).await?;
                let hello = client.hello_info().clone();
                let status = client.status().await?;
                let list = client.list().await?;
                let _ = client.detach().await;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "hello": hello,
                        "status": status,
                        "sessions": list.sessions,
                    }))?
                );
                Ok::<_, Box<dyn std::error::Error>>(())
            })
        }
        "print-unit" => {
            let platform = parse_opt(&args[1..], "--platform")?
                .unwrap_or_else(|| if cfg!(target_os = "macos") { "macos".into() } else { "linux".into() });
            let label = parse_opt(&args[1..], "--label")?
                .unwrap_or_else(|| DEFAULT_LAUNCHD_LABEL.into());
            let socket = parse_opt(&args[1..], "--socket")?
                .map(PathBuf::from)
                .map_or_else(default_socket_path, Ok)?;
            let bin = parse_opt(&args[1..], "--bin")?
                .map(PathBuf::from)
                .unwrap_or_else(|| env::current_exe().unwrap_or_else(|_| PathBuf::from("swarmhub-herdr")));
            match platform.as_str() {
                "macos" | "launchd" => {
                    if let Some(folder) = socket
                        .parent()
                        .filter(|folder| !folder.as_os_str().is_empty() && !folder.is_dir())
                    {
                        eprintln!(
                            "Create {} with mode 0700 before you load this plist: launchd cannot open the holder's logs without it.",
                            folder.display()
                        );
                    }
                    print!("{}", render_launchd_plist(&label, &bin, &socket));
                }
                "linux" | "systemd" => print!("{}", render_systemd_unit(&bin, &socket)),
                other => return Err(format!("unsupported platform '{other}'; use macos or linux").into()),
            }
            Ok(())
        }
        other => Err(format!("unknown holder subcommand '{other}'\n{USAGE}").into()),
    }
}

fn parse_opt(args: &[String], flag: &str) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("missing value for {flag}"))?;
            return Ok(Some(val.clone()));
        }
        if let Some(val) = args[i].strip_prefix(&format!("{flag}=")) {
            return Ok(Some(val.to_owned()));
        }
        i += 1;
    }
    Ok(None)
}

fn run_server(socket: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if !socket.is_absolute() {
        return Err("holder socket path must be absolute".into());
    }
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    // SAFETY: handler only stores to an AtomicBool (async-signal-safe).
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let listener = bind_private_socket(socket)?;
        let server = HolderServer::new(HolderConfig::default())?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let watcher = tokio::spawn(async move {
            loop {
                if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                    let _ = shutdown_tx.send(true);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        let result = server.serve(listener, shutdown_rx).await;
        watcher.abort();
        let _ = fs::remove_file(socket);
        result.map_err(|e| e.into())
    })
}
