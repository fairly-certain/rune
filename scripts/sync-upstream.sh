#!/usr/bin/env bash
set -euo pipefail

# Sync the Fairly Certain Rune fork with upstream anomalyco/rune (dev branch).
# Usage: ./scripts/sync-upstream.sh [--push]

PUSH=0
case "${1:-}" in
    "") ;;
    --push) PUSH=1 ;;
    *)
        echo "usage: $0 [--push]" >&2
        exit 2
        ;;
esac

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

if ! git diff --quiet || ! git diff --cached --quiet; then
    echo "error: working tree has uncommitted changes; commit or stash first" >&2
    exit 1
fi

if ! git show-ref --verify --quiet refs/heads/fairly-certain; then
    echo "error: local branch fairly-certain does not exist" >&2
    exit 1
fi

if ! git remote get-url upstream >/dev/null 2>&1; then
    echo "adding upstream remote https://github.com/anomalyco/rune.git"
    git remote add upstream https://github.com/anomalyco/rune.git
fi

echo "Fetching upstream/dev..."
git fetch upstream dev

OLD_REMOTE_SHA=""
if [[ "$PUSH" == "1" ]]; then
    echo "Fetching origin/fairly-certain to verify lease ancestry..."
    git fetch origin fairly-certain 2>/dev/null || true
    if git show-ref --verify --quiet refs/remotes/origin/fairly-certain; then
        OLD_REMOTE_SHA="$(git rev-parse refs/remotes/origin/fairly-certain)"
        if ! git merge-base --is-ancestor "$OLD_REMOTE_SHA" refs/heads/fairly-certain; then
            echo "error: local fairly-certain does not incorporate origin/fairly-certain ($OLD_REMOTE_SHA); pull/rebase origin first" >&2
            exit 1
        fi
    fi
fi

if git show-ref --verify --quiet refs/heads/dev; then
    if ! git merge-base --is-ancestor refs/heads/dev refs/remotes/upstream/dev; then
        echo "error: local dev has diverged from upstream/dev; aborting before changing any branch" >&2
        exit 1
    fi
fi

CURRENT_BRANCH="$(git rev-parse --abbrev-ref HEAD)"
if [[ "$CURRENT_BRANCH" != "fairly-certain" ]]; then
    git checkout fairly-certain
fi

echo "Rebasing fairly-certain onto upstream/dev..."
git rebase refs/remotes/upstream/dev

echo "Fast-forwarding local dev to upstream/dev..."
if git show-ref --verify --quiet refs/heads/dev; then
    git fetch . refs/remotes/upstream/dev:refs/heads/dev
else
    git branch dev refs/remotes/upstream/dev
fi

NEW_SHA="$(git rev-parse HEAD)"
UPSTREAM_SHA="$(git rev-parse refs/remotes/upstream/dev)"
echo ""
echo "Synced fairly-certain onto upstream/dev ($UPSTREAM_SHA)"
echo "New fairly-certain HEAD: $NEW_SHA"

if [[ "$PUSH" == "1" ]]; then
    echo "Pushing dev and fairly-certain atomically to origin..."
    if [[ -n "$OLD_REMOTE_SHA" ]]; then
        git push --atomic --force-with-lease="refs/heads/fairly-certain:${OLD_REMOTE_SHA}" origin dev fairly-certain
    else
        git push --atomic origin dev fairly-certain
    fi
fi
