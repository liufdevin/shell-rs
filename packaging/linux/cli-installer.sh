#!/bin/sh
set -eu

mode=install
case "${1:-}" in
    --help|-h)
        printf '%s\n' \
            'Usage: bash shelllf-cli-*.run [OPTION]' \
            'Installs the headless ShellLF CLI and Codex skill for the current user.' \
            'Run as the user who runs Codex; sudo is not needed.' \
            '' \
            'Options:' \
            '  --check       Verify package integrity and compatibility without installing' \
            '  --version     Show the CLI version bundled in this package' \
            '  --uninstall   Remove installed CLI, skill, and docs (keeps pairing identity)' \
            '  -h, --help    Show this help message'
        exit 0
        ;;
    --check) mode=check ;;
    --version) mode=version ;;
    --uninstall) mode=uninstall ;;
    '') ;;
    *) printf '%s\n' "Unknown argument: $1" >&2; exit 1 ;;
esac

test "$(uname -s)" = Linux || { echo 'This package requires Linux.' >&2; exit 1; }
test -n "${HOME:-}" && test -d "$HOME" || { echo 'HOME must be an existing directory.' >&2; exit 1; }

bin_dir="$HOME/.local/bin"
skill_dir="${CODEX_HOME:-$HOME/.codex}/skills/shelllf-cli"
doc_dir="$HOME/.local/share/shelllf-cli"

if [ "$mode" = uninstall ]; then
    rm -f "$bin_dir/shelllf-cli" "$skill_dir/SKILL.md"
    rmdir "$skill_dir" 2>/dev/null || true
    for extra_root in "$HOME/.claude/skills" "$HOME/.agents/skills"; do
        if [ -f "$extra_root/shelllf-cli/SKILL.md" ]; then
            rm -f "$extra_root/shelllf-cli/SKILL.md"
            rmdir "$extra_root/shelllf-cli" 2>/dev/null || true
        fi
    done
    rm -rf "$doc_dir"
    printf '%s\n' \
        'Uninstalled ShellLF CLI and skill.' \
        'Pairing identity in ~/.local/share/shellrs/lan-cli/ was preserved.'
    exit 0
fi

for tool in awk tail tar sha256sum install mktemp grep; do
    command -v "$tool" >/dev/null || { echo "Missing command: $tool" >&2; exit 1; }
done

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
payload=$(awk '/^__SHELLLF_PAYLOAD__$/ { print NR + 1; exit }' "$0")
test -n "$payload" || { echo 'Installer payload is missing.' >&2; exit 1; }
tail -n +"$payload" "$0" | tar -xz -C "$work"
cd "$work"
sha256sum --check --status SHA256SUMS || { echo 'Package checksum failed.' >&2; exit 1; }
test "$(uname -m)" = "$(cat ARCH)" || { echo "This package is for $(cat ARCH); this computer is $(uname -m)." >&2; exit 1; }
chmod +x bin/shelllf-cli
bin/shelllf-cli lan debug --help >/dev/null || { echo 'The CLI cannot run on this system. No files were installed.' >&2; exit 1; }

new_version=$(bin/shelllf-cli --version | awk '{print $2}')
if [ "$mode" = version ]; then
    printf '%s\n' "$new_version"
    exit 0
fi
if [ "$mode" = check ]; then
    printf 'OK: shelllf-cli %s (%s) verified and runnable.\n' "$new_version" "$(cat ARCH)"
    exit 0
fi

old_version=''
if [ -x "$bin_dir/shelllf-cli" ]; then
    old_version=$("$bin_dir/shelllf-cli" --version 2>/dev/null | awk '{print $2}' || true)
fi

mkdir -p "$bin_dir" "$skill_dir" "$doc_dir"
install -m 755 bin/shelllf-cli "$bin_dir/.shelllf-cli-new-$$"
mv -f "$bin_dir/.shelllf-cli-new-$$" "$bin_dir/shelllf-cli"
install -m 644 skills/shelllf-cli/SKILL.md "$skill_dir/SKILL.md"
for extra_root in "$HOME/.claude/skills" "$HOME/.agents/skills"; do
    if [ -d "$extra_root" ]; then
        mkdir -p "$extra_root/shelllf-cli"
        install -m 644 skills/shelllf-cli/SKILL.md "$extra_root/shelllf-cli/SKILL.md"
    fi
done
install -m 644 README.zh.md LICENSE BUILD-INFO "$doc_dir/"

path_line='export PATH="$HOME/.local/bin:$PATH"'
for profile in "$HOME/.profile" "$HOME/.bashrc"; do
    if ! grep -Fqx "$path_line" "$profile" 2>/dev/null; then
        printf '\n%s\n' "$path_line" >> "$profile"
    fi
done
if [ -f "$HOME/.zshrc" ] && ! grep -Fqx "$path_line" "$HOME/.zshrc" 2>/dev/null; then
    printf '\n%s\n' "$path_line" >> "$HOME/.zshrc"
fi

if [ -n "$old_version" ] && [ "$old_version" != "$new_version" ]; then
    printf '\nUpgraded ShellLF CLI %s -> %s.\n' "$old_version" "$new_version"
else
    printf '\nInstalled ShellLF CLI %s and Codex skill.\n' "$new_version"
fi
printf '%s\n' \
    "CLI:   $bin_dir/shelllf-cli" \
    "Skill: $skill_dir/SKILL.md" \
    'Restart Codex to load the skill. In the current shell run:' \
    '  export PATH="$HOME/.local/bin:$PATH"' \
    'Quick start:' \
    "  $bin_dir/shelllf-cli discover --raw" \
    "  $bin_dir/shelllf-cli pair 192.168.1.20" \
    "  $bin_dir/shelllf-cli status --raw"
exit 0
__SHELLLF_PAYLOAD__
