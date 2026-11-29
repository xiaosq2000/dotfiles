#!/usr/bin/env bash

# Interactive shell overview helpers (sourced from ~/.zshrc after basics.sh).
: "${INDENT:=  }"
display_xdg_envs() {
    header "XDG Environment Variables"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_DATA_HOME" "${RESET}" "$XDG_DATA_HOME"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_CONFIG_HOME" "${RESET}" "$XDG_CONFIG_HOME"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_STATE_HOME" "${RESET}" "$XDG_STATE_HOME"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_CACHE_HOME" "${RESET}" "$XDG_CACHE_HOME"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_DATA_DIRS" "${RESET}" "$XDG_DATA_DIRS"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_CONFIG_DIRS" "${RESET}" "$XDG_CONFIG_DIRS"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_RUNTIME_DIR" "${RESET}" "$XDG_RUNTIME_DIR"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_PREFIX_DIR" "${RESET}" "$XDG_PREFIX_DIR"
    printf '  %s%-18s%s %s\n' "${DIM}" "XDG_PREFIX_HOME" "${RESET}" "$XDG_PREFIX_HOME"
}

software_overview() {
    header "Software Overview"
    local WIDTH=14
    _software_overview_row() {
        local cli_name="$1"
        shift
        if has "$cli_name"; then
            local version
            version="$("$@" 2>/dev/null || true)"
            printf '  %s%s%s  %s%-'"${WIDTH}"'s%s %s\n' \
                "${GREEN}" "${ICON_SUCCESS:-✓}" "${RESET}" \
                "${BOLD}" "$cli_name" "${RESET}" "${version:-installed}"
        else
            printf '  %s%s%s  %s%-'"${WIDTH}"'s%s %snot found%s\n' \
                "${RED}" "${ICON_ERROR:-✗}" "${RESET}" \
                "${DIM}" "$cli_name" "${RESET}" "${DIM}" "${RESET}"
        fi
    }
    printf '  %s%-17s%s %s\n' "${DIM}" "kernel" "${RESET}" "$(uname -sr)"
    if [ -r /etc/os-release ]; then
        printf '  %s%-17s%s %s\n' "${DIM}" "distro" "${RESET}" "$(sed -n 's/^PRETTY_NAME="\([^"]*\)"/\1/p' /etc/os-release)"
    fi
    _software_overview_row "chezmoi" bash -c 'chezmoi --version | awk "{print \$3}" | tr -d ,'
    _software_overview_row "pixi" bash -c 'pixi --version | awk "{print \$2}"'
    _software_overview_row "mise" bash -c 'mise --version | awk "{print \$1}"'
    _software_overview_row "uv" bash -c 'uv --version | awk "{print \$2}"'
    _software_overview_row "zsh" bash -c 'zsh --version | awk "{print \$2}"'
    _software_overview_row "starship" bash -c 'starship --version | head -n1 | awk "{print \$2}"'
    _software_overview_row "sheldon" bash -c 'sheldon --version | awk "{print \$2}"'
    _software_overview_row "nvim" bash -c 'nvim --version | head -n1 | awk "{print \$2}" | sed "s/^v//"'
    _software_overview_row "tmux" bash -c 'tmux -V | awk "{print \$2}"'
    _software_overview_row "herdr" bash -c 'herdr --version | awk "{print \$2}"'
    _software_overview_row "git" bash -c 'git --version | awk "{print \$3}"'
    _software_overview_row "gh" bash -c 'gh --version | head -n1 | awk "{print \$3}"'
    _software_overview_row "difft" bash -c 'difft --version | awk "{print \$2}"'
    _software_overview_row "kitty" bash -c 'kitty --version | awk "{print \$2}"'
    _software_overview_row "yazi" bash -c 'yazi --version | awk "{print \$2}"'
    _software_overview_row "fzf" bash -c 'fzf --version | awk "{print \$1}"'
    _software_overview_row "zoxide" bash -c 'zoxide --version | awk "{print \$2}"'
    _software_overview_row "rg" bash -c 'rg --version | head -n1 | awk "{print \$2}"'
    _software_overview_row "fd" bash -c 'fd --version | awk "{print \$2}"'
    _software_overview_row "python3" bash -c 'python3 --version | awk "{print \$2}"'
    _software_overview_row "node" bash -c 'node --version | sed "s/^v//"'
    _software_overview_row "pnpm" pnpm --version
    _software_overview_row "pi" pi --version
    _software_overview_row "rtk" rtk --version
    _software_overview_row "agy" agy --version
    _software_overview_row "codex" codex --version
    _software_overview_row "claude" claude --version
    echo
    unset -f _software_overview_row 2>/dev/null || true
}
