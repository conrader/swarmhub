//! Verifies that agent lifecycle hooks (`UserPromptSubmit`, `Stop`, etc.) were invoked
//! by the root interactive agent process owned by this SwarmHub launch, rather than by a
//! child agent process (such as `agy -p` or `claude -p`) spawned inside the bot's shell
//! that inherited `SWARMHUB_JOURNAL`, `SWARMHUB_LAUNCH_KEY`, and workspace env vars.

use std::{
    collections::HashSet,
    env,
    ffi::OsString,
    path::Path,
    process::Command,
};

const MAX_ANCESTOR_DEPTH: usize = 64;

const SHELL_AND_UTIL_NAMES: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "ksh", "csh", "tcsh", "env",
];

const JS_RUNTIMES: &[&str] = &["node", "nodejs", "bun", "deno"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub tty: Option<String>,
    pub comm: String,
    pub args: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentMatcher {
    names: Vec<String>,
    match_js_runtime: bool,
    js_path_marker: Option<&'static str>,
}

impl AgentMatcher {
    pub(crate) fn antigravity(bin_env: Option<OsString>) -> Self {
        let mut names = vec![
            "agy".to_owned(),
            "antigravity".to_owned(),
            "antigravity-cli".to_owned(),
        ];
        push_custom_bin_name(&mut names, bin_env);
        Self {
            names,
            match_js_runtime: false,
            js_path_marker: None,
        }
    }

    pub(crate) fn claude(bin_env: Option<OsString>) -> Self {
        let mut names = vec!["claude".to_owned()];
        push_custom_bin_name(&mut names, bin_env);
        Self {
            names,
            match_js_runtime: true,
            js_path_marker: Some("claude-code"),
        }
    }

    pub(crate) fn matches(&self, info: &ProcessInfo) -> bool {
        if let Some(base) = comm_basename(&info.comm) {
            if self.matches_name(base) {
                return true;
            }
            if self.match_js_runtime
                && is_js_runtime(base)
                && let Some(args) = info.args.as_deref()
            {
                return self.matches_js_args(args);
            }
        }
        false
    }

    fn matches_name(&self, name: &str) -> bool {
        self.names.iter().any(|candidate| candidate.eq_ignore_ascii_case(name))
    }

    fn matches_js_args(&self, args: &str) -> bool {
        // Skip argv[0] (the JS runtime) and leading runtime flags (`--max-old-space-size=...`, etc.)
        // to inspect only the entrypoint script path, not arbitrary prompt arguments.
        let mut tokens = args.split_whitespace();
        let Some(_runtime) = tokens.next() else {
            return false;
        };
        for token in tokens {
            if token == "--" {
                continue;
            }
            if token.starts_with('-') {
                continue;
            }
            if let Some(base) = comm_basename(token)
                && self.matches_name(base)
            {
                return true;
            }
            if let Some(marker) = self.js_path_marker
                && token.to_ascii_lowercase().contains(marker)
            {
                return true;
            }
            // Only examine the script entrypoint itself.
            return false;
        }
        false
    }
}

fn push_custom_bin_name(names: &mut Vec<String>, bin_env: Option<OsString>) {
    let Some(raw) = bin_env else {
        return;
    };
    let Some(base) = Path::new(&raw)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.trim_start_matches('-'))
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if SHELL_AND_UTIL_NAMES
        .iter()
        .any(|shell| shell.eq_ignore_ascii_case(base))
    {
        return;
    }
    if !names.iter().any(|existing| existing.eq_ignore_ascii_case(base)) {
        names.push(base.to_owned());
    }
}

fn comm_basename(comm: &str) -> Option<&str> {
    let trimmed = comm.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed);
    let clean = name.trim_start_matches('-');
    (!clean.is_empty()).then_some(clean)
}

fn is_js_runtime(basename: &str) -> bool {
    JS_RUNTIMES
        .iter()
        .any(|rt| rt.eq_ignore_ascii_case(basename))
}

/// Normalizes a TTY path or `ps` TTY column (`"/dev/ttys013"` -> `Some("ttys013")`,
/// `"/dev/pts/3"` -> `Some("pts/3")`, `"??"` / `"?"` / `"-"` -> `None`).
pub(crate) fn normalize_tty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "?" | "??" | "-") {
        return None;
    }
    let short = trimmed.strip_prefix("/dev/").unwrap_or(trimmed);
    (!short.is_empty()).then(|| short.to_owned())
}

/// Parses an optional `SWARMHUB_*_ROOT_PID` env var.
/// - Missing or blank -> `Ok(None)` (pre-upgrade launch or direct unit test).
/// - Valid positive `u32` -> `Ok(Some(pid))`.
/// - Malformed / zero / non-UTF8 -> `Err(())` (reject).
pub(crate) fn parse_root_pid(raw: Option<OsString>) -> Result<Option<u32>, ()> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let Some(text) = raw.to_str() else {
        return Err(());
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.parse::<u32>() {
        Ok(pid) if pid > 0 => Ok(Some(pid)),
        _ => Err(()),
    }
}

fn split_ws_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let idx = s.find(char::is_whitespace)?;
    Some((&s[..idx], &s[idx..]))
}

/// Parses a single line of `ps -ww -o pid=,ppid=,tty=,comm=`.
/// Because `comm=` is the final column, spaces inside paths (e.g. `Herdr Core.app`) are preserved.
pub(crate) fn parse_ps_line(line: &str) -> Option<ProcessInfo> {
    let (pid_str, rest) = split_ws_token(line)?;
    let (ppid_str, rest) = split_ws_token(rest)?;
    let (tty_str, rest) = split_ws_token(rest)?;
    let comm = rest.trim();
    if comm.is_empty() {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    let ppid = ppid_str.parse::<u32>().ok()?;
    Some(ProcessInfo {
        pid,
        ppid,
        tty: normalize_tty(tty_str),
        comm: comm.to_owned(),
        args: None,
    })
}

/// Pure verification over a process ancestor list ordered from nearest parent to init.
///
/// Rejects (`false`) when:
/// 1. Two or more ancestors match the agent binary (nested agent inside agent).
/// 2. `expected_root_pid` is set and the nearest matching agent ancestor's PID differs from
///    `expected_root_pid` (or, if no ancestor matched by binary name, `expected_root_pid` is not
///    present in the ancestry at all).
/// 3. `expected_tty` is set (normalized, e.g. `ttys013` or `pts/3`) and the owning agent
///    ancestor has a different (or missing) controlling TTY.
pub(crate) fn verify_ancestry(
    ancestors: &[ProcessInfo],
    expected_root_pid: Option<u32>,
    expected_tty: Option<&str>,
    matcher: &AgentMatcher,
) -> bool {
    if ancestors.is_empty() {
        return expected_root_pid.is_none();
    }
    let matching: Vec<&ProcessInfo> = ancestors
        .iter()
        .filter(|proc| matcher.matches(proc))
        .collect();
    if matching.len() >= 2 {
        return false;
    }
    let nearest = matching.first().copied();
    if let Some(root_pid) = expected_root_pid {
        match nearest {
            Some(agent) => {
                if agent.pid != root_pid {
                    return false;
                }
            }
            None => {
                if !ancestors.iter().any(|proc| proc.pid == root_pid) {
                    return false;
                }
            }
        }
    }
    if let Some(tty) = expected_tty.and_then(normalize_tty) {
        let target = nearest.or_else(|| {
            expected_root_pid.and_then(|rp| ancestors.iter().find(|proc| proc.pid == rp))
        });
        match target {
            Some(proc) => {
                if proc.tty.as_deref() != Some(tty.as_str()) {
                    return false;
                }
            }
            None => {
                if !ancestors
                    .iter()
                    .any(|proc| proc.tty.as_deref() == Some(tty.as_str()))
                {
                    return false;
                }
            }
        }
    }
    true
}

fn run_ps(args: &[&str]) -> Option<String> {
    let output = Command::new("ps")
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn read_process_info(pid: u32, fetch_js_args: bool) -> Option<ProcessInfo> {
    let pid_arg = pid.to_string();
    let stdout = run_ps(&["-ww", "-o", "pid=,ppid=,tty=,comm=", "-p", &pid_arg])
        .or_else(|| run_ps(&["-o", "pid=,ppid=,tty=,comm=", "-p", &pid_arg]))?;
    let mut info = stdout.lines().find_map(parse_ps_line)?;
    if info.pid != pid {
        return None;
    }
    if fetch_js_args
        && comm_basename(&info.comm).is_some_and(is_js_runtime)
        && let Some(args_out) = run_ps(&["-ww", "-o", "args=", "-p", &pid_arg])
            .or_else(|| run_ps(&["-o", "args=", "-p", &pid_arg]))
    {
        let trimmed = args_out.trim();
        if !trimmed.is_empty() {
            info.args = Some(trimmed.to_owned());
        }
    }
    Some(info)
}

/// Walks parent PIDs starting from `start_pid` up to PID 1 using a single `ps` snapshot.
pub(crate) fn collect_ancestors(start_pid: u32, fetch_js_args: bool) -> Vec<ProcessInfo> {
    let table: Option<std::collections::HashMap<u32, ProcessInfo>> = run_ps(&["-ww", "-axo", "pid=,ppid=,tty=,comm="])
        .or_else(|| run_ps(&["-axo", "pid=,ppid=,tty=,comm="]))
        .map(|stdout| {
            stdout
                .lines()
                .filter_map(parse_ps_line)
                .map(|info| (info.pid, info))
                .collect()
        });
    let mut ancestors = Vec::new();
    let mut seen = HashSet::new();
    let mut current = start_pid;
    while current > 1 && ancestors.len() < MAX_ANCESTOR_DEPTH && seen.insert(current) {
        let mut info = match table.as_ref().and_then(|map| map.get(&current).cloned()) {
            Some(found) => found,
            None => match read_process_info(current, fetch_js_args) {
                Some(found) => found,
                None => break,
            },
        };
        if fetch_js_args
            && info.args.is_none()
            && comm_basename(&info.comm).is_some_and(is_js_runtime)
            && let Some(args_out) = run_ps(&["-ww", "-o", "args=", "-p", &current.to_string()])
                .or_else(|| run_ps(&["-o", "args=", "-p", &current.to_string()]))
        {
            let trimmed = args_out.trim();
            if !trimmed.is_empty() {
                info.args = Some(trimmed.to_owned());
            }
        }
        let next = info.ppid;
        ancestors.push(info);
        if next == 0 || next == current {
            break;
        }
        current = next;
    }
    ancestors
}

/// Live guard called from hook entrypoints (`antigravity-session`, `antigravity-reply`,
/// `capture-claude-reply`, etc.).
pub(crate) fn verify_current_process(
    root_pid_env: &str,
    expected_tty: Option<&str>,
    matcher: &AgentMatcher,
) -> bool {
    let Ok(expected_root_pid) = parse_root_pid(env::var_os(root_pid_env)) else {
        return false;
    };
    // SAFETY: `getppid` is an infallible POSIX syscall with no preconditions.
    let ppid = unsafe { libc::getppid() };
    if ppid <= 1 {
        // An orphaned hook reparented directly to init cannot belong to a live root agent.
        return expected_root_pid.is_none() && expected_tty.and_then(normalize_tty).is_none();
    }
    let ancestors = collect_ancestors(ppid as u32, matcher.match_js_runtime);
    verify_ancestry(&ancestors, expected_root_pid, expected_tty, matcher)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_info(pid: u32, ppid: u32, tty: Option<&str>, comm: &str) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            tty: tty.map(str::to_owned),
            comm: comm.to_owned(),
            args: None,
        }
    }

    #[test]
    fn parses_macos_and_linux_ps_lines_preserving_spaces_in_paths() {
        assert_eq!(
            parse_ps_line("65945 98798 ttys023  /Users/example/.local/bin/agy"),
            Some(proc_info(
                65945,
                98798,
                Some("ttys023"),
                "/Users/example/.local/bin/agy"
            ))
        );
        assert_eq!(
            parse_ps_line(
                "98798   929 ??       /Users/example/.local/share/herdr-core/active/Herdr Core.app/Contents/MacOS/herdr-core"
            ),
            Some(proc_info(
                98798,
                929,
                None,
                "/Users/example/.local/share/herdr-core/active/Herdr Core.app/Contents/MacOS/herdr-core"
            ))
        );
        assert_eq!(
            parse_ps_line(" 12345  6789 pts/3    agy"),
            Some(proc_info(12345, 6789, Some("pts/3"), "agy"))
        );
        assert_eq!(
            parse_ps_line(" 12345  6789 ?        claude"),
            Some(proc_info(12345, 6789, None, "claude"))
        );
        assert_eq!(
            parse_ps_line(" 12345  6789 -        agy"),
            Some(proc_info(12345, 6789, None, "agy"))
        );
        assert_eq!(parse_ps_line("   "), None);
    }

    #[test]
    fn normalizes_ttys_and_parses_root_pid_strictly() {
        assert_eq!(normalize_tty("/dev/ttys013").as_deref(), Some("ttys013"));
        assert_eq!(normalize_tty("ttys013").as_deref(), Some("ttys013"));
        assert_eq!(normalize_tty("/dev/pts/7").as_deref(), Some("pts/7"));
        assert_eq!(normalize_tty("??"), None);
        assert_eq!(normalize_tty("?"), None);
        assert_eq!(normalize_tty("-"), None);
        assert_eq!(normalize_tty(""), None);

        assert_eq!(parse_root_pid(None), Ok(None));
        assert_eq!(parse_root_pid(Some(OsString::from("  "))), Ok(None));
        assert_eq!(parse_root_pid(Some(OsString::from("48298"))), Ok(Some(48298)));
        assert_eq!(parse_root_pid(Some(OsString::from("0"))), Err(()));
        assert_eq!(parse_root_pid(Some(OsString::from("not-a-pid"))), Err(()));
    }

    #[test]
    fn verifies_root_agy_allows_direct_hooks_and_blocks_nested_or_detached_children() {
        let matcher = AgentMatcher::antigravity(None);

        // 1. Direct hook from root agy (matching PID and TTY) -> ALLOWED.
        let direct = vec![
            proc_info(50001, 48298, Some("ttys013"), "/bin/sh"),
            proc_info(48298, 98798, Some("ttys013"), "/Users/example/.local/bin/agy"),
            proc_info(98798, 929, None, "/Users/example/Herdr Core.app/Contents/MacOS/herdr-core"),
        ];
        assert!(verify_ancestry(&direct, Some(48298), Some("/dev/ttys013"), &matcher));
        assert!(verify_ancestry(&direct, None, Some("/dev/ttys013"), &matcher));

        // 2. Child `agy -p` inside run_command -> BLOCKED (both PID mismatch and 2 agy in chain).
        let nested = vec![
            proc_info(60002, 60001, Some("ttys020"), "/bin/sh"),
            proc_info(60001, 60000, Some("ttys020"), "/Users/example/.local/bin/agy"),
            proc_info(60000, 48298, Some("ttys020"), "zsh"),
            proc_info(48298, 98798, Some("ttys013"), "/Users/example/.local/bin/agy"),
            proc_info(98798, 929, None, "herdr-core"),
        ];
        assert!(!verify_ancestry(&nested, Some(48298), Some("/dev/ttys013"), &matcher));
        assert!(!verify_ancestry(&nested, None, Some("/dev/ttys013"), &matcher));
        assert!(!verify_ancestry(&nested, None, None, &matcher));

        // 3. Detached child `agy -p` (reparented to PID 1, no TTY `??`) -> BLOCKED with or without ROOT_PID.
        let detached = vec![
            proc_info(70002, 70001, None, "/bin/sh"),
            proc_info(70001, 1, None, "/Users/example/.local/bin/agy"),
        ];
        assert!(!verify_ancestry(&detached, Some(48298), Some("/dev/ttys013"), &matcher));
        assert!(!verify_ancestry(&detached, Some(48298), None, &matcher));
        assert!(!verify_ancestry(&detached, None, Some("/dev/ttys013"), &matcher));

        // 4. Child `agy -p` sharing same PTY but different PID -> BLOCKED by ROOT_PID and nested count.
        let same_tty_nested = vec![
            proc_info(80002, 80001, Some("ttys013"), "/bin/sh"),
            proc_info(80001, 48298, Some("ttys013"), "agy"),
            proc_info(48298, 98798, Some("ttys013"), "agy"),
        ];
        assert!(!verify_ancestry(&same_tty_nested, Some(48298), Some("/dev/ttys013"), &matcher));
        assert!(!verify_ancestry(&same_tty_nested, None, Some("/dev/ttys013"), &matcher));

        // 5. Helper launch with its own ROOT_PID -> helper allowed, child of helper blocked.
        let helper_direct = vec![
            proc_info(90001, 90000, Some("ttys023"), "/bin/sh"),
            proc_info(90000, 98798, Some("ttys023"), "/Users/example/.local/bin/agy"),
            proc_info(98798, 929, None, "herdr-core"),
        ];
        assert!(verify_ancestry(&helper_direct, Some(90000), Some("/dev/ttys023"), &matcher));
        let helper_child = vec![
            proc_info(91002, 91001, None, "/bin/sh"),
            proc_info(91001, 91000, None, "/Users/example/.local/bin/agy"),
            proc_info(91000, 90000, Some("ttys024"), "zsh"),
            proc_info(90000, 98798, Some("ttys023"), "/Users/example/.local/bin/agy"),
        ];
        assert!(!verify_ancestry(&helper_child, Some(90000), Some("/dev/ttys023"), &matcher));
    }

    #[test]
    fn custom_bin_name_matches_while_generic_shells_are_excluded() {
        let custom = AgentMatcher::antigravity(Some(OsString::from("/opt/bin/my-agy-cli")));
        assert!(custom.matches(&proc_info(10, 1, None, "/opt/bin/my-agy-cli")));
        assert!(!custom.matches(&proc_info(10, 1, None, "/bin/sh")));

        // A shell binary set via env must never cause `/bin/sh` hook wrappers to count as a second agent.
        let shell_bin = AgentMatcher::antigravity(Some(OsString::from("/bin/sh")));
        assert!(!shell_bin.matches(&proc_info(10, 1, None, "/bin/sh")));
    }

    #[test]
    fn claude_matcher_handles_native_and_node_installs_without_matching_shells() {
        let claude = AgentMatcher::claude(None);
        assert!(claude.matches(&proc_info(100, 1, Some("ttys001"), "/Users/k/.local/bin/claude")));
        assert!(claude.matches(&proc_info(100, 1, Some("pts/0"), "claude")));

        let node_claude = ProcessInfo {
            pid: 200,
            ppid: 100,
            tty: None,
            comm: "/opt/homebrew/bin/node".to_owned(),
            args: Some("node --max-old-space-size=4096 /opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js -p hi".to_owned()),
        };
        assert!(claude.matches(&node_claude));

        let shell_running_claude = ProcessInfo {
            pid: 201,
            ppid: 100,
            tty: Some("ttys002".to_owned()),
            comm: "/bin/zsh".to_owned(),
            args: Some("zsh -c claude -p hi".to_owned()),
        };
        assert!(!claude.matches(&shell_running_claude));

        let node_other = ProcessInfo {
            pid: 202,
            ppid: 100,
            tty: None,
            comm: "node".to_owned(),
            args: Some("node /tmp/benchmark.js --model claude".to_owned()),
        };
        assert!(!claude.matches(&node_other));
    }

    #[test]
    fn live_collect_ancestors_returns_current_process_chain() {
        let ppid = unsafe { libc::getppid() };
        if ppid > 1 {
            let chain = collect_ancestors(ppid as u32, false);
            assert!(!chain.is_empty(), "expected at least the parent process");
            assert_eq!(chain[0].pid, ppid as u32);
        }
    }
}
