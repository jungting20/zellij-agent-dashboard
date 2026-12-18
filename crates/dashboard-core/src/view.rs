use crate::{
    text::{wrap, Line},
    Agent, Liveness, PaneOutput, Snapshot, Status, StatusSource,
};
use std::collections::BTreeSet;
use unicode_width::UnicodeWidthStr;

// Match zellij-with-codeagent's terminal palette.
const GREEN: u8 = 42;
const RED: u8 = 196;
const BLUE: u8 = 39;
const ORANGE: u8 = 214;
const SESSION: u8 = 69;
const TAB: u8 = 75;
const MUTED: u8 = 244;
const PINNED: u8 = 220;

#[derive(Default)]
pub struct View {
    pub menu: Option<crate::menu::Menu>,
    pub selected_id: Option<String>,
    pub query: String,
    pub searching: bool,
    pub source_session: String,
    pub output: Option<PaneOutput>,
    pub instruction_open: bool,
    pub instruction_offset: usize,
    instruction_text: String,
    instruction_at: Option<u64>,
    initial_selection_done: bool,
}

enum Row<'a> {
    Session(&'a Agent, usize),
    Tab(&'a Agent, usize),
    Agent(&'a Agent, usize),
    Empty,
}

impl View {
    pub fn rows<'a>(&self, snapshot: &'a Snapshot) -> Vec<&'a Agent> {
        let query = self.query.to_lowercase();
        let mut rows: Vec<_> = snapshot
            .agents
            .iter()
            .filter(|a| a.visible())
            .filter(|a| {
                query.is_empty()
                    || format!(
                        "{} {} {} {} {} {} {}",
                        a.tool,
                        a.cwd,
                        a.summary,
                        a.alias,
                        a.identity.session_name,
                        a.pane.tab_name,
                        a.status.label()
                    )
                    .to_lowercase()
                    .contains(&query)
            })
            .map(|a| (a, hierarchy_root(snapshot, a, true)))
            .collect();
        rows.sort_by_key(|&(a, root)| {
            (
                !root.pinned,
                !snapshot.pinned_sessions.contains(&a.identity.session_epoch),
                a.identity.session_name.as_str(),
                a.identity.session_epoch.as_str(),
                root.pane.tab_id,
                root.pane.tab_name.as_str(),
                a.liveness != Liveness::Live,
                a.status.rank(),
                a.identity.pane_id,
                a.identity.agent_id.as_str(),
            )
        });
        let mut ordered = Vec::with_capacity(rows.len());
        let mut visited = BTreeSet::new();
        for group in rows.chunk_by(|&(_, a), &(_, b)| same_session(a, b) && same_tab(a, b)) {
            let agents: Vec<_> = group.iter().map(|&(a, _)| a).collect();
            let roots = agents.iter().copied().filter(|a| {
                !agents.iter().any(|p| {
                    a.parent_id.as_deref() == Some(p.identity.agent_id.as_str())
                        && p.identity.agent_id != a.identity.agent_id
                })
            });
            // Malformed cycles stay in their own group and appear exactly once.
            for agent in roots.chain(agents.iter().copied()) {
                visit(agent, &agents, &mut ordered, &mut visited);
            }
        }
        ordered
    }

    pub fn reconcile_selection(&mut self, snapshot: &Snapshot) {
        self.reconcile_selection_at(snapshot, None);
    }

    pub fn reconcile_selection_after_close(&mut self, before: &Snapshot, snapshot: &Snapshot) {
        let index = self
            .rows(before)
            .iter()
            .position(|a| Some(&a.identity.agent_id) == self.selected_id.as_ref());
        self.reconcile_selection_at(snapshot, index);
    }

    fn reconcile_selection_at(&mut self, snapshot: &Snapshot, close_index: Option<usize>) {
        let rows = self.rows(snapshot);
        if !rows
            .iter()
            .any(|a| Some(&a.identity.agent_id) == self.selected_id.as_ref())
        {
            let preferred = if self.initial_selection_done {
                None
            } else {
                rows.iter()
                    .find(|a| a.identity.session_name == self.source_session)
            };
            self.selected_id = close_index
                .and_then(|index| rows.get(index.min(rows.len().saturating_sub(1))))
                .or(preferred)
                .or_else(|| rows.first())
                .map(|a| a.identity.agent_id.clone());
        }
        self.initial_selection_done |= !rows.is_empty();
        if self
            .output
            .as_ref()
            .is_some_and(|o| Some(&o.agent_id) != self.selected_id.as_ref())
        {
            self.output = None;
        }
    }

    pub fn select(&mut self, snapshot: &Snapshot, delta: isize) {
        let rows = self.rows(snapshot);
        if rows.is_empty() {
            self.selected_id = None;
            return;
        }
        let at = rows
            .iter()
            .position(|a| Some(&a.identity.agent_id) == self.selected_id.as_ref())
            .unwrap_or(0);
        let next = at.saturating_add_signed(delta).min(rows.len() - 1);
        self.selected_id = Some(rows[next].identity.agent_id.clone());
        self.reconcile_selection(snapshot);
    }

    pub fn select_number(&mut self, snapshot: &Snapshot, number: usize) {
        if let Some(agent) = self.rows(snapshot).get(number) {
            self.selected_id = Some(agent.identity.agent_id.clone());
            self.reconcile_selection(snapshot);
        }
    }

    pub fn open_instruction(&mut self, snapshot: &Snapshot) {
        if let Some(agent) = self.selected(snapshot) {
            let text = agent.summary.clone();
            let at = agent.last_instruction_ms;
            self.instruction_text = text;
            self.instruction_at = at;
            self.instruction_open = true;
            self.instruction_offset = 0;
        }
    }

    fn selected<'a>(&self, snapshot: &'a Snapshot) -> Option<&'a Agent> {
        snapshot
            .agents
            .iter()
            .find(|a| Some(&a.identity.agent_id) == self.selected_id.as_ref())
    }

    pub fn render(
        &self,
        snapshot: &Snapshot,
        height: usize,
        width: usize,
        message: &str,
    ) -> Vec<String> {
        self.frame(snapshot, height, width, message)
            .iter()
            .map(Line::render)
            .collect()
    }

    /// Same layout without terminal styles, used for accessible previews and QA.
    pub fn render_plain(
        &self,
        snapshot: &Snapshot,
        height: usize,
        width: usize,
        message: &str,
    ) -> Vec<String> {
        self.frame(snapshot, height, width, message)
            .iter()
            .map(Line::text)
            .collect()
    }

    fn frame(&self, snapshot: &Snapshot, height: usize, width: usize, message: &str) -> Vec<Line> {
        if height == 0 || width == 0 {
            return Vec::new();
        }
        let width = width.saturating_sub(1).max(1);
        let live = snapshot.now_ms.saturating_sub(snapshot.last_scan_ms) < 10_000;
        let all = self.rows(snapshot);
        let mut lines = vec![Line::color("AGENT DASHBOARD", GREEN, true)
            .append(Line::plain("  "))
            .append(Line::color(
                if live { "* LIVE" } else { "! DEGRADED" },
                if live { GREEN } else { RED },
                false,
            ))
            .append(Line::plain(format!("  {} agents", all.len())))];
        if self.searching || !self.query.is_empty() {
            lines.push(Line::color(
                format!("/{}{}", self.query, if self.searching { "▏" } else { "" }),
                TAB,
                false,
            ));
        }
        let mut body_height = height.saturating_sub(lines.len() + 2).max(1);
        let instruction =
            self.instruction_preview(snapshot, body_height.saturating_sub(3).min(4), width);
        body_height = body_height.saturating_sub(instruction.len()).max(1);
        let rows = self.display_rows(snapshot, &all);
        let required = rows.len() + 2;
        let output = self.output_preview(snapshot, body_height.saturating_sub(required), width);
        body_height = body_height.saturating_sub(output.len()).max(1);
        lines.extend(self.list(snapshot, &all, &rows, width, body_height));
        lines.extend(instruction);
        lines.extend(output);
        let text = if message == "Connected" {
            self.selected(snapshot)
                .map(|a| {
                    let report = a
                        .last_report_ms
                        .map(|at| {
                            format!(
                                "{}{}",
                                relative_age(snapshot.now_ms.saturating_sub(at)),
                                if a.stale(snapshot.now_ms) {
                                    " · stale"
                                } else {
                                    ""
                                }
                            )
                        })
                        .unwrap_or_else(|| "상태 보고 없음".into());
                    let source = match a.status_source {
                        StatusSource::Hook => "훅",
                        StatusSource::Screen => "화면",
                        StatusSource::Unknown => "미확인",
                    };
                    format!(
                        "{} · pane {} · {} · {} · {}",
                        a.identity.session_name, a.identity.pane_id, a.cwd, source, report
                    )
                })
                .unwrap_or_default()
        } else {
            message.into()
        };
        let heading = if text.is_empty() {
            String::new()
        } else {
            format!("── {} ", truncate(&text, width.saturating_sub(6)))
        };
        let rule = format!(
            "{}{}",
            heading,
            "─".repeat(width.saturating_sub(heading.width()))
        );
        let color = if !live || message.to_lowercase().contains("error") {
            RED
        } else {
            MUTED
        };
        let footer = vec![
            Line::color(rule, color, false),
            Line::plain(if width >= 75 {
                "q/Esc 닫기 S 세션 고정 Space 개별 고정 Tab working p 지시 o 오케스트레이션 n 새 실행 e Neovim i 입력/예약 Q 예약큐 I 에디터 g worktree m 병합 a 추가 Enter 이동 b 이전 R 갱신"
            } else {
                "q/Esc 닫기 S 세션 고정 Space 개별 고정 Tab working Enter 이동 b 이전 / 검색"
            }),
        ];
        if height < 3 {
            lines.truncate(height.saturating_sub(1));
            lines.push(footer[1].clone());
        } else {
            lines.truncate(height.saturating_sub(2));
            lines.extend(footer);
        }
        if self.instruction_open {
            lines = self.instruction_popup(snapshot, height, width, lines);
        }
        if let Some(menu) = &self.menu {
            lines = menu.overlay(height, width, lines);
        }
        lines
            .into_iter()
            .take(height)
            .map(|line| line.fit(width, false))
            .collect()
    }

    fn display_rows<'a>(&self, snapshot: &'a Snapshot, agents: &[&'a Agent]) -> Vec<Row<'a>> {
        if agents.is_empty() {
            return vec![Row::Empty];
        }
        let roots: Vec<_> = agents
            .iter()
            .map(|a| hierarchy_root(snapshot, a, true))
            .collect();
        let mut rows = Vec::new();
        let mut at = 0;
        while at < agents.len() {
            let root = roots[at];
            let mut session_end = at + 1;
            while session_end < agents.len() && same_session(root, roots[session_end]) {
                session_end += 1;
            }
            rows.push(Row::Session(root, session_end - at));
            let mut tab_at = at;
            while tab_at < session_end {
                let tab_root = roots[tab_at];
                let mut end = tab_at + 1;
                while end < session_end && same_tab(roots[end], tab_root) {
                    end += 1;
                }
                if !tab_root.pane.tab_name.is_empty() {
                    rows.push(Row::Tab(tab_root, end - tab_at));
                }
                for (index, agent) in agents.iter().enumerate().take(end).skip(tab_at) {
                    rows.push(Row::Agent(agent, index));
                }
                tab_at = end;
            }
            at = session_end;
        }
        rows
    }

    fn list(
        &self,
        snapshot: &Snapshot,
        agents: &[&Agent],
        rows: &[Row<'_>],
        width: usize,
        height: usize,
    ) -> Vec<Line> {
        let mut label = format!("── AGENTS ({}) ", agents.len());
        if let Some(activity) = snapshot.activities.iter().rev().find(|activity| {
            agents
                .iter()
                .any(|agent| agent.identity.agent_id == activity.agent_id)
        }) {
            let detail = format!(
                "{}: {} → {} · {}",
                activity.project,
                activity.previous.map(status_korean).unwrap_or("기록 없음"),
                status_korean(activity.status),
                relative_age(snapshot.now_ms.saturating_sub(activity.at_ms))
            );
            let available = width.saturating_sub(label.width() + 3);
            if available > 0 {
                label.push_str(&format!("({}) ", truncate(&detail, available)));
            }
        }
        let heading = Line::color(
            format!(
                "{}{}",
                label,
                "─".repeat(width.saturating_sub(label.width()))
            ),
            TAB,
            true,
        );
        let mut lines = vec![heading.fit(width, false)];
        if height > 1 {
            lines.push(Line::plain("PIN  PROJECT  STATE  AGENT  SINCE"));
        }
        let selection = self.selected_id.as_ref();
        let selected = rows
            .iter()
            .position(|r| matches!(r, Row::Agent(a, _) if Some(&a.identity.agent_id) == selection))
            .unwrap_or(0);
        let visible = height.saturating_sub(lines.len());
        let start = selected
            .saturating_sub(visible.saturating_sub(1))
            .min(rows.len().saturating_sub(visible));
        for row in rows.iter().skip(start).take(visible) {
            lines.push(match row {
                Row::Session(agent, count) => {
                    let pinned = snapshot
                        .pinned_sessions
                        .contains(&agent.identity.session_epoch);
                    Line::color(
                        format!(
                            "{}{} ({}){}",
                            if pinned { "* " } else { "" },
                            agent.identity.session_name,
                            count,
                            if agent.identity.session_name == self.source_session {
                                "  current"
                            } else {
                                ""
                            }
                        ),
                        if pinned { PINNED } else { SESSION },
                        true,
                    )
                }
                Row::Tab(agent, count) => {
                    Line::color(format!("  {} ({})", agent.pane.tab_name, count), TAB, false)
                }
                Row::Empty => Line::color(
                    if self.query.is_empty() {
                        "    No agents"
                    } else {
                        "    No matching agents"
                    },
                    MUTED,
                    false,
                ),
                Row::Agent(agent, index) => self.agent_row(
                    snapshot,
                    agent,
                    width,
                    *index,
                    Some(&agent.identity.agent_id) == selection,
                ),
            });
        }
        lines.resize_with(height, Line::default);
        lines.into_iter().map(|l| l.fit(width, false)).collect()
    }

    fn agent_row(
        &self,
        snapshot: &Snapshot,
        agent: &Agent,
        width: usize,
        index: usize,
        selected: bool,
    ) -> Line {
        let number = if index < 9 {
            format!("{} ", index + 1)
        } else {
            "  ".into()
        };
        let mut project = format!(
            "{}{}{}{}",
            child_label(snapshot, agent),
            if agent.orchestrator { "ORCH " } else { "" },
            if agent.alias.is_empty() {
                String::new()
            } else {
                format!("[{}] ", agent.alias)
            },
            agent.project()
        );
        if project == "unknown" {
            project = "-".into();
        }
        if !agent.instruction_queue.is_empty() {
            let queue = &agent.instruction_queue;
            let paused = queue
                .delivery
                .as_ref()
                .is_some_and(|d| d.state == crate::DeliveryState::Uncertain);
            project.push_str(&format!(
                " [예약 {}{}]",
                queue.pending.len(),
                if paused { " · 확인 필요" } else { "" }
            ));
        }
        let project_width = width.saturating_sub(39).max(8);
        let (status, color) = status_label(agent);
        let mut line = Line::plain(format!(
            "{} {}{} ",
            if selected { ">" } else { " " },
            number,
            if agent.pinned { "*" } else { " " }
        ))
        .append(if agent.has_draft {
            Line::color(format!("[입력중] {project}"), PINNED, true).fit(project_width, true)
        } else {
            Line::plain(project).fit(project_width, true)
        })
        .append(Line::plain("  "))
        .append(Line::color(status, color, false).fit(10, true))
        .append(Line::plain("  "))
        .append(Line::plain(agent_name(&agent.tool)).fit(12, true))
        .append(Line::plain(format!(
            "  {}",
            elapsed(snapshot.now_ms.saturating_sub(agent.status_since_ms))
        )));
        line.reverse = selected;
        line.fit(width, true)
    }

    fn instruction_preview(
        &self,
        snapshot: &Snapshot,
        available: usize,
        width: usize,
    ) -> Vec<Line> {
        if available < 2 {
            return Vec::new();
        }
        let Some(agent) = self.selected(snapshot).filter(|a| !a.summary.is_empty()) else {
            return Vec::new();
        };
        let at = agent
            .last_instruction_ms
            .or(agent.last_report_ms)
            .unwrap_or(snapshot.now_ms);
        let mut lines = vec![Line::color(
            format!(
                "── 마지막 지시 · {} · p 전체 보기 ──",
                relative_age(snapshot.now_ms.saturating_sub(at))
            ),
            MUTED,
            false,
        )];
        let wrapped = wrap(&agent.summary, width);
        let count = wrapped.len().min(available - 1);
        for (i, text) in wrapped.iter().take(count).enumerate() {
            let text = if i + 1 == count && count < wrapped.len() {
                format!("{}…", truncate(text, width.saturating_sub(1)))
            } else {
                text.clone()
            };
            lines.push(Line::plain(text));
        }
        lines
    }

    fn output_preview(&self, snapshot: &Snapshot, available: usize, width: usize) -> Vec<Line> {
        if available < 2 {
            return Vec::new();
        }
        let Some(agent) = self.selected(snapshot) else {
            return Vec::new();
        };
        let text = self
            .output
            .as_ref()
            .filter(|o| o.agent_id == agent.identity.agent_id)
            .map(|o| o.text.trim_end())
            .unwrap_or("");
        if text.is_empty() {
            return vec![
                Line::color("── Pane 출력 ──", MUTED, false),
                Line::color("아직 수집된 출력이 없습니다", MUTED, false),
            ];
        }
        let wrapped = wrap(text, width);
        let count = wrapped.len().min(available - 1).min(20);
        let mut lines = vec![Line::color(
            format!(
                "── Pane 출력 · {} · 마지막 {}줄 ──",
                agent_name(&agent.tool),
                count
            ),
            MUTED,
            false,
        )];
        lines.extend(wrapped.iter().skip(wrapped.len() - count).map(Line::plain));
        lines
    }

    fn instruction_popup(
        &self,
        snapshot: &Snapshot,
        height: usize,
        width: usize,
        mut base: Vec<Line>,
    ) -> Vec<Line> {
        if width < 8 || height < 5 {
            return base;
        }
        let inner = width.saturating_sub(6).max(1);
        let visible = height.saturating_sub(7).max(1);
        let text = if self.instruction_text.is_empty() {
            "아직 저장된 지시가 없습니다"
        } else {
            &self.instruction_text
        };
        let wrapped = wrap(text, inner);
        let offset = self
            .instruction_offset
            .min(wrapped.len().saturating_sub(visible));
        let age = self
            .instruction_at
            .map(|at| relative_age(snapshot.now_ms.saturating_sub(at)))
            .unwrap_or_else(|| "시간 정보 없음".into());
        let mut popup = vec![Line::color(
            format!("╭{}╮", "─".repeat(inner + 2)),
            MUTED,
            false,
        )];
        let border = |line: Line| {
            Line::color("│ ", MUTED, false)
                .append(line.fit(inner, true))
                .append(Line::color(" │", MUTED, false))
        };
        popup.push(border(Line::plain(format!("마지막 지시 · {age}"))));
        for i in 0..visible {
            popup.push(border(Line::plain(
                wrapped.get(offset + i).map(String::as_str).unwrap_or(""),
            )));
        }
        popup.push(border(Line::plain("↑/↓ j/k 스크롤 · p/Esc 닫기")));
        popup.push(Line::color(
            format!("╰{}╯", "─".repeat(inner + 2)),
            MUTED,
            false,
        ));
        for (i, line) in popup.into_iter().take(height).enumerate() {
            if let Some(target) = base.get_mut(i) {
                *target = line;
            } else {
                base.push(line);
            }
        }
        base
    }
}

fn visit<'a>(
    agent: &'a Agent,
    rows: &[&'a Agent],
    ordered: &mut Vec<&'a Agent>,
    visited: &mut BTreeSet<String>,
) {
    if !visited.insert(agent.identity.agent_id.clone()) {
        return;
    }
    ordered.push(agent);
    for child in rows
        .iter()
        .copied()
        .filter(|a| a.parent_id.as_deref() == Some(agent.identity.agent_id.as_str()))
    {
        visit(child, rows, ordered, visited);
    }
}

fn same_session(a: &Agent, b: &Agent) -> bool {
    a.identity.session_epoch == b.identity.session_epoch
        && a.identity.session_name == b.identity.session_name
}

fn same_tab(a: &Agent, b: &Agent) -> bool {
    a.pane.tab_id == b.pane.tab_id && a.pane.tab_name == b.pane.tab_name
}

pub fn individually_pinned(snapshot: &Snapshot, agent: &Agent) -> bool {
    hierarchy_root(snapshot, agent, false).pinned
}

fn hierarchy_root<'a>(
    snapshot: &'a Snapshot,
    mut agent: &'a Agent,
    within_session: bool,
) -> &'a Agent {
    let mut seen = BTreeSet::new();
    while let Some(parent) = agent.parent_id.as_ref() {
        if !seen.insert(agent.identity.agent_id.as_str()) {
            return snapshot
                .agents
                .iter()
                .filter(|a| seen.contains(a.identity.agent_id.as_str()))
                .min_by_key(|a| &a.identity.agent_id)
                .unwrap_or(agent);
        }
        let Some(next) = snapshot.agents.iter().find(|a| {
            &a.identity.agent_id == parent
                && a.visible()
                && (!within_session || same_session(agent, a))
        }) else {
            break;
        };
        agent = next;
    }
    agent
}

fn child_label<'a>(snapshot: &'a Snapshot, mut agent: &'a Agent) -> String {
    let mut depth = 0;
    let mut seen = BTreeSet::new();
    while let Some(parent) = agent.parent_id.as_ref() {
        if !seen.insert(agent.identity.agent_id.as_str()) {
            break;
        }
        depth += 1;
        let Some(next) = snapshot
            .agents
            .iter()
            .find(|a| &a.identity.agent_id == parent && a.visible())
        else {
            break;
        };
        agent = next;
    }
    if depth == 0 {
        String::new()
    } else {
        format!("{}↳ ", "  ".repeat(depth.min(4)))
    }
}

fn status_label(agent: &Agent) -> (&'static str, u8) {
    match agent.liveness {
        Liveness::Gone => ("× gone", MUTED),
        Liveness::Unverified => ("? cached", ORANGE),
        Liveness::Live => match agent.status {
            Status::Working => ("● working", GREEN),
            Status::Waiting => ("! waiting", RED),
            Status::Failed => ("! failed", RED),
            Status::Idle => ("○ idle", BLUE),
            Status::Done => ("✓ done", BLUE),
            Status::Compact => ("● compact", GREEN),
            Status::Found => ("? found", ORANGE),
        },
    }
}

fn agent_name(tool: &str) -> &str {
    match tool {
        "claude" => "Claude",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "gemini" => "Gemini",
        "hermes" => "Hermes",
        "pi" => "Pi",
        _ => tool,
    }
}
fn status_korean(status: Status) -> &'static str {
    match status {
        Status::Working => "작업 중",
        Status::Waiting => "확인 필요",
        Status::Failed => "실패",
        Status::Idle => "입력 대기",
        Status::Done => "완료",
        Status::Compact => "압축 중",
        Status::Found => "발견",
    }
}
fn relative_age(ms: u64) -> String {
    if ms < 60_000 {
        "방금 전".into()
    } else if ms < 3_600_000 {
        format!("{}분 전", ms / 60_000)
    } else if ms < 86_400_000 {
        format!("{}시간 전", ms / 3_600_000)
    } else {
        format!("{}일 전", ms / 86_400_000)
    }
}
fn elapsed(ms: u64) -> String {
    let s = ms / 1000;
    if s < 3600 {
        format!("{:02}:{:02}", s / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 3600, s / 60 % 60)
    }
}
pub fn age(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h", s / 3600)
    }
}
pub fn truncate(text: &str, width: usize) -> String {
    Line::plain(text).fit(width, false).text()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn populated() -> Snapshot {
        let mut store = crate::Store::default();
        let found: Vec<_> = (0..40)
            .map(|pane| crate::FoundProcess {
                identity: crate::Identity {
                    agent_id: format!("agent-{pane}"),
                    session_name: "한글 세션".into(),
                    session_epoch: "server-run".into(),
                    pane_id: pane,
                    incarnation_id: format!("run-{pane}"),
                    pid: pane + 100,
                    process_started: "start".into(),
                },
                tool: "claude".into(),
                cwd: "/프로젝트/긴 경로".into(),
            })
            .collect();
        store.reconcile(&found, 1000);
        for agent in store.data.agents.values_mut() {
            agent.pane.presence = crate::PanePresence::Present;
            agent.pane.observed_at_ms = 1000;
        }
        store.snapshot(1000)
    }

    #[test]
    fn orchestrator_label_preserves_child_and_alias_prefix() {
        let mut snapshot = populated();
        let parent = snapshot.agents[0].identity.agent_id.clone();
        snapshot.agents[1].parent_id = Some(parent);
        snapshot.agents[1].orchestrator = true;
        snapshot.agents[1].alias = "lead".into();
        let agent = &snapshot.agents[1];
        let row = View::default()
            .agent_row(&snapshot, agent, 120, 1, false)
            .text();
        assert!(row.contains(&format!(
            "{}ORCH [lead] {}",
            child_label(&snapshot, agent),
            agent.project()
        )));
        snapshot.agents[1].orchestrator = false;
        assert!(!View::default()
            .agent_row(&snapshot, &snapshot.agents[1], 120, 1, false)
            .text()
            .contains("ORCH"));
    }

    #[test]
    fn draft_label_is_yellow_even_when_selected_and_keeps_status() {
        let mut snapshot = populated();
        snapshot.agents[0].has_draft = true;
        let view = View::default();
        let agent = &snapshot.agents[0];
        for selected in [false, true] {
            let row = view.agent_row(&snapshot, agent, 80, 0, selected).render();
            assert!(row.contains("[입력중]"));
            assert!(row.contains("\x1b[38;5;220m"));
        }
        snapshot.agents[0].has_draft = false;
        assert!(!view
            .agent_row(&snapshot, &snapshot.agents[0], 80, 0, false)
            .render()
            .contains("[입력중]"));
    }

    #[test]
    fn idle_navigation_cycles_recent_idle_transitions_with_stable_ties() {
        let mut snapshot = populated();
        snapshot.agents.truncate(6);
        let ids: Vec<_> = snapshot
            .agents
            .iter()
            .map(|a| a.identity.agent_id.clone())
            .collect();
        for agent in &mut snapshot.agents {
            agent.status = Status::Idle;
            agent.status_since_ms = 0;
        }
        // Deliberately oppose pane/display order.
        snapshot.agents[0].status_since_ms = 2000;
        snapshot.agents[1].status_since_ms = 4000;
        snapshot.agents[2].status_since_ms = 3000;
        snapshot.agents[3].status_since_ms = 3000;
        snapshot.agents[4].status_since_ms = 9000;
        snapshot.agents[4].pinned = true;
        let view = View::default();
        let filter = crate::NextFilter::IdleAndUnpinned;
        let next = |snapshot: &Snapshot, current: Option<&str>| {
            view.next_agent(snapshot, filter, current)
                .unwrap()
                .identity
                .agent_id
                .clone()
        };
        let mut cursor = None;
        for index in [1, 2, 3, 0, 5, 1] {
            let id = next(&snapshot, cursor.as_deref());
            assert_eq!(id, ids[index]);
            cursor = Some(id);
        }
        assert_eq!(next(&snapshot, Some("gone")), ids[1]);
        // A working current pane is not an idle cursor; start at newest.
        snapshot.agents[0].status = Status::Working;
        assert_eq!(next(&snapshot, Some(&ids[0])), ids[1]);
        // A newly completed turn leads the next search from a working pane.
        snapshot.agents[3].status_since_ms = 5000;
        assert_eq!(next(&snapshot, Some(&ids[0])), ids[3]);
        snapshot.agents[3].pane.presence = crate::PanePresence::Missing;
        snapshot.agents[1].liveness = Liveness::Unverified;
        assert_eq!(next(&snapshot, None), ids[2]);
        assert_eq!(
            view.next_agent(&snapshot, crate::NextFilter::IdleAndPinned, None)
                .unwrap()
                .identity
                .agent_id,
            ids[4]
        );
        // Non-idle filters retain the existing display ordering.
        snapshot.agents[0].status = Status::Idle;
        assert_eq!(
            view.next_agent(&snapshot, crate::NextFilter::UnpinnedOnly, None)
                .unwrap()
                .identity
                .agent_id,
            ids[0]
        );
    }

    #[test]
    fn idle_navigation_prioritizes_waiting_within_each_pin_filter_and_restores_idle_order() {
        use crate::NextFilter as F;
        for (filter, pinned) in [(F::IdleAndPinned, true), (F::IdleAndUnpinned, false)] {
            let mut snapshot = populated();
            snapshot.agents.truncate(6);
            for a in &mut snapshot.agents {
                a.pinned = pinned;
                a.status = Status::Idle;
                a.status_since_ms = 0;
            }
            let ids: Vec<_> = snapshot
                .agents
                .iter()
                .map(|a| a.identity.agent_id.clone())
                .collect();
            snapshot.agents[0].status_since_ms = 100;
            snapshot.agents[1].status_since_ms = 200;
            snapshot.agents[2].status = Status::Waiting;
            snapshot.agents[3].status = Status::Waiting;
            // Inherit the filter's pin state from the parent, even with a different own pin.
            snapshot.agents[3].parent_id = Some(ids[2].clone());
            snapshot.agents[3].pinned = !pinned;
            snapshot.agents[4].status = Status::Waiting;
            snapshot.agents[4].pinned = !pinned;
            snapshot.agents[5].status = Status::Working;
            let view = View::default();
            let next = |snapshot: &Snapshot, current: Option<&str>| {
                view.next_agent(snapshot, filter, current)
                    .unwrap()
                    .identity
                    .agent_id
                    .clone()
            };
            assert_eq!(next(&snapshot, None), ids[2]);
            assert_eq!(next(&snapshot, Some("gone")), ids[2]);
            assert_eq!(next(&snapshot, Some(&ids[0])), ids[2]);
            assert_eq!(next(&snapshot, Some(&ids[2])), ids[3]);
            assert_eq!(next(&snapshot, Some(&ids[3])), ids[2]);
            snapshot.agents[2].liveness = Liveness::Unverified;
            assert_eq!(next(&snapshot, Some(&ids[3])), ids[3]);
            snapshot.agents[3].pane.presence = crate::PanePresence::Missing;
            assert_eq!(next(&snapshot, None), ids[1]);
            assert_eq!(next(&snapshot, Some(&ids[1])), ids[0]);
            snapshot.agents[2].liveness = Liveness::Live;
            snapshot.agents[2].ended = true;
            assert_eq!(next(&snapshot, None), ids[1]);
            snapshot.agents[2].ended = false;
            snapshot.agents[2].status = Status::Idle;
            snapshot.agents[2].status_since_ms = 300;
            assert_eq!(next(&snapshot, Some(&ids[5])), ids[2]);
        }
    }

    #[test]
    fn initial_selection_prefers_current_session_even_when_another_is_pinned() {
        for pinned in [false, true] {
            let mut snapshot = populated();
            let current = &mut snapshot.agents[20];
            current.identity.session_name = "현재 세션".into();
            current.identity.session_epoch = "current-epoch".into();
            snapshot.pinned_sessions.insert(
                if pinned {
                    "current-epoch"
                } else {
                    "server-run"
                }
                .into(),
            );
            let id = current.identity.agent_id.clone();
            let mut view = View {
                source_session: "현재 세션".into(),
                ..View::default()
            };
            view.reconcile_selection(&snapshot);
            assert_eq!(view.selected_id.as_deref(), Some(id.as_str()));
            view.select(&snapshot, 1);
            let selected = view.selected_id.clone();
            view.reconcile_selection(&snapshot);
            assert_eq!(view.selected_id, selected);
        }
    }

    #[test]
    fn initial_selection_falls_back_to_first_visible_agent() {
        let mut snapshot = populated();
        snapshot.agents[20].pinned = true;
        let mut view = View {
            source_session: "없는 세션".into(),
            ..View::default()
        };
        let first = view.rows(&snapshot)[0].identity.agent_id.clone();
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id, Some(first));
    }

    #[test]
    fn initial_selection_waits_for_agents_and_does_not_repeat() {
        let mut view = View {
            source_session: "현재 세션".into(),
            ..View::default()
        };
        view.reconcile_selection(&crate::Store::default().snapshot(1000));
        let mut snapshot = populated();
        snapshot.agents[20].identity.session_name = "현재 세션".into();
        view.reconcile_selection(&snapshot);
        assert_eq!(
            view.selected_id,
            Some(snapshot.agents[20].identity.agent_id.clone())
        );
        view.select(&snapshot, -1);
        let selected = view.selected_id.clone();
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id, selected);
    }

    #[test]
    fn working_cycle_wraps_in_display_order_and_preserves_empty_selection() {
        let mut snapshot = populated();
        for a in &mut snapshot.agents {
            a.status = Status::Idle;
        }
        snapshot.agents[0].pinned = true;
        snapshot.agents[0].status = Status::Working;
        snapshot.agents[2].status = Status::Working;
        snapshot.agents[3].status = Status::Working;
        snapshot.agents[3].liveness = Liveness::Unverified;
        let pinned = snapshot.agents[0].identity.agent_id.clone();
        let unpinned = snapshot.agents[2].identity.agent_id.clone();
        let mut view = View::default();
        view.select_next_working(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&pinned));
        view.select_next_working(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&unpinned));
        view.select_next_working(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&pinned));
        view.query = "no match".into();
        view.select_next_working(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&pinned));
        view.query.clear();
        snapshot.agents[0].status = Status::Idle;
        snapshot.agents[2].status = Status::Idle;
        view.select_next_working(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&pinned));
    }

    #[test]
    fn next_filters_use_live_panes_and_inherited_pin() {
        let mut snapshot = populated();
        snapshot.agents.truncate(5);
        for a in &mut snapshot.agents {
            a.status = Status::Idle;
        }
        let parent = snapshot.agents[0].identity.agent_id.clone();
        let child = snapshot.agents[1].identity.agent_id.clone();
        snapshot.agents[0].pinned = true;
        snapshot.agents[1].parent_id = Some(parent.clone());
        snapshot.agents[2].status = Status::Done;
        snapshot.agents[3].pane.presence = crate::PanePresence::Missing;
        snapshot.agents[4].liveness = Liveness::Gone;
        let view = View::default();
        use crate::NextFilter as F;
        assert_eq!(
            view.next_agent(&snapshot, F::IdleAndPinned, Some(&parent))
                .unwrap()
                .identity
                .agent_id,
            child
        );
        assert_eq!(
            view.next_agent(&snapshot, F::PinnedOnly, Some(&child))
                .unwrap()
                .identity
                .agent_id,
            parent
        );
        assert!(view
            .next_agent(&snapshot, F::IdleAndUnpinned, None)
            .is_none());
        assert_eq!(
            view.next_agent(&snapshot, F::UnpinnedOnly, None)
                .unwrap()
                .status,
            Status::Done
        );
        snapshot.agents[0].ended = true;
        assert_eq!(
            view.next_agent(&snapshot, F::IdleAndUnpinned, Some("deleted-cursor"))
                .unwrap()
                .identity
                .agent_id,
            child
        );
        assert!(F::parse("unexpected").is_err());
        assert_eq!(F::parse("working-only").unwrap(), F::WorkingOnly);
        assert_eq!(F::parse("non-idle").unwrap(), F::NonIdle);
    }

    #[test]
    fn non_idle_cycle_includes_every_other_status_and_skips_unavailable_panes() {
        let mut snapshot = populated();
        snapshot.agents.truncate(2);
        snapshot.agents[0].status = Status::Idle;
        let idle = snapshot.agents[0].identity.agent_id.clone();
        let target = snapshot.agents[1].identity.agent_id.clone();
        let view = View::default();
        use crate::NextFilter as F;
        for status in [
            Status::Failed,
            Status::Waiting,
            Status::Done,
            Status::Compact,
            Status::Working,
            Status::Found,
        ] {
            snapshot.agents[1].status = status;
            for pinned in [false, true] {
                snapshot.agents[1].pinned = pinned;
                for anchor in [&idle, &target] {
                    assert_eq!(
                        view.next_agent(&snapshot, F::NonIdle, Some(anchor))
                            .unwrap()
                            .identity
                            .agent_id,
                        target
                    );
                }
            }
        }
        snapshot.agents[1].liveness = Liveness::Unverified;
        assert!(view.next_agent(&snapshot, F::NonIdle, None).is_none());
        snapshot.agents[1].liveness = Liveness::Gone;
        assert!(view.next_agent(&snapshot, F::NonIdle, None).is_none());
        snapshot.agents[1].liveness = Liveness::Live;
        snapshot.agents[1].pane.presence = crate::PanePresence::Missing;
        assert!(view.next_agent(&snapshot, F::NonIdle, None).is_none());
        snapshot.agents[1].pane.presence = crate::PanePresence::Present;
        snapshot.agents[1].ended = true;
        assert!(view.next_agent(&snapshot, F::NonIdle, None).is_none());
        snapshot.agents[1].ended = false;
        snapshot.agents[1].status = Status::Idle;
        assert!(view
            .next_agent(&snapshot, F::NonIdle, Some(&idle))
            .is_none());
    }

    #[test]
    fn selection_survives_urgency_reordering_and_search_uses_identity() {
        let mut snapshot = populated();
        let mut view = View::default();
        view.reconcile_selection(&snapshot);
        view.select(&snapshot, 3);
        let selected = view.selected_id.clone();
        snapshot.agents.last_mut().unwrap().status = crate::Status::Waiting;
        snapshot.agents.reverse();
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id, selected);
        snapshot.agents[0].summary = "검색 대상".into();
        let expected = snapshot.agents[0].identity.agent_id.clone();
        view.query = "검색 대상".into();
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id.as_deref(), Some(expected.as_str()));
        view.query = "no matches".into();
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id, None);
    }

    #[test]
    fn closed_selection_keeps_its_position_through_refresh() {
        for (count, closed, expected) in [
            (40, "agent-25", Some("agent-26")),
            (40, "agent-39", Some("agent-38")),
            (1, "agent-0", None),
        ] {
            let mut before = populated();
            before.agents.retain(|a| a.identity.pane_id < count);
            let mut view = View {
                selected_id: Some(closed.into()),
                ..View::default()
            };
            view.reconcile_selection(&before);
            let highlight = |view: &View, snapshot: &Snapshot| {
                view.render_plain(snapshot, 12, 100, "Connected")
                    .iter()
                    .position(|line| line.starts_with('>'))
            };
            let before_highlight = highlight(&view, &before);
            assert!(before_highlight.is_some());
            let mut after = before.clone();
            after.agents.retain(|a| a.identity.agent_id != closed);

            view.reconcile_selection_after_close(&before, &before);
            assert_eq!(view.selected_id.as_deref(), Some(closed));
            view.reconcile_selection_after_close(&before, &after);
            assert_eq!(view.selected_id.as_deref(), expected);
            view.reconcile_selection(&after);
            assert_eq!(view.selected_id.as_deref(), expected);
            assert_eq!(highlight(&view, &after), expected.and(before_highlight));
        }
    }

    #[test]
    fn scrolled_selection_is_visible_and_populated_rows_fit_terminal() {
        let snapshot = populated();
        let view = View {
            selected_id: Some("agent-39".into()),
            ..View::default()
        };
        for width in [40, 80, 120] {
            let lines = view.render_plain(&snapshot, 24, width, "Connected");
            assert!(lines.iter().any(|l| l.contains('>')));
            assert!(lines.len() <= 24);
            assert!(lines.iter().all(|l| l.width() < width));
        }
    }

    #[test]
    fn truncation_respects_korean_columns_and_removes_terminal_controls() {
        let value = truncate("한국어 프로젝트\x1b\n\r", 10);
        assert!(value.width() <= 10);
        assert!(!value.contains('\x1b'));
        assert!(value.ends_with('…'));
    }

    #[test]
    fn small_viewport_never_exceeds_requested_dimensions() {
        let snapshot = crate::Store::default().snapshot(0);
        for height in [1, 3, 10, 24] {
            for width in [1, 40, 80, 120] {
                let lines = View::default().render_plain(&snapshot, height, width, "connecting");
                assert!(lines.len() <= height);
                assert!(lines.iter().all(|l| l.width() <= width));
            }
        }
    }

    #[test]
    fn pinned_session_moves_as_one_group_and_selection_keeps_agent_identity() {
        let mut snapshot = populated();
        snapshot.agents.truncate(5);
        for (i, agent) in snapshot.agents.iter_mut().enumerate() {
            let session = if i < 2 { "alpha" } else { "beta" };
            agent.identity.session_name = session.into();
            agent.identity.session_epoch = format!("{session}-epoch");
            agent.pane.tab_id = Some(1);
            agent.pane.tab_name = "개발 탭".into();
        }
        let new_agent = snapshot.agents.pop().unwrap();
        let alpha = snapshot.agents[0].identity.agent_id.clone();
        let beta = snapshot.agents[2].identity.agent_id.clone();
        snapshot.agents[2].parent_id = Some(alpha.clone());
        let mut view = View::default();
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&alpha));

        snapshot.pinned_sessions.insert("beta-epoch".into());
        snapshot.agents.push(new_agent);
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&alpha));
        let sorted = view.rows(&snapshot);
        assert_eq!(
            sorted
                .iter()
                .map(|a| a.identity.session_name.as_str())
                .collect::<Vec<_>>(),
            ["beta", "beta", "beta", "alpha", "alpha"]
        );
        assert_eq!(
            sorted
                .iter()
                .map(|a| &a.identity.agent_id)
                .collect::<BTreeSet<_>>()
                .len(),
            snapshot.agents.len()
        );
        for width in [80, 120] {
            let lines = view.render_plain(&snapshot, 24, width, "Connected");
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.starts_with("* beta (3)"))
                    .count(),
                1
            );
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.starts_with("alpha (2)"))
                    .count(),
                1
            );
            assert!(lines.iter().all(|line| !line.contains(" │ ")));
        }
        view.select_number(&snapshot, 0);
        assert_eq!(view.selected_id.as_ref(), Some(&beta));
        snapshot.pinned_sessions.clear();
        view.reconcile_selection(&snapshot);
        assert_eq!(view.selected_id.as_ref(), Some(&beta));
        assert_eq!(view.rows(&snapshot)[0].identity.agent_id, alpha);
    }

    #[test]
    fn pinned_agent_precedes_pinned_session_across_tabs_and_unpin_restores_order() {
        let mut snapshot = populated();
        snapshot.agents.truncate(3);
        for (i, agent) in snapshot.agents.iter_mut().enumerate() {
            agent.pinned = false;
            agent.parent_id = None;
            let session = if i == 0 { "alpha" } else { "beta" };
            agent.identity.session_name = session.into();
            agent.identity.session_epoch = format!("{session}-epoch");
            agent.pane.tab_id = Some(i as u32 + 1);
            agent.pane.tab_name = format!("tab-{i}");
        }
        snapshot.pinned_sessions.insert("beta-epoch".into());
        let alpha = snapshot.agents[0].identity.agent_id.clone();
        let beta = snapshot.agents[1].identity.agent_id.clone();
        let view = View::default();
        assert_eq!(view.rows(&snapshot)[0].identity.agent_id, beta);

        snapshot.agents[0].pinned = true;
        assert_eq!(view.rows(&snapshot)[0].identity.agent_id, alpha);
        snapshot.agents[0].pinned = false;
        assert_eq!(view.rows(&snapshot)[0].identity.agent_id, beta);

        snapshot.agents[2].pinned = true;
        let pinned_beta = snapshot.agents[2].identity.agent_id.clone();
        assert_eq!(view.rows(&snapshot)[0].identity.agent_id, pinned_beta);
        snapshot.agents[2].pinned = false;
        assert_eq!(view.rows(&snapshot)[0].identity.agent_id, beta);
    }

    #[test]
    fn cycles_render_once_and_multiline_instruction_and_output_fit() {
        let mut snapshot = populated();
        let a = snapshot.agents[0].identity.agent_id.clone();
        let b = snapshot.agents[1].identity.agent_id.clone();
        snapshot.agents[0].parent_id = Some(b);
        snapshot.agents[1].parent_id = Some(a.clone());
        snapshot.agents[0].summary = "한글과 👩‍💻\n두 번째 줄\x1b[31m".into();
        let mut view = View {
            selected_id: Some(a),
            ..View::default()
        };
        view.reconcile_selection(&snapshot);
        assert_eq!(view.rows(&snapshot).len(), snapshot.agents.len());
        for height in [0, 1, 3, 10, 24, 40] {
            for width in [0, 1, 40, 80, 100, 120] {
                for line in view.render_plain(&snapshot, height, width, "Connected") {
                    assert!(!line.contains('\x1b'));
                    assert!(line.width() <= width);
                }
            }
        }
        view.open_instruction(&snapshot);
        let popup = view.render_plain(&snapshot, 24, 80, "Connected").join("\n");
        assert!(popup.contains("마지막 지시"));
        assert!(popup.contains("두 번째 줄"));
    }

    #[test]
    fn only_reachable_current_agents_appear_and_hidden_parents_do_not_pin_children() {
        let mut snapshot = populated();
        let parent = snapshot.agents[0].identity.agent_id.clone();
        snapshot.agents[0].pinned = true;
        snapshot.agents[0].liveness = Liveness::Gone;
        snapshot.agents[1].parent_id = Some(parent.clone());
        snapshot.agents[2].pane.presence = crate::PanePresence::Missing;
        snapshot.agents[3].pane.presence = crate::PanePresence::Unknown;
        snapshot.agents[4].ended = true;
        snapshot.agents[5].liveness = Liveness::Unverified;
        snapshot.agents[6].status = Status::Done;
        let mut view = View {
            selected_id: Some(parent),
            ..View::default()
        };
        view.reconcile_selection(&snapshot);
        assert_eq!(view.rows(&snapshot).len(), snapshot.agents.len() - 4);
        assert!(view
            .rows(&snapshot)
            .iter()
            .all(|a| !individually_pinned(&snapshot, a)));
        assert_eq!(
            view.selected_id.as_ref(),
            Some(&view.rows(&snapshot)[0].identity.agent_id)
        );
        assert!(view
            .rows(&snapshot)
            .iter()
            .any(|a| a.identity == snapshot.agents[1].identity));
        assert!(view
            .rows(&snapshot)
            .iter()
            .any(|a| a.liveness == Liveness::Unverified));
        assert!(view
            .rows(&snapshot)
            .iter()
            .any(|a| a.status == Status::Done));
        view.query = "old deleted pane".into();
        snapshot.agents[0].alias = view.query.clone();
        assert!(view.rows(&snapshot).is_empty());
    }
}
