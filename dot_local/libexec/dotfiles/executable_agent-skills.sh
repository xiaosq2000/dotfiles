#!/usr/bin/env bash
set -eu

# Share one set of user-level agent skills across Claude Code, Codex, Pi
# and Antigravity CLI.
#
# The canonical copies live in ~/.agents/skills/<name>/SKILL.md and are the only
# ones tracked in this dotfiles repo. This script points each agent at them:
#
#   Claude Code  ~/.claude/skills/<name>        symlink
#   Codex        ~/.codex/skills/<name>         symlink (respects $CODEX_HOME)
#   Pi           reads ~/.agents/skills natively, nothing to do
#   Antigravity  ~/.gemini/config/skills/<name> symlink (respects $GEMINI_CONFIG_DIR)
#
# The script is idempotent. Run it again after adding a skill, or after a fresh
# clone of the dotfiles. Use --prune to also drop links whose canonical skill is
# gone, --dry-run to see what would change, and --verbose for full details.

UI_LIB="$HOME/.sh_utils/lib/ui.sh"

if [ -f "$UI_LIB" ]; then
    # shellcheck disable=SC1090
    source "$UI_LIB"
else
    echo "error: UI library not found at $UI_LIB" >&2
    exit 1
fi
: "${BOLD:=}" "${DIM:=}" "${YELLOW:=}" "${RESET:=}"
if ! declare -F detail >/dev/null 2>&1; then
    detail() { printf '     %s│%s %s\n' "${DIM}" "${RESET}" "$*"; }
fi

SKILLS_ROOT="${AGENT_SKILLS_ROOT:-$HOME/.agents/skills}"
DRY_RUN=false
PRUNE=false
VERBOSE_OUT=false

usage() {
    cat <<'EOF'
usage: agent-skills.sh [--prune] [--dry-run] [--verbose] [--help]

  --prune       remove links under an agent whose canonical skill no longer exists
  --dry-run     report what would change without writing anything
  -v, --verbose show full skill list and per-agent details even when unchanged
  --help        show this message

environment:
  AGENT_SKILLS_ROOT   canonical skills directory (default ~/.agents/skills)
  CODEX_HOME          Codex config directory (default ~/.codex)
  GEMINI_CONFIG_DIR   Gemini/Antigravity config directory (default ~/.gemini/config)
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --prune) PRUNE=true ;;
        --dry-run|-n) DRY_RUN=true ;;
        --verbose|-v) VERBOSE_OUT=true ;;
        --help|-h) usage; exit 0 ;;
        *) error "unknown option: $1"; usage; exit 2 ;;
    esac
    shift
done

if [ ! -d "$SKILLS_ROOT" ]; then
    error "canonical skills directory not found at $SKILLS_ROOT"
    exit 1
fi

# Normalise so link targets and prune checks compare against one spelling.
SKILLS_ROOT="$(realpath -m "$SKILLS_ROOT" 2>/dev/null || printf '%s' "$SKILLS_ROOT")"

# Collect the canonical skill names: a directory holding a SKILL.md.
SKILLS=()
WARNINGS=()
for candidate in "$SKILLS_ROOT"/*/; do
    [ -d "$candidate" ] || continue
    name="$(basename "$candidate")"
    if [ -f "$candidate/SKILL.md" ]; then
        SKILLS+=("$name")
    else
        WARNINGS+=("$name has no SKILL.md, skipping")
    fi
done

if [ ${#SKILLS[@]} -eq 0 ]; then
    warning "agent skills: no skills found in $SKILLS_ROOT"
    for warn_line in "${WARNINGS[@]}"; do
        detail "${YELLOW}${warn_line}${RESET}"
    done
    exit 0
fi

LINKED=0
UPDATED=0
SKIPPED=0
PRUNED=0
CONFLICTS=0
CHANGES=()
NOTES=()

link_target() {
    local agent_dir="$1" name="$2"
    local absolute="$SKILLS_ROOT/$name"
    local relative
    if relative="$(realpath -m --relative-to="$agent_dir" "$absolute" 2>/dev/null)" \
        && [ -n "$relative" ]; then
        printf '%s' "$relative"
    else
        printf '%s' "$absolute"
    fi
}

link_skill() {
    local agent="$1" agent_dir="$2" name="$3"
    local link="$agent_dir/$name"
    local want
    want="$(link_target "$agent_dir" "$name")"

    if [ -L "$link" ]; then
        local have
        have="$(readlink "$link")"
        if [ "$have" = "$want" ]; then
            SKIPPED=$((SKIPPED + 1))
            debug "$agent/$name already linked"
            return
        fi
        if [ "$DRY_RUN" = true ]; then
            CHANGES+=("relink  $agent/$name ($have -> $want)")
        else
            ln -sfn "$want" "$link"
            CHANGES+=("relinked  $agent/$name")
        fi
        UPDATED=$((UPDATED + 1))
        return
    fi

    if [ -e "$link" ]; then
        # A real file or directory is sitting where the link belongs.
        WARNINGS+=("$agent/$name is a real path, not a link; move or delete $link, then rerun")
        CONFLICTS=$((CONFLICTS + 1))
        return
    fi

    if [ "$DRY_RUN" = true ]; then
        CHANGES+=("link    $agent/$name -> $want")
    else
        ln -s "$want" "$link"
        CHANGES+=("linked    $agent/$name")
    fi
    LINKED=$((LINKED + 1))
}

prune_agent() {
    local agent="$1" agent_dir="$2"
    local link name resolved
    for link in "$agent_dir"/*; do
        [ -L "$link" ] || continue
        name="$(basename "$link")"
        # Only touch links that point into the canonical directory.
        resolved="$(realpath -m "$link" 2>/dev/null)" || continue
        case "$resolved" in
            "$SKILLS_ROOT"/*) ;;
            *) continue ;;
        esac
        [ -e "$link" ] && continue
        if [ "$DRY_RUN" = true ]; then
            CHANGES+=("prune   dangling $agent/$name")
        else
            rm -f "$link"
            CHANGES+=("pruned    dangling $agent/$name")
        fi
        PRUNED=$((PRUNED + 1))
    done
}

install_for_agent() {
    local agent="$1" agent_dir="$2"
    local name

    if [ "$DRY_RUN" = true ] && [ ! -d "$agent_dir" ]; then
        CHANGES+=("mkdir   $agent_dir")
    else
        mkdir -p "$agent_dir"
    fi

    for name in "${SKILLS[@]}"; do
        link_skill "$agent" "$agent_dir" "$name"
    done

    if [ "$PRUNE" = true ]; then
        prune_agent "$agent" "$agent_dir"
    fi
}

ACTIVE_AGENTS=()

if command -v claude >/dev/null 2>&1; then
    install_for_agent "claude" "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills"
    ACTIVE_AGENTS+=("claude")
else
    NOTES+=("claude not installed, skipping")
fi

if command -v codex >/dev/null 2>&1; then
    install_for_agent "codex" "${CODEX_HOME:-$HOME/.codex}/skills"
    ACTIVE_AGENTS+=("codex")
else
    NOTES+=("codex not installed, skipping")
fi

if command -v pi >/dev/null 2>&1; then
    ACTIVE_AGENTS+=("pi")
    NOTES+=("pi reads $SKILLS_ROOT natively, no links needed")
else
    NOTES+=("pi not installed, skipping")
fi

if command -v agy >/dev/null 2>&1 || command -v antigravity >/dev/null 2>&1; then
    install_for_agent "agy" "${GEMINI_CONFIG_DIR:-$HOME/.gemini/config}/skills"
    ACTIVE_AGENTS+=("agy")
else
    NOTES+=("agy not installed, skipping")
fi

TOTAL_CHANGED=$((LINKED + UPDATED + PRUNED))
SKILL_COUNT=${#SKILLS[@]}
TOTAL_LINKS=$((LINKED + UPDATED + SKIPPED))

if [ "$CONFLICTS" -gt 0 ]; then
    warning "${BOLD}agent skills${RESET}  ${CONFLICTS} conflict(s)"
    for line in "${CHANGES[@]}"; do
        detail "$line"
    done
    for warn_line in "${WARNINGS[@]}"; do
        detail "${YELLOW}${warn_line}${RESET}"
    done
    exit 1
fi

if [ "$DRY_RUN" = true ]; then
    step "agent skills (dry-run)  ${DIM}${SKILL_COUNT} skills · ${TOTAL_CHANGED} pending${RESET}"
    for line in "${CHANGES[@]}"; do
        detail "$line"
    done
    for warn_line in "${WARNINGS[@]}"; do
        detail "${YELLOW}${warn_line}${RESET}"
    done
    if [ "$VERBOSE_OUT" = true ]; then
        detail "${DIM}skills: ${SKILLS[*]}${RESET}"
        for note in "${NOTES[@]}"; do
            detail "${DIM}${note}${RESET}"
        done
    fi
    exit 0
fi

if [ "$VERBOSE_OUT" = true ] || [ "$TOTAL_CHANGED" -gt 0 ] || [ ${#WARNINGS[@]} -gt 0 ]; then
    stats="${SKILL_COUNT} skills · ${TOTAL_LINKS} linked"
    if [ "$TOTAL_CHANGED" -gt 0 ]; then
        parts=()
        [ "$LINKED" -gt 0 ] && parts+=("+${LINKED} linked")
        [ "$UPDATED" -gt 0 ] && parts+=("${UPDATED} relinked")
        [ "$PRUNED" -gt 0 ] && parts+=("-${PRUNED} pruned")
        stats="${stats} (${parts[*]})"
    fi
    completed "${BOLD}agent skills${RESET}  ${DIM}${stats}${RESET}"
    for line in "${CHANGES[@]}"; do
        detail "$line"
    done
    for warn_line in "${WARNINGS[@]}"; do
        detail "${YELLOW}${warn_line}${RESET}"
    done
    if [ "$VERBOSE_OUT" = true ]; then
        detail "${DIM}root: ${SKILLS_ROOT}${RESET}"
        detail "${DIM}skills: ${SKILLS[*]}${RESET}"
        for note in "${NOTES[@]}"; do
            detail "${DIM}${note}${RESET}"
        done
    fi
else
    # Calm one-line summary on no-op (keeps `dotfiles sync` high-signal).
    completed "${BOLD}agent skills${RESET}  ${DIM}${SKILL_COUNT} skills · ${TOTAL_LINKS} links ok${RESET}"
fi
