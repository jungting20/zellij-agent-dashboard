use crate::{
    command::{self, CommandSpec},
    host::{pane_id, pane_number, HostDependencies},
    orchestration, panes, process,
    repository::now_ms,
    terminal::{NewPane, SessionId},
};
use dashboard_core::{
    Action, ActionRequest, ActionResult, Agent, Catalog, Identity, LaunchInfo, Liveness,
    OrchestratorTool, RequestState, StateSignal, WorkerModel,
};
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

// Dashboard-created agents run with the user's requested full permissions.
const TOOLS: &[(&str, &str, &[&str])] = &[
    (
        "codex",
        "codex",
        &["--dangerously-bypass-approvals-and-sandbox"],
    ),
    (
        "cursor",
        "agent",
        &[
            "--force",
            "--sandbox",
            "disabled",
            "--approve-mcps",
            "--trust",
        ],
    ),
    ("claude", "claude", &["--dangerously-skip-permissions"]),
    ("gemini", "agy", &["--dangerously-skip-permissions"]),
    ("hermes", "hermes", &["--yolo"]),
    ("pi", "pi", &["--approve"]),
];

fn pi_path(
    runner: &dyn command::CommandRunner,
    path: &std::ffi::OsStr,
) -> Option<std::ffi::OsString> {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let candidates =
        env::split_paths(path).filter(|dir| dir.is_absolute() && dir.join("node").is_file());
    for (index, dir) in candidates.enumerate() {
        let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
        let spec = CommandSpec::new(
            dir.join("node"),
            Some(remaining.min(Duration::from_millis(300))),
            1024,
        )
        .args(["--version"]);
        let Ok(bytes) = command::output(runner, spec) else {
            continue;
        };
        let version = String::from_utf8_lossy(&bytes);
        let mut parts = version
            .trim()
            .trim_start_matches('v')
            .split('.')
            .map(str::parse::<u32>);
        let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
            continue;
        };
        if (major, minor) >= (22, 19) {
            if index == 0 {
                return None;
            }
            return env::join_paths(std::iter::once(dir).chain(env::split_paths(path))).ok();
        }
    }
    None
}

fn executable(name: &str) -> Result<PathBuf, String> {
    let mut paths: Vec<PathBuf> =
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
    if let Some(home) = env::var_os("HOME") {
        let home = PathBuf::from(home);
        paths.extend([
            home.join(".local/bin"),
            home.join("Library/pnpm"),
            home.join(".cargo/bin"),
        ]);
    }
    paths.extend([
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/bin"),
    ]);
    paths
        .iter()
        .map(|dir| dir.join(name))
        .find(|path| {
            fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or_else(|| format!("{name} 실행 파일을 찾을 수 없습니다"))
}

pub fn catalog(deps: &HostDependencies, initial_cwd: Option<&str>) -> Result<Catalog, String> {
    let store = deps.repository.catalog()?;
    let inventory = process::inventory(deps.runner)?;
    let mut directories: Vec<_> = initial_cwd.into_iter().map(String::from).collect();
    directories.extend(store.directories);
    directories.extend(store.agents.iter().map(|a| a.cwd.clone()));
    if let Ok(bytes) = command::output(
        deps.runner,
        CommandSpec::new("zoxide", Some(Duration::from_millis(500)), 128 * 1024)
            .args(["query", "--list"]),
    ) {
        directories.extend(String::from_utf8_lossy(&bytes).lines().map(String::from));
    }
    let mut seen = std::collections::BTreeSet::new();
    directories
        .retain(|p| Path::new(p).is_absolute() && Path::new(p).is_dir() && seen.insert(p.clone()));
    Ok(Catalog {
        directories,
        tools: TOOLS
            .iter()
            .filter(|(_, exe, _)| executable(exe).is_ok())
            .map(|(tool, _, _)| (*tool).into())
            .collect(),
        sessions: inventory.epochs.into_iter().collect(),
    })
}

pub fn link_launches(store: &mut dashboard_core::Store, inventory: &process::Inventory) {
    let observations: Vec<_> = store
        .agents
        .values()
        .filter_map(|agent| {
            let process = inventory
                .processes
                .iter()
                .find(|p| p.pid == agent.identity.pid)?;
            let id = process::env_value(&process.command, "ZAD_LAUNCH_ID")?;
            Some((agent.identity.clone(), id))
        })
        .collect();
    for (identity, id) in observations {
        store.associate_launch(&identity, &id);
    }
}

pub(crate) fn checked(target: &Identity, deps: &HostDependencies) -> Result<Agent, String> {
    let inventory_at = now_ms();
    let inventory = process::inventory(deps.runner)?;
    if !inventory.found.iter().any(|p| p.identity == *target) {
        return Err("agent process changed or exited".into());
    }
    let pane = panes::require_present(target, deps)?;
    let mut locked = deps.repository.begin_runtime()?;
    locked.store.reconcile(&inventory.found, inventory_at);
    link_launches(&mut locked.store, &inventory);
    locked.store.validate_target(target)?;
    if !locked.store.observe_pane(target, pane)
        && locked.store.agents[&target.agent_id].pane.presence
            != dashboard_core::PanePresence::Present
    {
        return Err("agent pane changed during verification".into());
    }
    locked.commit()?;
    Ok(locked.store.agents[&target.agent_id].clone())
}

pub fn resolve(id: &str, deps: &HostDependencies) -> Result<Agent, String> {
    let agent = deps.repository.agent(id)?.ok_or("agent no longer exists")?;
    checked(&agent.identity, deps)
}

pub fn next_agent(
    request: &dashboard_core::NextRequest,
    deps: &HostDependencies,
) -> Result<Option<Agent>, String> {
    let snapshot = crate::collector::scan(deps)?;
    let current = snapshot.agents.iter().find(|a| {
        a.identity.session_name == request.session
            && Some(a.identity.pane_id) == request.pane_id
            && a.visible()
            && a.liveness == dashboard_core::Liveness::Live
    });
    let view = dashboard_core::view::View::default();
    let mut remaining = snapshot.clone();
    // A candidate may exit between collection and verification. Skip that
    // exact execution; never resolve its ID into a replacement execution.
    while let Some(candidate) = view.next_agent(
        &remaining,
        request.filter,
        current.map(|a| a.identity.agent_id.as_str()),
    ) {
        let target = candidate.identity.clone();
        if let Ok(agent) = checked(&target, deps) {
            let fresh = deps.repository.snapshot(now_ms())?;
            let pinned = fresh.agents.iter().any(|a| {
                a.identity == agent.identity
                    && a.visible()
                    && dashboard_core::view::individually_pinned(&fresh, a)
            });
            if request.filter.matches(&agent, pinned) {
                return Ok(Some(agent));
            }
        }
        remaining.agents.retain(|a| a.identity != target);
    }
    Ok(None)
}

fn cwd(value: &str) -> Result<PathBuf, String> {
    if !Path::new(value).is_absolute() {
        return Err("작업 경로는 절대 경로여야 합니다".into());
    }
    let path = fs::canonicalize(value).map_err(|e| e.to_string())?;
    if !path.is_dir() {
        return Err("작업 경로가 디렉토리가 아닙니다".into());
    }
    Ok(path)
}

pub(crate) fn git(
    directory: &Path,
    args: &[&str],
    deps: &HostDependencies,
) -> Result<String, String> {
    let spec = CommandSpec::new("git", Some(Duration::from_secs(10)), 256 * 1024)
        .args([
            std::ffi::OsString::from("-C"),
            directory.as_os_str().to_owned(),
        ])
        .args(args.iter().copied());
    let bytes = command::output(deps.runner, spec)?;
    Ok(String::from_utf8_lossy(&bytes).trim().into())
}

fn find_launch_tab<'a>(
    sessions: impl Iterator<Item = &'a str>,
    preferred_session: &'a str,
    path: &Path,
    terminal: &dyn crate::terminal::TerminalHost,
) -> Result<Option<(String, u32)>, String> {
    for name in
        std::iter::once(preferred_session).chain(sessions.filter(|name| *name != preferred_session))
    {
        let panes = terminal
            .list_panes(&SessionId(name.into()), true, Duration::from_millis(1200))
            .map_err(|error| format!("Zellij 세션 {name:?}의 실행 대상 조회 실패: {error}"))?;
        let matching_tab = panes.into_iter().find_map(|pane| {
            let tab = pane.tab_id?;
            let matches = pane
                .cwd
                .as_deref()
                .and_then(|p| fs::canonicalize(p).ok())
                .as_deref()
                == Some(path);
            matches.then_some(tab)
        });
        if let Some(tab) = matching_tab {
            return Ok(Some((name.into(), tab)));
        }
    }
    Ok(None)
}

struct LaunchTarget<'a> {
    tab_id: Option<u32>,
    session: &'a str,
    epoch: &'a str,
    directory: &'a str,
    tool: &'a str,
    parent: Option<&'a Identity>,
    mode: LaunchMode<'a>,
}

enum LaunchMode<'a> {
    Standard,
    PiOrch,
    Orchestrator {
        state: &'a Path,
        origin: Option<u32>,
    },
    Worker {
        state: &'a Path,
        model: WorkerModel,
        prompt: &'a str,
    },
}

impl LaunchMode<'_> {
    fn command(&self, tool: &str) -> Result<(&'static str, &'static [&'static str]), String> {
        if matches!(self, Self::PiOrch) {
            return Ok(("pi-orch", &["codex"]));
        }
        TOOLS
            .iter()
            .find(|(id, _, _)| *id == tool)
            .map(|(_, executable, flags)| (*executable, *flags))
            .ok_or_else(|| "지원하지 않는 에이전트 도구".into())
    }
}

fn launch(
    request: &ActionRequest,
    target: LaunchTarget<'_>,
    deps: &HostDependencies,
) -> Result<(String, Option<u32>, String), String> {
    let LaunchTarget {
        tab_id,
        session,
        epoch,
        directory,
        tool,
        parent,
        mode,
    } = target;
    let path = cwd(directory)?;
    let (name, flags) = mode.command(tool)?;
    let exe = executable(name)?;
    let inventory = process::inventory(deps.runner)?;
    if inventory.epochs.get(session).map(String::as_str) != Some(epoch) {
        return Err("Zellij session changed or exited".into());
    }
    if let Some(parent) = parent {
        checked(parent, deps)?;
    }
    if let Some(tab) = tab_id {
        let panes = deps.terminal.list_panes(
            &SessionId(session.into()),
            true,
            Duration::from_millis(1200),
        )?;
        let reference = match mode {
            LaunchMode::Standard | LaunchMode::PiOrch => None,
            LaunchMode::Orchestrator { origin, .. } => origin,
            LaunchMode::Worker { .. } => parent.map(|p| p.pane_id),
        };
        if !panes.iter().any(|pane| {
            pane.tab_id == Some(tab)
                && match reference {
                    Some(id) => pane.id == pane_id(id),
                    None => {
                        pane.cwd
                            .as_deref()
                            .and_then(|p| fs::canonicalize(p).ok())
                            .as_ref()
                            == Some(&path)
                    }
                }
        }) {
            return Err("실행 대상 탭의 작업 경로가 변경되었습니다. 다시 시도하세요".into());
        }
    }
    let dashboard_orchestrator = matches!(mode, LaunchMode::Orchestrator { .. });
    let orchestrator = dashboard_orchestrator || matches!(mode, LaunchMode::PiOrch);
    // The marker lives with the parent process, including across host reloads.
    // Older orchestrators keep using their existing tab's normal pane placement.
    let grid_parent = parent
        .and_then(|parent| inventory.processes.iter().find(|p| p.pid == parent.pid))
        .and_then(|p| process::env_value(&p.command, "ZAD_GRID_LAUNCH"));
    let mut layout_lock = None;
    let editor = if let LaunchMode::Orchestrator { state, .. } = mode {
        let nvim = executable("nvim")?;
        let log = orchestration::log_path(state, &request.request_id);
        layout_lock =
            Some(fs::File::create_new(&log).map_err(|e| format!("완료 기록 생성 실패: {e}"))?);
        Some((nvim, log))
    } else {
        if let (LaunchMode::Worker { state, .. }, Some(issuer)) = (&mode, &grid_parent) {
            layout_lock = Some(
                fs::File::open(orchestration::log_path(state, issuer))
                    .map_err(|e| e.to_string())?,
            );
        }
        None
    };
    if let Some(file) = &layout_lock {
        fs2::FileExt::lock_exclusive(file).map_err(|e| e.to_string())?;
    }
    let mut args = vec![format!("ZAD_LAUNCH_ID={}", request.request_id).into()];
    if dashboard_orchestrator {
        args.push(format!("ZAD_GRID_LAUNCH={}", request.request_id).into());
    }
    if matches!(name, "pi" | "pi-orch") {
        if let Some(path) = pi_path(deps.runner, &env::var_os("PATH").unwrap_or_default()) {
            let mut assignment = std::ffi::OsString::from("PATH=");
            assignment.push(path);
            args.push(assignment);
        }
    }
    args.push(exe.into_os_string());
    args.extend(flags.iter().map(std::ffi::OsString::from));
    let mut label = tool.to_owned();
    let invocation = match mode {
        LaunchMode::Standard => None,
        LaunchMode::PiOrch => {
            label = format!("{} 오케스트레이터", OrchestratorTool::Codex.label());
            None
        }
        LaunchMode::Orchestrator { state, .. } => {
            let tool =
                OrchestratorTool::from_id(tool).ok_or("지원하지 않는 오케스트레이터 도구")?;
            label = format!("{} 오케스트레이터", tool.label());
            if tool == OrchestratorTool::Codex {
                args.extend(["-c".into(), r#"model_reasoning_effort="medium""#.into()]);
            }
            Some((
                orchestration::judgment_model(tool),
                orchestration::prompt(tool, state, &request.request_id)?,
            ))
        }
        LaunchMode::Worker {
            state,
            model,
            prompt,
        } => Some((
            model,
            orchestration::worker_prompt(prompt, state, &request.request_id)?,
        )),
    };
    if let Some((model, prompt)) = invocation {
        args.extend([
            "--model".into(),
            orchestration::model_id(model).into(),
            "--".into(),
            prompt.into(),
        ]);
    }
    let directory = path.to_string_lossy().to_string();
    {
        let mut locked = deps.repository.begin_request(&request.request_id)?;
        locked.store.record_launch(
            &request.request_id,
            LaunchInfo {
                parent_id: parent.map(|p| p.agent_id.clone()),
                session: session.into(),
                epoch: epoch.into(),
                cwd: directory.clone(),
                tool: tool.into(),
                pane_id: None,
                agent_id: None,
                orchestrator,
            },
        )?;
        locked.commit()?;
    }
    let session_id = SessionId(session.into());
    let tab_name = format!(
        "ORCH {} · {}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        request.request_id
    );
    let slots = if dashboard_orchestrator {
        Some(
            deps.terminal
                .orchestration_slots(&session_id, &path, &tab_name)?,
        )
    } else {
        None
    };
    let tab_id = slots.map(|s| s.tab).or(tab_id);
    let options = NewPane {
        replace: slots.map(|s| s.parent),
        tab_id,
        cwd: path.clone(),
        title: format!(
            "{label} · {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ),
        no_focus: true,
        floating: false,
        close_on_exit: false,
        program: "/usr/bin/env".into(),
        args,
    };
    let pane = pane_number(&match (mode, parent) {
        (LaunchMode::PiOrch, _) => {
            deps.terminal
                .new_orchestrator_tab(&session_id, &tab_name, &options)?
        }
        (LaunchMode::Worker { .. }, Some(parent)) if grid_parent.is_some() => deps
            .terminal
            .new_worker(&session_id, &options, parent.pane_id)?,
        _ => deps.terminal.new_pane(&session_id, &options)?,
    })?;
    let mut locked = deps.repository.begin_request(&request.request_id)?;
    locked.store.record_launch_pane(&request.request_id, pane)?;
    locked.store.remember_directory(&directory);
    locked.commit()?;
    drop(locked);
    if let Some((nvim, log)) = editor {
        deps.terminal
            .new_pane(
                &SessionId(session.into()),
                &NewPane {
                    replace: slots.map(|s| s.record),
                    tab_id,
                    cwd: path,
                    title: "워커 완료 기록".into(),
                    no_focus: true,
                    floating: false,
                    close_on_exit: true,
                    program: nvim.into_os_string(),
                    args: vec![
                        "-i".into(),
                        "NONE".into(),
                        "-n".into(),
                        "-M".into(),
                        "--cmd".into(),
                        "set nomodeline | if exists(\"+messagesopt\") | set messagesopt=wait:0,history:100 | endif".into(),
                        "-c".into(),
                        orchestration::FOLLOW_LOG.into(),
                        "--".into(),
                        log.into_os_string(),
                    ],
                },
            )
            .map_err(|e| format!("오케스트레이터 pane {pane} 실행 후 Neovim 열기 실패: {e}"))?;
    }
    Ok((format!("{label} 실행 완료"), Some(pane), directory))
}

pub(crate) fn send(target: &Identity, text: &str, deps: &HostDependencies) -> Result<(), String> {
    dashboard_core::validate_instruction(text)?;
    checked(target, deps)?;
    // Paste preserves multiline instructions. Delivery failures are uncertain.
    let paste = format!("\x1b[200~{text}\x1b[201~");
    let session = SessionId(target.session_name.clone());
    let pane = pane_id(target.pane_id);
    deps.terminal.write_text(&session, &pane, &paste)?;
    checked(target, deps)?;
    deps.terminal.write_bytes(&session, &pane, &[13])?;
    let mut locked = deps.repository.begin_runtime()?;
    let at = now_ms();
    locked.store.validate_target(target)?;
    locked.store.apply_signal(&StateSignal::Instruction {
        identity: target.clone(),
        observed_at_ms: at,
        text: text.into(),
    })?;
    locked.commit()
}

fn send_merge_instruction(
    parent: &Identity,
    children: &[Identity],
    deps: &HostDependencies,
) -> Result<(String, Option<u32>, String), String> {
    if children.is_empty() {
        return Err("병합할 자식 worktree를 선택하세요".into());
    }
    checked(parent, deps)?;
    let mut targets = Vec::new();
    for child in children {
        let agent = checked(child, deps)?;
        let branch = git(Path::new(&agent.cwd), &["branch", "--show-current"], deps)?;
        targets.push((agent, branch));
    }
    let store = deps.repository.runtime()?;
    for child in children {
        store.validate_merge(parent, child)?;
    }

    let mut instruction = if let [(child, _)] = targets.as_slice() {
        format!(
            "자식 worktree {}의 작업을 검토하고 현재 브랜치에 병합해주세요.\n",
            child.project()
        )
    } else {
        "다음 자식 worktree의 작업을 모두 검토하고 현재 브랜치에 병합해주세요.\n".into()
    };
    for (child, branch) in targets {
        instruction.push_str(&format!(
            "자식 경로: {}\n자식 브랜치: {branch}\n",
            child.cwd
        ));
    }
    instruction.push_str("충돌과 테스트 결과를 확인하고 처리 결과를 보고해주세요.");
    send(parent, &instruction, deps)?;
    Ok(("부모에게 병합 지시 전송 완료".into(), None, String::new()))
}

fn execute(
    dir: &Path,
    request: &ActionRequest,
    deps: &HostDependencies,
) -> Result<(String, Option<u32>, String), String> {
    match &request.action {
        Action::Input { target, text } => {
            dashboard_core::validate_instruction(text)?;
            checked(target, deps)?;
            let mut locked = deps.repository.begin_runtime()?;
            if let Some(position) =
                locked
                    .store
                    .queue_input(target, &request.request_id, text, now_ms())?
            {
                locked.commit()?;
                return Ok((
                    format!("예약 추가 완료 · 대기 {position}번째 · Q에서 확인/취소"),
                    None,
                    String::new(),
                ));
            }
            drop(locked);
            send(target, text, deps)?;
            Ok(("입력 전송 완료".into(), None, String::new()))
        }
        Action::CancelQueued { target, queued_id } => {
            let mut locked = deps.repository.begin_runtime()?;
            locked.store.cancel_queued_input(target, queued_id)?;
            locked.commit()?;
            Ok(("예약 취소 완료".into(), None, String::new()))
        }
        Action::ResumeQueue { target } => {
            checked(target, deps)?;
            let mut locked = deps.repository.begin_runtime()?;
            locked.store.resume_instruction_queue(target)?;
            locked.commit()?;
            Ok((
                "확인된 항목을 제외하고 다음 예약부터 재개합니다".into(),
                None,
                String::new(),
            ))
        }
        Action::Alias { target, alias } => {
            checked(target, deps)?;
            let mut locked = deps.repository.begin_runtime()?;
            locked.store.set_alias(target, alias)?;
            locked.commit()?;
            Ok(("태그 저장 완료".into(), None, String::new()))
        }
        Action::Close { target } => {
            checked(target, deps)?;
            // Serialize pin settings through the final protection check/close.
            let mut locked = deps.repository.begin_runtime()?;
            locked.store.validate_close(target)?;
            deps.terminal.close_pane(
                &SessionId(target.session_name.clone()),
                &pane_id(target.pane_id),
            )?;
            locked.store.close_confirmed(target)?;
            locked.commit()?;
            Ok(("pane 종료 완료".into(), None, String::new()))
        }
        Action::Orchestrate { session, origin } => {
            let inventory = process::inventory(deps.runner)?;
            let epoch = inventory
                .epochs
                .get(session)
                .ok_or("Zellij session no longer exists")?;
            let panes = deps.terminal.list_panes(
                &SessionId(session.clone()),
                true,
                Duration::from_millis(1200),
            )?;
            let origin_pane = panes
                .iter()
                .find(|pane| pane.id == pane_id(*origin))
                .ok_or("오케스트레이터의 기준 pane을 찾을 수 없습니다")?;
            let directory = origin_pane
                .cwd
                .as_deref()
                .ok_or("기준 pane의 작업 경로가 없습니다")?;
            let root = git(
                Path::new(directory),
                &["rev-parse", "--show-toplevel"],
                deps,
            )?;
            let tab = origin_pane
                .tab_id
                .ok_or("기준 pane의 탭을 찾을 수 없습니다")?;
            launch(
                request,
                LaunchTarget {
                    tab_id: Some(tab),
                    session,
                    epoch,
                    directory: &root,
                    tool: "codex",
                    parent: None,
                    mode: LaunchMode::Orchestrator {
                        state: dir,
                        origin: Some(*origin),
                    },
                },
                deps,
            )
        }
        Action::SpawnWorker {
            parent,
            model,
            cwd: directory,
            prompt,
        } => {
            dashboard_core::validate_instruction(prompt)?;
            let agent = checked(parent, deps)?;
            if !agent.orchestrator {
                return Err("워커는 오케스트레이터에만 연결할 수 있습니다".into());
            }
            let tool = OrchestratorTool::from_id(&agent.tool)
                .ok_or("지원하지 않는 오케스트레이터 도구")?;
            orchestration::validate_worker_model(tool, *model)?;
            let path = cwd(directory)?;
            let parent_path = cwd(&agent.cwd)?;
            let common_dir = |path: &Path| {
                git(
                    path,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    deps,
                )
            };
            let worker_common = common_dir(&path)?;
            if path == parent_path
                || worker_common != common_dir(&parent_path)?
                || worker_common == git(&path, &["rev-parse", "--absolute-git-dir"], deps)?
                || path != cwd(&git(&path, &["rev-parse", "--show-toplevel"], deps)?)?
            {
                return Err("같은 저장소에 생성한 Git worktree의 루트 경로를 지정하세요".into());
            }
            let tab = agent
                .pane
                .tab_id
                .ok_or("오케스트레이터 탭을 찾을 수 없습니다")?;
            launch(
                request,
                LaunchTarget {
                    tab_id: Some(tab),
                    session: &parent.session_name,
                    epoch: &parent.session_epoch,
                    directory,
                    tool: tool.id(),
                    parent: Some(parent),
                    mode: LaunchMode::Worker {
                        state: dir,
                        model: *model,
                        prompt,
                    },
                },
                deps,
            )
        }
        Action::Launch {
            session,
            epoch,
            cwd,
            ..
        }
        | Action::LaunchOrchestrator {
            session,
            epoch,
            cwd,
            ..
        } => {
            let (tool, mode) = match &request.action {
                Action::Launch { tool, .. } => (tool.as_str(), LaunchMode::Standard),
                Action::LaunchOrchestrator {
                    tool: OrchestratorTool::Codex,
                    ..
                } => (OrchestratorTool::Codex.id(), LaunchMode::PiOrch),
                Action::LaunchOrchestrator { tool, .. } => (
                    tool.id(),
                    LaunchMode::Orchestrator {
                        state: dir,
                        origin: None,
                    },
                ),
                _ => unreachable!("matched launch action"),
            };
            let path = self::cwd(cwd)?;
            if !matches!(mode, LaunchMode::Standard) {
                git(&path, &["rev-parse", "--show-toplevel"], deps).map_err(|error| {
                    format!("오케스트레이터는 Git 저장소에서 실행해야 합니다: {error}")
                })?;
            }
            let mut inventory = process::inventory(deps.runner)?;
            if let Some(active) = deps.terminal.active_sessions()? {
                inventory.epochs.retain(|name, _| active.contains(name));
            }
            if inventory.epochs.get(session) != Some(epoch) {
                return Err("Zellij session changed or exited".into());
            }
            // Validate the tool before creating any Zellij resources.
            let (executable_name, _) = mode.command(tool)?;
            executable(executable_name)?;
            let existing = find_launch_tab(
                inventory.epochs.keys().map(String::as_str),
                session,
                &path,
                deps.terminal,
            )?;
            let (destination, tab) = match existing {
                Some((destination, tab)) => (destination, Some(tab)),
                None => {
                    let project = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .filter(|name| !name.is_empty())
                        .ok_or("프로젝트 이름을 확인할 수 없습니다")?;
                    let new_session = !inventory.epochs.contains_key(project);
                    let tab = if new_session || matches!(mode, LaunchMode::Standard) {
                        Some(deps.terminal.create_project_tab(
                            &SessionId(project.into()),
                            &path,
                            new_session,
                        )?)
                    } else {
                        None
                    };
                    (project.into(), tab)
                }
            };
            let destination_inventory = process::inventory(deps.runner)?;
            let destination_epoch = destination_inventory
                .epochs
                .get(&destination)
                .ok_or("생성한 Zellij 세션을 확인할 수 없습니다")?;
            if let Some(previous) = inventory.epochs.get(&destination) {
                if previous != destination_epoch {
                    return Err("Zellij session changed or exited".into());
                }
            }
            launch(
                request,
                LaunchTarget {
                    tab_id: tab,
                    session: &destination,
                    epoch: destination_epoch,
                    directory: cwd,
                    tool,
                    parent: None,
                    mode,
                },
                deps,
            )
        }
        Action::Worktree {
            parent,
            branch,
            tool,
        } => {
            let agent = checked(parent, deps)?;
            let root = cwd(&git(
                Path::new(&agent.cwd),
                &["rev-parse", "--show-toplevel"],
                deps,
            )?)?;
            git(&root, &["check-ref-format", "--branch", branch], deps)?;
            if branch.starts_with('-') {
                return Err("invalid branch name".into());
            }
            let name = format!(
                "{}-{}",
                branch.replace('/', "-"),
                request
                    .request_id
                    .chars()
                    .filter(char::is_ascii_alphanumeric)
                    .take(8)
                    .collect::<String>()
            );
            let path = root
                .parent()
                .ok_or("repository has no parent directory")?
                .join(format!(
                    "{}-{}",
                    root.file_name().unwrap_or_default().to_string_lossy(),
                    name
                ));
            let mut locked = deps.repository.begin_request(&request.request_id)?;
            locked
                .store
                .record_request_path(&request.request_id, path.to_string_lossy().into())?;
            locked.commit()?;
            drop(locked);
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-b",
                    &name,
                    "--",
                    &path.to_string_lossy(),
                    "HEAD",
                ],
                deps,
            )?;
            launch(
                request,
                LaunchTarget {
                    tab_id: None,
                    session: &parent.session_name,
                    epoch: &parent.session_epoch,
                    directory: &path.to_string_lossy(),
                    tool,
                    parent: Some(parent),
                    mode: LaunchMode::Standard,
                },
                deps,
            )
        }
        Action::Lazygit { target, session } => {
            let agent = checked(target, deps)?;
            let exe = executable("lazygit")?;
            let pane = pane_number(&deps.terminal.new_pane(
                &SessionId(session.as_ref().unwrap_or(&target.session_name).clone()),
                &NewPane {
                    replace: None,
                    tab_id: None,
                    cwd: agent.cwd.into(),
                    title: "lazygit".into(),
                    floating: true,
                    close_on_exit: true,
                    no_focus: false,
                    program: exe.into_os_string(),
                    args: vec![],
                },
            )?)?;
            Ok(("lazygit 실행 완료".into(), Some(pane), String::new()))
        }
        Action::Neovim { target, session } => {
            let panes = deps.terminal.list_panes(
                &SessionId(target.session_name.clone()),
                true,
                Duration::from_millis(500),
            )?;
            let pane = panes
                .iter()
                .find(|pane| pane.id == pane_id(target.pane_id))
                .ok_or("agent pane no longer exists; refresh the list")?;
            // Revalidate the execution after reading its current directory.
            let agent = checked(target, deps)?;
            let exe = executable("nvim")?;
            let pane = pane_number(&deps.terminal.new_pane(
                &SessionId(session.clone()),
                &NewPane {
                    replace: None,
                    tab_id: None,
                    cwd: pane.cwd.clone().unwrap_or(agent.cwd).into(),
                    title: "Neovim".into(),
                    floating: true,
                    close_on_exit: true,
                    no_focus: false,
                    program: exe.into_os_string(),
                    args: vec![".".into()],
                },
            )?)?;
            Ok(("Neovim 실행 완료".into(), Some(pane), String::new()))
        }
        Action::Editor {
            target,
            text,
            session,
        } => {
            let session = session.as_deref().unwrap_or(&target.session_name);
            if session.is_empty() {
                return Err("대시보드의 Zellij 세션을 확인할 수 없습니다".into());
            }
            let agent = checked(target, deps)?;
            let path = dir.join(format!("edit-{}.txt", uuid::Uuid::new_v4()));
            fs::write(&path, text).map_err(|e| e.to_string())?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            let editor = env::var("VISUAL")
                .or_else(|_| env::var("EDITOR"))
                .unwrap_or_else(|_| "vi".into());
            // EDITOR is a user command; the filename is a positional argument.
            let script = format!("exec {editor} \"$1\"");
            let pane = pane_number(&deps.terminal.new_pane(
                &SessionId(session.into()),
                &NewPane {
                    replace: None,
                    tab_id: None,
                    cwd: agent.cwd.into(),
                    title: "지시 편집".into(),
                    floating: true,
                    close_on_exit: true,
                    no_focus: false,
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        script.into(),
                        "editor".into(),
                        path.as_os_str().to_owned(),
                    ],
                },
            )?)?;
            Ok((
                "에디터를 닫으면 편집한 지시를 복원합니다".into(),
                Some(pane),
                path.to_string_lossy().into(),
            ))
        }
        Action::ShellChildren {
            parent,
            command: shell,
        } => {
            checked(parent, deps)?;
            if shell.trim().is_empty() || shell.len() > 64 * 1024 {
                return Err("셸 명령어를 입력하세요".into());
            }
            let store = deps.repository.runtime()?;
            let children: Vec<_> = store
                .agents
                .values()
                .filter(|a| {
                    a.parent_id.as_ref() == Some(&parent.agent_id) && a.liveness == Liveness::Live
                })
                .cloned()
                .collect();
            drop(store);
            let mut results = Vec::new();
            let mut paths = std::collections::BTreeSet::new();
            for child in children {
                if !paths.insert(child.cwd.clone()) {
                    continue;
                }
                checked(&child.identity, deps)?;
                let mut spec =
                    CommandSpec::new("/bin/sh", Some(Duration::from_secs(60)), 64 * 1024)
                        .args(["-lc", shell]);
                spec.cwd = Some(cwd(&child.cwd)?);
                let result = command::output(deps.runner, spec);
                results.push(format!(
                    "{}\n{}",
                    child.cwd,
                    match result {
                        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        Err(e) => format!("실패: {e}"),
                    }
                ));
            }
            if results.is_empty() {
                return Err("실행할 자식 worktree가 없습니다".into());
            }
            Ok((results.join("\n\n"), None, String::new()))
        }
        Action::Merge { parent, child } => {
            send_merge_instruction(parent, std::slice::from_ref(child), deps)
        }
        Action::MergeChildren { parent, children } => {
            send_merge_instruction(parent, children, deps)
        }
    }
}

pub fn action(
    dir: &Path,
    request: ActionRequest,
    deps: &HostDependencies,
) -> Result<ActionResult, String> {
    {
        let inventory_at = now_ms();
        let inventory = process::inventory(deps.runner)?;
        let mut locked = deps.repository.begin_action(&request.request_id)?;
        locked.store.reconcile(&inventory.found, inventory_at);
        link_launches(&mut locked.store, &inventory);
        if !locked.store.claim(&request, now_ms())? {
            return Ok(locked.store.requests[&request.request_id].clone());
        }
        locked.commit()?;
    }
    let result = execute(dir, &request, deps);
    let mut locked = deps.repository.begin_request(&request.request_id)?;
    let response = match result {
        Ok((message, pane, path)) => locked.store.finish_request(
            &request.request_id,
            RequestState::Succeeded,
            message,
            pane,
            Some(path),
        )?,
        Err(error) => {
            let launch_not_started = matches!(
                request.action,
                Action::Launch { .. }
                    | Action::Orchestrate { .. }
                    | Action::LaunchOrchestrator { .. }
                    | Action::SpawnWorker { .. }
            ) && !locked.store.launches.contains_key(&request.request_id);
            let state = if matches!(
                request.action,
                Action::Alias { .. } | Action::CancelQueued { .. } | Action::ResumeQueue { .. }
            ) || launch_not_started
            {
                RequestState::Failed
            } else {
                RequestState::Uncertain
            };
            locked
                .store
                .finish_request(&request.request_id, state, error, None, None)?
        }
    };
    locked.commit()?;
    Ok(response)
}

pub fn result(
    repository: &dyn crate::repository::Repository,
    id: &str,
) -> Result<ActionResult, String> {
    repository.request(id)?.ok_or("unknown request ID".into())
}

pub fn edited(id: &str, deps: &HostDependencies) -> Result<serde_json::Value, String> {
    let result = result(deps.repository, id)?;
    let Action::Editor {
        target, session, ..
    } = &result.request.action
    else {
        return Err("request is not an editor action".into());
    };
    let panes = deps.terminal.list_panes(
        &SessionId(session.as_ref().unwrap_or(&target.session_name).clone()),
        false,
        Duration::from_millis(1200),
    )?;
    let open = panes
        .iter()
        .any(|pane| result.pane_id.is_some_and(|id| pane.id == pane_id(id)));
    if open {
        return Ok(serde_json::json!({"ready":false}));
    }
    if fs::metadata(&result.path).map_err(|e| e.to_string())?.len() > 64 * 1024 {
        return Err("edited instruction exceeds 64 KiB".into());
    }
    let text = fs::read_to_string(&result.path).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"ready":true,"text":text,"target":target}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::{CommandError, CommandOutput, CommandRunner},
        terminal::{PaneId, TerminalHost, TerminalPane},
    };
    use std::cell::{Cell, RefCell};

    #[test]
    fn pi_path_skips_incompatible_node_and_preserves_other_tools() {
        struct NodeVersions;
        impl CommandRunner for NodeVersions {
            fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
                assert_eq!(spec.args, ["--version"]);
                Ok(CommandOutput {
                    success: true,
                    code: Some(0),
                    stdout: fs::read(&spec.program).unwrap(),
                    stderr: vec![],
                })
            }
        }
        let root = tempfile::tempdir().unwrap();
        let node = |version: &str| {
            let bin = root.path().join(version);
            fs::create_dir(&bin).unwrap();
            fs::write(bin.join("node"), format!("v{version}\n")).unwrap();
            bin
        };
        let old = node("16.15.1");
        let early = node("22.18.0");
        let usable = node("22.19.0");
        let newer = node("24.22.1");
        let runner = &NodeVersions;
        let path = env::join_paths([&old, &early, &usable, &newer]).unwrap();
        assert_eq!(
            pi_path(runner, &path),
            Some(env::join_paths([&usable, &old, &early, &usable, &newer]).unwrap())
        );
        assert_eq!(pi_path(runner, newer.as_os_str()), None);
        assert_eq!(pi_path(runner, old.as_os_str()), None);
    }

    #[derive(Default)]
    struct FakeHost {
        changed: Cell<bool>,
        missing_pane: Cell<bool>,
        routing: Cell<bool>,
        change_after_paste: Cell<bool>,
        calls: RefCell<Vec<String>>,
        editor_session: RefCell<Option<String>>,
        editor_open: Cell<bool>,
    }
    impl FakeHost {
        fn inventory_text(&self) -> String {
            let started = if self.changed.get() {
                "10:02:00"
            } else {
                "10:01:00"
            };
            format!("10 1 Mon Oct 5 10:00:00 2026 zellij --server /tmp/dev\n20 10 Mon Oct 5 {started} 2026 /bin/codex ZELLIJ_SESSION_NAME=dev ZELLIJ_PANE_ID=7 PWD=/tmp\n{} 1 Mon Oct 5 10:00:00 2026 /bin/test\n", std::process::id())
        }
        fn seed(&self, dir: &Path) -> Identity {
            let inventory_at = now_ms();
            let inventory = process::parse_inventory(&self.inventory_text()).unwrap();
            let target = inventory.found[0].identity.clone();
            let mut locked = crate::repository::at(dir).begin().unwrap();
            locked.store.reconcile(&inventory.found, inventory_at);
            locked.commit().unwrap();
            target
        }
    }
    impl CommandRunner for FakeHost {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
            assert_eq!(spec.program, "ps");
            assert_eq!(
                spec.args,
                ["axeww", "-o", "pid=,ppid=,lstart=,command="].map(std::ffi::OsString::from)
            );
            assert_eq!(
                spec.env,
                vec![
                    ("LC_ALL".into(), None),
                    ("LC_TIME".into(), Some("C".into())),
                    ("LC_CTYPE".into(), Some("en_US.UTF-8".into()))
                ]
            );
            Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout: self.inventory_text().into_bytes(),
                stderr: vec![],
            })
        }
    }
    impl TerminalHost for FakeHost {
        fn list_panes(
            &self,
            session: &SessionId,
            all_tabs: bool,
            _: Duration,
        ) -> Result<Vec<TerminalPane>, String> {
            if let Some(editor_session) = self.editor_session.borrow().as_ref() {
                if all_tabs {
                    assert_eq!(session.0, "dev");
                    return Ok(vec![TerminalPane {
                        id: pane_id(7),
                        tab_id: None,
                        tab_name: String::new(),
                        title: String::new(),
                        cwd: Some("/tmp".into()),
                    }]);
                }
                assert_eq!(&session.0, editor_session);
                self.calls.borrow_mut().push(format!("list:{}", session.0));
                return Ok(if self.editor_open.get() {
                    vec![TerminalPane {
                        id: pane_id(7),
                        tab_id: None,
                        tab_name: String::new(),
                        title: "지시 편집".into(),
                        cwd: Some("/tmp".into()),
                    }]
                } else {
                    vec![]
                });
            }
            if self.routing.get() {
                self.calls.borrow_mut().push(session.0.clone());
                if session.0 != "dev" {
                    return Err("invalid JSON response".into());
                }
                return Ok(vec![TerminalPane {
                    id: pane_id(7),
                    tab_id: Some(3),
                    tab_name: String::new(),
                    title: String::new(),
                    cwd: Some("/tmp".into()),
                }]);
            }
            Ok(if self.missing_pane.get() {
                vec![]
            } else {
                vec![TerminalPane {
                    id: pane_id(7),
                    tab_id: None,
                    tab_name: String::new(),
                    title: String::new(),
                    cwd: None,
                }]
            })
        }
        fn screen(&self, _: &SessionId, _: &PaneId) -> Result<String, String> {
            panic!("unexpected screen")
        }
        fn write_text(&self, session: &SessionId, pane: &PaneId, text: &str) -> Result<(), String> {
            assert_eq!(session.0, "dev");
            assert_eq!(*pane, pane_id(7));
            self.calls.borrow_mut().push(text.into());
            if self.change_after_paste.get() {
                self.changed.set(true);
            }
            Ok(())
        }
        fn write_bytes(&self, _: &SessionId, _: &PaneId, bytes: &[u8]) -> Result<(), String> {
            assert_eq!(bytes, [13]);
            self.calls.borrow_mut().push("enter".into());
            Ok(())
        }
        fn close_pane(&self, _: &SessionId, _: &PaneId) -> Result<(), String> {
            self.calls.borrow_mut().push("close".into());
            Ok(())
        }
        fn new_pane(&self, session: &SessionId, options: &NewPane) -> Result<PaneId, String> {
            if let Some(editor_session) = self.editor_session.borrow().as_ref() {
                assert_eq!(&session.0, editor_session);
                assert_eq!(options.title, "지시 편집");
                assert!(options.floating && options.close_on_exit && !options.no_focus);
                self.calls.borrow_mut().push(format!("new:{}", session.0));
                return Ok(pane_id(7));
            }
            panic!("unexpected new pane")
        }
        fn notify_changed(&self, _: &SessionId, _: &str) -> Result<(), String> {
            panic!("unexpected notify")
        }
    }

    #[test]
    fn editor_creation_and_recovery_use_persisted_session() {
        for session in [Some("dashboard"), None] {
            let dir = tempfile::tempdir().unwrap();
            let fake = FakeHost::default();
            let target = fake.seed(dir.path());
            *fake.editor_session.borrow_mut() = Some(session.unwrap_or("dev").into());
            fake.editor_open.set(true);
            let request = ActionRequest {
                request_id: "editor-session".into(),
                action: Action::Editor {
                    target,
                    text: "original prompt".into(),
                    session: session.map(str::to_owned),
                },
            };
            let repository = crate::repository::at(dir.path());
            let deps = HostDependencies {
                repository: repository.as_ref(),
                runner: &fake,
                terminal: &fake,
            };
            let result = action(dir.path(), request.clone(), &deps).unwrap();
            assert_eq!(result.state, RequestState::Succeeded);
            assert_eq!(action(dir.path(), request, &deps).unwrap().pane_id, Some(7));
            assert_eq!(fake.calls.borrow().len(), 1);

            let restored_repository = crate::repository::at(dir.path());
            let restored_deps = HostDependencies {
                repository: restored_repository.as_ref(),
                runner: &fake,
                terminal: &fake,
            };
            assert_eq!(
                edited("editor-session", &restored_deps).unwrap()["ready"],
                false
            );
            fs::write(result.path, "edited prompt").unwrap();
            fake.editor_open.set(false);
            let recovered = edited("editor-session", &restored_deps).unwrap();
            assert_eq!(recovered["ready"], true);
            assert_eq!(recovered["text"], "edited prompt");
        }
    }

    #[test]
    fn editor_rejects_empty_destination_before_external_operations() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        let target = fake.seed(dir.path());
        fake.changed.set(true);
        let repository = crate::repository::at(dir.path());
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        let error = execute(
            dir.path(),
            &ActionRequest {
                request_id: "empty-editor-session".into(),
                action: Action::Editor {
                    target,
                    text: "prompt".into(),
                    session: Some(String::new()),
                },
            },
            &deps,
        )
        .unwrap_err();
        assert!(error.contains("Zellij 세션"));
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn stale_target_is_rejected_before_querying_its_panes() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        let target = fake.seed(directory.path());
        fake.changed.set(true);
        fake.routing.set(true);
        let repository = crate::repository::at(directory.path());
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        assert!(checked(&target, &deps).is_err());
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn launch_preflight_failure_is_failed_and_duplicate_is_not_reexecuted() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        let target = fake.seed(dir.path());
        let repository = crate::repository::at(dir.path());
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        let request = ActionRequest {
            request_id: "launch-preflight".into(),
            action: Action::Launch {
                session: "dev".into(),
                epoch: target.session_epoch,
                cwd: "/tmp".into(),
                tool: "unsupported-tool".into(),
            },
        };
        let result = action(dir.path(), request.clone(), &deps).unwrap();
        assert_eq!(result.state, RequestState::Failed);
        assert!(result.message.contains("지원하지 않는"));
        let duplicate = action(dir.path(), request, &deps).unwrap();
        assert_eq!(duplicate.state, result.state);
        assert_eq!(duplicate.message, result.message);
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn launch_in_preferred_session_does_not_query_broken_unrelated_session() {
        let host = FakeHost::default();
        host.routing.set(true);
        let path = fs::canonicalize("/tmp").unwrap();
        assert_eq!(
            find_launch_tab(["broken", "dev"].into_iter(), "dev", &path, &host).unwrap(),
            Some(("dev".into(), 3))
        );
        assert_eq!(*host.calls.borrow(), ["dev"]);

        host.calls.borrow_mut().clear();
        let missing = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(missing.path()).unwrap();
        let error =
            find_launch_tab(["broken", "dev"].into_iter(), "dev", &path, &host).unwrap_err();
        assert!(error.contains("broken") && error.contains("invalid JSON response"));
        assert_eq!(*host.calls.borrow(), ["dev", "broken"]);
    }

    #[test]
    fn next_verifies_exact_execution_and_returns_none_for_recycled_or_missing_pane() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        let target = fake.seed(dir.path());
        let repository = crate::repository::at(dir.path());
        {
            let mut locked = repository.begin_runtime().unwrap();
            locked.store.observe_pane(
                &target,
                dashboard_core::PaneInfo {
                    presence: dashboard_core::PanePresence::Present,
                    observed_at_ms: now_ms(),
                    ..Default::default()
                },
            );
            locked.commit().unwrap();
        }
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        // Freshly discovered agents stay within the screen startup grace.
        let request = dashboard_core::NextRequest {
            filter: dashboard_core::NextFilter::All,
            session: "dev".into(),
            pane_id: Some(7),
        };
        assert_eq!(
            next_agent(&request, &deps).unwrap().unwrap().identity,
            target
        );
        fake.missing_pane.set(true);
        assert!(next_agent(&request, &deps).unwrap().is_none());
        fake.missing_pane.set(false);
        fake.changed.set(true);
        assert!(next_agent(&request, &deps).unwrap().is_none());
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn duplicate_input_does_not_repeat_paste_or_enter() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        let target = fake.seed(directory.path());
        let repository = crate::repository::at(directory.path());
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        let request = ActionRequest {
            request_id: "input-once".into(),
            action: Action::Input {
                target,
                text: "한글\n두 줄".into(),
            },
        };
        assert_eq!(
            action(directory.path(), request.clone(), &deps)
                .unwrap()
                .state,
            RequestState::Succeeded
        );
        assert_eq!(
            action(directory.path(), request, &deps).unwrap().state,
            RequestState::Succeeded
        );
        assert_eq!(
            *fake.calls.borrow(),
            ["\x1b[200~한글\n두 줄\x1b[201~", "enter"]
        );
    }

    #[test]
    fn replaced_process_after_paste_blocks_enter_and_retry() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        fake.change_after_paste.set(true);
        let target = fake.seed(directory.path());
        let repository = crate::repository::at(directory.path());
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        let request = ActionRequest {
            request_id: "changed-input".into(),
            action: Action::Input {
                target,
                text: "hello".into(),
            },
        };
        assert_eq!(
            action(directory.path(), request.clone(), &deps)
                .unwrap()
                .state,
            RequestState::Uncertain
        );
        assert_eq!(
            action(directory.path(), request, &deps).unwrap().state,
            RequestState::Uncertain
        );
        assert_eq!(*fake.calls.borrow(), ["\x1b[200~hello\x1b[201~"]);
    }

    #[test]
    fn pin_protection_blocks_close_before_adapter_call() {
        let directory = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        let target = fake.seed(directory.path());
        {
            let mut locked = crate::repository::at(directory.path()).begin().unwrap();
            locked.store.set_pinned(&target.agent_id, true).unwrap();
            locked.commit().unwrap();
        }
        let repository = crate::repository::at(directory.path());
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        let request = ActionRequest {
            request_id: "pinned-close".into(),
            action: Action::Close { target },
        };
        let error = action(directory.path(), request, &deps).unwrap_err();
        assert!(error.contains("고정"));
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn missing_pane_blocks_resolution_and_input_even_when_process_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeHost::default();
        let target = fake.seed(dir.path());
        fake.missing_pane.set(true);
        let repository = crate::repository::at(dir.path());
        let deps = HostDependencies {
            repository: repository.as_ref(),
            runner: &fake,
            terminal: &fake,
        };
        assert!(resolve(&target.agent_id, &deps)
            .unwrap_err()
            .contains("pane no longer exists"));
        let result = action(
            dir.path(),
            ActionRequest {
                request_id: "missing".into(),
                action: Action::Input {
                    target,
                    text: "must not send".into(),
                },
            },
            &deps,
        )
        .unwrap();
        assert_eq!(result.state, RequestState::Uncertain);
        assert!(fake.calls.borrow().is_empty());
    }
}
