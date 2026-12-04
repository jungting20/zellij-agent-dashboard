use crate::command::{CommandRunner, CommandSpec};
use dashboard_core::{FoundProcess, Identity};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub started: String,
    pub command: String,
}

pub struct Inventory {
    pub processes: Vec<Process>,
    pub found: Vec<FoundProcess>,
    pub epochs: BTreeMap<String, String>,
}

pub fn env_value(command: &str, key: &str) -> Option<String> {
    let needle = format!(" {key}=");
    // ps appends the environment after argv, which can contain prompt text.
    let start = command.rfind(&needle)? + needle.len();
    let rest = &command[start..];
    let end = rest
        .char_indices()
        .find_map(|(index, c)| {
            if c != ' ' {
                return None;
            }
            let next = &rest[index + 1..];
            let equal = next.find('=')?;
            let name = &next[..equal];
            (!name.is_empty()
                && name.chars().enumerate().all(|(i, c)| {
                    c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
                }))
            .then_some(index)
        })
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn parse_line(line: &str) -> Result<Process, String> {
    let mut fields = line.split_whitespace();
    let pid = fields
        .next()
        .ok_or("missing PID")?
        .parse()
        .map_err(|_| "invalid PID")?;
    let ppid = fields
        .next()
        .ok_or("missing PPID")?
        .parse()
        .map_err(|_| "invalid PPID")?;
    let mut started = Vec::new();
    for _ in 0..5 {
        started.push(fields.next().ok_or("incomplete process timestamp")?);
    }
    // Preserve spaces in both argv and environment values.
    let command_start = fields.next().ok_or("missing process command")?;
    let offset = command_start.as_ptr() as usize - line.as_ptr() as usize;
    Ok(Process {
        pid,
        ppid,
        started: started.join(" "),
        command: line[offset..].into(),
    })
}

fn codex_app_server<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    while let Some(arg) = args.next() {
        match arg {
            "--" => return false,
            "-c" | "--config" | "--enable" | "--disable" | "-m" | "--model" | "-p"
            | "--profile" | "-C" | "--cd" | "-a" | "--ask-for-approval" | "-s" | "--sandbox"
            | "-i" | "--image" => {
                args.next();
            }
            flag if flag.starts_with('-') => {}
            command => return command == "app-server",
        }
    }
    false
}

fn tool(command: &str) -> Option<&'static str> {
    let mut args = command.split_whitespace();
    let first = args.next()?;
    let name = Path::new(first).file_name()?.to_str()?;
    match name {
        "claude" => Some("claude"),
        "codex" => (!codex_app_server(args)).then_some("codex"),
        "agent" => Some("cursor"),
        "agy" => Some("gemini"),
        "hermes" => Some("hermes"),
        "gemini" => Some("gemini"),
        "node" => {
            let script = args.next()?;
            if script.contains("/@anthropic-ai/claude-code/") {
                Some("claude")
            } else if script.contains("/@openai/codex/") {
                (!codex_app_server(args)).then_some("codex")
            } else if script.contains("/@google/gemini-cli/") {
                Some("gemini")
            } else {
                None
            }
        }
        _ if first.contains("/claude/versions/") => Some("claude"),
        _ => None,
    }
}

fn pi_command(executable: &Path, argv0: &str, script: Option<&str>) -> bool {
    let name = Path::new(argv0).file_name().and_then(|name| name.to_str());
    match (executable.file_name().and_then(|name| name.to_str()), name) {
        (Some("pi"), Some("pi")) => true,
        // Pi rewrites Node's process title and clears the remaining argv bytes.
        (Some("node"), Some("pi")) => script.is_none_or(str::is_empty),
        (Some("node"), Some("node")) => script.map(Path::new).is_some_and(|path| {
            path.ends_with("node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js")
                || path.ends_with("node_modules/@mariozechner/pi-coding-agent/dist/cli.js")
        }),
        _ => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ProcessLocation {
    session: String,
    pane: u32,
    cwd: String,
}

impl ProcessLocation {
    fn from_env(mut get: impl FnMut(&str) -> Option<String>) -> Option<Self> {
        Some(Self {
            session: get("ZELLIJ_SESSION_NAME")?,
            pane: get("ZELLIJ_PANE_ID")?.parse().ok()?,
            cwd: get("PWD").unwrap_or_default(),
        })
    }
}

fn pi_location(process: &Process) -> Option<ProcessLocation> {
    let name = process
        .command
        .split_whitespace()
        .next()
        .and_then(|arg| Path::new(arg).file_name());
    // Use ps only as a prefilter. Its flattened command cannot distinguish
    // an argument containing spaces from multiple arguments.
    if name == Some("pi".as_ref()) || process.command.contains("/pi-coding-agent/") {
        return pi_process(process.pid);
    }
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn location_from_nul_env<'a>(
    env: impl Iterator<Item = &'a [u8]> + Clone,
) -> Option<ProcessLocation> {
    ProcessLocation::from_env(|key| {
        env.clone()
            .find_map(|var| var.strip_prefix(key.as_bytes())?.strip_prefix(b"="))
            .and_then(|value| std::str::from_utf8(value).ok())
            .map(str::to_owned)
    })
}

#[cfg(target_os = "macos")]
fn pi_process(pid: u32) -> Option<ProcessLocation> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid.try_into().ok()?];
    let mut len = 0;
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as _,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    let mut data = vec![0; len];
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as _,
            data.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0).then_some(())?;
    pi_procargs(data.get(..len)?)
}

#[cfg(target_os = "macos")]
fn pi_procargs(data: &[u8]) -> Option<ProcessLocation> {
    let (argc, data) = data.split_at_checked(std::mem::size_of::<libc::c_int>())?;
    let argc = libc::c_int::from_ne_bytes(argc.try_into().ok()?);
    let end = data.iter().position(|byte| *byte == 0)?;
    let (executable, data) = data.split_at(end);
    let start = data.iter().position(|byte| *byte != 0)?;
    let mut fields = data[start..].split(|byte| *byte == 0);
    let mut args = fields.by_ref().take(argc.try_into().ok()?);
    let matches = pi_command(
        Path::new(std::str::from_utf8(executable).ok()?),
        std::str::from_utf8(args.next()?).ok()?,
        args.next().map(std::str::from_utf8).transpose().ok()?,
    );
    matches.then_some(())?;
    // A rewritten process title can hide the entire environment from ps.
    args.for_each(drop);
    location_from_nul_env(fields)
}

#[cfg(target_os = "linux")]
fn pi_process(pid: u32) -> Option<ProcessLocation> {
    let data = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let mut args = data.split(|byte| *byte == 0);
    let matches = pi_command(
        &executable,
        std::str::from_utf8(args.next()?).ok()?,
        args.next().map(std::str::from_utf8).transpose().ok()?,
    );
    matches.then_some(())?;
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    location_from_nul_env(env.split(|byte| *byte == 0))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn pi_process(_pid: u32) -> Option<ProcessLocation> {
    None
}

pub(crate) fn server_socket(process: &Process) -> Option<std::path::PathBuf> {
    let mut args = process.command.split_whitespace();
    let executable = args.next().unwrap_or("");
    if Path::new(executable).file_name().and_then(|s| s.to_str()) != Some("zellij")
        || args.next() != Some("--server")
    {
        return None;
    }
    // Server socket names can contain spaces. Environment values follow argv.
    let socket_and_env = args.collect::<Vec<_>>().join(" ");
    let socket = socket_and_env
        .split(" ZELLIJ=")
        .next()
        .unwrap_or(&socket_and_env);
    let socket = socket.split(" PATH=").next().unwrap_or(socket);
    let socket_end = socket
        .char_indices()
        .find_map(|(i, c)| {
            if c != ' ' {
                return None;
            }
            let tail = &socket[i + 1..];
            let name = tail.split('=').next()?;
            (tail.contains('=') && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()))
                .then_some(i)
        })
        .unwrap_or(socket.len());
    Some(std::path::PathBuf::from(socket[..socket_end].trim()))
}

pub fn parse_inventory(text: &str) -> Result<Inventory, String> {
    parse_inventory_with_sessions(text, &crate::session_names::SessionResolution::default())
}

fn parse_inventory_with_sessions(
    text: &str,
    current_sessions: &crate::session_names::SessionResolution,
) -> Result<Inventory, String> {
    let processes: Vec<_> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(parse_line)
        .collect::<Result<_, _>>()?;
    if processes.is_empty() {
        return Err("empty process inventory; previous state retained".into());
    }
    let mut servers = BTreeMap::new();
    let mut server_names = BTreeMap::new();
    let mut disconnected_servers = Vec::new();
    for process in &processes {
        let Some(socket) = server_socket(process) else {
            continue;
        };
        let original_session = socket
            .as_path()
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if current_sessions.displaced.contains(&process.pid) {
            disconnected_servers.push(process.pid);
            continue;
        }
        let session = current_sessions
            .names
            .get(&process.pid)
            .map(String::as_str)
            .unwrap_or(original_session);
        if !session.is_empty() {
            server_names.insert(process.pid, session.to_owned());
            servers.insert(
                session.to_owned(),
                format!("{}:{}", process.pid, process.started),
            );
        }
    }
    let mut found = Vec::new();
    for process in &processes {
        let (tool, location) = if let Some(location) = pi_location(process) {
            ("pi", location)
        } else {
            let Some(tool) = tool(&process.command) else {
                continue;
            };
            let Some(location) = ProcessLocation::from_env(|key| env_value(&process.command, key))
            else {
                continue;
            };
            (tool, location)
        };
        if disconnected_servers
            .iter()
            .any(|pid| is_ancestor(&processes, *pid, process.pid))
        {
            continue;
        }
        // Rename does not update existing processes' argv or environment.
        // Bind descendants to their server, even when the old name was reused.
        let session = server_names
            .iter()
            .find(|(pid, _)| is_ancestor(&processes, **pid, process.pid))
            .map(|(_, name)| name.clone())
            .unwrap_or(location.session);
        let pane = location.pane;
        let Some(epoch) = servers.get(&session) else {
            continue;
        };
        let incarnation = format!("{}:{}", process.pid, process.started);
        // JSON tuple encoding avoids ambiguous IDs even for spaces and punctuation.
        let agent_id = serde_json::to_string(&(&session, epoch, pane, &incarnation)).unwrap();
        found.push(FoundProcess {
            identity: Identity {
                agent_id,
                session_name: session,
                session_epoch: epoch.clone(),
                pane_id: pane,
                incarnation_id: incarnation,
                pid: process.pid,
                process_started: process.started.clone(),
            },
            tool: tool.into(),
            cwd: location.cwd,
        });
    }
    // Node launchers and native children may both have the same pane environment.
    // Keep the deepest agent process; it is the one hooks execute beneath.
    let candidates = found.clone();
    found.retain(|candidate| {
        !candidates.iter().any(|other| {
            other.identity.slot() == candidate.identity.slot()
                && other.identity.pid != candidate.identity.pid
                && is_ancestor(&processes, candidate.identity.pid, other.identity.pid)
        })
    });
    Ok(Inventory {
        processes,
        found,
        epochs: servers,
    })
}

pub fn is_ancestor(processes: &[Process], ancestor: u32, mut child: u32) -> bool {
    for _ in 0..64 {
        if child == ancestor {
            return true;
        }
        let Some(process) = processes.iter().find(|p| p.pid == child) else {
            return false;
        };
        if process.ppid == child || process.ppid == 0 {
            return false;
        }
        child = process.ppid;
    }
    false
}

pub fn inventory(runner: &dyn CommandRunner) -> Result<Inventory, String> {
    let mut spec = CommandSpec::new("ps", None, 64 * 1024 * 1024).args([
        "axeww",
        "-o",
        "pid=,ppid=,lstart=,command=",
    ]);
    // Keep timestamps English while preserving Korean argv/environment bytes.
    spec.env = vec![
        ("LC_ALL".into(), None),
        ("LC_TIME".into(), Some("C".into())),
        ("LC_CTYPE".into(), Some("en_US.UTF-8".into())),
    ];
    let output = runner
        .run(&spec)
        .map_err(|e| format!("process inventory: {e}"))?;
    if !output.success {
        return Err("process inventory failed; previous state retained".into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let parsed = parse_inventory(&text)?;
    if !parsed.processes.iter().any(|p| p.pid == std::process::id()) {
        return Err("incomplete process inventory; previous state retained".into());
    }
    let sessions = crate::session_names::current_sessions(&parsed.processes);
    parse_inventory_with_sessions(&text, &sessions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_pi_executable_title_and_node_entrypoints() {
        for (executable, argv0, script) in [
            ("/bin/pi", "/bin/pi", None),
            ("/bin/node", "pi", Some("")),
            ("/bin/node", "pi", None),
            ("/bin/node", "/bin/node", Some("/Library/User Packages/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js")),
            ("/bin/node", "node", Some("./node_modules/@mariozechner/pi-coding-agent/dist/cli.js")),
        ] {
            assert!(pi_command(Path::new(executable), argv0, script), "{argv0}: {script:?}");
        }
    }

    #[test]
    fn rejects_pi_like_processes_and_argument_text() {
        let cli = "/pkg/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js";
        let cli_with_extra_text = format!("{cli} backup");
        for (executable, argv0, script) in [
            ("/bin/echo", "echo", Some("pi")),
            ("/bin/sleep", "pi", None),
            ("/bin/pi-helper", "/bin/pi-helper", None),
            ("/bin/sh", "sh", Some(cli)),
            ("/bin/node", "pi", Some("server.js")),
            ("/bin/node", "node", Some("server.js")),
            ("/bin/node", "node", Some(cli_with_extra_text.as_str())),
            (
                "/bin/node",
                "node",
                Some("/tmp/pi-coding-agent/dist/bundle/cli.js"),
            ),
            (
                "/bin/node",
                "node",
                Some("/tmp/node_modules/@unrelated/pi-coding-agent/dist/bundle/cli.js"),
            ),
            (
                "/bin/node",
                "node",
                Some("/pkg/node_modules/@earendil-works/pi-coding-agent/dist/bundle/rpc-entry.js"),
            ),
        ] {
            assert!(
                !pi_command(Path::new(executable), argv0, script),
                "{argv0}: {script:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_only_the_node_script_argument_from_macos_process_data() {
        let cli = "/pkg/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js";
        for (argc, tail, expected) in [
            (2_i32, format!("node\0{cli}\0"), true),
            (2, format!("node\0{cli} backup\0"), false),
            (3, format!("node\0server.js\0{cli}\0"), false),
            (1, format!("node\0{cli}\0"), false),
            (3, "pi\0\0\0\0\0".into(), true),
            (3, format!("node\0{cli}\0ZELLIJ_PANE_ID=88\0"), true),
        ] {
            let mut data = argc.to_ne_bytes().to_vec();
            data.extend(b"/bin/node\0\0\0");
            data.extend(tail.as_bytes());
            data.extend(b"ZELLIJ_SESSION_NAME=my session\0ZELLIJ_PANE_ID=7\0PWD=/a path\0");
            assert_eq!(
                pi_procargs(&data),
                expected.then(|| ProcessLocation {
                    session: "my session".into(),
                    pane: 7,
                    cwd: "/a path".into(),
                }),
                "{tail:?}"
            );
        }
    }

    #[test]
    fn still_recognizes_existing_tools() {
        for (command, expected) in [
            ("/bin/claude", "claude"),
            ("node /pkg/@anthropic-ai/claude-code/cli.js", "claude"),
            ("/bin/codex", "codex"),
            ("node /pkg/@openai/codex/bin/codex.js", "codex"),
            ("/bin/agent", "cursor"),
            ("/bin/agy", "gemini"),
            ("/bin/gemini", "gemini"),
            ("node /pkg/@google/gemini-cli/dist/index.js", "gemini"),
            ("/bin/hermes", "hermes"),
        ] {
            assert_eq!(tool(command), Some(expected), "{command}");
        }
        assert_eq!(
            tool("node server.js /tmp/pi-coding-agent/dist/cli.js"),
            None
        );
    }

    #[test]
    fn discovers_session_names_with_spaces_and_ignores_unrelated_commands() {
        let text = "10 1 Mon Oct 5 10:00:00 2026 /usr/bin/zellij --server /tmp/my session PATH=/bin PWD=/tmp\n20 10 Mon Oct 5 10:01:00 2026 /bin/codex ZELLIJ_SESSION_NAME=my session ZELLIJ_PANE_ID=7 PWD=/a path X=1\n21 20 Mon Oct 5 10:01:01 2026 /bin/sh -c codex ZELLIJ_SESSION_NAME=my session ZELLIJ_PANE_ID=8\n";
        let inventory = parse_inventory(text).unwrap();
        assert_eq!(inventory.found.len(), 1);
        assert_eq!(inventory.found[0].identity.session_name, "my session");
        assert_eq!(inventory.found[0].cwd, "/a path");
    }

    #[test]
    fn detects_claude_native_version_and_deepest_codex_child() {
        let text = "10 1 Mon Oct 5 10:00:00 2026 zellij --server /tmp/dev\n20 10 Mon Oct 5 10:01:00 2026 node /x/@openai/codex/bin/codex.js ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=7\n21 20 Mon Oct 5 10:01:01 2026 /bin/codex ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=7\n22 10 Mon Oct 5 10:02:00 2026 /Users/me/.local/share/claude/versions/2.1.70 ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=8\n";
        let inventory = parse_inventory(text).unwrap();
        assert_eq!(inventory.found.len(), 2);
        assert_eq!(inventory.found[0].identity.pid, 21);
        assert_eq!(inventory.found[1].tool, "claude");
    }

    #[test]
    fn a_restarted_server_produces_a_new_identity() {
        let a = "10 1 Mon Oct 5 10:00:00 2026 zellij --server /tmp/dev\n20 10 Mon Oct 5 10:01:00 2026 codex ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=7\n";
        let first = parse_inventory(a).unwrap();
        let second = parse_inventory(&a.replace("10 1", "11 1")).unwrap();
        assert_ne!(
            first.found[0].identity.agent_id,
            second.found[0].identity.agent_id
        );
        assert!(parse_inventory("truncated").is_err());
        assert!(parse_inventory("").is_err());
    }

    #[test]
    fn renamed_server_owns_old_and_new_environments_when_old_name_is_reused() {
        let text = "10 1 Mon Oct 5 10:00:00 2026 zellij --server /tmp/old\n20 10 Mon Oct 5 10:01:00 2026 codex ZELLIJ_SESSION_NAME=old ZELLIJ_PANE_ID=7\n21 10 Mon Oct 5 10:02:00 2026 claude ZELLIJ_SESSION_NAME=new ZELLIJ_PANE_ID=8\n30 1 Mon Oct 5 10:03:00 2026 zellij --server /tmp/old\n40 30 Mon Oct 5 10:04:00 2026 codex ZELLIJ_SESSION_NAME=old ZELLIJ_PANE_ID=7\n";
        let names = BTreeMap::from([(10, "new".into()), (30, "old".into())]);
        let inventory = parse_inventory_with_sessions(
            text,
            &crate::session_names::SessionResolution {
                names,
                displaced: Default::default(),
            },
        )
        .unwrap();
        assert_eq!(inventory.found.len(), 3);
        assert_eq!(inventory.found[0].identity.session_name, "new");
        assert_eq!(inventory.found[1].identity.session_name, "new");
        assert_eq!(inventory.found[2].identity.session_name, "old");
        assert_eq!(
            inventory.found[0].identity.session_epoch,
            inventory.epochs["new"]
        );
        assert_eq!(
            inventory.found[2].identity.session_epoch,
            inventory.epochs["old"]
        );
        assert_ne!(
            inventory.found[0].identity.session_epoch,
            inventory.found[2].identity.session_epoch
        );
    }

    #[test]
    fn disconnected_server_descendants_are_not_rebound_to_replacement() {
        let text = "10 1 Mon Oct 5 10:00:00 2026 zellij --server /tmp/dev\n20 10 Mon Oct 5 10:01:00 2026 codex ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=7\n30 1 Mon Oct 5 10:03:00 2026 zellij --server /tmp/dev\n40 30 Mon Oct 5 10:04:00 2026 codex ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=7\n";
        let names = BTreeMap::from([(30, "dev".into())]);
        let inventory = parse_inventory_with_sessions(
            text,
            &crate::session_names::SessionResolution {
                names,
                displaced: [10].into(),
            },
        )
        .unwrap();
        assert_eq!(inventory.found.len(), 1);
        assert_eq!(inventory.found[0].identity.pid, 40);
        assert_eq!(inventory.epochs.len(), 1);
        assert!(inventory.epochs["dev"].starts_with("30:"));
    }

    #[test]
    fn excludes_codex_app_servers_with_inherited_terminal_environment() {
        let text = "10 1 Mon Oct 5 10:00:00 2026 zellij --server /tmp/dev\n20 10 Mon Oct 5 10:01:00 2026 codex ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=7\n21 1 Mon Oct 5 10:01:01 2026 codex app-server daemon ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=8\n22 1 Mon Oct 5 10:01:02 2026 node /x/@openai/codex/bin/codex.js app-server --listen unix:// ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=9\n23 1 Mon Oct 5 10:01:03 2026 /x/.codex/packages/app-server-daemon/releases/test/bin/codex --config x=1 app-server ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=10\n";
        let inventory = parse_inventory(text).unwrap();
        assert_eq!(inventory.found.len(), 1);
        assert_eq!(inventory.found[0].identity.pid, 20);
        assert_eq!(tool("codex --config x=1 app-server --listen unix://"), None);
        assert_eq!(
            tool("/x/app-server-daemon/bin/codex -- interactive app-server prompt"),
            Some("codex")
        );
    }
}
