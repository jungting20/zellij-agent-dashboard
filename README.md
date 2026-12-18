# Zellij Agent Dashboard

별도 에이전트 관리 데몬 없이 Zellij 플러그인으로 에이전트 상태를 확인하고 pane을 조작하는 프로젝트다. `/Users/in05908_mac/zellij-with-codeagent`의 `agent-dashboard`를 먼저 이관하며, `/Users/in05908_mac/study/zj-agent-mob`의 훅과 상태 파일 구조를 참고한다.

조회·기본 조작과 보조 메뉴를 구현했다. Rust 상태 코어, 유한한 호스트 보조 명령, 백그라운드 수집기, 대시보드 화면과 Claude 훅 설정 생성기를 포함한다. 기능별 구현·검증 범위와 남은 작업은 [기능 이관표](docs/feature-map.md#현재-구현과-검증)에 정리한다.

## 실행

기본 대시보드는 Zellij `0.45.0`, 오케스트레이션 전용 탭은 `0.46.1`에서 검증했다. 빌드에는 rustup의 Rust `1.88.0`과 `wasm32-wasip1` 타깃이 필요하다. 현재 호스트 어댑터의 실행 검증 환경은 macOS다.

```sh
rustup toolchain install 1.88.0 --profile minimal --component rustfmt,clippy
rustup target add wasm32-wasip1 --toolchain 1.88.0
./scripts/build.sh
./scripts/install.sh
./scripts/dashboard.sh SESSION_NAME
```

클라이언트가 연결된 실행 중인 세션을 지정한다. Zellij 안에서는 세션 이름을 생략할 수 있다. 처음 로드할 때 표시되는 플러그인 권한을 승인하면 수집을 시작한다. 수집기는 화면 pane을 닫아도 남는다. 스크립트는 지정한 세션에만 수집기와 화면을 로드하며 사용자 Zellij 설정을 수정하지 않는다.

`n`으로 생성하는 에이전트(자식 worktree 에이전트 포함)는 도구별 전체 권한 옵션으로 실행한다. Codex는 `--dangerously-bypass-approvals-and-sandbox`, Cursor는 `--force --sandbox disabled --approve-mcps --trust`, Claude와 agy는 `--dangerously-skip-permissions`, Hermes는 `--yolo`를 사용한다. Pi는 `--approve`로 프로젝트 파일을 신뢰한다. Pi 확장 기능이 별도로 요구하는 승인은 이 옵션의 대상이 아니다. 기존 실행에는 소급 적용되지 않는다.

목록은 현재 pane이 확인된 실행만 표시하며 종료 기록과 Codex app-server는 제외한다. 상태는 훅이 연결되지 않은 실행에서 화면으로 판별한다. Claude 훅을 연결하면 해당 실행은 훅 경로로 전환한다. 별도 설정 파일을 생성해 Zellij pane 안의 Claude 실행에 적용한다.

```sh
mkdir -p .local
./dist/dashboard-host hook-config > .local/claude-dashboard.json
claude --settings "$PWD/.local/claude-dashboard.json"
```

훅 생성과 로드는 자동으로 전역 Claude 설정을 수정하지 않는다. `ZAD_STATE_DIR`로 다른 저장 위치를 사용하면 생성기에도 같은 절대 경로를 전달한다.

```sh
export ZAD_STATE_DIR="$PWD/.local/state"
./dist/dashboard-host --state-dir "$ZAD_STATE_DIR" hook-config > .local/claude-dashboard.json
./scripts/dashboard.sh SESSION_NAME
```

Codex/Claude 채팅 입력창에 보내지 않은 내용이 남아 있으면 프로젝트 칸 앞에 노란색 **`[입력중]`**을 표시한다. 다른 pane으로 포커스를 옮겨도 유지되며, 삭제하거나 전송한 뒤 빈 입력창이 관측되면 해제한다. 입력 내용은 저장하지 않고 기존 수집 주기에 따라 갱신한다. 다른 도구의 입력창 감지는 아직 지원하지 않는다.

상태는 기본적으로 `${XDG_STATE_HOME:-$HOME/.local/state}/zellij-agent-dashboard/store.sqlite3`에 저장한다. Repository 계층을 통해 SQLite를 사용하며 네이티브 host에 SQLite 라이브러리를 포함하므로 별도 DB 서버나 SQLite CLI 설치는 필요하지 않다. 기존 `store.json`은 최초 실행에 자동 이관하고 원본을 보존한다. 업그레이드 전에 이전 host를 사용하는 collector와 훅을 중단한다. 백업·복구와 버전 정책은 [공유 상태 문서](docs/architecture.md#공유-상태와-동시성)를 참고한다.

화면 키는 `j/k`, `↑/↓`, 숫자 `1–9` 선택, `/` 검색, `R` 새로고침, `Enter` pane 이동이다. `q` 또는 `Esc`로 대시보드를 닫는다. `Tab`은 검색 결과에서 살아 있는 `working` 에이전트만 순환 선택한다. 마지막 대상 다음에는 처음으로 돌아가며 대상이 없으면 선택을 유지한다. `a` 추가 메뉴(`a a` 에이전트 추가, `a t` 태그), `i` 입력(working 중 자동 예약), `Q` 예약 큐, `d` 종료, `n` 새 실행(`a a`와 같은 경로·도구 선택), `p` 마지막 지시, `I` 외부 에디터, `g` worktree 메뉴, `m` 병합 지시, `u` 최근 조작 결과를 제공한다. 보조 메뉴 전체 흐름의 실제 검증은 남아 있다.

`S`는 선택한 에이전트가 속한 세션을 고정하거나 해제한다. 고정된 세션은 이름 앞에 `*`를 표시한다. 같은 세션에서 새 에이전트가 발견되면 해당 그룹에 추가된다. `Space`는 선택한 에이전트의 개별 고정을 바꾼다. 개별 고정한 에이전트는 세션과 탭에 관계없이 목록 맨 위에 모인다. 각 구역에서는 고정된 세션이 먼저 나온다. 자식은 부모의 고정 상태를 따라 함께 표시된다. 개별 고정은 종료 보호와 전역 고정 필터에도 사용한다. 세션 고정과 개별 고정은 독립적으로 저장된다.

병합 지시 화면은 `g m` 또는 `m`으로 연다. `a`는 스크롤 밖의 병합 후보까지 전체 선택하고, `Space`는 현재 항목을 선택하거나 해제한다. `Enter`는 선택한 자식 브랜치를 부모 에이전트에 한 번에 전달한다. 선택을 바꾸지 않고 `Enter`를 누르면 커서가 가리키는 브랜치의 병합 지시를 보낸다. 부모와 대상 자식은 모두 `idle` 또는 `done` 상태여야 한다.

## 전역 agent next 키

`Alt q`로 대시보드를 열려면 `shared_except "locked"`에 다음 키를 추가한다. 아래 collector 설정과 같은 경로를 사용한다. 수집기가 유한한 host 명령으로 창을 처음부터 너비·높이 90%로 생성하므로 실행용 terminal pane과 크기 변경 단계가 없다. 이미 열린 화면은 재사용한다. 여러 클라이언트에서는 agent next와 동일하게 연결된 최소 ID 클라이언트가 처리한다.

```kdl
bind "Alt q" {
    MessagePlugin "agent-dashboard" {
        mode "collector"
        name "agent-dashboard-open"
    }
    SwitchToMode "normal";
}
```

CLI에서는 `bash scripts/open-dashboard.sh SESSION_NAME`으로 같은 동작을 요청한다. host와 WASM은 같은 `dist` 디렉터리에 둔다. 실행 중인 collector에는 새 메시지 처리를 위해 대상을 지정한 reload가 필요하다.

대시보드에서 `Enter`로 이동하면 대상 실행을 다시 확인한 뒤 에이전트 pane으로 이동하고 대시보드 pane을 닫는다. 대상 확인에 실패하면 대시보드를 유지하고 오류를 표시한다. collector는 계속 동작하며 `Alt q`로 대시보드를 다시 열 수 있다.

대시보드에서 `o`를 누르고 최근 경로를 고르거나 Git 저장소의 절대 경로를 입력한 뒤 Enter를 누른다. 방향키 또는 `j`/`k`로 Codex나 Cursor를 선택하고 Enter로 실행한다. 두 선택 화면에서 Esc 또는 Ctrl+C로 취소할 수 있다. 선택한 경로가 열린 세션을 찾고, 후보가 없으면 폴더 이름을 프로젝트 세션으로 사용한다. 실행마다 대상 세션에 새 전용 탭이 열린다. 대시보드는 열린 상태를 유지한다.

Codex를 선택하면 Zellij가 `~/.config/zellij/layouts/agent-dashboard-orchestration.kdl`을 읽어 전용 탭을 연다. 대시보드는 기록용 슬롯을 닫고 오케스트레이터 슬롯에 선택한 작업 디렉터리에서 `pi-orch codex`를 실행한다. 탭은 하단 compact-bar와 실행 pane 하나로 시작한다. `pi-orch`는 첫 워커를 시작할 때 오른쪽에 완료 기록용 Neovim을 연다.

Cursor를 선택하면 첫 행 왼쪽에 오케스트레이터가, 오른쪽에 완료 기록을 여는 Neovim이 놓인다. 워커는 둘째 행부터 생성 순서대로 한 행에 최대 네 개씩 놓인다. 다른 탭을 보고 있어도 워커는 부모 탭에 추가된다.

Cursor 워커는 기본으로 `sonnet5.5`를 쓰고 복잡한 판단에는 `opus5.5`를 쓴다. 사용자가 지원 모델 중 하나를 지정하면 그 모델을 우선한다. Cursor CLI `agent`에는 각각 `claude-sonnet-5-5-medium`과 `claude-opus-5-5-medium`을 전달한다. Cursor 오케스트레이터는 Opus 5.5로 시작한다. CLI가 지정 모델을 사용할 수 없으면 pane에 오류가 표시된다.

Cursor 오케스트레이터는 `cursor/<슬러그>` 브랜치와 `../<저장소명>-wt/<슬러그>` worktree를 만들고, 워커는 그 worktree에서 작업을 시작한다. 대시보드에서 Cursor 오케스트레이터는 `ORCH`, 워커는 그 아래에 `↳`로 표시된다.

세션 이름을 변경하면 macOS/Linux 호스트가 현재 Unix socket의 서버 PID를 확인해 새 이름으로 수집·이동한다. 기존 프로세스의 환경변수와 서버 argv에는 옛 이름이 남으므로 프로세스의 서버 조상과 함께 확인한다. 같은 실행의 작업 상태, 감지 출처, 고정·별칭은 유지하며 이전 이름의 조작 대상은 거절한다. 상태 파일 형식 변경은 없고, 기존 설치본에서 옛 이름이 남았다면 새 host 설치 후 collector 갱신과 대시보드 `R` 또는 재열기로 복구한다.

`e`는 선택한 에이전트 pane의 현재 폴더에서 `nvim .`을 실행한다. Neovim은 대시보드가 있는 세션의 새 floating pane에 열리며 종료하면 대시보드로 돌아온다. 실행 환경의 PATH에 `nvim`이 필요하다.

별도 bridge 없이 같은 `agent-dashboard.wasm`의 collector가 `agent-next` 메시지를 처리한다. 대시보드 화면이 닫혀 있어도 사용할 수 있다. 연결된 클라이언트 중 가장 작은 ID의 클라이언트가 처리하며 그 클라이언트의 현재 세션·pane을 기준으로 순환한다. 기본 순서는 대시보드 표시 순서이며 idle 필터는 아래의 최근 전환 순서를 사용한다. 종료·미확인 실행과 부재 pane은 제외하고 이동 직전 실행 세대를 재검증한다. 고정 필터는 개별 에이전트의 부모 고정 상속을 적용한다.

`Alt i`와 `Alt p`의 idle 이동은 실행별 마지막 `working → idle` 전환 시각이 최신인 순서로 순환한다. 현재 실행이 후보이면 그 다음으로 오래된 후보로 이동하고, 후보가 아니면 최신 후보부터 시작한다. 끝에서는 최신 후보로 돌아간다. 전환 기록이 없는 초기 idle·이전 버전의 실행은 뒤에 두고, 시각이 같은 경우에는 표시 순서를 유지한다. 같은 idle의 반복 관측은 순서를 바꾸지 않는다. 해당 대상이 없으면 이동하지 않는다.

대시보드에서 `b`를 누르면 이전 pane으로 돌아간다. 대시보드 `Enter`와 전역 `agent-next`는 이동 전의 터미널 pane을 최대 10개 저장한다. 같은 pane에 머무르면 기록을 추가하지 않으며, 닫힌 pane이나 교체된 에이전트 실행은 건너뛴다. 현재 이동의 도착 pane에서 연속으로 돌아갈 수 있고, 다른 pane에서 새 이동을 시작하면 그 pane부터 새 기록을 쌓는다. 일반 셸 pane과 다른 세션의 pane도 돌아갈 수 있다. 대시보드에서는 floating 창 아래의 터미널 pane을 출발점으로 사용한다.

기록은 상태 디렉터리의 `navigation-v1.json`에 저장되어 collector 재로딩 뒤에도 남는다. 파일이 없으면 빈 기록으로 시작한다. 기록을 초기화하거나 JSON이 손상된 경우 해당 파일을 옮긴 뒤 다시 이동하면 새 파일이 생성된다.

working(또는 compact) 중 `i`로 보낸 지시는 에이전트별 예약 큐에 FIFO로 추가한다. idle에서 예약이 없으면 즉시 전송하며, 이미 대기/전송 중인 예약이 있으면 그 뒤에 추가해 순서를 유지한다. collector가 idle 화면 또는 훅의 턴 완료를 확인하면 하나를 전송하고, 해당 지시의 working 시작과 다음 idle/턴 완료가 확인되어야 다음 항목을 전송한다. 여러 지시는 입력창을 다시 열어 하나씩 추가한다. 한 실행당 최대 32개·전체 텍스트 64 KiB다.

`Q`에서 진행 상태와 대기 목록을 확인한다. Enter는 전체 내용 보기, `d`는 선택한 대기 항목 취소다. 전송 결과 불명확·작업 실패·시작 확인 시간 초과 시 자동 진행과 재전송을 멈춘다. 실제 에이전트에서 전송 여부를 확인한 뒤 `Q` → `r`의 확인 메뉴에서 재개하면 불명확한 항목은 다시 보내지 않고 다음 예약부터 진행한다. 전송/실행 중인 항목은 `d`로 취소하거나 중단하지 않는다. collector reload 후 큐는 보존되며, 에이전트가 종료·교체되면 이전 예약을 새 실행에 전달하지 않는다. 화면 관측 사이에 짧은 작업이 끝나 시작을 확인하지 못한 경우에도 자동 추정 대신 확인 대기로 멈춘다.

각 컴퓨터에서 `bash scripts/build.sh && bash scripts/install.sh`를 실행하면 WASM과 해당 컴퓨터용 host를 `~/.config/zellij/plugins/`에 함께 설치한다. 전용 레이아웃 `agent-dashboard-orchestration.kdl`과 같은 이름의 `.swap.kdl`은 `~/.config/zellij/layouts/`에 설치한다. Zellij `config.kdl`의 기존 `plugins` 블록에 아래 별칭을 추가한다.

```kdl
plugins {
    agent-dashboard location="file:~/.config/zellij/plugins/agent-dashboard.wasm"
}
```

`host_path`를 생략하면 `~/.config/zellij/plugins/dashboard-host`를 사용하고, `state_dir`를 생략하면 host의 HOME/XDG 기본 상태 경로를 사용한다. 명시할 때는 절대 경로나 `~/` 경로를 지원한다. 설정과 payload는 셸의 위치 인자로 전달한다. 별칭 변경은 Zellij 세션 재시작 후 반영된다. `load_plugins`와 키의 설정은 동일하게 유지하며 `scripts/dashboard.sh`에서도 같은 WASM과 상태 경로를 사용한다. 기존 `agent-next-bridge.wasm`, `executable_path`, `bridge_revision` 설정을 대체한다.

```kdl
keybinds {
    shared_except "locked" {
        bind "Alt u" {
            MessagePlugin "agent-dashboard" {
                mode "collector"
                name "agent-next"
                payload "pinned-only"
            }
        }
        bind "Alt b" {
            MessagePlugin "agent-dashboard" {
                mode "collector"
                name "agent-prev"
            }
        }
    }
}
load_plugins {
    "agent-dashboard" {
        mode "collector"
    }
}
```

`Alt b`는 대시보드가 닫힌 상태에서도 이전 pane으로 돌아간다. 아래 이동 키는 `agent-next`와 해당 payload를 사용한다.

| 키 | payload | 대상 |
|---|---|---|
| `Alt u` | `pinned-only` | 고정 |
| `Alt i` | `idle-and-pinned` | 고정 waiting 우선, 없으면 idle |
| `Alt o` | `unpinned-only` | 일반 |
| `Alt p` | `idle-and-unpinned` | 일반 waiting 우선, 없으면 idle |
| `Alt w` | `non-idle` | idle 이외 전체 · 고정 여부 무관 |

`Alt i`/`Alt p`는 해당 고정 필터의 `waiting`을 먼저 순환한다. `waiting`이 없으면 이전 상태와 관계없이 가장 최근 idle로 전환한 순서로 idle을 순환한다.

`Alt w`는 개별 고정 여부와 관계없이 `idle` 이외의 상태(`working`, `waiting`, `compact`, `done`, `failed`, `found`)인 실행을 순환한다. 종료되거나 pane이 없거나 생존이 확인되지 않은 실행은 제외한다. `all`, `working-only` payload도 지원하며 대시보드 `Tab`은 기존처럼 working만 선택한다. 대상 지정 없이 브로드캐스트한 `agent-next`는 무시하고 collector를 지정한 private 메시지만 처리한다. 화면 인스턴스는 이동 요청을 처리하지 않는다. Zellij 0.45.0의 키 메시지는 여러 클라이언트 인스턴스로 전달되므로 연결된 최소 ID 클라이언트만 처리하고 다른 인스턴스는 요청을 버린다. 다중 클라이언트에서는 처리 클라이언트의 초점만 이동하며, 키를 누른 클라이언트 식별자는 메시지 계약에 없다. 연속 키는 순서대로 처리한다. 활성 config.kdl의 키바인딩 변경은 파일 감시로 실행 중 세션에도 반영된다. 플러그인 별칭 위치 변경은 세션 재시작이 필요하며 설치·reload할 때는 대상을 명시한다.

Claude, Codex, Cursor CLI(`agent`), Gemini(`agy`/`gemini`), Hermes와 Pi 프로세스를 발견한다. macOS와 Linux에서는 `pi` 실행 파일, Node의 Pi CLI 진입점, Pi가 설정한 `pi` 프로세스 제목으로 Pi를 식별한다. Node 실행에서는 스크립트 인자 하나를 확인한다. 도구별 실제 검증 범위는 기능 이관표를 따른다. 상세 훅 어댑터는 현재 Claude만 제공한다. Claude, Codex, Gemini, Cursor는 훅이 없으면 화면 규칙으로 상태를 판별한다. Hermes와 Pi는 화면 규칙이 없어 `found`로 표시한다. 훅 없는 경로 정보는 프로세스가 상속한 `PWD`나 확인한 pane 메타데이터를 사용한다.

## 검증

```sh
./scripts/check.sh
python3 scripts/smoke.py
python3 scripts/smoke.py --navigation-only
python3 scripts/smoke.py --session-pins-only
python3 scripts/smoke.py --orchestration-only
python3 scripts/smoke.py --portable-paths
python3 scripts/smoke.py --real-claude
```

smoke 검증은 이름이 무작위인 전용 임시 세션만 만들고 종료한다. `--session-pins-only`는 `scripts/install.sh`로 설치한 host와 WASM을 사용한다. `--portable-paths`는 플러그인 별칭과 `~/` host·상태 경로로 같은 검증을 실행한다. `--real-claude`는 격리한 설정으로 Claude를 실행하고 모델 요청 없이 SessionStart 훅을 확인한다. 테스트용 `codex` 실행 파일은 프로세스 발견용 fixture다. 상세 범위와 결과는 [실행 검증 기록](docs/runtime-validation.md)에 기록한다.

## 현재 구현 범위

- 백그라운드 수집기와 화면용 대시보드를 분리한다.
- 실행별로 훅 또는 화면 중 하나로 상태를 관측하고 프로세스 스캔으로 생존 여부를 확인한다.
- 여러 Zellij 세션의 상태, 작업 요약, 경과 시간, 마지막 보고 시점을 표시한다.
- 고정된 세션을 위에 배치하는 단일 목록, 세션·탭 그룹, launch ID로 연결한 부모·자식 계층과 활동 기록을 표시한다.
- 목록 이동, 검색, 새로고침, 선택한 pane으로 이동을 제공한다.
- 고정·별칭 저장, 입력 전송, 종료, 새 에이전트 실행과 요청 결과 저장을 제공한다.
- `n` 실행은 선택 경로와 기존 terminal pane의 현재 cwd를 정규화해 비교하고, 일치하는 세션·탭에 새 pane을 만든다. 여러 후보는 대시보드 세션을 우선하며, 후보가 없으면 폴더 이름의 세션·탭을 만들고 선택한 agent를 실행한다. 새 세션은 사용자 Zellij 기본 레이아웃과 연관 swap 레이아웃을 사용하며, 생성된 탭 이름을 프로젝트 이름으로 맞춘다. 같은 이름의 실행 중 세션이 있으면 해당 세션에 새 프로젝트 탭을 추가하며, 종료된 세션은 탐색에서 제외한다. 일치하는 탭이 여전히 여러 개면 오류를 표시한다.
- 마지막 지시·출력 preview·에디터·최근 경로·worktree 등의 보조 메뉴를 제공한다. 실제 검증 범위는 기능별로 구분한다.

에이전트별 FIFO 예약 입력은 지원한다. 티켓 큐, 시간·조건 기반 후속 지시 스케줄러, 전체 RuntimeService, 기존 HTTP API의 이관은 후속 작업으로 남긴다. 기존 대시보드의 관련 메뉴도 기능 이관표에서 추적한다.

## 문서

- [구현 계획](docs/implementation-plan.md): 단계별 작업과 완료 조건
- [아키텍처](docs/architecture.md): 수집기, 화면, 상태 저장, 메시지 계약
- [기능 이관표](docs/feature-map.md): 기존 기능과 이번 구현 범위

## 기술 방향

Rust와 Zellij `0.45.0`에 맞춘 `zellij-tile`로 WASI 실행 파일을 만든다. 하나의 플러그인 바이너리가 설정에 따라 `collector`와 `dashboard` 역할로 실행된다.

Zellij 서버가 수집기의 실행 기반이다. 수집기는 2초마다 유한한 호스트 명령을 실행하고 공유 SQLite 저장소를 갱신한다. 여러 수집기의 쓰기는 SQLite 트랜잭션으로 직렬화하고 프로세스 스캔은 공유 주기로 제한한다. 모든 수집기 세션이 종료되면 수집도 중단되고, 다음 실행에서 저장 상태와 실제 프로세스를 대조해 복원한다.

프로세스 탐지와 파일 갱신에 호스트 프로그램이 필요하면 요청 하나를 처리하고 종료하는 보조 명령을 사용한다. 기존 `agentd` 또는 `zellij-agent daemon serve`에 연결하지 않는다.

상태 변경은 코어 메서드로 모았으며, 용도별 Repository 조회와 작업별 트랜잭션의 변경분 저장을 적용했다. DB 구조 버전 1은 2로 자동 이관한다. 이관 전 백업과 롤백 방법은 공유 상태 문서를 따른다. 프로젝트별 독립 그룹과 보조 메뉴 전체 실동작 검증 등의 남은 기능 작업은 [계획](docs/implementation-plan.md)과 기능 이관표에서 추적한다.

여러 브랜치의 병합 지시는 조작 기록에 `merge_children`으로 저장한다. 상태 스키마 버전은 유지하며 기존 단일 브랜치 기록도 읽을 수 있다. 구버전으로 복구할 때는 다중 병합 지시를 보내기 전의 SQLite 백업을 사용한다.
