use crate::{host::HostDependencies, process};
use dashboard_core::{Action, ActionRequest, CodexWorkerModel};
use std::{env, path::Path};

pub fn codex_model(model: CodexWorkerModel) -> &'static str {
    match model {
        CodexWorkerModel::Sol => "gpt-6.2-sol",
        CodexWorkerModel::Astra => "gpt-6.2-astra",
    }
}

fn quote_shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn prompt(state: &Path, launch_id: &str) -> Result<String, String> {
    let executable = env::current_exe().map_err(|e| e.to_string())?;
    let executable = executable.to_str().ok_or("host path is not UTF-8")?;
    let state = state.to_str().ok_or("state path is not UTF-8")?;
    Ok(format!(
        "{}\n실행할 때는 spawn-worker 이름 대신 아래 명령 접두사를 그대로 사용하고, \
         뒤에 --model, --cwd, --prompt를 붙인다. 경로와 프롬프트는 각각 하나의 셸 인자로 전달한다.\n\n\
         {} --state-dir {} spawn-worker --orchestrator {}\n",
        include_str!("orchestrator-prompt.md"),
        quote_shell(executable),
        quote_shell(state),
        quote_shell(launch_id),
    ))
}

pub fn worker_request(args: &[String], deps: &HostDependencies) -> Result<ActionRequest, String> {
    let argv: Vec<_> = args.iter().map(String::as_str).collect();
    let ["--orchestrator", issuer, "--model", model, "--cwd", cwd, "--prompt", prompt] =
        argv.as_slice()
    else {
        return Err(
            "usage: spawn-worker --orchestrator ID --model sol|astra --cwd PATH --prompt TEXT"
                .into(),
        );
    };
    let model = match *model {
        "sol" => CodexWorkerModel::Sol,
        "astra" => CodexWorkerModel::Astra,
        _ => return Err("지원 모델: sol, astra".into()),
    };
    let runtime = deps.repository.runtime()?;
    let launch = runtime
        .launches
        .get(*issuer)
        .filter(|launch| launch.orchestrator)
        .ok_or("오케스트레이터 실행 기록을 찾을 수 없습니다")?;
    let inventory = process::inventory(deps.runner)?;
    let parent = inventory
        .found
        .iter()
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
                            == Some(*issuer)
                })
        })
        .ok_or("오케스트레이터 pane이 종료되었거나 실행 세대가 바뀌었습니다")?;
    Ok(ActionRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        action: Action::SpawnWorker {
            parent: parent.identity.clone(),
            model,
            cwd: (*cwd).into(),
            prompt: (*prompt).into(),
        },
    })
}
