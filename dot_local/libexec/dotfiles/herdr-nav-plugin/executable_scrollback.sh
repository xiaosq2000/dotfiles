#!/bin/sh
# Open the focused Herdr pane's unwrapped, ANSI-colored scrollback inside a
# native Herdr overlay pane (reuses the pane surface without a floating popup
# modal, restoring layout, zoom state, and origin pane focus on exit).
set -eu

if [ "${1:-}" = "--pager" ]; then
    shift
    script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
    exec "${script_dir}/../herdr-scrollback-pager" "$@"
fi

search=0
lines="${HERDR_SCROLLBACK_LINES:-50000}"
pane_id="${HERDR_ACTIVE_PANE_ID:-${HERDR_PANE_ID:-}}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --search)
            search=1
            shift
            ;;
        --lines)
            if [ "$#" -lt 2 ]; then
                printf 'scrollback.sh: --lines requires a value\n' >&2
                exit 2
            fi
            lines="$2"
            shift 2
            ;;
        --pane)
            if [ "$#" -lt 2 ]; then
                printf 'scrollback.sh: --pane requires a value\n' >&2
                exit 2
            fi
            pane_id="$2"
            shift 2
            ;;
        *)
            printf 'scrollback.sh: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
done

if [ -z "$pane_id" ]; then
    printf 'scrollback.sh: no active Herdr pane id\n' >&2
    exit 1
fi

# Guard against nested scrollback overlays: opening an overlay on top of an
# active pager pane would break Herdr's origin-pane focus restoration.
state_dir="${HERDR_PLUGIN_STATE_DIR:-}"
if [ -n "$state_dir" ]; then
    safe_pane=$(printf '%s' "$pane_id" | tr -c 'A-Za-z0-9_-' '_')
    marker="${state_dir}/pager-${safe_pane}.pid"
    if [ -r "$marker" ]; then
        pid=$(cat "$marker" 2>/dev/null || true)
        case "$pid" in
            ''|*[!0-9]*)
                rm -f "$marker"
                ;;
            *)
                if kill -0 "$pid" 2>/dev/null; then
                    exit 0
                fi
                rm -f "$marker"
                ;;
        esac
    fi
fi

# Validate HERDR_BIN_PATH before use: long-lived Herdr servers whose binary was
# replaced/removed expose a dead "... (deleted)" /proc/self/exe path.
if [ -n "${HERDR_BIN_PATH:-}" ] && [ -x "$HERDR_BIN_PATH" ] && [ ! -d "$HERDR_BIN_PATH" ]; then
    herdr_bin="$HERDR_BIN_PATH"
elif [ -n "${HOME:-}" ] && [ -x "${HOME}/.local/bin/herdr" ] && [ ! -d "${HOME}/.local/bin/herdr" ]; then
    herdr_bin="${HOME}/.local/bin/herdr"
else
    herdr_bin="herdr"
fi
tmpfile=$(mktemp "${TMPDIR:-/tmp}/herdr-scrollback.XXXXXX")
unwrapped_tmpfile=$(mktemp "${TMPDIR:-/tmp}/herdr-scrollback-unwrapped.XXXXXX")

# Snapshot exact visual rows (`recent`) plus plain logical lines
# (`recent-unwrapped`) before opening the overlay so the origin pane cannot
# redraw or reflow first. The pager renders 1:1 visual rows (nowrap) and uses
# the logical companion to detect soft-wrap boundaries for copy, hints, and `gw`.
if ! "$herdr_bin" pane read "$pane_id" --source recent --ansi --lines "$lines" >"$tmpfile" 2>/dev/null; then
    if ! "$herdr_bin" pane read "$pane_id" --source recent --lines "$lines" >"$tmpfile"; then
        rm -f "$tmpfile" "$unwrapped_tmpfile"
        exit 1
    fi
fi

if ! "$herdr_bin" pane read "$pane_id" --source recent-unwrapped --lines "$lines" >"$unwrapped_tmpfile" 2>/dev/null; then
    rm -f "$unwrapped_tmpfile"
    unwrapped_tmpfile=""
fi

if ! "$herdr_bin" plugin pane open \
    --plugin "${HERDR_PLUGIN_ID:-dotfiles.herdr-nav}" \
    --entrypoint scrollback \
    --placement overlay \
    --focus \
    --env "HERDR_SCROLLBACK_PANE_ID=$pane_id" \
    --env "HERDR_SCROLLBACK_FILE=$tmpfile" \
    --env "HERDR_SCROLLBACK_UNWRAPPED_FILE=$unwrapped_tmpfile" \
    --env "HERDR_SCROLLBACK_DELETE_FILE=1" \
    --env "HERDR_SCROLLBACK_SEARCH=$search" \
    --env "HERDR_SCROLLBACK_LINES=$lines" >/dev/null; then
    rm -f "$tmpfile" "$unwrapped_tmpfile"
    exit 1
fi
