#!/usr/bin/env bash
set -euo pipefail
dashboard_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
dashboard_plugins="$HOME/.config/zellij/plugins"
for dashboard_artifact in agent-dashboard.wasm dashboard-host; do
    if [[ ! -f "$dashboard_root/dist/$dashboard_artifact" ]]; then
        printf 'Run scripts/build.sh first.\n' >&2
        exit 1
    fi
done
dashboard_layouts="$HOME/.config/zellij/layouts"
mkdir -p "$dashboard_plugins" "$dashboard_layouts"
layout=agent-dashboard-orchestration
install -m 644 "$dashboard_root/layouts/$layout.kdl" "$dashboard_layouts/.$layout.new"
awk -f "$dashboard_root/scripts/orchestration-swap.awk" > "$dashboard_layouts/.$layout.swap.new"
mv -f "$dashboard_layouts/.$layout.swap.new" "$dashboard_layouts/$layout.swap.kdl"
mv -f "$dashboard_layouts/.$layout.new" "$dashboard_layouts/$layout.kdl"
for dashboard_artifact in agent-dashboard.wasm dashboard-host; do
    install -m 755 "$dashboard_root/dist/$dashboard_artifact" "$dashboard_plugins/.$dashboard_artifact.new"
    mv -f "$dashboard_plugins/.$dashboard_artifact.new" "$dashboard_plugins/$dashboard_artifact"
done
rm -f "$dashboard_plugins/agent-notification.wasm"
printf 'Installed dashboard to %s\n' "$dashboard_plugins"
