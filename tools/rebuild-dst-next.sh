#!/usr/bin/env bash
# Assemble (or rebuild) the disposable DST integration branch (`dst/next`) by merging:
#   <base-ref> (default: upstream/develop)
#     + <dst-branch> (pure DST infra/scenarios)
#     + every open fix/* or draft branch listed in tools/dst-pending-prs.list
#
# Safe for both manual developer use and automated CI/cron runs (`--worktree <dir>`).
# Tip: enable `git config rerere.enabled true` so conflict resolutions are reused automatically.
set -euo pipefail

BASE_REF="${DST_NEXT_BASE:-upstream/develop}"
DST_BRANCH="${DST_NEXT_DST_BRANCH:-dst/upstream-deterministic-simulation}"
NEXT_BRANCH="${DST_NEXT_BRANCH:-dst/next}"
PR_LIST="${DST_NEXT_PR_LIST:-tools/dst-pending-prs.list}"
WORKTREE_DIR=""
DO_FETCH=1
DRY_RUN=0
ABORT_ON_CONFLICT=0

usage() {
    cat <<'EOF'
Usage: tools/rebuild-dst-next.sh [options]

Options:
  --base <ref>          Base upstream ref (default: upstream/develop)
  --dst <branch>        Pure DST branch to merge first (default: dst/upstream-deterministic-simulation)
  --next <branch>       Output integration branch name (default: dst/next)
  --list <file>         Newline-delimited pending PR/draft branch list (default: tools/dst-pending-prs.list)
  --worktree <dir>      Build inside a dedicated git worktree (never touches current checkout)
  --no-fetch            Skip `git fetch`
  --abort-on-conflict   Run `git merge --abort` on conflict before exiting (useful for cron/CI)
  --dry-run             Print the merge plan without modifying git state
  -h, --help            Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --base) BASE_REF="$2"; shift 2 ;;
        --dst) DST_BRANCH="$2"; shift 2 ;;
        --next) NEXT_BRANCH="$2"; shift 2 ;;
        --list) PR_LIST="$2"; shift 2 ;;
        --worktree) WORKTREE_DIR="$2"; shift 2 ;;
        --no-fetch) DO_FETCH=0; shift ;;
        --abort-on-conflict) ABORT_ON_CONFLICT=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

if [[ "$PR_LIST" != /* ]]; then
    PR_LIST="$REPO_ROOT/$PR_LIST"
fi

if [[ ! -f "$PR_LIST" ]]; then
    echo "Pending PR list not found: $PR_LIST" >&2
    exit 2
fi

mapfile -t PENDING_BRANCHES < <(
    sed -e 's/#.*$//' -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' "$PR_LIST" | awk 'NF > 0'
)

if [[ $DO_FETCH -eq 1 && $DRY_RUN -eq 0 ]]; then
    echo "[rebuild-dst-next] fetching remotes..."
    git fetch --prune upstream >/dev/null 2>&1 || true
    git fetch --prune origin >/dev/null 2>&1 || true
fi

if ! git rev-parse --verify --quiet "$BASE_REF" >/dev/null; then
    if git rev-parse --verify --quiet "origin/develop" >/dev/null; then
        echo "[rebuild-dst-next] $BASE_REF not found; falling back to origin/develop"
        BASE_REF="origin/develop"
    else
        echo "[rebuild-dst-next] base ref not found: $BASE_REF" >&2
        exit 1
    fi
fi

echo "[rebuild-dst-next] plan:"
echo "  base:   $BASE_REF ($(git rev-parse --short "$BASE_REF"))"
echo "  dst:    $DST_BRANCH ($(git rev-parse --short "$DST_BRANCH"))"
echo "  target: $NEXT_BRANCH"
if [[ -n "$WORKTREE_DIR" ]]; then
    echo "  worktree: $WORKTREE_DIR"
fi
echo "  pending PRs (${#PENDING_BRANCHES[@]}):"
for b in "${PENDING_BRANCHES[@]}"; do
    if [[ "$b" == pr:* ]]; then
        pr_num="${b#pr:}"
        ref="upstream/pr-${pr_num}"
        if [[ $DO_FETCH -eq 1 && $DRY_RUN -eq 0 ]]; then
            git fetch --quiet upstream "pull/${pr_num}/head:refs/remotes/${ref}"
        fi
        if git rev-parse --verify --quiet "$ref" >/dev/null; then
            echo "    - $b -> $ref ($(git rev-parse --short "$ref"))"
        else
            echo "    - $b (MISSING ref $ref!)" >&2
            exit 1
        fi
    elif git rev-parse --verify --quiet "$b" >/dev/null; then
        echo "    - $b ($(git rev-parse --short "$b"))"
    else
        echo "    - $b (MISSING!)" >&2
        exit 1
    fi
done

if [[ $DRY_RUN -eq 1 ]]; then
    echo "[rebuild-dst-next] dry-run complete."
    exit 0
fi

if [[ "$(git config --bool rerere.enabled || echo false)" != "true" ]]; then
    echo "[rebuild-dst-next] tip: run 'git config rerere.enabled true' to auto-reuse conflict resolutions."
fi

TARGET_DIR="$REPO_ROOT"
if [[ -n "$WORKTREE_DIR" ]]; then
    if [[ -d "$WORKTREE_DIR/.git" || -f "$WORKTREE_DIR/.git" ]]; then
        TARGET_DIR="$WORKTREE_DIR"
        git -C "$TARGET_DIR" merge --abort >/dev/null 2>&1 || true
        git -C "$TARGET_DIR" checkout -B "$NEXT_BRANCH" "$BASE_REF"
    else
        git worktree add -B "$NEXT_BRANCH" "$WORKTREE_DIR" "$BASE_REF"
        TARGET_DIR="$WORKTREE_DIR"
    fi
else
    if [[ -n "$(git status --porcelain)" ]]; then
        echo "[rebuild-dst-next] working tree is dirty; commit/stash changes or use --worktree <dir>." >&2
        exit 1
    fi
    git checkout -B "$NEXT_BRANCH" "$BASE_REF"
fi

merge_one() {
    local branch="$1"
    echo "[rebuild-dst-next] merging $branch ..."
    if ! git -C "$TARGET_DIR" merge --no-ff --no-edit "$branch"; then
        echo "[rebuild-dst-next] CONFLICT while merging: $branch" >&2
        if [[ $ABORT_ON_CONFLICT -eq 1 ]]; then
            git -C "$TARGET_DIR" merge --abort >/dev/null 2>&1 || true
            echo "[rebuild-dst-next] aborted merge cleanly (--abort-on-conflict)." >&2
        else
            echo "[rebuild-dst-next] resolve conflicts in $TARGET_DIR, run 'git commit', then re-run (rerere will remember)." >&2
        fi
        exit 1
    fi
}

merge_one "$DST_BRANCH"
for branch in "${PENDING_BRANCHES[@]}"; do
    if [[ "$branch" == pr:* ]]; then
        merge_one "upstream/pr-${branch#pr:}"
    else
        merge_one "$branch"
    fi
done

echo "[rebuild-dst-next] SUCCESS: $NEXT_BRANCH is ready at $(git -C "$TARGET_DIR" rev-parse --short HEAD)"
