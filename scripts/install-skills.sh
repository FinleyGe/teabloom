#!/usr/bin/env bash
set -euo pipefail

# Install (symlink) official Teabloom skills into user skill directories
# compatible with Claude Code / Delta (~/.claude/skills) and/or generic agents (~/.agents/skills).
#
# Usage:
#   ./scripts/install-skills.sh              # installs into ~/.claude/skills (default)
#   ./scripts/install-skills.sh --agents     # installs into ~/.agents/skills
#   ./scripts/install-skills.sh --all        # installs into both ~/.claude/skills and ~/.agents/skills
#   ./scripts/install-skills.sh --dir PATH   # installs into a custom directory
#   ./scripts/install-skills.sh --copy       # copy directories instead of symlinking

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SKILLS_SRC="${REPO_ROOT}/skills"

if [[ ! -d "${SKILLS_SRC}" ]]; then
    echo "Error: skills directory not found at ${SKILLS_SRC}" >&2
    exit 1
fi

TARGETS=()
MODE="symlink"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --claude)
            TARGETS+=("${HOME}/.claude/skills")
            shift
            ;;
        --agents)
            TARGETS+=("${HOME}/.agents/skills")
            shift
            ;;
        --all)
            TARGETS+=("${HOME}/.claude/skills" "${HOME}/.agents/skills")
            shift
            ;;
        --dir)
            if [[ $# -lt 2 ]]; then
                echo "Error: --dir requires a path argument" >&2
                exit 1
            fi
            TARGETS+=("$2")
            shift 2
            ;;
        --copy)
            MODE="copy"
            shift
            ;;
        -h|--help)
            sed -n '3,12p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

if [[ ${#TARGETS[@]} -eq 0 ]]; then
    TARGETS=("${HOME}/.claude/skills")
fi

install_into() {
    local dest_root="$1"
    mkdir -p "${dest_root}"

    local count=0
    for skill_dir in "${SKILLS_SRC}"/teabloom-*; do
        [[ -d "${skill_dir}" && -f "${skill_dir}/SKILL.md" ]] || continue
        local skill_name
        skill_name="$(basename "${skill_dir}")"
        local dest="${dest_root}/${skill_name}"

        if [[ -L "${dest}" ]]; then
            rm -f "${dest}"
        elif [[ -e "${dest}" ]]; then
            if [[ "${MODE}" == "copy" ]]; then
                rm -rf "${dest}"
            else
                echo "Skipping ${dest} (existing non-symlink directory; remove it or pass --copy)" >&2
                continue
            fi
        fi

        if [[ "${MODE}" == "copy" ]]; then
            cp -R "${skill_dir}" "${dest}"
            echo "Copied   ${skill_name} -> ${dest}"
        else
            ln -s "${skill_dir}" "${dest}"
            echo "Linked   ${skill_name} -> ${dest}"
        fi
        count=$((count + 1))
    done

    echo "Installed ${count} Teabloom skill(s) into ${dest_root}."
}

for target in "${TARGETS[@]}"; do
    install_into "${target}"
done
