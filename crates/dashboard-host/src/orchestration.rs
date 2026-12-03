use crate::{collector, host::HostDependencies, panes, process};
use dashboard_core::{
    Action, ActionRequest, FoundProcess, Liveness, OrchestratorTool, PaneOutput, Status,
    StatusSource, WorkerModel,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerSummary {
    pub agent_id: String,
    pub pane_id: u32,
    pub session_name: String,
    pub cwd: String,
    pub tool: String,
    pub liveness: Liveness,
    pub status: Status,
    pub ended: bool,
    pub status_source: StatusSource,
    pub summary: String,
}

pub fn model_id(model: WorkerModel) -> &'static str {
    match model {
        WorkerModel::Sol => "gpt-6.2-sol",
        WorkerModel::Astra => "gpt-6.2-astra",
        WorkerModel::Sonnet55 => "claude-sonnet-5-5-medium",
        WorkerModel::Opus55 => "claude-opus-5-5-medium",
    }
}

fn worker_models(tool: OrchestratorTool) -> [(&'static str, WorkerModel); 2] {
    match tool {
        OrchestratorTool::Codex => [("sol", WorkerModel::Sol), ("astra", WorkerModel::Astra)],
        OrchestratorTool::Cursor => [
            ("sonnet5.5", WorkerModel::Sonnet55),
            ("opus5.5", WorkerModel::Opus55),
        ],
    }
}

pub fn judgment_model(tool: OrchestratorTool) -> WorkerModel {
    worker_models(tool)[1].1
}

fn model_error(tool: OrchestratorTool) -> String {
    let [(default, _), (judgment, _)] = worker_models(tool);
    format!(
        "{} 오케스트레이터의 지원 모델: {default}, {judgment}",
        tool.label()
    )
}

pub fn validate_worker_model(tool: OrchestratorTool, model: WorkerModel) -> Result<(), String> {
    worker_models(tool)
        .iter()
        .any(|(_, supported)| *supported == model)
        .then_some(())
        .ok_or_else(|| model_error(tool))
}

fn quote_shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

// Refresh the read-only buffer only when an append changes its size.
pub const FOLLOW_LOG: &str = r#"lua
local buffer = vim.api.nvim_get_current_buf()
local size = -1
vim.fn.timer_start(300, function()
    if vim.api.nvim_get_current_buf() ~= buffer then return end
    local current = vim.fn.getfsize(vim.api.nvim_buf_get_name(buffer))
    if current >= 0 and current ~= size then
        vim.cmd('silent edit!')
        vim.cmd('normal! G')
        size = current
    end
end, {['repeat'] = -1})"#;

pub fn log_path(state: &Path, issuer: &str) -> PathBuf {
    let digest = Sha256::digest(issuer.as_bytes());
    let key: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    state.join(format!("completion-{key}.log"))
}

pub fn worker_prompt(task: &str, state: &Path, worker: &str) -> Result<String, String> {
    let executable = env::current_exe().map_err(|e| e.to_string())?;
    Ok(format!(
        "{}\n작업 완료 후 최종 보고 직전에 아래 명령을 한 번 실행한다. 가운데 줄 전체를 실제 작업의 짧은 한 줄 요약으로 바꾼다. 브랜치명은 명령이 자동으로 읽는다.\n{} --state-dir {} worker-complete {} <<'ZAD_SUMMARY'\n간단한완료작업\nZAD_SUMMARY\n\n=== TASK ===\n{}",
        include_str!("worker-preamble.md"), quote_shell(executable.to_str().ok_or("invalid host path")?),
        quote_shell(state.to_str().ok_or("invalid state path")?), quote_shell(worker), task
    ))
}

pub fn complete(
    state: &Path,
    worker_id: &str,
    summary: &str,
    deps: &HostDependencies,
) -> Result<(), String> {
    let summary = summary
        .strip_suffix('\n')
        .unwrap_or(summary)
        .trim_matches(' ');
    if summary.is_empty() || summary.chars().any(char::is_control) {
        return Err("완료 요약은 한 줄이어야 합니다".into());
    }
    let runtime = deps.repository.runtime()?;
    let worker = runtime
        .launches
        .get(worker_id)
        .ok_or("워커 실행 기록이 없습니다")?;
    let parent = worker.parent_id.as_ref().ok_or("워커의 부모가 없습니다")?;
    let (issuer, _) = runtime
        .launches
        .iter()
        .find(|(_, launch)| launch.orchestrator && launch.agent_id.as_ref() == Some(parent))
        .ok_or("오케스트레이터 실행 기록이 없습니다")?;
    let branch = crate::actions::git(Path::new(&worker.cwd), &["branch", "--show-current"], deps)?;
    if branch.is_empty() {
        return Err("워커 worktree의 현재 브랜치가 없습니다".into());
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(log_path(state, issuer))
        .map_err(|e| format!("완료 기록 열기 실패: {e}"))?;
    fs2::FileExt::lock_exclusive(&file).map_err(|e| e.to_string())?;
    file.write_all(format!("{branch}-{summary}\n").as_bytes())
        .map_err(|e| e.to_string())
}

pub fn prompt(tool: OrchestratorTool, state: &Path, launch_id: &str) -> Result<String, String> {
    let executable = env::current_exe().map_err(|e| e.to_string())?;
    let executable = executable.to_str().ok_or("host path is not UTF-8")?;
    let state = state.to_str().ok_or("state path is not UTF-8")?;
    let [(default, _), (judgment, _)] = worker_models(tool);
    Ok(format!(
        include_str!("orchestrator-prompt.md"),
        tool = tool.label(),
        branch_prefix = tool.id(),
        default = default,
        judgment = judgment,
        host = quote_shell(executable),
        state = quote_shell(state),
        issuer = quote_shell(launch_id),
    ))
}

fn resolve_orchestrator(issuer: &str, deps: &HostDependencies) -> Result<FoundProcess, String> {
    let runtime = deps.repository.runtime()?;
    let launch = runtime
        .launches
        .get(issuer)
        .filter(|launch| launch.orchestrator)
        .ok_or("오케스트레이터 실행 기록을 찾을 수 없습니다")?;
    let inventory = process::inventory(deps.runner)?;
    inventory
        .found
        .into_iter()
        .find(|found| {
            let id = &found.identity;
            id.session_epoch == launch.epoch
                && Some(id.pane_id) == launch.pane_id
                && found.tool == launch.tool
                && launch.agent_id.as_ref().is_none_or(|recorded| {
                    runtime
                        .agents
                        .get(recorded)
                        .is_some_and(|agent| agent.identity.incarnation_id == id.incarnation_id)
                })
                && inventory.processes.iter().any(|process| {
                    process.pid == id.pid
                        && process::env_value(&process.command, "ZAD_LAUNCH_ID").as_deref()
                            == Some(issuer)
                })
        })
        .ok_or_else(|| "오케스트레이터 pane이 종료되었거나 실행 세대가 바뀌었습니다".into())
}

fn parse_worker_args(args: &[String]) -> Result<(&str, &str, &str, String), String> {
    let argv: Vec<_> = args.iter().map(String::as_str).collect();
    let (issuer, model, cwd, prompt) = match argv.as_slice() {
        ["--orchestrator", issuer, "--model", model, "--cwd", cwd, "--prompt", prompt] => {
            (*issuer, *model, *cwd, (*prompt).to_owned())
        }
        ["--orchestrator", issuer, "--model", model, "--cwd", cwd, "--prompt-file", path] => {
            let content = fs::read_to_string(path)
                .map_err(|e| format!("프롬프트 파일을 읽을 수 없습니다 ({path}): {e}"))?;
            (*issuer, *model, *cwd, content)
        }
        _ => {
            return Err(
                "usage: spawn-worker --orchestrator ID --model MODEL --cwd PATH (--prompt TEXT | --prompt-file PATH)"
                    .into(),
            );
        }
    };
    Ok((issuer, model, cwd, prompt))
}

pub fn worker_request(args: &[String], deps: &HostDependencies) -> Result<ActionRequest, String> {
    let (issuer, alias, cwd, prompt) = parse_worker_args(args)?;
    let parent = resolve_orchestrator(issuer, deps)?;
    let tool =
        OrchestratorTool::from_id(&parent.tool).ok_or("지원하지 않는 오케스트레이터 도구")?;
    let model = worker_models(tool)
        .into_iter()
        .find_map(|(name, model)| (name == alias).then_some(model))
        .ok_or_else(|| model_error(tool))?;
    Ok(ActionRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        action: Action::SpawnWorker {
            parent: parent.identity,
            model,
            cwd: cwd.into(),
            prompt,
        },
    })
}

pub fn worker_list(args: &[String], deps: &HostDependencies) -> Result<Vec<WorkerSummary>, String> {
    let argv: Vec<_> = args.iter().map(String::as_str).collect();
    let ["--orchestrator", issuer] = argv.as_slice() else {
        return Err("usage: worker-list --orchestrator ID".into());
    };
    let parent = resolve_orchestrator(issuer, deps)?;
    let snapshot = collector::scan(deps)?;
    let mut workers: Vec<WorkerSummary> = snapshot
        .agents
        .into_iter()
        .filter(|agent| agent.parent_id.as_deref() == Some(parent.identity.agent_id.as_str()))
        .map(|agent| WorkerSummary {
            agent_id: agent.identity.agent_id,
            pane_id: agent.identity.pane_id,
            session_name: agent.identity.session_name,
            cwd: agent.cwd,
            tool: agent.tool,
            liveness: agent.liveness,
            status: agent.status,
            ended: agent.ended,
            status_source: agent.status_source,
            summary: agent.summary,
        })
        .collect();
    workers.sort_by(|a, b| a.pane_id.cmp(&b.pane_id).then(a.agent_id.cmp(&b.agent_id)));
    Ok(workers)
}

pub fn worker_read(args: &[String], deps: &HostDependencies) -> Result<PaneOutput, String> {
    let argv: Vec<_> = args.iter().map(String::as_str).collect();
    let ["--orchestrator", issuer, "--worker", worker_id] = argv.as_slice() else {
        return Err("usage: worker-read --orchestrator ID --worker AGENT_ID".into());
    };
    let parent = resolve_orchestrator(issuer, deps)?;
    let worker = deps
        .repository
        .agent(worker_id)?
        .ok_or("워커 에이전트를 찾을 수 없습니다")?;
    if worker.parent_id.as_deref() != Some(parent.identity.agent_id.as_str()) {
        return Err("이 오케스트레이터에 속한 워커가 아닙니다".into());
    }
    panes::preview(&worker, deps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_prompt_wraps_task_with_preamble_and_marker() {
        let wrapped = worker_prompt("테스트 작업 지시", Path::new("/state"), "worker").unwrap();
        assert!(wrapped.contains("Zellij 대시보드 오케스트레이터가 실행한 워커"));
        assert!(wrapped.contains("임의로 서브에이전트나 보조 워커를 띄우지 않는다"));
        assert!(wrapped.contains("사용자가 이 pane에 직접 지시를 내리면"));
        assert!(wrapped.ends_with("\n=== TASK ===\n테스트 작업 지시"));
    }

    #[test]
    fn parse_worker_args_reads_prompt_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("task.md");
        fs::write(&file, "첫 줄\n둘째 줄 '따옴표'").unwrap();
        let args = vec![
            "--orchestrator".into(),
            "launch-1".into(),
            "--model".into(),
            "sol".into(),
            "--cwd".into(),
            "/tmp/wt".into(),
            "--prompt-file".into(),
            file.to_string_lossy().into_owned(),
        ];
        let (issuer, model, cwd, prompt) = parse_worker_args(&args).unwrap();
        assert_eq!(issuer, "launch-1");
        assert_eq!(model, "sol");
        assert_eq!(cwd, "/tmp/wt");
        assert_eq!(prompt, "첫 줄\n둘째 줄 '따옴표'");
    }

    #[test]
    fn parse_worker_args_reports_missing_prompt_file() {
        let args = vec![
            "--orchestrator".into(),
            "launch-1".into(),
            "--model".into(),
            "astra".into(),
            "--cwd".into(),
            "/tmp/wt".into(),
            "--prompt-file".into(),
            "/nonexistent/path/task.md".into(),
        ];
        let err = parse_worker_args(&args).unwrap_err();
        assert!(err.contains("프롬프트 파일을 읽을 수 없습니다"));
    }
}
