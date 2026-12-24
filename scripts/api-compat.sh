#!/bin/sh
# The semver gate for the public surface (AGENTS.md, "The public surface and
# the semver gate"). Compares this checkout with BASE, a commit on the base
# branch:
#
#   - api/openapi.json: breaking changes, per `oasdiff breaking`;
#   - api/config.json: removed, renamed or retyped keys, changed defaults and
#     new required keys, per scripts/config-compat.py;
#   - migrations/: a migration the base branch has must never change.
#
# A breaking API or config change passes only when the pull request title
# marks it with `!` before the colon (`feat(api)!: …`), because release-plz
# picks the next version from that title. An edited migration always fails.
#
# Usage: PR_TITLE="feat!: …" scripts/api-compat.sh BASE
# Needs oasdiff and python3 on PATH. Run from the repository root.
set -eu

if [ $# -ne 1 ]; then
	echo "usage: PR_TITLE=… $0 BASE" >&2
	exit 2
fi
base=$1
title=${PR_TITLE:-}
status=0
breaking=0
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Renames count as a delete plus an add, so moving a migration is caught too.
edited=$(git diff --name-status --no-renames "$base"...HEAD -- migrations/ | awk '$1 != "A"')
if [ -n "$edited" ]; then
	echo "::error::Released migrations were changed. Add a new migration instead:"
	printf '%s\n' "$edited"
	status=1
fi

# A snapshot the base branch doesn't have yet has nothing to break.
base_snapshot() {
	if git cat-file -e "$base:$1" 2>/dev/null; then
		git show "$base:$1" >"$tmp/$(basename "$1")"
	else
		echo "$1 isn't on the base branch yet; nothing to compare it with."
		return 1
	fi
}

if base_snapshot api/openapi.json; then
	echo "Comparing api/openapi.json with the base branch:"
	if ! oasdiff breaking --fail-on ERR "$tmp/openapi.json" api/openapi.json; then
		breaking=1
	fi
fi

if base_snapshot api/config.json; then
	echo "Comparing api/config.json with the base branch:"
	if ! python3 scripts/config-compat.py "$tmp/config.json" api/config.json; then
		breaking=1
	fi
fi

if [ "$breaking" -eq 1 ]; then
	if printf '%s\n' "$title" | grep -Eq '^[a-z]+(\([^)]*\))?!: '; then
		echo "Breaking changes above, marked with '!' in the title: release-plz will bump accordingly."
	else
		echo "::error::The API or config changes above break existing clients or deployments." \
			"Mark the pull request title with '!' (e.g. 'feat(api)!: …') and add a" \
			"'BREAKING CHANGE:' footer saying what to do, or make the change compatible."
		status=1
	fi
fi

exit $status
