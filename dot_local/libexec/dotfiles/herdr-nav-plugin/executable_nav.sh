#!/bin/sh
# Low-latency Ctrl-h/j/k/l dispatcher invoked as a Herdr plugin_action
# (direct execve without /bin/sh -lc login-shell startup or jq forks).
set -eu

case "${1:-}" in
    left)  dir=left;  key=ctrl+h ;;
    down)  dir=down;  key=ctrl+j ;;
    up)    dir=up;    key=ctrl+k ;;
    right) dir=right; key=ctrl+l ;;
    *)
        printf 'Usage: nav.sh <left|down|up|right>\n' >&2
        exit 2
        ;;
esac

# Validate HERDR_BIN_PATH before use: long-lived Herdr servers whose binary was
# replaced/removed expose a dead "... (deleted)" /proc/self/exe path.
if [ -n "${HERDR_BIN_PATH:-}" ] && [ -x "$HERDR_BIN_PATH" ] && [ ! -d "$HERDR_BIN_PATH" ]; then
    herdr_bin="$HERDR_BIN_PATH"
elif [ -n "${HOME:-}" ] && [ -x "${HOME}/.local/bin/herdr" ] && [ ! -d "${HOME}/.local/bin/herdr" ]; then
    herdr_bin="${HOME}/.local/bin/herdr"
else
    herdr_bin="herdr"
fi
pane_id="${HERDR_ACTIVE_PANE_ID:-${HERDR_PANE_ID:-}}"
if [ -z "$pane_id" ]; then
    exec "$herdr_bin" pane focus --direction "$dir"
fi

info=$("$herdr_bin" pane process-info --pane "$pane_id" 2>/dev/null || true)
case "$info" in
    # Forward only to apps with matching navigation handlers (Neovim via
    # core.herdr_nav, and nested tmux clients owning their own splits).
    *'"name":"nvim"'*|*'"name":"tmux"'*)
        exec "$herdr_bin" pane send-keys "$pane_id" "$key"
        ;;
esac

exec "$herdr_bin" pane focus --pane "$pane_id" --direction "$dir"
