use crate::{collector, host::HostDependencies, panes, process};
use dashboard_core::{
    Action, ActionRequest, CodexWorkerModel, FoundProcess, Liveness, PaneOutput, Status,
    StatusSource,
};
use serde::Serialize;
use std::{env, fs, path::Path};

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

pub fn codex_model(model: CodexWorkerModel) -> &'static str {
    match model {
        CodexWorkerModel::Sol => "gpt-6.2-sol",
        CodexWorkerModel::Astra => "gpt-6.2-astra",
    }
}

fn quote_shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn worker_prompt(task: &str) -> String {
    format!(
        "{}\n=== TASK ===\n{}",
        include_str!("worker-preamble.md"),
        task
    )
}

pub fn prompt(state: &Path, launch_id: &str) -> Result<String, String> {
    let executable = env::current_exe().map_err(|e| e.to_string())?;
    let executable = executable.to_str().ok_or("host path is not UTF-8")?;
    let state = state.to_str().ok_or("state path is not UTF-8")?;
    let host = quote_shell(executable);
    let state = quote_shell(state);
    let issuer = quote_shell(launch_id);
    Ok(format!(
        "{}\n실행할 때는 명령 이름 대신 아래 명령 접두사를 그대로 사용한다.\n\
         - 워커 생성: 뒤에 --model, --cwd, 그리고 --prompt 또는 --prompt-file을 붙인다. 경로와 프롬프트는 각각 하나의 셸 인자로 전달한다.\n\
         - 워커 목록 조회: 아래 worker-list 명령을 그대로 실행한다.\n\
         - 워커 화면 읽기: 아래 worker-read 명령 뒤에 --worker <에이전트ID>를 붙인다.\n\n\
         {host} --state-dir {state} spawn-worker --orchestrator {issuer}\n\
         {host} --state-dir {state} worker-list --orchestrator {issuer}\n\
         {host} --state-dir {state} worker-read --orchestrator {issuer}\n",
        include_str!("orchestrator-prompt.md"),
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

fn parse_worker_args(args: &[String]) -> Result<(&str, CodexWorkerModel, &str, String), String> {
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
                "usage: spawn-worker --orchestrator ID --model sol|astra --cwd PATH (--prompt TEXT | --prompt-file PATH)"
                    .into(),
            );
        }
    };
    let model = match model {
        "sol" => CodexWorkerModel::Sol,
        "astra" => CodexWorkerModel::Astra,
        _ => return Err("지원 모델: sol, astra".into()),
    };
    Ok((issuer, model, cwd, prompt))
}

pub fn worker_request(args: &[String], deps: &HostDependencies) -> Result<ActionRequest, String> {
    let (issuer, model, cwd, prompt) = parse_worker_args(args)?;
    let parent = resolve_orchestrator(issuer, deps)?;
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
        let wrapped = worker_prompt("테스트 작업 지시");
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
        assert_eq!(model, CodexWorkerModel::Sol);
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
