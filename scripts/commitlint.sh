#!/bin/sh
# Lints a commit message (or, from stdin, a pull request title) against
# .commitlintrc.json: the rules CI applies to every commit on a pull request.
#
# Usage:
#   scripts/commitlint.sh FILE              lint a commit message file
#   printf '%s\n' "$TITLE" | scripts/commitlint.sh
#
# The repo has no package.json, and committing shouldn't need a global
# install, so commitlint runs through npx at pinned versions. They match
# the commitlint major that wagoid/commitlint-github-action@v6 bundles, so a
# message passes here exactly when it passes in CI.
set -eu

COMMITLINT_VERSION=19.8.1

if ! command -v npx >/dev/null 2>&1; then
	echo "commitlint: npx not found. Install Node.js (it ships npx) to lint" >&2
	echo "commit messages locally; see 'Before you commit' in AGENTS.md." >&2
	exit 1
fi

# commitlint finds .commitlintrc.json from the working directory.
cd "$(git rev-parse --show-toplevel)"

# npx installs commitlint in its own cache, where commitlint can't find
# "@commitlint/config-conventional" by name from this repo. Passing the
# installed file's path makes it load the copy npx just fetched; the rules in
# .commitlintrc.json still apply on top.
export COMMITLINT_MSG_FILE="${1:-}"
# The script below runs in npx's shell, so it must not expand here.
# shellcheck disable=SC2016
exec npx --yes \
	-p "@commitlint/cli@$COMMITLINT_VERSION" \
	-p "@commitlint/config-conventional@$COMMITLINT_VERSION" \
	-c 'preset="$(dirname "$(command -v commitlint)")/../@commitlint/config-conventional/lib/index.js"
if [ -n "$COMMITLINT_MSG_FILE" ]; then
	commitlint --extends "$preset" --edit "$COMMITLINT_MSG_FILE"
else
	commitlint --extends "$preset"
fi'
