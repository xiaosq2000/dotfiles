#!/usr/bin/env bash

# Shared UI library for consistent CLI output across shell scripts.
# Automatically adapts to TTY, NO_COLOR, and Nerd Font capability.

# The colour and icon names below are the library's interface: scripts that
# source this file use them directly, so shellcheck cannot see the uses.
# shellcheck disable=SC2034

# Detect if we're in an interactive environment (stdout)
if [ -t 1 ] && [ -z "${DOCKER_CONTAINER:-}" ]; then
    INTERACTIVE=true
else
    INTERACTIVE=false
fi

_term_supports_ansi() {
    case "${TERM:-}" in
        ansi|linux|xterm*|rxvt*|screen*|tmux*|alacritty*|foot*|wezterm*|kitty*|ghostty*)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

# Clear every style on each source, including when a terminal becomes a pipe.
BOLD=""
DIM=""
GREY=""
UNDERLINE=""
RED=""
GREEN=""
YELLOW=""
BLUE=""
MAGENTA=""
CYAN=""
RESET=""

if [ "$INTERACTIVE" = true ] && [ -z "${NO_COLOR:-}" ] && _term_supports_ansi; then
    # Bash and zsh both decode these literals without spawning terminfo subprocesses.
    BOLD=$'\033[1m'
    DIM=$'\033[2m'
    GREY=$'\033[30m'
    UNDERLINE=$'\033[4m'
    RED=$'\033[31m'
    GREEN=$'\033[32m'
    YELLOW=$'\033[33m'
    BLUE=$'\033[34m'
    MAGENTA=$'\033[35m'
    CYAN=$'\033[36m'
    RESET=$'\033[0m'
fi

# Detect Nerd Font support (mirrors cli/src/ui.rs; bash & zsh safe).
_has_nerd_font() {
    case "${NERD_FONT-}" in
        0|[Ff][Aa][Ll][Ss][Ee]|[Nn][Oo]|[Oo][Ff][Ff]) return 1 ;;
        ?*) return 0 ;;
    esac
    case "${USE_NERD_FONT-}" in
        [Tt][Rr][Uu][Ee]|1) return 0 ;;
        [Ff][Aa][Ll][Ss][Ee]|0) return 1 ;;
    esac

    # Require UTF-8 locale before emitting Nerd Font codepoints.
    case "${LC_ALL-}${LC_CTYPE-}${LANG-}" in
        *[Uu][Tt][Ff]-8*|*[Uu][Tt][Ff]8*) ;;
        *) return 1 ;;
    esac

    if [ "${HERDR_ENV-}" = "1" ] || \
        [ -n "${KITTY_WINDOW_ID-}" ] || \
        [ -n "${ALACRITTY_SOCKET-}" ] || \
        [ -n "${WEZTERM_EXECUTABLE-}" ] || \
        [ -n "${GHOSTTY_RESOURCES_DIR-}" ]; then
        return 0
    fi

    case "${TERM_PROGRAM-}" in
        herdr|WezTerm|iTerm.app|ghostty|Rio) return 0 ;;
    esac

    case "${TERM-}" in
        *kitty*|*alacritty*|*wezterm*|*ghostty*) return 0 ;;
    esac

    return 1
}

# Set semantic icons: Nerd Font only on interactive TTYs, crisp Unicode fallback otherwise.
if [ "$INTERACTIVE" = true ] && _has_nerd_font; then
    ICON_BRAND=""
    ICON_ERROR=""
    ICON_WARNING=""
    ICON_INFO=""
    ICON_DEBUG=""
    ICON_SUCCESS=""
    ICON_HINT=""
    ICON_STEP=""
    ICON_ROS=""
else
    ICON_BRAND="◈"
    ICON_ERROR="✗"
    ICON_WARNING="▲"
    ICON_INFO="●"
    ICON_DEBUG="·"
    ICON_SUCCESS="✓"
    ICON_HINT="›"
    ICON_STEP="▸"
    ICON_ROS="◈"
fi

# Core message helpers (harmonized with cli/src/ui.rs).
# error() writes to stderr, so detect ANSI/Nerd capability on fd 2 rather than fd 1.
error() {
    local e_red="" e_bold="" e_reset="" e_icon="✗"
    if [ -t 2 ] && [ -z "${DOCKER_CONTAINER:-}" ]; then
        if [ -z "${NO_COLOR:-}" ] && _term_supports_ansi; then
            e_bold=$'\033[1m'
            e_red=$'\033[31m'
            e_reset=$'\033[0m'
        fi
        if _has_nerd_font; then
            e_icon=""
        fi
    fi
    printf '  %s%s%s %s%s%s\n' "$e_red" "$e_icon" "$e_reset" "${e_bold}${e_red}" "$*" "$e_reset" >&2
}
warning() { printf '  %s%s%s %s%s%s\n' "${YELLOW}" "${ICON_WARNING}" "${RESET}" "${YELLOW}" "$*" "${RESET}"; }
info() { printf '  %s%s%s %s\n' "${BLUE}" "${ICON_INFO}" "${RESET}" "$*"; }
completed() { printf '  %s%s%s %s\n' "${GREEN}" "${ICON_SUCCESS}" "${RESET}" "$*"; }
success() { completed "$@"; }
hint() { printf '  %s%s %s%s\n' "${DIM}" "${ICON_HINT}" "$*" "${RESET}"; }
detail() { printf '     %s│%s %s\n' "${DIM}" "${RESET}" "$*"; }
debug() {
    local debug_enabled=false
    local value
    for value in "${DEBUG-}" "${debug-}" "${VERBOSE-}" "${verbose-}"; do
        case "$value" in
            [Tt][Rr][Uu][Ee]|1|[Oo][Nn]|[Yy][Ee][Ss])
                debug_enabled=true
                break
                ;;
        esac
    done
    if [ "$debug_enabled" = "true" ]; then
        printf '  %s%s %s%s\n' "${DIM}" "${ICON_DEBUG}" "$*" "${RESET}"
    fi
}
msg() { printf '%s\n' "$*"; }

# Lightweight spinner for long-running shell operations (bash & zsh compatible).
# Animates on stderr and propagates the child process exit status.
spinner() {
    local pid=$1
    local rc=0
    if [ -t 2 ] && [ -z "${DOCKER_CONTAINER:-}" ]; then
        local s_cyan="" s_reset="" frame
        if [ -z "${NO_COLOR:-}" ] && _term_supports_ansi; then
            s_cyan=$'\033[36m'
            s_reset=$'\033[0m'
        fi
        while kill -0 "$pid" 2>/dev/null; do
            for frame in ⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧ ⠇ ⠏; do
                kill -0 "$pid" 2>/dev/null || break
                printf '\r  %s%s%s ' "$s_cyan" "$frame" "$s_reset" >&2
                sleep 0.08
            done
        done
        printf '\r\033[2K' >&2
    fi
    wait "$pid" || rc=$?
    return "$rc"
}

# Display a step/action being performed
step() {
    printf '  %s%s%s %s%s%s\n' "${CYAN}" "${ICON_STEP}" "${RESET}" "${BOLD}" "$*" "${RESET}"
}

# Display a compact section header (without noisy ==> banners)
header() {
    printf '  %s%s%s %s%s%s\n' "${CYAN}" "${ICON_BRAND}" "${RESET}" "${BOLD}" "$*" "${RESET}"
}

# Kept as a no-op for caller compatibility (replaces noisy <== footers).
footer() { :; }
