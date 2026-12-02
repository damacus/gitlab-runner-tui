# Agent Instructions

Track work in GitHub Issues. Use the available GitHub tools to find, read and update issues and pull requests.

## Code Design

- Naming. Read [GLOSSARY.md](GLOSSARY.md) when naming runner or dashboard concepts. Name variants for what changes for the caller. For runner queries, distinguish when results arrive from how much data they contain.
- Consolidation. Before adding a branch for a condition handled elsewhere, compare the triggers and outcomes. Give a shared rule one owner when both paths must change together. For example, translate a closed update channel into a cancellation error at the sender and propagate it through each publishing phase.

## Local Tooling

- Use `mise install` to install the Rust toolchain and local development tools.
- List project tasks with `mise tasks` and run them with `mise run <task>`. Add missing project commands as reusable tasks in `mise.toml`. Use these tasks in place of direct Rust tool invocations.

## Session Completion

1. Run the relevant checks. Use `mise run check` when code changes.
2. Update related GitHub issues and file any follow-up work.
3. Commit the scoped changes and push the working branch. If the branch has diverged from its upstream, inspect the divergence before reconciling it.
4. Verify with `git status` that the worktree is clean and the branch is up to date with its upstream. Report what shipped, which checks passed, and any remaining blocker.
