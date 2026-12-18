#!/usr/bin/env python3
"""Run Zellij integration checks in owned temporary sessions only."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import shutil
import signal
import sqlite3
import subprocess
import struct
import tempfile
import termios
import time
import uuid

ROOT = Path(__file__).resolve().parent.parent
ANSI = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x1b\a]*(?:\x1b\\|\a))")


class Client:
    def __init__(self, command, directory):
        self.pid, self.fd = pty.fork()
        self.closed = False
        self.text = ""
        self.capture = ""
        if self.pid != 0:
            fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 120, 0, 0))
        if self.pid == 0:
            environment = os.environ.copy()
            for key in ("ZELLIJ", "ZELLIJ_SESSION_NAME", "ZELLIJ_PANE_ID", "CLAUDECODE"):
                environment.pop(key, None)
            environment["TERM"] = "xterm-256color"
            environment["PATH"] = str(directory) + os.pathsep + environment.get("PATH", "")
            os.chdir(directory)
            os.execvpe(command[0], command, environment)

    def pump(self):
        if self.closed:
            return
        for _ in range(16):
            if not select.select([self.fd], [], [], 0)[0]:
                break
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                break
            if not data:
                break
            decoded = data.decode(errors="replace")
            self.text += decoded
            self.capture += decoded
            self.capture = self.capture[-2_000_000:]
        self.text = self.text[-200000:]
        plain = ANSI.sub("", self.text).lower()
        if "allow? (y/n)" in plain or (
                "permission" in plain and ("(y/n)" in plain or "(y)" in plain or "[y]" in plain)):
            os.write(self.fd, b"y")
            self.text = ""

    def stop(self):
        if self.closed:
            return
        self.closed = True
        try:
            os.kill(self.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            deadline = time.monotonic() + 1
            while time.monotonic() < deadline:
                if os.waitpid(self.pid, os.WNOHANG)[0]:
                    break
                time.sleep(0.05)
            else:
                os.kill(self.pid, signal.SIGKILL)
                # Some macOS Zellij clients remain in kernel teardown after a
                # signal. Do not let temporary-test cleanup wait indefinitely.
                os.waitpid(self.pid, os.WNOHANG)
        except (ChildProcessError, ProcessLookupError):
            pass
        finally:
            os.close(self.fd)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--real-claude", action="store_true", help="also start Claude without submitting a model request")
    parser.add_argument("--portable-paths", action="store_true", help="check aliases and ~/ host/state paths")
    parser.add_argument("--add-menu-only", action="store_true", help="check Add popup, tags and keyboard launch only")
    parser.add_argument("--editor-only", action="store_true", help="check cross-session prompt editor and restored draft")
    parser.add_argument("--navigation-only", action="store_true", help="check next and previous pane history")
    parser.add_argument("--session-pins-only", nargs="?", type=Path, metavar="PLUGIN_DIR",
                        const=Path.home() / ".config/zellij/plugins",
                        help="check session pins with the host and WASM installed in PLUGIN_DIR")
    parser.add_argument("--orchestration-only", action="store_true", help="check Codex and Cursor orchestration with fixtures")
    parser.add_argument("--directory-first-only", type=Path, metavar="PLUGIN_DIR",
                        help="check n/o directory selection using the artifacts in PLUGIN_DIR")
    parser.add_argument("--installed", action="store_true", help="verify the installed dashboard artifacts")
    args = parser.parse_args()
    zellij = shutil.which("zellij")
    assert zellij, "zellij is required"
    default_artifacts = Path.home() / ".config/zellij/plugins" if args.installed else ROOT / "dist"
    artifacts = (args.directory_first_only or args.session_pins_only or default_artifacts).resolve()
    host = artifacts / "dashboard-host"
    assert host.exists(), "run scripts/build.sh and install.sh for installed verification"
    run_id = uuid.uuid4().hex[:10]
    directory = ROOT / ".local" / f"smoke-{run_id}"
    directory.mkdir(parents=True)
    if args.orchestration_only:
        # Use the same isolated Neovim configuration in the control run and both sessions.
        for key in ("NVIM_APPNAME", "VIMINIT", "EXINIT"):
            os.environ.pop(key, None)
        for kind in ("CONFIG", "DATA", "STATE", "CACHE"):
            os.environ[f"XDG_{kind}_HOME"] = str(directory / f"xdg-{kind.lower()}")
        nvim_config = directory / "xdg-config" / "nvim"
        nvim_config.mkdir(parents=True)
        nvim_marker = f"zad-config-{run_id}"
        (nvim_config / "init.lua").write_text(f'vim.g.zad_smoke_config = "{nvim_marker}"\n')
        nvim = shutil.which("nvim")
        assert nvim, "nvim is required"
        baseline = subprocess.check_output([nvim, "--headless", "+lua print(vim.g.zad_smoke_config)",
                                            "+qa!"], stderr=subprocess.STDOUT, text=True, timeout=8).strip()
        assert baseline == nvim_marker, baseline
    state = directory / "state"
    state.mkdir(mode=0o700)
    # Seed the previous format before collectors start. Concurrent initialization
    # must import once while preserving the original bytes for rollback.
    legacy_bytes = json.dumps({"schema_version": 2, "revision": 17,
                               "last_scan_ms": 0, "agents": {}, "activities": []}).encode()
    (state / "store.json").write_bytes(legacy_bytes)
    wasm = artifacts / "agent-dashboard.wasm"
    if not (args.session_pins_only or args.directory_first_only or args.installed):
        wasm = Path(shutil.copy2(wasm, directory / "dashboard.wasm"))
    host_path = str(host)
    state_path = str(state)
    plugin_url = f"file:{wasm}"
    alias_block = ""
    if args.portable_paths:
        host_path = "~/" + str(host.relative_to(Path.home()))
        state_path = "~/" + str(state.relative_to(Path.home()))
        plugin_url = "agent-dashboard"
        alias_block = f'plugins {{\n    agent-dashboard location="file:~/{wasm.relative_to(Path.home())}"\n}}\n'
    config = directory / "config"
    (config / "layouts").mkdir(parents=True)
    (config / "layouts/test.kdl").write_text("layout {\n    pane\n}\n")
    (config / "config.kdl").write_text(f'''default_layout "test"
show_startup_tips false
show_release_notes false
{alias_block}keybinds {{
    shared_except "locked" {{
        bind "Alt q" {{
            MessagePlugin "{plugin_url}" {{
                mode "collector"
                host_path "{host_path}"
                state_dir "{state_path}"
                name "agent-dashboard-open"
            }}
            SwitchToMode "normal"
        }}
        bind "Alt u" {{
            MessagePlugin "{plugin_url}" {{
                mode "collector"
                host_path "{host_path}"
                state_dir "{state_path}"
                name "agent-next"
                payload "pinned-only"
            }}
        }}
        bind "Alt b" {{
            MessagePlugin "{plugin_url}" {{
                mode "collector"
                host_path "{host_path}"
                state_dir "{state_path}"
                name "agent-prev"
            }}
        }}
        bind "Alt i" {{
            MessagePlugin "{plugin_url}" {{
                mode "collector"
                host_path "{host_path}"
                state_dir "{state_path}"
                name "agent-next"
                payload "idle-and-pinned"
            }}
        }}
        bind "Alt w" {{
            MessagePlugin "{plugin_url}" {{
                mode "collector"
                host_path "{host_path}"
                state_dir "{state_path}"
                name "agent-next"
                payload "non-idle"
            }}
        }}
    }}
}}
load_plugins {{
    "{plugin_url}" {{
        mode "collector"
        host_path "{host_path}"
        state_dir "{state_path}"
    }}
}}
''')
    sessions = [f"zad-smoke-{run_id}", f"zad smoke {run_id}"]
    if args.session_pins_only:
        sessions.reverse()
    clients = []
    background_fixtures = []
    base_config = f"host_path={host_path},state_dir={state_path}"

    def call(session, *command, timeout=8, cwd=None):
        for client in clients:
            client.pump()
        environment = os.environ.copy()
        for key in ("ZELLIJ", "ZELLIJ_SESSION_NAME", "ZELLIJ_PANE_ID"):
            environment.pop(key, None)
        result = subprocess.run([zellij, "--session", session, *command], env=environment, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=timeout, cwd=cwd)
        if result.returncode and "already focused" not in result.stderr:
            raise RuntimeError(f"Zellij {command[0]} failed: {result.stderr.strip()}")
        return result.stdout

    def host_call(*command, input=None):
        return json.loads(subprocess.check_output([str(host), "--state-dir", str(state), *command],
                                                 input=input, text=True))

    def dashboard_frame(session, pane):
        subscription = subprocess.Popen(
            [zellij, "--session", session, "subscribe", "--pane-id", pane, "--format", "json"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
        try:
            if not select.select([subscription.stdout], [], [], 2)[0]:
                return ""
            line = subscription.stdout.readline()
            if not line.startswith("{"):
                return ""
            return "\n".join(json.loads(line).get("viewport", []))
        finally:
            subscription.kill()
            subscription.wait(timeout=3)
            subscription.stdout.close()

    def ping(session, mode="collector", plugin=wasm):
        # The CLI launcher resolves paths before configuring its dashboard.
        configuration = (f"host_path={host},state_dir={state}"
                         if plugin == ROOT / "dist/agent-dashboard.wasm" else base_config)
        output = call(session, "pipe", "--plugin", f"file:{plugin}", "--plugin-configuration",
                      f"mode={mode},{configuration}", "--name", "agent-dashboard-ping", "--", "ping", timeout=3)
        return [json.loads(line) for line in output.splitlines() if line.strip().startswith("{")]

    def wait_for(description, check, seconds=25):
        deadline = time.monotonic() + seconds
        last_error = ""
        while time.monotonic() < deadline:
            for client in clients:
                client.pump()
            try:
                result = check()
                if result:
                    print(f"PASS {description}", flush=True)
                    return result
            except (RuntimeError, subprocess.TimeoutExpired, FileNotFoundError) as error:
                last_error = str(error)
            time.sleep(0.1)
        (directory / "terminal.log").write_text("\n".join(c.capture for c in clients))
        try:
            (directory / "navigation-debug.json").write_text(json.dumps(ping(sessions[0]), indent=2))
        except (RuntimeError, subprocess.TimeoutExpired):
            pass
        if description.startswith("Enter focuses"):
            diagnostics = {}
            for session in sessions:
                diagnostics[session] = {"clients": call(session, "action", "list-clients"),
                                        "dashboard": ping(session, "dashboard") if session == sessions[0] else []}
            (directory / "focus-debug.json").write_text(json.dumps(diagnostics, indent=2))
        raise AssertionError(f"{description}: {last_error}; artifacts: {directory}")

    def check_prompt_editor(target):
        def editors(session):
            return [p for p in json.loads(call(session, "action", "list-panes", "--all", "--json"))
                    if not p["is_plugin"] and p["title"] == "지시 편집"]
        os.write(clients[0].fd, b"I")
        pane = wait_for("I opens prompt editor in dashboard session", lambda: next(iter(editors(first)), None))
        assert pane["is_floating"]
        assert not editors(target["identity"]["session_name"])
        record = next(r for r in host_call("requests") if r["request"]["action"]["kind"] == "editor")
        assert record["state"] == "succeeded"
        assert record["request"]["action"]["target"] == target["identity"]
        assert host_call("action", json.dumps(record["request"]))["pane_id"] == pane["id"]
        assert len(editors(first)) == 1
        assert host_call("edited", record["request"]["request_id"])["ready"] is False
        draft = "cross-session draft\n두 번째 줄\n"
        Path(record["path"]).write_text(draft)
        call(first, "action", "write", "--pane-id", f'terminal_{pane["id"]}', "27")
        call(first, "action", "write-chars", "--pane-id", f'terminal_{pane["id"]}', ":qa!")
        call(first, "action", "write", "--pane-id", f'terminal_{pane["id"]}', "13")
        wait_for("closing prompt editor restores Input menu", lambda: not editors(first) and any(
            p["menu"] == "Input" and not p["menu_busy"] for p in ping(first, "dashboard")))
        restored = host_call("edited", record["request"]["request_id"])
        assert restored["ready"] and restored["text"] == draft and restored["target"] == target["identity"]
        os.write(clients[0].fd, b"\x05")
        reopened = wait_for("Ctrl+e reopens restored draft in dashboard session", lambda: next(iter(editors(first)), None))
        second = wait_for("restored draft is passed back to editor", lambda: next((r for r in host_call("requests")
            if r["request"]["action"]["kind"] == "editor" and r["path"] != record["path"]
            and r["request"]["action"]["text"] == draft), None))
        assert Path(second["path"]).read_text() == draft
        call(first, "action", "close-pane", "--pane-id", f'terminal_{reopened["id"]}')
        wait_for("second editor closes", lambda: not editors(first))
        os.write(clients[0].fd, b"\x1b[27u")
        print("PASS prompt editor preserves target, draft, and duplicate request identity", flush=True)

    def check_add_menu(target, focus_ui):
        original_alias = next(a["alias"] for a in host_call("snapshot")["agents"]
                              if a["identity"] == target["identity"])
        os.write(clients[0].fd, b"a")
        wait_for("a opens Add popup", lambda: any(p["menu"] == "Add" for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\x1b[27u")
        wait_for("Escape closes Add and preserves selection", lambda: any(
            p["menu"] is None and p["selected_id"] == target["identity"]["agent_id"]
            for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"aj\r")
        wait_for("Add navigation and Enter open tag menu", lambda: any(
            p["menu"] == "Alias" for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\x1b[27u")
        wait_for("Escape closes tag menu", lambda: all(p["menu"] is None for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"at")
        wait_for("at opens existing tag menu", lambda: any(p["menu"] == "Alias" for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"kkkkkkkkj\r")
        wait_for("keyboard tag choice persists on selected agent", lambda: any(
            a["identity"] == target["identity"] and a["alias"] == "implement"
            for a in host_call("snapshot")["agents"]))
        wait_for("tag action closes menu", lambda: all(p["menu"] is None for p in ping(first, "dashboard")))
        assert host_call("action", json.dumps({"request_id": "restore-keyboard-tag", "action": {
            "kind": "alias", "target": target["identity"], "alias": original_alias}}))["state"] == "succeeded"
        ui_launch_dir = directory
        (ui_launch_dir / "launch-args.log").unlink(missing_ok=True)
        os.write(clients[0].fd, b"aa")
        wait_for("aa loads existing directory catalog", lambda: any(
            p["menu"] == "Recent" and not p["menu_busy"] for p in ping(first, "dashboard")))
        os.write(clients[0].fd, (str(ui_launch_dir) + "\r").encode())
        wait_for("directory choice opens existing tool menu", lambda: any(
            p["menu"] == "Tool" for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\r")
        def keyboard_launch():
            return next((r for r in host_call("requests")
                         if r["request"]["action"]["kind"] == "launch"
                         and r["request"]["action"]["cwd"] == str(ui_launch_dir)
                         and r["state"] == "succeeded"), None)
        ui_launch = wait_for("keyboard Add flow launches agent", keyboard_launch)
        try:
            wait_for("keyboard-launched pane runs local fixture", lambda:
                     (ui_launch_dir / "launch-args.log").exists()
                     and (ui_launch_dir / "launch-args.log").read_text()
                     == "--dangerously-bypass-approvals-and-sandbox")
            assert ui_launch["request"]["action"]["tool"] == "codex"
        finally:
            call(first, "action", "close-pane", "--pane-id", f'terminal_{ui_launch["pane_id"]}')
            call(first, "action", "focus-pane-id", focus_ui)
        wait_for("dashboard returns after keyboard launch", lambda: any(
            p["menu"] is None and p["selected_id"] == target["identity"]["agent_id"]
            for p in ping(first, "dashboard")))

    try:
        for session in sessions:
            clients.append(Client([zellij, "--config-dir", str(config), "--session", session], directory))
            wait_for(f"collector loaded in {session}", lambda: any(p["permissions"] for p in ping(session)))
        first = sessions[0]
        pane = call(first, "plugin", "--configuration", f"mode=dashboard,{base_config}", "--", f"file:{wasm}").strip()
        wait_for("dashboard loaded", lambda: any(p["permissions"] and p["revision"] is not None for p in ping(first, "dashboard")))
        os.write(clients[0].fd, f"/{run_id}-no-agent\r".encode())
        wait_for("empty search clears selected agent", lambda: any(
            p["selected_id"] is None and p["query"] == f"{run_id}-no-agent"
            for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"a")
        wait_for("a opens Add without a selected agent", lambda: any(
            p["menu"] == "Add" for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"t")
        wait_for("tag without selection reports existing message", lambda: any(
            p["menu"] is None and p["message"] == "선택한 에이전트가 없습니다"
            for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"aa")
        wait_for("aa opens directory selection without an agent", lambda: any(
            p["menu"] == "Recent" and not p["menu_busy"] for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\x1b[27u")
        wait_for("Escape closes add flow", lambda: all(p["menu"] is None for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"n")
        wait_for("n retains direct new-agent flow", lambda: any(
            p["menu"] == "Recent" and not p["menu_busy"] for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\x1b[27u")
        wait_for("Escape closes direct new-agent flow", lambda: all(p["menu"] is None for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"o")
        wait_for("o opens directory selection without an agent", lambda: any(
            p["menu"] == "OrchestratorDirectory" and not p["menu_busy"] for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\x1b[27u")
        wait_for("Escape cancels orchestration directory selection", lambda: all(
            p["menu"] is None for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"/" + b"\x7f" * len(f"{run_id}-no-agent") + b"\r")
        wait_for("empty-selection check restores dashboard query", lambda: all(
            p["query"] == "" for p in ping(first, "dashboard")))
        call(first, "action", "close-pane", "--pane-id", pane)
        before = max(p["polls"] for p in ping(first))
        wait_for("collector survives dashboard pane close", lambda: max(p["polls"] for p in ping(first)) > before)
        if not (args.navigation_only or args.orchestration_only or args.session_pins_only
                or args.directory_first_only):
            clients.append(Client([zellij, "attach", first], directory))
            wait_for("collector with two attached clients", lambda: any(p["permissions"] for p in ping(first)))

        # A fixture executable named codex tests discovery without inference.
        fake = directory / "codex"
        source = directory / "codex.rs"
        source.write_text(r'''use std::io::{BufRead, Write};
fn main() {
    if std::env::var_os("ZAD_LAUNCH_ID").is_some() {
        std::fs::write("launch-args.log", std::env::args().skip(1).collect::<Vec<_>>().join("\n")).unwrap();
    }
    println!("fixture ready\n› ");
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open("input.log").unwrap();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        writeln!(log, "{line}").unwrap();
        log.flush().unwrap();
        let screen = match line.trim() {
            ":working" => Some("• Thinking (3s • esc to interrupt)\n› "),
            ":waiting" => Some("› task\nAllow command?"),
            ":idle" => Some("› "),
            ":overlay" => Some("› \n↑/↓ to scroll · PgUp/PgDn to scroll · Home/End to jump · q to quit · esc to edit prev"),
            ":unknown" => Some("ordinary output"),
            _ => None,
        };
        if let Some(screen) = screen {
            print!("\x1b[2J\x1b[H{screen}\n");
            std::io::stdout().flush().unwrap();
        }
    }
}
''')
        rustup = os.environ.get("ZAD_RUSTUP", str(Path.home() / ".cargo/bin/rustup"))
        subprocess.run([rustup, "run", "1.88.0", "rustc", str(source), "-o", str(fake)], check=True)
        if args.orchestration_only or args.directory_first_only:
            pi_orch = directory / "pi-orch"
            pi_orch.write_text('''#!/bin/sh
set -eu
printf '%s\\n' "$@" > pi-orch-args.log
stty -icanon -echo
exec /bin/cat > pi-orch-input.log
''')
            pi_orch.chmod(0o755)
        if args.directory_first_only:
            zoxide = directory / "zoxide"
            zoxide.write_text('#!/bin/sh\ncat "${0%/*}/zoxide-list"\n')
            zoxide.chmod(0o755)
            call(first, "action", "start-or-reload-plugin", f"file:{wasm}",
                 "--configuration", f"mode=collector,{base_config}")
            wait_for("collector ready after reload", lambda: any(
                p["revision"] is not None for p in ping(first)))
            # Keep paths short enough for the popup to display them in full.
            with tempfile.TemporaryDirectory(prefix="zad-dir-", dir="/tmp") as projects:
                projects = Path(projects).resolve()
                (directory / "zoxide-list").write_text(f"{Path.home()}\n")
                call(first, "action", "new-tab", "--cwd", str(projects))

                def current_panes():
                    return json.loads(call(first, "action", "list-panes", "--all", "--json"))

                def focused_pane():
                    return call(first, "action", "list-clients").splitlines()[1].split()[1]

                def floating_dashboard():
                    focused = focused_pane()
                    return next((f'plugin_{p["id"]}' for p in current_panes()
                                 if p["is_plugin"] and p["is_floating"]
                                 and p["title"] == "Agent Dashboard" and f'plugin_{p["id"]}' == focused), None)

                def terminal_in(expected):
                    focused = focused_pane()
                    return next((p for p in current_panes() if not p["is_plugin"]
                                 and f'terminal_{p["id"]}' == focused
                                 and p.get("pane_cwd") == str(expected)), None)

                def check_picker_headings(dashboard, expected):
                    for key, title in (("o", "새 오케스트레이터"), ("n", "새 에이전트")):
                        os.write(clients[0].fd, key.encode())

                        def heading():
                            frame = dashboard_frame(first, dashboard)
                            row = re.search(r"│ > (/[^\n]+?) +│", frame)
                            return row.group(1) if title in frame and row else None

                        actual = wait_for(f"{key} shows a selected directory", heading)
                        assert actual == str(expected), f"{key}: expected {expected}, got {actual}"
                        print(f"PASS {key} first directory: {actual}", flush=True)
                        os.write(clients[0].fd, b"\x1b[27u")
                        wait_for(f"Escape closes {key} picker",
                                 lambda: title not in dashboard_frame(first, dashboard))

                for expected in (projects, Path.home()):
                    if expected == Path.home():
                        call(first, "action", "write-chars", "--pane-id", source_terminal,
                             f"cd {shlex.quote(str(expected))}")
                        call(first, "action", "write", "--pane-id", source_terminal, "13")
                    origin = wait_for(f"focused shell cwd is {expected}", lambda: terminal_in(expected))
                    source_terminal = f"terminal_{origin['id']}"
                    os.write(clients[0].fd, b"\x1bq")
                    opened = wait_for("Alt+q focuses the floating dashboard", floating_dashboard)
                    if expected == projects:
                        shortcut_dashboard = opened
                    else:
                        assert opened == shortcut_dashboard
                    print(f"Source {source_terminal}: {origin['pane_cwd']}", flush=True)
                    check_picker_headings(opened, expected)
                    call(first, "action", "hide-floating-panes")
                call(first, "action", "close-pane", "--pane-id", shortcut_dashboard)

                # The shell launcher still uses its own working directory.
                subprocess.run([str(host), "--state-dir", str(state), "open-dashboard", first],
                               stdin=subprocess.DEVNULL, cwd=projects, check=True, timeout=8)
                opened = wait_for("host CLI opens the dashboard", floating_dashboard)
                check_picker_headings(opened, projects)
                call(first, "action", "close-pane", "--pane-id", opened)

                for key, kind, action in (("n", "Recent", "launch"),
                                          ("o", "OrchestratorDirectory", "launch_orchestrator")):
                    for present in (False, True):
                        case = projects / f"{key}-{'present' if present else 'absent'}"
                        case.mkdir()
                        project, before, after = (case / name for name in ("project", "before", "after"))
                        before.mkdir()
                        after.mkdir()
                        subprocess.run(["git", "init", "-q", str(project)], check=True)
                        candidates = [before, project, after, project] if present else [before, after]
                        (directory / "zoxide-list").write_text("\n".join(map(str, candidates)) + "\n")
                        # Give the launch adapters a destination in an owned session.
                        call(first, "action", "new-tab", "--cwd", str(project))
                        if present:
                            original = wait_for(f"first terminal is in {project}", lambda: terminal_in(project))
                            call(first, "action", "new-tab", "--cwd", str(project))
                            duplicate = wait_for(f"second terminal is in {project}", lambda: terminal_in(project))
                            call(first, "action", "move-tab", "--tab-id", str(duplicate["tab_id"]), "left")
                            matching_tabs = [p for p in current_panes() if p["id"] in
                                             (original["id"], duplicate["id"]) and not p["is_plugin"]]
                            assert min(matching_tabs, key=lambda p: p["tab_position"])["tab_id"] == duplicate["tab_id"]
                            call(first, "action", "go-to-tab", "1")
                            dashboard = call(first, "plugin", "--configuration", f"mode=dashboard,{base_config}",
                                             "--skip-plugin-cache", "--", f"file:{wasm}", cwd=project).strip()
                        else:
                            wait_for(f"focused terminal is in {project}", lambda: terminal_in(project))
                            os.write(clients[0].fd, b"\x1bq")
                            dashboard = wait_for("Alt+q opens dashboard in the project tab", floating_dashboard)

                        def dashboard_menu(menu):
                            return any(f'plugin_{p["plugin_id"]}' == dashboard and p["revision"] is not None
                                       and p["menu"] == menu and not p["menu_busy"]
                                       for p in ping(first, "dashboard"))

                        wait_for("reopened dashboard loaded", lambda: dashboard_menu(None))
                        os.write(clients[0].fd, key.encode())
                        wait_for(f"{key} loads directory picker", lambda: dashboard_menu(kind))
                        frame = dashboard_frame(first, dashboard)
                        assert f"│ > {project} " in frame, frame
                        query = f"{projects.name}/{case.name}"
                        os.write(clients[0].fd, query.encode())

                        def fixture_rows():
                            frame = dashboard_frame(first, dashboard)
                            return frame if f"> {query}▏" in frame else None

                        frame = wait_for("filter isolates the fixture directories", fixture_rows)
                        rows = [Path(m.group(1)) for m in re.finditer(
                            rf"│ [ >] ({re.escape(str(case))}/\S+) +│", frame)]
                        assert rows == [project, before, after], frame
                        os.write(clients[0].fd, b"\x1b[27u")
                        wait_for("Escape closes the filtered picker", lambda: dashboard_menu(None))
                        os.write(clients[0].fd, key.encode())
                        wait_for("directory picker reopens", lambda: dashboard_menu(kind))
                        print(f"PASS {key} first directory is {project} (existing candidate: {present})", flush=True)
                        os.write(clients[0].fd, b"\r")
                        tool_menu = "Tool" if key == "n" else "OrchestratorTool"
                        wait_for(f"{key} opens the tool menu", lambda: dashboard_menu(tool_menu))
                        os.write(clients[0].fd, b"\r")
                        def launch_result():
                            result = next((r for r in host_call("requests")
                                           if r["request"]["action"]["kind"] == action
                                           and r["request"]["action"]["cwd"] == str(project)
                                           and r["state"] in ("succeeded", "failed")), None)
                            assert result is None or result["state"] == "succeeded", result
                            return result

                        request = wait_for(f"{key} launches {action} in {project}", launch_result)
                        expected = ("launch-args.log", "--dangerously-bypass-approvals-and-sandbox") if key == "n" else (
                            "pi-orch-args.log", "codex\n")
                        received = wait_for(f"fixture starts in {project}", lambda: (project / expected[0]).read_text())
                        assert received == expected[1], received
                        if present and key == "n":
                            launched = next(p for p in current_panes()
                                            if not p["is_plugin"] and p["id"] == request["pane_id"])
                            assert launched["tab_id"] == duplicate["tab_id"], launched
                            print("PASS n launches in the first matching tab after reordering", flush=True)
                        call(first, "action", "close-pane", "--pane-id", f'terminal_{request["pane_id"]}')
                        call(first, "action", "close-pane", "--pane-id", dashboard)
            print(f"PASS directory selection with {wasm} in {first}", flush=True)
            return
        for session in sessions:
            call(session, "action", "new-pane", "--name", "discovery-test", "--cwd", str(directory), "--", str(fake), "300")
        def discovered():
            return [a for a in host_call("snapshot")["agents"] if a["identity"]["session_name"] in sessions and a["tool"] == "codex"]

        def visible_fixtures():
            agents = discovered()
            if len(agents) == 2 and all(a["pane"]["presence"] == "present" for a in agents):
                return agents

        rows = wait_for("discovery and visible panes across two sessions including spaces", visible_fixtures)
        if args.session_pins_only:
            other = sessions[1]
            local, remote = [next(a["identity"] for a in rows if a["identity"]["session_name"] == name)
                             for name in sessions]

            def dashboard_ready(selection):
                return any(p["permissions"] and p["revision"] is not None and p["selected_id"] == selection
                           and p["query"] == run_id for p in ping(first, "dashboard"))

            def open_pin_dashboard():
                pane = call(first, "plugin", "--floating", "--width", "95%", "--height", "90%",
                            "--configuration", f"mode=dashboard,{base_config}", "--", f"file:{wasm}").strip()
                wait_for("installed dashboard initially selects its source session", lambda: any(
                    p["permissions"] and p["revision"] is not None and p["selected_id"] == local["agent_id"]
                    for p in ping(first, "dashboard")))
                os.write(clients[0].fd, f"/{run_id}\r".encode())
                wait_for("dashboard search shows both owned sessions", lambda: dashboard_ready(local["agent_id"]))
                return pane

            def session_group(name, count, pinned=False):
                return f'{"* " if pinned else ""}{name} ({count})'

            def screen_has_groups(first_group, second_group):
                frame = dashboard_frame(first, dashboard)
                if (frame.count(first_group) == 1 and frame.count(second_group) == 1
                        and frame.index(first_group) < frame.index(second_group)
                        and "PINNED (" not in frame and " │ " not in frame):
                    with (directory / "dashboard-frames.txt").open("a") as output:
                        output.write(frame + "\n\n")
                    return True
                return False

            def saved_pins(*epochs):
                return host_call("snapshot")["pinned_sessions"] == sorted(epochs)

            def select_row(index, identity):
                os.write(clients[0].fd, str(index).encode())
                wait_for(f"row {index} selects {identity['session_name']} pane {identity['pane_id']}",
                         lambda: dashboard_ready(identity["agent_id"]))

            remote_epoch = remote["session_epoch"]
            host_call("pin", local["agent_id"], "true")
            dashboard = open_pin_dashboard()
            local_group = session_group(first, 1)
            wait_for("one list before pinning",
                     lambda: screen_has_groups(local_group, session_group(other, 1)))
            select_row(2, remote)
            os.write(clients[0].fd, b"S")
            wait_for("S pins only the selected session", lambda: saved_pins(remote_epoch))
            wait_for("individual pin stays above a pinned session",
                     lambda: dashboard_ready(remote["agent_id"])
                     and screen_has_groups(local_group, session_group(other, 1, True)))
            host_call("pin", local["agent_id"], "false")
            wait_for("pinned session is first and selected identity is preserved",
                     lambda: dashboard_ready(remote["agent_id"])
                     and screen_has_groups(session_group(other, 1, True), local_group))
            os.write(clients[0].fd, b"j")
            wait_for("j moves down into the other session", lambda: dashboard_ready(local["agent_id"]))
            os.write(clients[0].fd, b"k")
            wait_for("k moves back into the pinned session", lambda: dashboard_ready(remote["agent_id"]))

            # Pinning a session leaves existing agents and future discoveries individually unpinned.
            fresh_dir = directory / "new-remote-agent"
            fresh_dir.mkdir()
            call(other, "action", "new-pane", "--name", "new-remote-agent", "--cwd", str(fresh_dir), "--", str(fake))
            added = wait_for("agent discovered after its session was pinned",
                             lambda: next((a for a in discovered() if a["cwd"] == str(fresh_dir)
                                           and a["pane"]["presence"] == "present"), None))
            assert not added["pinned"]
            assert not next(a for a in discovered() if a["identity"] == remote)["pinned"]
            assert not next(a for a in discovered() if a["identity"] == local)["pinned"]
            wait_for("new agent joins the existing pinned group without duplicate rows",
                     lambda: screen_has_groups(session_group(other, 2, True), local_group)
                     and dashboard_frame(first, dashboard).count("new-remote-agent") == 1)

            def collector_polls(session):
                return {p["plugin_id"]: p["polls"] for p in ping(session)
                        if p["permissions"] and p["revision"] is not None}

            before = {session: collector_polls(session) for session in sessions}

            def collector_reloaded(session):
                polls = collector_polls(session)
                return (polls and polls.keys() == before[session].keys()
                        and all(polls[pane] < before[session][pane] for pane in polls))

            call(first, "action", "close-pane", "--pane-id", dashboard)
            for session in sessions:
                call(session, "action", "start-or-reload-plugin", f"file:{wasm}",
                     "--configuration", f"mode=collector,{base_config}")
                wait_for(f"installed collector reload resets polls with the same pane in {session}",
                         lambda: collector_reloaded(session))
            dashboard = open_pin_dashboard()
            wait_for("reopened dashboard restores pinned group order",
                     lambda: saved_pins(remote_epoch) and screen_has_groups(session_group(other, 2, True), local_group))

            select_row(1, remote)
            os.write(clients[0].fd, b"S")
            wait_for("S unpins only the selected session", saved_pins)
            wait_for("unpinned session moves back and selected identity is preserved",
                     lambda: dashboard_ready(remote["agent_id"])
                     and screen_has_groups(local_group, session_group(other, 2)))
            host_call("pin", local["agent_id"], "true")
            # Keep the local and remote fixture logs separate when checking input delivery.
            fresh = added["identity"]
            select_row(3, fresh)
            os.write(clients[0].fd, b"i")
            wait_for("Input opens for the selected agent", lambda: any(
                p["menu"] == "Input" and p["selected_id"] == fresh["agent_id"] for p in ping(first, "dashboard")))
            os.write(clients[0].fd, b"session pin smoke input\r")
            wait_for("input reaches only the selected pane after reordering",
                     lambda: "session pin smoke input" in (fresh_dir / "input.log").read_text())
            assert "session pin smoke input" not in (directory / "input.log").read_text()
            os.write(clients[0].fd, b" ")
            wait_for("Space still pins the selected agent", lambda: any(
                a["identity"] == fresh and a["pinned"] for a in discovered()))
            assert saved_pins() and next(a for a in discovered() if a["identity"] == local)["pinned"]

            close = {"request_id": "session-pin-close", "action": {"kind": "close", "target": local}}
            blocked = subprocess.run([str(host), "--state-dir", str(state), "action", json.dumps(close)],
                                     text=True, capture_output=True)
            assert blocked.returncode == 1 and "고정" in blocked.stderr, blocked
            wait_for("individually pinned pane remains protected", lambda: any(
                a["identity"] == local and a["pinned"] for a in discovered()))
            os.write(clients[0].fd, b"\r")
            wait_for("Enter focuses the selected pane in the other session", lambda: any(
                line.split()[1:2] == [f'terminal_{fresh["pane_id"]}']
                for line in call(other, "action", "list-clients").splitlines()))
            (directory / "terminal.log").write_text(clients[0].capture)
            (directory / "result.json").write_text(json.dumps(
                {"passed": True, "sessions": sessions, "installed_host": str(host),
                 "installed_wasm": str(wasm), "session_pins": True, "selected_input": True}, indent=2))
            print(f"Artifacts: {directory}", flush=True)
            return
        if args.orchestration_only:
            project = directory / "orchestration project"
            project.mkdir()
            subprocess.run(["git", "init", "-q", str(project)], check=True)
            subprocess.run(["git", "-C", str(project), "-c", "user.name=Fixture", "-c",
                            "user.email=fixture@example.invalid", "commit", "-qm", "base",
                            "--allow-empty"], check=True)
            destination = sessions[1]
            reference = call(destination, "action", "new-pane", "--cwd", str(project), "--", "/bin/sh").strip()

            def verify_tab_bar(tab_id, panes):
                tiled = [p for p in panes if p["tab_id"] == tab_id
                         and not p["is_floating"] and not p["is_suppressed"]]
                bars = [p for p in tiled if p["is_plugin"] and p["plugin_url"] == "zellij:compact-bar"]
                assert len(bars) == 1, f"expected one compact bar in tab {tab_id}, found {len(bars)}"
                bar = bars[0]
                terminals = [p for p in tiled if not p["is_plugin"]]
                assert bar["pane_rows"] == 1 and bar["pane_x"] == 0, bar
                assert bar["pane_y"] == max(p["pane_y"] + p["pane_rows"] for p in terminals), bar
                assert bar["pane_columns"] == max(p["pane_x"] + p["pane_columns"] for p in terminals), bar

            call(destination, "action", "write-chars", "--pane-id", reference, "echo ORIGINAL-TAB-ALIVE")
            call(destination, "action", "write", "--pane-id", reference, "13")

            def open_orchestration_dashboard():
                plugin = call(first, "plugin", "--floating", "--configuration",
                              f"mode=dashboard,{base_config}", "--width", "90%", "--height", "90%",
                              "--", f"file:{wasm}").strip()
                wait_for("orchestration dashboard loaded", lambda: any(
                    p["permissions"] and p["revision"] is not None and f'plugin_{p["plugin_id"]}' == plugin
                    for p in ping(first, "dashboard")))
                return plugin

            dashboard_pane = open_orchestration_dashboard()

            def choose_orchestrator_tool(directory):
                os.write(clients[0].fd, b"o")
                wait_for("o loads the directory catalog", lambda: any(
                    p["menu"] == "OrchestratorDirectory" and not p["menu_busy"] for p in ping(first, "dashboard")))
                os.write(clients[0].fd, (str(directory) + "\r").encode())
                wait_for("directory choice opens the orchestrator tool menu", lambda: any(
                    p["menu"] == "OrchestratorTool" and not p["menu_busy"] for p in ping(first, "dashboard")))

            choose_orchestrator_tool(project)
            requests_before = host_call("requests")
            os.write(clients[0].fd, b"\x1b[27u")
            wait_for("Escape cancels the orchestrator tool choice", lambda: any(
                p["menu"] is None for p in ping(first, "dashboard")))
            assert host_call("requests") == requests_before
            before_shortcut = json.loads(call(destination, "action", "list-panes", "--json", "--all"))
            choose_orchestrator_tool(project)
            os.write(clients[0].fd, b"\r")
            shortcut = wait_for("o launches pi-orch", lambda: next(
                (r for r in host_call("requests") if r["request"]["action"]["kind"] == "launch_orchestrator"
                 and r["state"] in ("succeeded", "failed")), None))
            assert shortcut["state"] == "succeeded", shortcut
            args_log = project / "pi-orch-args.log"
            wait_for("pi-orch receives the Codex profile", lambda: args_log.read_text() == "codex\n")
            input_log = project / "pi-orch-input.log"
            wait_for("pi-orch fixture records raw pane input in the selected Git directory", input_log.exists)
            wait_for("dashboard returns after launching pi-orch", lambda: any(
                p["menu"] is None for p in ping(first, "dashboard")))
            polls = max(p["polls"] for p in ping(destination))
            wait_for("collector polls after pi-orch starts", lambda: max(
                p["polls"] for p in ping(destination)) > polls)
            rows_after_shortcut = json.loads(call(destination, "action", "list-panes", "--json", "--all"))
            launch_pane = next(p for p in rows_after_shortcut if not p["is_plugin"]
                               and p["id"] == shortcut["pane_id"])
            assert launch_pane["pane_cwd"] == str(project.resolve())
            tab = launch_pane["tab_id"]
            assert launch_pane["tab_name"].startswith("ORCH ")
            assert [p["id"] for p in rows_after_shortcut if p["tab_id"] == tab
                    and not p["is_plugin"]] == [launch_pane["id"]]
            assert {p["id"] for p in rows_after_shortcut if not p["is_plugin"]} - {
                p["id"] for p in before_shortcut if not p["is_plugin"]} == {launch_pane["id"]}
            assert not list(state.glob("completion-*.log"))
            assert not (project / "launch-args.log").exists()
            probe_input = "input-probe-without-newline"
            call(destination, "action", "write-chars", "--pane-id", f'terminal_{launch_pane["id"]}', probe_input)
            received = wait_for("recorder receives an explicit probe without a newline", lambda:
                                data if probe_input in (data := input_log.read_text()) else None)
            assert received == probe_input, received
            verify_tab_bar(tab, rows_after_shortcut)
            # Match pi-orch's first worker: it opens its notes pane to the right.
            notes = call(destination, "run", "--tab-id", str(tab), "--direction", "right",
                         "--no-focus", "--name", "pi-orch notes", "--", "/bin/cat").strip()
            shortcut_panes = [p for p in json.loads(call(destination, "action", "list-panes", "--all", "--json"))
                              if p["tab_id"] == tab and not p["is_plugin"]]
            orchestrator, record = sorted(shortcut_panes, key=lambda p: p["pane_x"])
            assert orchestrator["id"] == launch_pane["id"] and f'terminal_{record["id"]}' == notes
            assert orchestrator["pane_y"] == record["pane_y"] == 0
            assert orchestrator["pane_x"] + orchestrator["pane_columns"] == record["pane_x"]
            call(destination, "action", "apply-tiled-swap-layout", "--tab-id", str(tab), "dashboard-workers")
            tabs = json.loads(call(destination, "action", "list-tabs", "--layout", "--json"))
            assert next(t for t in tabs if t["tab_id"] == tab)["active_swap_layout_name"] == "dashboard-workers"
            print("PASS o loads the installed layout and leaves room for pi-orch notes", flush=True)
            call(destination, "action", "close-tab-by-id", str(tab))

            worker_environment = os.environ.copy()
            worker_environment["PATH"] = str(directory) + os.pathsep + worker_environment.get("PATH", "")

            def launch_legacy_orchestrator(request_id):
                request = {"request_id": request_id, "action": {
                    "kind": "orchestrate", "session": destination, "origin": int(reference.split("_")[-1])}}
                launched = json.loads(subprocess.check_output(
                    [str(host), "--state-dir", str(state), "action", json.dumps(request)],
                    env=worker_environment, text=True))
                assert launched["state"] == "succeeded", launched
                return launched

            launch_legacy_orchestrator("legacy-orch-1")
            parent = wait_for("legacy action launches a discoverable orchestration pane", lambda: next(
                (a for a in discovered() if a.get("orchestrator") and a["pane"]["presence"] == "present"),
                None))
            parent_pane = f'terminal_{parent["identity"]["pane_id"]}'
            assert parent["identity"]["session_name"] == destination
            assert parent["cwd"] == str(project.resolve())
            pane_rows = json.loads(call(destination, "action", "list-panes", "--json", "--all"))
            reference_row = next(p for p in pane_rows if p["id"] == int(reference.split("_")[-1]) and not p["is_plugin"])
            assert parent["pane"]["tab_id"] != reference_row["tab_id"]

            verify_tab_bar(parent["pane"]["tab_id"], pane_rows)
            wait_for("o returns to the dashboard after launch", lambda: any(
                p["menu"] is None for p in ping(first, "dashboard")))
            def adjacent_log(session, orch_pane):
                panes = json.loads(call(session, "action", "list-panes", "--json", "--all"))
                terminals = [p for p in panes if not p["is_plugin"]]
                orch = next(p for p in terminals if p["id"] == orch_pane)
                logs = [p for p in terminals if p["title"] == "워커 완료 기록" and p["tab_id"] == orch["tab_id"]]
                if len(logs) == 1:
                    log = logs[0]
                    if (log["tab_id"] == orch["tab_id"] and not log["is_floating"]
                            and log["pane_x"] == orch["pane_x"] + orch["pane_columns"]
                            and log["pane_y"] == orch["pane_y"]):
                        return f'terminal_{log["id"]}'

            log_pane = wait_for("one Neovim opens to the right of the orchestrator",
                                lambda: adjacent_log(destination, parent["identity"]["pane_id"]))
            (completion_log,) = state.glob("completion-*.log")
            probe = project / "neovim-record.json"
            call(destination, "action", "write", "--pane-id", log_pane, "27")
            call(destination, "action", "write-chars", "--pane-id", log_pane,
                 ":call writefile([json_encode([get(g:, 'zad_smoke_config', ''), expand('%:p'), "
                 "&modifiable, &write, &updatecount, &modeline, &shadafile])], 'neovim-record.json')")
            call(destination, "action", "write", "--pane-id", log_pane, "13")
            observed = wait_for("record Neovim reports its startup settings and active buffer",
                                lambda: json.loads(probe.read_text()) if probe.exists() else None)
            assert observed == [baseline, str(completion_log), 0, 0, 0, 0, "NONE"], observed
            print("PASS record Neovim loaded the same init.lua as plain nvim and opened the completion log", flush=True)
            arguments = wait_for("orchestration fixture receives its initial prompt",
                                 lambda: (project / "launch-args.log").read_text())
            assert arguments.startswith(
                '--dangerously-bypass-approvals-and-sandbox\n'
                '-c\nmodel_reasoning_effort="medium"\n'
                '--model\ngpt-6.2-astra\n--\n너는 Zellij 대시보드')
            assert "일반 작업에서는 직접 코드를 수정하지 않고 워커 실행과 상태 확인만 담당한다." in arguments
            assert "사용자가 실제 브랜치 병합을 지시하면 오케스트레이터가 직접 병합한다." in arguments
            assert "병합을 워커에 위임하거나 병합용 워커·브랜치·worktree를 새로 만들지 않는다." in arguments
            assert "일반 구현 등 워커에 맡길 작업 지시를 받으면 sol과 astra 중 하나를 고른다." in arguments
            assert "codex/<슬러그>" in arguments and "워커를 폴링하지" in arguments
            print("PASS startup prompt distinguishes direct merges from delegated work", flush=True)
            command_lines = [line for line in arguments.splitlines() if line.startswith("'")]
            prefix = shlex.split(next(line for line in command_lines if " spawn-worker " in line))
            worker_list_prefix = shlex.split(next(line for line in command_lines if " worker-list " in line))
            worker_read_prefix = shlex.split(next(line for line in command_lines if " worker-read " in line))
            worker_path = directory / f"{project.name}-wt" / "fixture"
            worker_path.parent.mkdir()
            subprocess.run(["git", "-C", str(project), "worktree", "add", "-qb", "codex/fixture",
                            str(worker_path), "HEAD"], check=True)
            worker_prompt = "첫 줄 with 'quotes' and \"double quotes\"\n둘째 줄 $(literal) ZAD_LAUNCH_ID=not-the-launch"
            prompt_file = directory / "worker-task.md"
            prompt_file.write_text(worker_prompt)
            worker_args = [*prefix, "--model", "astra", "--cwd", str(worker_path), "--prompt-file", str(prompt_file)]
            invalid = subprocess.run([*prefix, "--model", "sol", "--cwd", str(project),
                                      "--prompt", "hook"], env=worker_environment, capture_output=True, text=True)
            assert invalid.returncode == 1 and "Git worktree" in invalid.stderr, invalid
            worker = json.loads(subprocess.check_output(worker_args, env=worker_environment, text=True))
            assert worker["state"] == "succeeded"
            worker_id = worker["pane_id"]
            child = wait_for("worker is associated with the orchestration generation", lambda: next(
                (a for a in discovered() if a["identity"]["session_name"] == destination
                 and a["identity"]["pane_id"] == worker_id
                 and a["pane"]["presence"] == "present"
                 and a["parent_id"] == parent["identity"]["agent_id"]), None))
            assert parent["pane"]["tab_id"] == child["pane"]["tab_id"]
            worker_launch_log = wait_for("worker fixture receives its initial prompt",
                                         lambda: (worker_path / "launch-args.log").read_text())
            assert worker_launch_log.startswith(
                "--dangerously-bypass-approvals-and-sandbox\n"
                "--model\ngpt-6.2-astra\n--\n너는 Zellij 대시보드 오케스트레이터가 실행한 워커")
            assert worker_launch_log.endswith("\n=== TASK ===\n" + worker_prompt)
            listed = json.loads(subprocess.check_output(worker_list_prefix, env=worker_environment, text=True))
            assert [item["agent_id"] for item in listed] == [child["identity"]["agent_id"]], listed
            read_out = json.loads(subprocess.check_output(
                [*worker_read_prefix, "--worker", child["identity"]["agent_id"]],
                env=worker_environment, text=True))
            assert isinstance(read_out.get("text"), str), read_out
            unrelated = next(a for a in rows if a["identity"]["agent_id"] != child["identity"]["agent_id"])
            denied = subprocess.run(
                [*worker_read_prefix, "--worker", unrelated["identity"]["agent_id"]],
                env=worker_environment, capture_output=True, text=True)
            assert denied.returncode == 1 and "속한 워커가 아닙니다" in denied.stderr, denied
            def spawn_fixture(spawn_prefix, branch):
                worktree = worker_path.parent / branch
                subprocess.run(["git", "-C", str(project), "worktree", "add", "-qb", branch,
                                str(worktree), "HEAD"], check=True)
                subprocess.run([*spawn_prefix, "--model", "sol", "--cwd", str(worktree),
                                "--prompt", "완료 기록 검증"], env=worker_environment, check=True,
                               stdout=subprocess.DEVNULL)
                return wait_for(f"{branch} worker receives --prompt",
                                lambda: (worktree / "launch-args.log").read_text())

            prior_workers = {}

            def verify_grid(worker_paths):
                panes = json.loads(call(destination, "action", "list-panes", "--json", "--all"))
                verify_tab_bar(parent["pane"]["tab_id"], panes)
                tiled = sorted((p for p in panes if not p["is_plugin"] and not p["is_floating"]
                                and p["tab_id"] == parent["pane"]["tab_id"]),
                               key=lambda p: (p["pane_y"], p["pane_x"]))
                assert [p["id"] for p in tiled[:2]] == [parent["identity"]["pane_id"],
                                                        int(log_pane.split("_")[-1])]
                assert [Path(p["pane_cwd"]) for p in tiled[2:]] == worker_paths
                for p in tiled[2:]:
                    assert prior_workers.setdefault(p["pane_cwd"], p["id"]) == p["id"]
                positions = [(p["id"], p["pane_x"], p["pane_y"]) for p in tiled]
                groups = {}
                for _, x, y in positions:
                    groups.setdefault(y, []).append(x)
                assert [len(row) for row in groups.values()] == [2] + [
                    len(worker_paths[i:i+4]) for i in range(0, len(worker_paths), 4)], positions
                assert "ORIGINAL-TAB-ALIVE" in call(destination, "action", "dump-screen", "--pane-id", reference)
                print(f"PASS {destination} tab {parent['pane']['tab_id']} (pane,x,y) {positions}", flush=True)

            verify_grid([worker_path])
            second_worker = spawn_fixture(prefix, "w2")
            (project / "launch-args.log").unlink()
            other = launch_legacy_orchestrator("legacy-orch-2")
            other_log = wait_for("second orchestrator opens its own adjacent Neovim",
                                 lambda: adjacent_log(destination, other["pane_id"]))
            assert dashboard_pane in call(first, "action", "list-clients")
            other_arguments = wait_for("second legacy orchestrator receives its initial prompt",
                                       (project / "launch-args.log").read_text)
            other_prefix = shlex.split(next(line for line in other_arguments.splitlines()
                                            if line.startswith("'") and " spawn-worker " in line))
            assert prefix != other_prefix
            other_tab = next(p["tab_id"] for p in json.loads(call(destination, "action", "list-panes", "--all", "--json"))
                             if not p["is_plugin"] and p["id"] == other["pane_id"])
            assert other_tab != parent["pane"]["tab_id"]
            call(destination, "action", "go-to-tab-by-id", str(other_tab))
            third_worker = spawn_fixture(other_prefix, "w3")
            paths = [worker_path, worker_path.parent / "w2"]
            for branch in ("w4", "w5", "w6"):
                spawn_fixture(prefix, branch)
                paths.append(worker_path.parent / branch)
                verify_grid(paths)
            active = next(t for t in json.loads(call(destination, "action", "list-tabs", "--json")) if t["active"])
            assert active["tab_id"] == other_tab
            print(f"PASS destination tab {other_tab} stayed active while workers appeared in tab {parent['pane']['tab_id']}", flush=True)
            logs = list(state.glob("completion-*.log"))
            assert len(logs) == 2 and all(p.read_bytes() == b"" for p in logs)

            summaries = ["선택 유지", "동시 완료", "$(id) 한글"]
            records = [branch + "-" + summary for branch, summary in zip(["codex/fixture", "w2", "w3"], summaries)]
            writers = []
            for prompt, summary in zip([worker_launch_log, second_worker, third_worker], summaries):
                template = re.search(r"^'.* worker-complete .* <<'ZAD_SUMMARY'\n간단한완료작업\nZAD_SUMMARY$",
                                     prompt, re.MULTILINE).group()
                writers.append(subprocess.Popen(["/bin/sh", "-c", template.replace("간단한완료작업", summary)]))
            assert [writer.wait(timeout=15) for writer in writers] == [0, 0, 0]
            def screen(session, pane):
                return call(session, "action", "dump-screen", "--pane-id", pane)
            wait_for("both concurrent completions appear in the original Neovim",
                     lambda: all(r in screen(destination, log_pane) for r in records[:2]))
            wait_for("other orchestrator displays its own completion", lambda: records[2] in screen(destination, other_log))
            assert records[2] not in screen(destination, log_pane)
            assert all(r not in screen(destination, other_log) for r in records[:2])
            assert sorted(sorted(p.read_text().splitlines()) for p in logs) == sorted([sorted(records[:2]), records[2:]])
            print(f"PASS {sessions}: {records}", flush=True)
            assert parent_pane not in call(destination, "action", "list-clients")
            call(first, "action", "start-or-reload-plugin", f"file:{wasm}",
                 "--configuration", f"mode=collector,{base_config}")
            wait_for("collector responds after orchestration reload", lambda: any(
                p["permissions"] for p in ping(first)))
            call(first, "action", "close-pane", "--pane-id", dashboard_pane)
            clients[0].capture = ""
            dashboard_pane = open_orchestration_dashboard()
            os.write(clients[0].fd, f"/{destination}\r".encode())
            wait_for("dashboard isolates the orchestration session", lambda: any(
                p["query"] == destination for p in ping(first, "dashboard")))

            def hierarchy_rendered():
                terminal = ANSI.sub("", clients[0].capture)
                return "ORCH orchestration project" in terminal and "↳ fixture" in terminal

            wait_for("dashboard renders the ORCH marker and its indented worker after reload", hierarchy_rendered)
            call(destination, "action", "close-pane", "--pane-id", parent_pane)
            rejected = subprocess.run(worker_args, capture_output=True, text=True)
            assert rejected.returncode == 1 and "pane" in rejected.stderr, rejected
            assert worker_path.is_dir()
            print("PASS stale orchestration launch rejected without deleting the worktree", flush=True)
            cursor_project = directory / "cursor project"
            subprocess.run(["git", "clone", "-q", str(project), str(cursor_project)], check=True)
            call(destination, "action", "new-tab", "--cwd", str(cursor_project))
            shutil.copy2(fake, directory / "agent")
            choose_orchestrator_tool(cursor_project)
            os.write(clients[0].fd, b"\x1b[B")
            wait_for("Down selects Cursor", lambda: "> Cursor" in dashboard_frame(first, dashboard_pane))
            os.write(clients[0].fd, b"\r")

            def visible_cursor():
                return [a for a in host_call("snapshot")["agents"]
                        if a["tool"] == "cursor" and a["identity"]["session_name"] == destination
                        and a["pane"]["presence"] == "present"]

            cursor_parent = wait_for("Cursor orchestrator is discoverable", lambda: next(
                (a for a in visible_cursor() if a["orchestrator"]), None))
            wait_for("Cursor opens Neovim in its dedicated tab",
                     lambda: adjacent_log(destination, cursor_parent["identity"]["pane_id"]))
            cursor_arguments = wait_for("Cursor receives its orchestration prompt",
                                        lambda: (cursor_project / "launch-args.log").read_text())
            flags = "--force\n--sandbox\ndisabled\n--approve-mcps\n--trust\n--model\n"
            assert cursor_arguments.startswith(
                flags + "claude-opus-5-5-medium\n--\n너는 Zellij 대시보드의 Cursor 오케스트레이터다.")
            assert "기본 모델은 sonnet5.5" in cursor_arguments
            assert "opus5.5 모델을 고른다" in cursor_arguments
            for instruction in ("시작 시 작업 지시가 없으면", "병합을 워커에 위임하거나",
                                "워커를 폴링하지"):
                assert instruction in arguments and instruction in cursor_arguments
            assert "cursor/<슬러그>" in cursor_arguments
            assert "codex/<슬러그>" not in cursor_arguments

            def cursor_command(command):
                return shlex.split(next(line for line in cursor_arguments.splitlines()
                                        if line.startswith("'") and f" {command} " in line))

            spawn = cursor_command("spawn-worker")
            wrong_model = subprocess.run(
                [*spawn, "--model", "astra", "--cwd", str(cursor_project), "--prompt", worker_prompt],
                env=worker_environment, capture_output=True, text=True)
            assert wrong_model.returncode == 1 and "sonnet5.5, opus5.5" in wrong_model.stderr
            children = []
            for alias, model in [("sonnet5.5", "claude-sonnet-5-5-medium"),
                                 ("opus5.5", "claude-opus-5-5-medium")]:
                worktree = directory / f"cursor-{alias}"
                subprocess.run(["git", "-C", str(cursor_project), "worktree", "add", "-qb",
                                f"cursor/{alias}", str(worktree), "HEAD"], check=True)
                request = json.loads(subprocess.check_output(
                    [*spawn, "--model", alias, "--cwd", str(worktree), "--prompt-file", str(prompt_file)],
                    env=worker_environment, text=True))
                assert request["state"] == "succeeded", request
                child = wait_for(f"Cursor worker {alias} is linked to its parent", lambda: next(
                    (a for a in visible_cursor() if a["identity"]["pane_id"] == request["pane_id"]
                     and a["parent_id"] == cursor_parent["identity"]["agent_id"]), None))
                received = wait_for(f"Cursor worker {alias} receives the task and exact model", lambda:
                                    (worktree / "launch-args.log").read_text())
                assert received.startswith(flags + model + "\n--\n너는 Zellij 대시보드 오케스트레이터가 실행한 워커")
                assert received.endswith("\n=== TASK ===\n" + worker_prompt)
                children.append(child["identity"]["agent_id"])
                output = json.loads(subprocess.check_output(
                    [*cursor_command("worker-read"), "--worker", children[-1]],
                    env=worker_environment, text=True))
                assert "fixture ready" in output["text"], output
            listed = json.loads(subprocess.check_output(cursor_command("worker-list"),
                                                        env=worker_environment, text=True))
            assert {item["agent_id"] for item in listed} == set(children), listed
            print(f"PASS Cursor spawn, worker-list and worker-read in {destination}", flush=True)
            (directory / "result.json").write_text(json.dumps(
                {"passed": True, "orchestration": True, "sessions": sessions,
                 "codex_shortcut": {"executable": "pi-orch", "args": ["codex"], "cwd": str(project),
                                    "installed_swap": "dashboard-workers", "automatic_input": False,
                                    "notes_slot_available": True}}, indent=2))
            print(f"Artifacts: {directory}", flush=True)
            return
        if args.navigation_only:
            def focused(session):
                return [line.split()[1] for line in call(session, "action", "list-clients").splitlines()
                        if re.match(r"^\d+\s+", line)]

            clients[1].stop()
            first_agent, remote_agent = [next(a for a in rows if a["identity"]["session_name"] == session)
                                         for session in sessions]
            first_pane, remote_pane = [f'terminal_{a["identity"]["pane_id"]}' for a in (first_agent, remote_agent)]
            shell = next(p for p in json.loads(call(first, "action", "list-panes", "--json"))
                         if not p["is_plugin"] and f'terminal_{p["id"]}' != first_pane)
            shell_pane = f'terminal_{shell["id"]}'
            host_call("pin", remote_agent["identity"]["agent_id"], "true")

            def open_dashboard():
                pane = call(first, "plugin", "--floating", "--configuration", f"mode=dashboard,{base_config}",
                            "--", f"file:{wasm}").strip()
                wait_for("floating dashboard receives keyboard input", lambda: focused(first) == [pane]
                         and any(p["revision"] is not None for p in ping(first, "dashboard")))

            def select_local_from_shell():
                call(first, "action", "focus-pane-id", shell_pane)
                open_dashboard()
                os.write(clients[0].fd, f"/{first}\r".encode())
                wait_for("dashboard selects local fixture", lambda: any(
                    p["selected_id"] == first_agent["identity"]["agent_id"] for p in ping(first, "dashboard")))
                os.write(clients[0].fd, b"\r")
                wait_for("Enter moves from shell to local agent", lambda: focused(first) == [first_pane])

            def jump_remote():
                os.write(clients[0].fd, b"\x1bu")
                wait_for("Alt u moves to the remote agent", lambda: focused(sessions[1]) == [remote_pane]
                         and not focused(first))

            select_local_from_shell()
            jump_remote()
            call(sessions[1], "action", "start-or-reload-plugin", f"file:{wasm}",
                 "--configuration", f"mode=collector,{base_config}")
            wait_for("destination collector responds after reload", lambda: any(
                p["revision"] is not None for p in ping(sessions[1])))
            os.write(clients[0].fd, b"\x1bb")
            wait_for("Alt b returns across sessions after collector reload", lambda: focused(first) == [first_pane])
            open_dashboard()
            os.write(clients[0].fd, b"b")
            wait_for("dashboard b returns to the shell saved by Enter", lambda: focused(first) == [shell_pane])

            select_local_from_shell()
            jump_remote()
            call(first, "action", "close-pane", "--pane-id", first_pane)
            os.write(clients[0].fd, b"\x1bb")
            wait_for("Alt b skips the closed agent and returns to the shell", lambda: focused(first) == [shell_pane])
            (directory / "result.json").write_text(json.dumps({"passed": True, "agent_prev": True}, indent=2))
            print(f"Artifacts: {directory}", flush=True)
            return
        if args.editor_only:
            target = next(a for a in rows if a["identity"]["session_name"] == sessions[1])
            call(first, "plugin", "--floating", "--configuration", f"mode=dashboard,{base_config}", "--", f"file:{wasm}")
            wait_for("editor dashboard loaded", lambda: any(p["permissions"] and p["revision"] is not None
                     for p in ping(first, "dashboard")))
            os.write(clients[0].fd, f"/{sessions[1]}\r".encode())
            wait_for("editor dashboard selects remote agent", lambda: any(
                p["selected_id"] == target["identity"]["agent_id"] for p in ping(first, "dashboard")))
            check_prompt_editor(target)
            (directory / "result.json").write_text(json.dumps({"passed": True, "editor": True, "sessions": sessions}, indent=2))
            print(f"Artifacts: {directory}", flush=True)
            return
        if args.add_menu_only:
            target = next(a for a in rows if a["identity"]["session_name"] == first)
            focus_ui = call(first, "plugin", "--floating", "--configuration", f"mode=dashboard,{base_config}", "--", f"file:{wasm}").strip()
            wait_for("focused Add dashboard loaded", lambda: any(p["permissions"] and p["revision"] is not None
                     for p in ping(first, "dashboard")))
            os.write(clients[0].fd, f"/{first}\r".encode())
            wait_for("focused Add dashboard selects fixture", lambda: any(
                p["selected_id"] == target["identity"]["agent_id"] for p in ping(first, "dashboard")))
            check_add_menu(target, focus_ui)
            (directory / "result.json").write_text(json.dumps({"passed": True, "add_menu": True, "sessions": sessions}, indent=2))
            print(f"Artifacts: {directory}", flush=True)
            return
        initial_ui = call(first, "plugin", "--configuration", f"mode=dashboard,{base_config}", "--", f"file:{wasm}").strip()
        current_id = next(a["identity"]["agent_id"] for a in rows if a["identity"]["session_name"] == first)
        wait_for("initial dashboard selection prefers current session", lambda: any(
            p["source_session"] == first and p["selected_id"] == current_id
            for p in ping(first, "dashboard")))
        call(first, "action", "close-pane", "--pane-id", initial_ui)
        screen_row = next(a for a in rows if a["identity"]["session_name"] == first)
        def current_screen_row():
            return next(a for a in discovered() if a["identity"] == screen_row["identity"])
        def show_fixture(command):
            pane_id = f'terminal_{screen_row["identity"]["pane_id"]}'
            # Clear any buffered keys from permission-dialog automation.
            call(first, "action", "write", "--pane-id", pane_id, "21")
            call(first, "action", "write-chars", "--pane-id", pane_id, command)
            call(first, "action", "write", "--pane-id", pane_id, "13")
        wait_for("hook-free fixture selects screen adapter", lambda: current_screen_row()["status_source"] == "screen")
        for command, status in [(":working", "working"), (":waiting", "waiting"), (":idle", "idle")]:
            show_fixture(command)
            wait_for(f"screen adapter detects {status}", lambda: current_screen_row()["status"] == status)
        show_fixture(":working")
        wait_for("screen working before overlay", lambda: current_screen_row()["status"] == "working")
        show_fixture(":overlay")
        before_screen = current_screen_row()["last_screen_report_ms"]
        wait_for("transcript overlay preserves working", lambda: current_screen_row()["last_screen_report_ms"] > before_screen
                 and current_screen_row()["status"] == "working")
        show_fixture(":unknown")
        wait_for("unmatched idle requires fresh confirmations", lambda: current_screen_row()["status"] == "idle")
        # Processes can outlive their pane while retaining its environment.
        orphan_environment = os.environ.copy()
        orphan_environment["ZELLIJ_SESSION_NAME"] = first
        orphan_environment["ZELLIJ_PANE_ID"] = "999999"
        for arguments in [[], ["app-server"]]:
            background_fixtures.append(subprocess.Popen([str(fake), *arguments], env=orphan_environment,
                                        cwd=directory, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                                        stderr=subprocess.DEVNULL))
        orphan, app_server = background_fixtures
        def missing_pane_record():
            host_call("scan")
            return next((a for a in host_call("snapshot")["agents"]
                         if a["identity"]["pid"] == orphan.pid and a["pane"]["presence"] == "missing"), None)
        missing = wait_for("live orphan process has confirmed missing pane", missing_pane_record)
        assert missing["liveness"] == "live"
        assert all(a["identity"]["pid"] != app_server.pid for a in host_call("snapshot")["agents"])
        rejected = subprocess.run([str(host), "--state-dir", str(state), "resolve", missing["identity"]["agent_id"]],
                                  capture_output=True, text=True)
        assert rejected.returncode == 1 and "pane no longer exists" in rejected.stderr
        print("PASS app-server excluded and missing pane focus rejected", flush=True)

        # Drive host adapters with a local fixture, never a model request.
        action_environment = os.environ.copy()
        # A caller's pane ID belongs to its own session, not this test session.
        for key in ("ZELLIJ", "ZELLIJ_SESSION_NAME", "ZELLIJ_PANE_ID"):
            action_environment.pop(key, None)
        action_environment["PATH"] = str(directory) + os.pathsep + action_environment.get("PATH", "")
        def host_action(request):
            return json.loads(subprocess.check_output([str(host), "--state-dir", str(state), "action", json.dumps(request)],
                                                     env=action_environment, text=True))
        command_dir = directory / "명령 검증"
        command_dir.mkdir()
        # The requested session differs from the path's session; its tab is inactive.
        call(first, "action", "new-tab", "--name", "launch-destination", "--cwd", str(command_dir))
        destination = next(p for p in json.loads(call(first, "action", "list-panes", "--all", "--json"))
                           if p.get("pane_cwd") == str(command_dir) and not p["is_plugin"])
        call(first, "action", "go-to-tab", "1")
        epoch = next(a["identity"]["session_epoch"] for a in rows if a["identity"]["session_name"] == sessions[1])
        launch_request = {"request_id": "adapter-launch", "action": {"kind": "launch", "session": sessions[1],
                          "epoch": epoch, "cwd": str(command_dir), "tool": "codex"}}
        launched = host_action(launch_request)
        assert launched["state"] == "succeeded", launched
        created = next(p for p in json.loads(call(first, "action", "list-panes", "--all", "--json"))
                       if not p["is_plugin"] and p["id"] == launched["pane_id"])
        assert created["tab_id"] == destination["tab_id"], (created, destination)
        print("PASS launch routes by directory to another session and inactive tab", flush=True)
        missing_dir = directory / "unopened"
        missing_dir.mkdir()
        missing = host_action({"request_id": "launch-missing-path", "action": {
            **launch_request["action"], "cwd": str(missing_dir)}})
        assert missing["state"] != "succeeded" and "찾을 수 없습니다" in missing["message"], missing

        assert host_action(launch_request)["pane_id"] == launched["pane_id"]
        def launched_agent():
            host_call("scan")
            return next((a for a in host_call("snapshot")["agents"] if a["identity"]["session_name"] == first
                         and a["identity"]["pane_id"] == launched["pane_id"] and a["liveness"] == "live"), None)
        agent = wait_for("host adapter creates and discovers pane once", launched_agent)
        wait_for("host adapter reads pane screen", lambda: "fixture ready" in host_call("preview", agent["identity"]["agent_id"])["text"])
        assert (command_dir / "launch-args.log").read_text() == "--dangerously-bypass-approvals-and-sandbox"
        print("PASS launched pane receives full-permission argv", flush=True)
        # Inspect argv received inside real Zellij panes for every supported tool.
        for tool, executable, expected in (
            ("cursor", "agent", ["--force", "--sandbox", "disabled", "--approve-mcps", "--trust"]),
            ("claude", "claude", ["--dangerously-skip-permissions"]),
            ("gemini", "agy", ["--dangerously-skip-permissions"]),
            ("hermes", "hermes", ["--yolo"]),
            ("pi", "pi", ["--approve"]),
        ):
            shutil.copy2(fake, directory / executable)
            argv_log = command_dir / "launch-args.log"
            argv_log.unlink()
            result = host_action({"request_id": "permission-" + tool,
                                  "action": {**launch_request["action"], "tool": tool}})
            assert result["state"] == "succeeded", result
            try:
                wait_for(tool + " full-permission argv", lambda: argv_log.exists()
                         and argv_log.read_text().splitlines() == expected)
            finally:
                call(first, "action", "close-pane", "--pane-id", "terminal_" + str(result["pane_id"]))
        input_request = {"request_id": "adapter-input", "action": {"kind": "input", "target": agent["identity"], "text": "한글 첫 줄\nsecond line"}}
        assert host_action(input_request)["state"] == "succeeded"
        assert host_action(input_request)["state"] == "succeeded"
        input_log = command_dir / "input.log"
        wait_for("host adapter sends multiline input", lambda: "second line" in input_log.read_text())
        assert input_log.read_text().count("한글 첫 줄") == 1
        print("PASS duplicate input does not repeat delivery", flush=True)
        # Tab selects working rows without leaving the dashboard.
        show_fixture(":working")
        wait_for("screen working for Tab navigation", lambda: current_screen_row()["status"] == "working")
        fixture_pane = f'terminal_{agent["identity"]["pane_id"]}'
        call(first, "action", "write-chars", "--pane-id", fixture_pane, ":working")
        call(first, "action", "write", "--pane-id", fixture_pane, "13")
        host_call("pin", agent["identity"]["agent_id"], "true")
        wait_for("second working fixture", lambda: next(a for a in host_call("snapshot")["agents"]
                 if a["identity"] == agent["identity"])["status"] == "working")
        tab_ui = call(first, "plugin", "--configuration", f"mode=dashboard,{base_config}", "--", f"file:{wasm}").strip()
        wait_for("Tab dashboard loaded", lambda: any(p["permissions"] for p in ping(first, "dashboard")))
        wait_for("initial dashboard selection focuses pinned current-session agent", lambda: any(
            p["selected_id"] == agent["identity"]["agent_id"]
            for p in ping(first, "dashboard")))
        os.write(clients[0].fd, f"/{first}\r".encode())
        wait_for("Tab query scoped to temporary session", lambda: any(p["query"] == first for p in ping(first, "dashboard")))
        tab_client = next(p["client_id"] for p in ping(first, "dashboard") if p["query"] == first)
        os.write(clients[0].fd, b"\t")
        wait_for("Tab selects the next working agent", lambda: any(p["query"] == first
                 and p["selected_id"] == screen_row["identity"]["agent_id"] for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\t")
        wait_for("Tab wraps to pinned working agent", lambda: any(p["query"] == first
                 and p["selected_id"] == agent["identity"]["agent_id"] for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"\r")
        wait_for("Enter focuses same-session agent and closes dashboard", lambda: any(
            p["id"] == agent["identity"]["pane_id"] and not p["is_plugin"] and p["is_focused"]
            for p in json.loads(call(first, "action", "list-panes", "--all", "--json"))) and not any(
            p["is_plugin"] and f'plugin_{p["id"]}' == tab_ui
            for p in json.loads(call(first, "action", "list-panes", "--json"))))
        wait_for("collector survives dashboard navigation", lambda: any(
            p["permissions"] and p["revision"] is not None for p in ping(first)))
        # Only these two owned agents are pinned in this isolated state.
        host_call("pin", screen_row["identity"]["agent_id"], "true")
        call(first, "action", "focus-pane-id", fixture_pane)
        def client_panes(session):
            return {int(line.split()[0]): line.split()[1] for line in call(session, "action", "list-clients").splitlines()
                    if re.match(r"^\d+\s+", line)}
        # Both fixtures are pinned in this isolated state. Start at the earlier
        # pane so the next working candidate stays within the owned session.
        working_fixtures = sorted([agent, screen_row], key=lambda a: a["identity"]["pane_id"])
        call(first, "action", "focus-pane-id", f'terminal_{working_fixtures[0]["identity"]["pane_id"]}')
        os.write(clients[0].fd, b"\x1bw")
        wait_for("Alt w selects next working agent", lambda: client_panes(first).get(tab_client)
                 == f'terminal_{working_fixtures[1]["identity"]["pane_id"]}')
        call(first, "action", "focus-pane-id", fixture_pane)
        before_navigation = client_panes(first)
        os.write(clients[0].fd, b"\x1bu")
        wait_for("global agent-next works without dashboard", lambda: client_panes(first).get(tab_client) == f'terminal_{screen_row["identity"]["pane_id"]}')
        assert all(pane == before_navigation[cid] for cid, pane in client_panes(first).items() if cid != tab_client)
        print("PASS global navigation leaves other client focus unchanged", flush=True)
        os.write(clients[0].fd, b"\x1bu")
        wait_for("global agent-next wraps using actual focus", lambda: client_panes(first).get(tab_client) == fixture_pane)
        before_messages = max(p["next_messages"] for p in ping(first))
        os.write(clients[0].fd, b"\x1bu\x1bu")
        wait_for("rapid global keys each advance once", lambda: any(p["client_id"] == tab_client
                 and p["next_messages"] >= before_messages + 2 and not p["next_pending"] and not p.get("next_check_pending", False)
                 and p.get("next_queued", 0) == 0 for p in ping(first))
                 and client_panes(first).get(tab_client) == fixture_pane)
        call(first, "action", "write-chars", "--pane-id", fixture_pane, ":idle")
        call(first, "action", "write", "--pane-id", fixture_pane, "13")
        wait_for("idle fixture for global filter", lambda: next(a for a in host_call("snapshot")["agents"]
                 if a["identity"] == agent["identity"])["status"] == "idle")
        call(first, "action", "focus-pane-id", f'terminal_{screen_row["identity"]["pane_id"]}')
        os.write(clients[0].fd, b"\x1bi")
        wait_for("global idle-and-pinned skips working agent", lambda: client_panes(first).get(tab_client) == fixture_pane)
        show_fixture(":waiting")
        wait_for("waiting fixture for non-idle navigation", lambda: current_screen_row()["status"] == "waiting")
        call(first, "action", "focus-pane-id", fixture_pane)
        os.write(clients[0].fd, b"\x1bi")
        wait_for("idle navigation prioritizes waiting over idle", lambda: client_panes(first).get(tab_client)
                 == f'terminal_{screen_row["identity"]["pane_id"]}')
        before_messages = max(p["next_messages"] for p in ping(first))
        os.write(clients[0].fd, b"\x1bi")
        wait_for("idle navigation stays on the only waiting agent", lambda: any(p["client_id"] == tab_client
                 and p["next_messages"] > before_messages and not p["next_pending"]
                 and not p.get("next_check_pending", False) for p in ping(first))
                 and client_panes(first).get(tab_client) == f'terminal_{screen_row["identity"]["pane_id"]}')
        # A non-agent anchor starts at the first pinned match. Starting at the
        # idle row would wrap into agents discovered in unrelated real sessions.
        non_agent_pane = next(p for p in json.loads(call(first, "action", "list-panes", "--json"))
                              if not p["is_plugin"] and p["id"] not in
                              {agent["identity"]["pane_id"], screen_row["identity"]["pane_id"]})
        call(first, "action", "focus-pane-id", f'terminal_{non_agent_pane["id"]}')
        os.write(clients[0].fd, b"\x1bw")
        wait_for("Alt w includes waiting with an idle peer", lambda: client_panes(first).get(tab_client)
                 == f'terminal_{screen_row["identity"]["pane_id"]}')
        show_fixture(":working")
        wait_for("restore working fixture after non-idle navigation", lambda: current_screen_row()["status"] == "working")
        other_agent = next(a for a in rows if a["identity"]["session_name"] == sessions[1])
        host_call("pin", other_agent["identity"]["agent_id"], "true")
        host_call("pin", agent["identity"]["agent_id"], "false")
        first_hop = host_call("next", json.dumps({"filter": "pinned-only", "session": first,
                                                  "pane_id": agent["identity"]["pane_id"]}))
        second_hop = host_call("next", json.dumps({"filter": "pinned-only", "session": first_hop["identity"]["session_name"],
                                                   "pane_id": first_hop["identity"]["pane_id"]}))
        assert first_hop["identity"]["session_name"] == sessions[1]
        assert second_hop["identity"]["session_name"] == first
        before_messages = max(p["next_messages"] for p in ping(first))
        os.write(clients[0].fd, b"\x1bu\x1bu")
        wait_for("rapid keys finish cross-session cycle before switching", lambda: any(p["client_id"] == tab_client
                 and p["next_messages"] >= before_messages + 2 and not p["next_pending"]
                 and not p.get("next_check_pending", False) and p.get("next_queued", 0) == 0 for p in ping(first))
                 and client_panes(first).get(tab_client) == f'terminal_{second_hop["identity"]["pane_id"]}')
        host_call("pin", other_agent["identity"]["agent_id"], "false")
        host_call("pin", screen_row["identity"]["agent_id"], "false")
        host_call("pin", agent["identity"]["agent_id"], "false")
        for next_filter in ("unpinned-only", "idle-and-unpinned"):
            next_row = host_call("next", json.dumps({"filter": next_filter, "session": first,
                                                     "pane_id": agent["identity"]["pane_id"]}))
            assert next_row and not next_row["pinned"]
            if next_filter == "idle-and-unpinned":
                assert next_row["status"] == "idle"
        print("PASS host next unpinned and idle-unpinned filters", flush=True)
        working_row = host_call("next", json.dumps({"filter": "working-only", "session": first,
                                                   "pane_id": agent["identity"]["pane_id"]}))
        assert working_row and working_row["status"] == "working"
        print("PASS working-only skips idle and includes unpinned agents", flush=True)
        before_messages = max(p["next_messages"] for p in ping(first))
        before_navigation = client_panes(first)
        os.write(clients[0].fd, b"\x1bu")
        wait_for("empty pinned filter completes", lambda: any(p["client_id"] == tab_client
                 and p["next_messages"] > before_messages and not p["next_pending"] and not p.get("next_check_pending", False)
                 and p.get("next_queued", 0) == 0 for p in ping(first)))
        assert client_panes(first) == before_navigation
        print("PASS no matching global target preserves focus", flush=True)
        close_request = {"request_id": "adapter-close", "action": {"kind": "close", "target": agent["identity"]}}
        assert host_action(close_request)["state"] == "succeeded"
        assert host_action(close_request)["state"] == "succeeded"
        assert not any(p["id"] == launched["pane_id"] and not p["is_plugin"]
                       for p in json.loads(call(first, "action", "list-panes", "--all", "--json")))
        print("PASS host adapter closes pane once", flush=True)

        # Exercise keyboard search and the actual cross-session focus API.
        target = next(a for a in rows if a["identity"]["session_name"] == sessions[1])
        old_session = sessions[1]
        sessions[1] = f"zad renamed {run_id}"
        call(old_session, "action", "rename-session", sessions[1])
        def renamed_target():
            return next((a for a in host_call("scan")["agents"]
                         if a["identity"]["session_name"] == sessions[1]
                         and a["identity"]["pid"] == target["identity"]["pid"]
                         and a["liveness"] == "live"), None)
        target = wait_for("renamed session discovers existing agent with current name", renamed_target)
        assert host_call("resolve", target["identity"]["agent_id"])["identity"] == target["identity"]
        alias_request = json.dumps({"request_id": "sqlite-alias-once", "action": {
            "kind": "alias", "target": target["identity"], "alias": "SQLite 보존 확인"}})
        first_alias = host_call("action", alias_request)
        assert first_alias["state"] == "succeeded"
        assert host_call("action", alias_request) == first_alias
        print("PASS duplicate action result and alias persisted", flush=True)
        def attached(session):
            return [line.split() for line in call(session, "action", "list-clients").splitlines()
                    if re.match(r"^\d+\s+", line)]
        source_clients = len(attached(first))
        focus_ui = call(first, "plugin", "--floating", "--configuration", f"mode=dashboard,{base_config}", "--", f"file:{wasm}").strip()
        wait_for("focus dashboard loaded", lambda: any(p["revision"] is not None for p in ping(first, "dashboard")))
        # Drive one attached client; each client has its own dashboard view.
        os.write(clients[0].fd, f"/{sessions[1]}\r".encode())
        wait_for("keyboard search selects requested agent", lambda: any(p["selected_id"] == target["identity"]["agent_id"]
                 and p["query"] == sessions[1] for p in ping(first, "dashboard")))
        check_add_menu(target, focus_ui)
        check_prompt_editor(target)
        # gg must open the selected remote agent's repository over this dashboard.
        def lazygit_panes(session):
            return [p for p in json.loads(call(session, "action", "list-panes", "--all", "--json"))
                    if not p["is_plugin"] and p["title"] == "lazygit"]
        target_pane = next(p for p in json.loads(call(sessions[1], "action", "list-panes", "--all", "--json"))
                           if not p["is_plugin"] and p["id"] == target["identity"]["pane_id"])
        def neovim_panes(session):
            return [p for p in json.loads(call(session, "action", "list-panes", "--all", "--json"))
                    if not p["is_plugin"] and p["title"] == "Neovim"]
        os.write(clients[0].fd, b"e")
        nvim_pane = wait_for("e opens Neovim in dashboard session", lambda: next(iter(neovim_panes(first)), None))
        assert nvim_pane["is_floating"]
        assert not neovim_panes(sessions[1])
        assert Path(nvim_pane["pane_cwd"]).resolve() == Path(target_pane["pane_cwd"]).resolve()
        nvim_result = next(r for r in host_call("requests") if r["request"]["action"]["kind"] == "neovim")
        assert nvim_result["state"] == "succeeded"
        assert nvim_result["request"]["action"]["target"] == target["identity"]
        assert host_call("action", json.dumps(nvim_result["request"]))["pane_id"] == nvim_result["pane_id"]
        assert len(neovim_panes(first)) == 1
        wait_for("Neovim renders editor", lambda: call(
            first, "action", "dump-screen", "--pane-id", f'terminal_{nvim_pane["id"]}').strip())
        call(first, "action", "write", "--pane-id", f'terminal_{nvim_pane["id"]}', "27")
        call(first, "action", "write-chars", "--pane-id", f'terminal_{nvim_pane["id"]}',
             ":call writefile([getcwd()], 'neovim-cwd.txt')")
        call(first, "action", "write", "--pane-id", f'terminal_{nvim_pane["id"]}', "13")
        def neovim_directory_confirmed():
            (directory / "neovim-screen.log").write_text(call(
                first, "action", "dump-screen", "--pane-id", f'terminal_{nvim_pane["id"]}'))
            cwd_file = Path(target_pane["pane_cwd"]) / "neovim-cwd.txt"
            return cwd_file.exists() and Path(cwd_file.read_text().strip()).resolve() == Path(target_pane["pane_cwd"]).resolve()
        wait_for("Neovim confirms selected directory", neovim_directory_confirmed)
        call(first, "action", "write", "--pane-id", f'terminal_{nvim_pane["id"]}', "27")
        call(first, "action", "write-chars", "--pane-id", f'terminal_{nvim_pane["id"]}', ":qa!")
        call(first, "action", "write", "--pane-id", f'terminal_{nvim_pane["id"]}', "13")
        wait_for("quitting Neovim closes floating pane", lambda: not neovim_panes(first))
        wait_for("dashboard remains after Neovim", lambda: any(
            p["menu"] is None and p["selected_id"] == target["identity"]["agent_id"]
            for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b"gg")
        git_pane = wait_for("gg opens lazygit in dashboard session", lambda: next(iter(lazygit_panes(first)), None))
        assert git_pane["is_floating"], git_pane
        assert not lazygit_panes(sessions[1])
        git_result = next(r for r in host_call("requests") if r["request"]["action"]["kind"] == "lazygit")
        assert git_result["state"] == "succeeded", git_result
        assert git_result["request"]["action"]["session"] == first
        assert git_result["request"]["action"]["target"] == target["identity"]
        git_root = subprocess.check_output(
            ["git", "-C", target_pane["pane_cwd"], "rev-parse", "--show-toplevel"], text=True).strip()
        # Lazygit can change its own cwd to the repository root during startup.
        assert Path(git_pane["pane_cwd"]).resolve() in {
            Path(target_pane["pane_cwd"]).resolve(), Path(git_root).resolve()
        }, git_pane
        assert host_call("action", json.dumps(git_result["request"]))["pane_id"] == git_result["pane_id"]
        assert len(lazygit_panes(first)) == 1
        call(first, "action", "write-chars", "--pane-id", f'terminal_{git_pane["id"]}', "q")
        wait_for("quitting lazygit closes floating pane", lambda: not lazygit_panes(first))
        wait_for("lazygit request completes in dashboard", lambda: any(p["menu"] is None for p in ping(first, "dashboard")))
        os.write(clients[0].fd, b" ")
        wait_for("Space pins the selected agent", lambda: any(
            a["pinned"] and a["identity"] == target["identity"] for a in host_call("snapshot")["agents"]))
        wait_for("individual pin keeps the selected agent", lambda: any(
            p["selected_id"] == target["identity"]["agent_id"] for p in ping(first, "dashboard")))
        host_call("pin", target["identity"]["agent_id"], "false")
        os.write(clients[0].fd, b"\r")
        wait_for("Enter focuses agent in other session", lambda: len(attached(first)) < source_clients
                 and any(row[1] == f'terminal_{target["identity"]["pane_id"]}' for row in attached(sessions[1])))
        clients.append(Client([zellij, "attach", first], directory))
        wait_for("collector available after focus", lambda: any(p["permissions"] for p in ping(first)))
        wait_for("cross-session navigation closes source dashboard", lambda: not any(
            p["is_plugin"] and f'plugin_{p["id"]}' == focus_ui
            for p in json.loads(call(first, "action", "list-panes", "--json"))))
        # Preserve an individual pin across collector reload.
        host_call("pin", target["identity"]["agent_id"], "true")
        row = next(a for a in rows if a["identity"]["session_name"] == first)
        event = {"schema_version":1, "event_id":"smoke-event", "identity":row["identity"], "tool":"codex",
                 "kind":"turn_started", "sequence":1, "observed_at_ms":int(time.time()*1000),
                 "summary":"한글, 여러 줄\n테스트", "cwd":str(directory)}
        first_result = host_call("ingest", input=json.dumps(event))
        second_result = host_call("ingest", input=json.dumps(event))
        assert first_result["applied"] and not second_result["applied"]
        print("PASS duplicate event persisted once", flush=True)
        assert current_screen_row()["status_source"] == "hook"
        show_fixture(":idle")
        before_scan = host_call("snapshot")["last_scan_ms"]
        wait_for("hook ownership rejects later idle screen", lambda: host_call("snapshot")["last_scan_ms"] > before_scan
                 and current_screen_row()["status_source"] == "hook" and current_screen_row()["status"] == "working")
        resolved = host_call("resolve", row["identity"]["agent_id"])
        assert resolved["identity"] == row["identity"]
        call(resolved["identity"]["session_name"], "action", "close-pane", "--pane-id", f'terminal_{resolved["identity"]["pane_id"]}')
        result = subprocess.run([str(host), "--state-dir", str(state), "resolve", row["identity"]["agent_id"]], capture_output=True)
        assert result.returncode == 1
        print("PASS stale pane identity rejected", flush=True)
        wait_for("ended execution excluded from UI snapshot", lambda: all(
            a["identity"] != row["identity"] for a in host_call("snapshot")["agents"]))

        for client in clients:
            client.stop()
        before = max(p["polls"] for p in ping(first))
        wait_for("collector survives all clients detaching", lambda: max(p["polls"] for p in ping(first)) > before)
        # Zellij 0.45.0 explicitly rejects plugin reload with no attached client.
        clients.append(Client([zellij, "attach", first], directory))
        # A background collector can answer before the new client registers.
        # Reload needs a real attached client, not merely a responsive collector.
        wait_for("client registered before reload", lambda: attached(first))
        wait_for("collector available after reattach", lambda: any(p["revision"] is not None for p in ping(first)))
        revision = host_call("snapshot")["revision"]
        call(first, "action", "start-or-reload-plugin", f"file:{wasm}", "--configuration", f"mode=collector,{base_config}")
        wait_for("collector reload recovers stored state", lambda: any(p["revision"] is not None and p["revision"] >= revision for p in ping(first)))
        environment = os.environ.copy()
        environment["ZAD_STATE_DIR"] = str(state)
        subprocess.run([str(ROOT / "scripts/dashboard.sh"), first], env=environment,
                       stdin=subprocess.DEVNULL, capture_output=True, text=True, check=True, timeout=8)
        wait_for("launcher opens floating dashboard", lambda: any(p["revision"] is not None
                 for p in ping(first, "dashboard", ROOT / "dist/agent-dashboard.wasm")))
        # Discovery includes other live user sessions. Restrict the UI search to
        # this test session, whose agents are now ended or have no pane.
        os.write(clients[-1].fd, f"/{first}\r".encode())
        wait_for("ended and missing panes excluded from selection",
                 lambda: any(p["revision"] is not None and p["query"] == first and p["selected_id"] is None
                             for p in ping(first, "dashboard", ROOT / "dist/agent-dashboard.wasm")))
        # Keep optional tool onboarding after the collector lifecycle checks.
        if args.real_claude:
            claude = shutil.which("claude")
            assert claude, "claude is required for --real-claude"
            settings = directory / "claude-settings.json"
            settings.write_text(json.dumps(host_call("hook-config")))
            # Keep onboarding/trust records inside this test, outside user settings.
            claude_config = directory / "claude-config"
            claude_config.mkdir(mode=0o700)
            (claude_config / ".claude.json").write_text(json.dumps({"hasCompletedOnboarding": True}))
            claude_pane = call(first, "action", "new-pane", "--name", "real-claude-hook", "--cwd", str(ROOT), "--",
                 "/usr/bin/env", f"CLAUDE_CONFIG_DIR={claude_config}", claude,
                 "--setting-sources", "", "--settings", str(settings)).strip()
            def reported():
                screen = call(first, "action", "dump-screen", "--pane-id", claude_pane)
                if "Yes, I trust this folder" in screen:
                    keys = ["27", "91", "66", "13"] if re.search(r"❯\s*(?:\d\.\s*)?No", screen) else ["13"]
                    call(first, "action", "write", "--pane-id", claude_pane, *keys)
                return any(a["tool"] == "claude" and a["status_source"] == "hook"
                           for a in host_call("snapshot")["agents"] if a["identity"]["session_name"] == first)
            wait_for("real Claude SessionStart hook", reported, seconds=40)

        saved_target = next(a for a in host_call("snapshot")["agents"]
                            if a["identity"] == target["identity"])
        assert saved_target["pinned"] and saved_target["alias"] == "SQLite 보존 확인"
        assert host_call("result", "sqlite-alias-once") == first_alias
        assert (state / "store.json").read_bytes() == legacy_bytes
        with sqlite3.connect(state / "store.sqlite3") as database:
            assert database.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
            assert database.execute("PRAGMA user_version").fetchone()[0] == 2
            assert database.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
            metadata = json.loads(database.execute("SELECT body FROM metadata WHERE id='store'").fetchone()[0])
            assert metadata["revision"] >= 17
            assert database.execute("SELECT count(*) FROM agents").fetchone()[0] >= 2
        print("PASS SQLite persistence, integrity and preserved JSON import", flush=True)
        source_clients = len(attached(first))
        os.write(clients[-1].fd, b"\x1bu")
        wait_for("global agent-next crosses sessions after detach and reload", lambda: len(attached(first)) < source_clients
                 and any(row[1] == f'terminal_{target["identity"]["pane_id"]}' for row in attached(sessions[1])))
        (directory / "result.json").write_text(json.dumps({"passed":True, "sessions":sessions, "real_claude":args.real_claude, "screen_adapter":True, "sqlite_repository":True, "legacy_import":True, "pane_presence":True, "agent_next":True, "working_tab":True, "non_idle_next":True}, indent=2))
        print(f"Artifacts: {directory}", flush=True)
    finally:
        for fixture in background_fixtures:
            if fixture.poll() is None:
                fixture.terminate()
                fixture.wait(timeout=5)
            if fixture.stdin:
                fixture.stdin.close()
        for session in sessions:
            subprocess.run([zellij, "kill-session", session], stdin=subprocess.DEVNULL, capture_output=True, timeout=5)
        for client in clients:
            client.stop()


if __name__ == "__main__":
    main()
