//! Pinned provider artifacts. Update the version and corresponding published digests together.
use super::{Places, Program, Stop, executable, setting, valid_ai};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256, Sha512};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_ARTIFACT: u64 = 512 * 1024 * 1024;
const CLAUDE_VERSION: &str = "2.1.337";
const CODEX_VERSION: &str = "0.174.0";
const OPENCODE_VERSION: &str = "2.3.2";
const ANTIGRAVITY_BUILD: &str = "1.5.25-4542227695927296";

enum Integrity {
    Sha256(&'static str),
    Sha512(&'static str),
    Sha512Hex(&'static str),
}

struct Artifact {
    url: String,
    integrity: Integrity,
    member: Option<String>,
}

pub(super) struct Plan {
    artifact: Artifact,
    destination: PathBuf,
}

fn artifact(id: &str, os: &str, arch: &str, musl: bool) -> Option<Artifact> {
    let (platform, checksum) = match (id, os, arch, musl) {
        // downloads.claude.ai/claude-code-releases/2.1.337/manifest.json
        ("claude", "macos", "aarch64", _) => ("darwin-arm64", "75b51a9f6ec341865954479a8ea2096e4831222816712b51bb32ace1ee45657f"),
        ("claude", "macos", "x86_64", _) => ("darwin-x64", "c42fbaf51be2563b983cc7ec7926688fa1dc994857c1c550220b0099fcdf4d8f"),
        ("claude", "linux", "aarch64", false) => ("linux-arm64", "1159d8c5981163c3c988f8f543f0314ae2decee19d9c97926bad203ce93fb5ca"),
        ("claude", "linux", "x86_64", false) => ("linux-x64", "e102f5752019657477a0f39f9c8eed2bab7bf99e6adbbe4be10f939a8990e282"),
        ("claude", "linux", "aarch64", true) => ("linux-arm64-musl", "7ba572ed08c0ff12023ac1e21a5f774b2a6b07b092594514b7e6ba03c53b017d"),
        ("claude", "linux", "x86_64", true) => ("linux-x64-musl", "cd423eaa2cbb6d52e20439213bb2c8828676bd4caad652f824b8b931f157470e"),
        // github.com/openai/codex/releases/tag/rust-v0.174.0
        ("codex", "macos", "aarch64", _) => ("aarch64-apple-darwin", "129aec211a2fcaffc7292fca4b7d9a413daa87b1cb562b83b31ed3058bb222d0"),
        ("codex", "macos", "x86_64", _) => ("x86_64-apple-darwin", "aa52912c59d71e6bfd61ec8af2b5da193a36a333fb54bb81cc2a51da45d5957c"),
        ("codex", "linux", "aarch64", _) => ("aarch64-unknown-linux-musl", "0e9d1672dababe7ff0acdb78126d44faefaba7481805e7f1adad6f96e371275f"),
        ("codex", "linux", "x86_64", _) => ("x86_64-unknown-linux-musl", "f724403204e9c42ce4d4f7d4a3de15b1d7aadb267cd0dd86e1f8d6e6da54aca1"),
        // github.com/anomalyco/opencode/blob/v2.3.2/install selects these platform npm packages.
        ("opencode", "macos", "aarch64", _) => ("darwin-arm64", "cYrIzW8CvYc52INFA/cXmw7U2mk+JNWaV+olH7AflYqa/5srSrA/hbLwF7G1N4QTRMtOFrmeTM0LVN81q396sg=="),
        ("opencode", "macos", "x86_64", _) => ("darwin-x64-baseline", "3jFsRoamhPAzMEzhIDDWteqElOlfW45jnP/5JKKQcQXsCEZ9WDMz8XzDzOaO7xInsCY0XDaUhEF2HrvP5iTIWw=="),
        ("opencode", "linux", "aarch64", false) => ("linux-arm64", "t44ZuW5CKaWiRSp4gWUDurMf4edyXw/SmUty1pRi827zda0T2RatKWj4LnMUewNCL05COLB1Ppg8RWicswhFaQ=="),
        ("opencode", "linux", "x86_64", false) => ("linux-x64-baseline", "c8f1PimJ0dtKcF1sF7I+BSsySOH6HzmELqEfDTduzqBG2OzBH6g1sPwC/R5LhTf6kfG7FeLH5UFr9ZTTlcRdEw=="),
        ("opencode", "linux", "aarch64", true) => ("linux-arm64-musl", "g25SO2YjCaPxwjVu72K4MAzvQPgZtzOLtmEZM+YuJZfcMSiZ7gQvOaWqFaH9+4DqC8X1Qb+4Vd2AQMI1ruxg5A=="),
        ("opencode", "linux", "x86_64", true) => ("linux-x64-baseline-musl", "7i2d0bUI87QHZYYvcc8VE1kKWXESPgKziQHotKs9lnFZC8jsuTNgCY1x2YpgOy38zqPVxeFagF5pzoSCwn+mfw=="),
        // antigravity.google/cli/install.sh manifests for Antigravity CLI 1.5.25
        ("antigravity", "macos", "aarch64", _) => ("darwin-arm/cli_mac_arm64.tar.gz", "e007426b67a3fbff14bd954c1061cb839b3229562731a5a4968448bddcf4a68c0d6d55e5ed6de0bbf049673e31a4fd3b50522848b6e0c142996ed79352c2e40a"),
        ("antigravity", "macos", "x86_64", _) => ("darwin-x64/cli_mac_x64.tar.gz", "243220c0275aa4349300cbbe9e59da3ed0eb60c753d0acaada777aa5bfe5862a03cc883df19e2cd126ed3e537d10faf1d38681ec61cb0e4edf278fb6300ccac5"),
        ("antigravity", "linux", "aarch64", false) => ("linux-arm/cli_linux_arm64.tar.gz", "dc0b974affde9623b159eec34d72fd48f0d220538a7fa60c68ff78615e65b732a3e02069f0c46c3c7d25493a19f9a6da6fe60dd71d35dc3eb1dc5718b747d446"),
        ("antigravity", "linux", "x86_64", false) => ("linux-x64/cli_linux_x64.tar.gz", "b14aeb6be86ba4111ed327e18c6b7b624bb17d34dbf9d72b9e3abb77af7caf1108a45fe6f480764f1e95adeb684bc4112642bc0ce4d5a7637a6eef74edf85e0a"),
        ("antigravity", "linux", "aarch64", true) => ("linux-arm-musl/cli_linux_arm64_musl.tar.gz", "cb8e95157889f8b38b32eaa75b530473e602cdc800b7026ca30aae31fe3acd0ccfe7ad4f77f682350455f9507756811fe83d6835e7198eb89109cef1bf250195"),
        ("antigravity", "linux", "x86_64", true) => ("linux-x64-musl/cli_linux_x64_musl.tar.gz", "2b61481376d21aae1bd1f940b23b10a84aa7c123e7fd6c07983b9de1899969eabdc1a19a480d4aa94a30eed02ab7f4a6eefae5922c67f486aea93fb8b5f8820a"),
        _ => return None,
    };
    Some(match id {
        "claude" => Artifact {
            url: format!("https://downloads.claude.ai/claude-code-releases/{CLAUDE_VERSION}/{platform}/claude"),
            integrity: Integrity::Sha256(checksum),
            member: None,
        },
        "codex" => Artifact {
            url: format!("https://github.com/openai/codex/releases/download/rust-v{CODEX_VERSION}/codex-{platform}.tar.gz"),
            integrity: Integrity::Sha256(checksum),
            member: Some(format!("codex-{platform}")),
        },
        "antigravity" => Artifact {
            url: format!("https://storage.googleapis.com/antigravity-public/antigravity-cli/{ANTIGRAVITY_BUILD}/{platform}"),
            integrity: Integrity::Sha512Hex(checksum),
            member: Some("antigravity".into()),
        },
        _ => Artifact {
            url: format!("https://registry.npmjs.org/@opencode/cli-{platform}/-/cli-{platform}-{OPENCODE_VERSION}.tgz"),
            integrity: Integrity::Sha512(checksum),
            member: Some("package/bin/opencode".into()),
        },
    })
}

pub(super) fn plan(places: &Places, program: &Program, folders: &[PathBuf], candidate: Option<&Path>) -> Option<Plan> {
    let artifact = artifact(program.id, std::env::consts::OS, std::env::consts::ARCH, cfg!(target_env = "musl"))?;
    if setting(super::override_name(program)).is_some()
        || !executable(Path::new("/usr/bin/curl"))
        || (artifact.member.is_some() && !executable(Path::new("/usr/bin/tar")))
    {
        return None;
    }
    let folder = places.home.join(".local/bin");
    if !folders.contains(&folder) {
        return None;
    }
    // A V1 opencode can coexist with the new executable, which the wrapper resolves as opencode2.
    let name = if program.id == "opencode" { "opencode2" } else { program.bin };
    if candidate.is_some_and(|path| program.id != "opencode" || path.file_name().and_then(|name| name.to_str()) != Some("opencode")) {
        return None;
    }
    let destination = folder.join(name);
    if !matches!(destination.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    Some(Plan { artifact, destination })
}

fn verified(path: &Path, expected: &Integrity) -> io::Result<bool> {
    fn hash<D: Digest>(path: &Path) -> io::Result<D> {
        let mut file = fs::File::open(path)?;
        if file.metadata()?.len() > MAX_ARTIFACT {
            return Err(io::Error::other("AI artifact exceeded the download limit"));
        }
        let mut hash = D::new();
        let mut buffer = [0; 64 * 1024];
        let mut remaining = MAX_ARTIFACT;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                return Ok(hash);
            }
            remaining = remaining.checked_sub(count as u64)
                .ok_or_else(|| io::Error::other("AI artifact exceeded the download limit"))?;
            hash.update(&buffer[..count]);
        }
    }
    Ok(match expected {
        Integrity::Sha256(expected) => format!("{:x}", hash::<Sha256>(path)?.finalize()) == *expected,
        Integrity::Sha512(expected) => STANDARD.encode(hash::<Sha512>(path)?.finalize()) == *expected,
        Integrity::Sha512Hex(expected) => format!("{:x}", hash::<Sha512>(path)?.finalize()) == *expected,
    })
}

pub(super) fn install(plan: Plan, program: &Program, folders: &[PathBuf]) -> Result<(), Stop> {
    let fail = |what: &str| Stop::new("ai_install", format!("Could not install {}: {what}. {}", program.full, program.how));
    let folder = plan.destination.parent().ok_or_else(|| fail("the destination is unavailable"))?;
    fs::create_dir_all(folder).map_err(|_| fail("the user’s bin folder could not be created"))?;
    let staging = tempfile::tempdir_in(folder).map_err(|_| fail("a private staging folder could not be created"))?;
    let download = staging.path().join("download");
    let download_path = download.to_str().ok_or_else(|| fail("the download path is unreadable"))?;
    let size = MAX_ARTIFACT.to_string();
    let arguments = super::words(&[
        "--disable", "--fail", "--silent", "--show-error", "--location", "--proto", "=https",
        "--proto-redir", "=https", "--max-filesize", &size, "--output", download_path, &plan.artifact.url,
    ]);
    if !crate::skillshare::run_in(Path::new("/usr/bin/curl"), &arguments, &[], Duration::from_secs(600),
        staging.path(), Some(MAX_ARTIFACT)).is_ok_and(|run| run.ok) {
        return Err(fail("the official download failed"));
    }
    if !verified(&download, &plan.artifact.integrity).unwrap_or(false) {
        return Err(fail("the download did not match the pinned checksum"));
    }
    stage_and_publish(&plan, program, folders, staging.path())
}

fn stage_and_publish(plan: &Plan, program: &Program, folders: &[PathBuf], staging: &Path) -> Result<(), Stop> {
    let fail = |what: &str| Stop::new("ai_install", format!("Could not install {}: {what}. {}", program.full, program.how));
    let download = staging.join("download");
    let binary = staging.join(plan.destination.file_name().unwrap_or_default());
    if let Some(member) = &plan.artifact.member {
        let download_path = download.to_str().ok_or_else(|| fail("the download path is unreadable"))?;
        let target = staging.join(member);
        if !crate::skillshare::run_in(Path::new("/usr/bin/tar"), &super::words(&["-xzf", download_path, "--", member]),
            &[("TAR_OPTIONS", "")], Duration::from_secs(60), staging, Some(MAX_ARTIFACT)).is_ok_and(|run| run.ok)
            || !target.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
        {
            return Err(fail("the official archive did not contain its executable"));
        }
        fs::rename(target, &binary).map_err(|_| fail("the executable could not be staged"))?;
    } else {
        fs::rename(download, &binary).map_err(|_| fail("the executable could not be staged"))?;
    }
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).map_err(|_| fail("the executable could not be enabled"))?;
    if !valid_ai(program, &binary, folders) {
        return Err(fail("the verified executable could not report a supported version"));
    }
    fs::hard_link(&binary, &plan.destination).map_err(|_| fail("the executable could not be placed without overwriting an existing file"))?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_platforms_use_pinned_native_executables() {
        for (os, musl) in [("macos", false), ("linux", false), ("linux", true)] {
            for arch in ["aarch64", "x86_64"] {
                let claude = artifact("claude", os, arch, musl).unwrap();
                assert!(claude.url.ends_with("/claude") && claude.member.is_none());
                assert!(matches!(claude.integrity, Integrity::Sha256(hash) if hash.len() == 64));
                let codex = artifact("codex", os, arch, musl).unwrap();
                assert!(codex.url.ends_with(&format!("{}.tar.gz", codex.member.unwrap())));
                assert!(matches!(codex.integrity, Integrity::Sha256(hash) if hash.len() == 64));
                let opencode = artifact("opencode", os, arch, musl).unwrap();
                assert!(opencode.url.ends_with("-2.3.2.tgz"));
                assert_eq!(opencode.member.as_deref(), Some("package/bin/opencode"));
                assert!(matches!(opencode.integrity, Integrity::Sha512(hash) if STANDARD.decode(hash).unwrap().len() == 64));
                let antigravity = artifact("antigravity", os, arch, musl).unwrap();
                assert!(antigravity.url.ends_with(".tar.gz"));
                assert_eq!(antigravity.member.as_deref(), Some("antigravity"));
                assert!(matches!(antigravity.integrity, Integrity::Sha512Hex(hash) if hash.len() == 128));
            }
        }
        assert!(artifact("claude", "linux", "powerpc", false).is_none());
        assert!(artifact("antigravity", "linux", "powerpc", false).is_none());
    }

    #[test]
    fn codex_fixture_archive_publishes_only_the_versioned_executable_without_clobbering() {
        let root = tempfile::tempdir().unwrap();
        let program = super::super::ai_program("codex").unwrap();
        let artifact = artifact("codex", "linux", "x86_64", false).unwrap();
        let member = artifact.member.as_deref().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let fixture = b"#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho codex-cli 0.174.0\n";
        fs::write(source.join(member), fixture).unwrap();
        fs::write(source.join("unrelated"), b"keep in archive").unwrap();
        let staging = root.path().join("staging");
        fs::create_dir(&staging).unwrap();
        let archive = staging.join("download");
        let archive_fixture = || {
            assert!(std::process::Command::new("/usr/bin/tar")
                .env_remove("TAR_OPTIONS")
                .current_dir(&source)
                .arg("-czf").arg(&archive).arg(member).arg("unrelated")
                .status().unwrap().success());
        };
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let destination = bin.join("codex");
        let folders = [bin.clone()];

        archive_fixture();
        let plan = Plan {
            artifact: super::artifact("codex", "linux", "x86_64", false).unwrap(),
            destination: destination.clone(),
        };
        stage_and_publish(&plan, program, &folders, &staging).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), fixture);
        assert!(executable(&destination));
        assert_eq!(fs::read_dir(&bin).unwrap().count(), 1);
        assert!(!staging.join("unrelated").exists());

        fs::remove_file(staging.join("codex")).unwrap();
        fs::write(source.join(member), b"#!/bin/sh\necho codex-cli 9.9.9\n").unwrap();
        archive_fixture();
        let error = stage_and_publish(&plan, program, &folders, &staging).unwrap_err();
        assert!(error.message.contains("without overwriting"));
        assert_eq!(fs::read(&destination).unwrap(), fixture);
    }

    #[test]
    fn antigravity_fixture_archive_publishes_agy_executable() {
        let root = tempfile::tempdir().unwrap();
        let program = super::super::ai_program("antigravity").unwrap();
        let artifact = artifact("antigravity", "linux", "x86_64", false).unwrap();
        let member = artifact.member.as_deref().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let fixture = b"#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho 1.5.25\n";
        fs::write(source.join(member), fixture).unwrap();
        let staging = root.path().join("staging");
        fs::create_dir(&staging).unwrap();
        let archive = staging.join("download");
        assert!(std::process::Command::new("/usr/bin/tar")
            .env_remove("TAR_OPTIONS")
            .current_dir(&source)
            .arg("-czf").arg(&archive).arg(member)
            .status().unwrap().success());
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let destination = bin.join("agy");
        let folders = [bin.clone()];

        let plan = Plan { artifact, destination: destination.clone() };
        stage_and_publish(&plan, program, &folders, &staging).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), fixture);
        assert!(executable(&destination));
    }

    #[test]
    fn changed_bytes_fail_both_integrity_checks() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"abc").unwrap();
        let sha256 = Integrity::Sha256("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let sha512 = Integrity::Sha512("3a81oZNherrMQXNJriBBMRLm+k6JqX6iCp7u5ktV05ohkpkqJ0/BqDa6PCOj/uu9RU1EI2Q86A4qmslPpUyknw==");
        let sha512_hex = Integrity::Sha512Hex("ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f");
        for checksum in [&sha256, &sha512, &sha512_hex] {
            assert!(verified(file.path(), checksum).unwrap());
        }
        fs::write(file.path(), b"changed").unwrap();
        for checksum in [&sha256, &sha512, &sha512_hex] {
            assert!(!verified(file.path(), checksum).unwrap());
        }
    }
}
