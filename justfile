# Tasks for working on gnerkulfloot. Run `just` to list them.

# List the recipes.
default:
    @just --list

# What CI runs (.github/workflows/ci.yml), in the same order. Like CI, it
# migrates the database DATABASE_URL points at. Clippy runs offline, so it
# checks against the committed .sqlx/ the way the Docker build does.
#
# Run what CI runs (needs DATABASE_URL)
check:
    cargo fmt --check
    SQLX_OFFLINE=true cargo clippy --all-targets -- -D warnings
    sqlx migrate run
    cargo sqlx prepare --check -- --all-targets
    cargo test
    cargo deny check

# main's history is linear, so `git pull` and `git merge` are set to refuse
# to create merge commits rather than make one the pre-push hook rejects.
#
# Turn on the git hooks and fast-forward-only pull and merge
setup:
    git config core.hooksPath .githooks
    git config pull.ff only
    git config merge.ff only

# The snapshots of the public surface (api/openapi.json, api/config.json)
# that CI's api-compat job compares with the base branch. See AGENTS.md,
# "The public surface and the semver gate". Offline: no database needed.
#
# Regenerate the API and config snapshots from the code
api-update:
    SQLX_OFFLINE=true UPDATE_API=1 cargo test --test api

# Check the API and config snapshots match the code
api-check:
    SQLX_OFFLINE=true cargo test --test api
