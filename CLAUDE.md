# AGENTS.md

This file provides guidance for Claude Code and other AI assistants working on this repository.

## Project Overview

**git-gud (gg)** is a stacked-diffs CLI tool for GitHub and GitLab, inspired by Gerrit, Phabricator/Arcanist, and Graphite. It enables developers to break large changes into small, reviewable commits where each commit becomes its own PR/MR with proper dependency chains.

**Status**: Active development (v0.9.x).

## Code Quality Requirements

**All committed code MUST meet these requirements:**

1. **Tests are required** - All new functionality must have corresponding tests. Do not commit code without tests.

2. **Code must be formatted** - Run `cargo fmt --all` before finishing any work. CI will reject unformatted code.

3. **No clippy warnings** - Run `cargo clippy --all-targets --all-features -- -D warnings` and fix all warnings before committing.

### Pre-commit Checklist

```bash
cargo fmt --all                                              # Format code
cargo clippy --all-targets --all-features -- -D warnings     # Check for warnings
cargo test --all-features                                    # Run all tests
```

## Project Structure

This is a Cargo workspace with three crates:

```
Cargo.toml                   # Workspace manifest
dist-workspace.toml           # cargo-dist configuration
crates/
├── gg-core/                  # Core library (all business logic)
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs            # Public API
│       ├── context.rs        # Context trait for interactive/non-interactive modes
│       ├── config.rs         # Config file management (.git/gg/config.json)
│       ├── error.rs          # Error types using thiserror
│       ├── git.rs            # Git operations via git2-rs
│       ├── gh.rs             # GitHub CLI (gh) integration
│       ├── github_stacks.rs  # GitHub-specific stack operations
│       ├── glab.rs           # GitLab CLI (glab) integration
│       ├── immutability.rs   # Immutable state tracking
│       ├── managed_body.rs   # Managed PR/MR body content
│       ├── operations.rs     # Core git operations
│       ├── provider.rs       # Unified provider abstraction
│       ├── stack.rs          # Stack data model and operations
│       ├── stack_nav.rs      # Stack navigation helpers
│       ├── output.rs         # Structured JSON output helpers
│       ├── template.rs       # PR description templates
│       └── commands/         # Individual command implementations
│           ├── mod.rs        # Command module declarations
│           ├── absorb.rs     # Auto-distribute changes to commits
│           ├── checkout.rs   # Create/switch stacks (gg co)
│           ├── clean.rs      # Remove merged stacks
│           ├── completions.rs # Shell completions
│           ├── drop_cmd.rs   # Drop commits from stack
│           ├── inbox.rs      # Review inbox command orchestration
│           ├── inbox/        # Review inbox refresh/render helpers
│           ├── init.rs       # Initialize gg in a repository
│           ├── land.rs       # Merge approved PRs/MRs
│           ├── lint.rs       # Run lint commands per commit
│           ├── log.rs        # Stack log display
│           ├── ls.rs         # List stacks and commits
│           ├── nav.rs        # Navigation (first/last/next/prev/mv)
│           ├── rebase.rs     # Rebase onto base branch
│           ├── reconcile.rs  # Reconcile stack state
│           ├── reorder.rs    # Interactive reorder commits
│           ├── reorder_tui.rs # TUI for reorder
│           ├── restack.rs    # Restack commits
│           ├── run.rs        # Run commands per commit
│           ├── setup.rs      # Config setup wizard
│           ├── split.rs      # Split commits
│           ├── split_protocol.rs # Split protocol/state shared by split UIs
│           ├── split_tui.rs  # TUI for split
│           ├── squash.rs     # Squash changes into current commit
│           ├── sync.rs       # Push branches and create/update PRs/MRs
│           ├── undo.rs       # Undo last operation
│           ├── unstack.rs    # Unstack commits from a stack
│           └── unstack_tui.rs # TUI for unstack
├── gg-cli/                   # CLI binary (entry point)
│   ├── Cargo.toml
│   ├── src/
│   │   └── main.rs           # clap parsing + command dispatch
│   └── tests/
│       ├── integration_tests/    # Integration tests with temp repos, split by command
│       └── skill_contract.rs     # Skill contract tests
└── gg-mcp/                   # MCP server binary (stub, in development)
    ├── Cargo.toml
    └── src/
        └── main.rs

docs/
└── src/                     # mdBook documentation source

skills/
└── gg/                      # Unified agent skill (GitHub + GitLab)
    ├── SKILL.md             # Core instructions + agent rules
    └── references/          # Goal-routed operational workflows
        ├── setup-and-inspection.md
        ├── editing-stacks.md
        ├── syncing-and-reviews.md
        ├── landing-and-cleanup.md
        ├── recovery.md
        └── native-clients.md
```

## Key Concepts

### GG-ID System
- Stable identifier format: `c-` + 7 UUID chars (e.g., `c-abc1234`)
- Stored as trailer in commit messages: `GG-ID: c-abc1234`
- Persists through rebases/reorders
- Used to track commit-to-MR mappings

### Branch Naming Convention
- Stack branch: `<username>/<stack-name>` (e.g., `nacho/my-feature`)
- Per-commit branches: `<username>/<stack-name>/<gg-id>` (e.g., `nacho/my-feature/c-abc1234`)

### Configuration
- Stored in `.git/gg/config.json` (per-repository)
- Contains: base branch, username, lint commands, stack configs, PR/MR mappings

## Testing Patterns

### Integration Tests
Tests use temporary git repositories created with the `tempfile` crate. See `tests/integration_tests/` for examples.

Key test helpers:
- `create_test_repo()` - Creates isolated temp repo with git config
- `run_gg()` - Executes gg commands and captures output
- `run_git()` - Executes git commands

### Unit Tests
Unit tests are co-located in source files (e.g., `config.rs`, `git.rs`). Use `#[cfg(test)]` modules.

### Writing New Tests
```rust
#[test]
fn test_new_feature() {
    let repo = create_test_repo();

    // Setup: create commits, branches, etc.
    run_git(&repo, &["commit", "--allow-empty", "-m", "test commit"]);

    // Execute
    let result = run_gg(&repo, &["your-command"]);

    // Assert
    assert!(result.status.success());
    assert!(result.stdout.contains("expected output"));
}
```

## Dependencies

Key crates:
- `clap` - CLI argument parsing
- `git2` - libgit2 bindings for git operations
- `serde`/`serde_json` - Configuration serialization
- `tokio` - Async runtime for subprocess handling
- `indicatif`/`console`/`dialoguer` - Terminal UI
- `thiserror`/`anyhow` - Error handling

## Common Commands

```bash
cargo build                    # Debug build
cargo build --release          # Release build
cargo test                     # Run all tests
cargo test <test_name>         # Run specific test
cargo run -- <args>            # Run gg with arguments
cargo install --path .         # Install locally
```

## Commit Style

Use [Conventional Commits](https://www.conventionalcommits.org/). Release notes are auto-generated from these prefixes:

- `feat:` — new feature (→ ✨ Features)
- `fix:` — bug fix (→ 🐛 Fixes)
- `refactor:` — code restructuring (→ 🏗️ Internal)
- `docs:` — documentation only (→ 📚 Docs)
- `ci:` — CI/workflow changes
- `test:` — test-only changes
- `chore:` — maintenance tasks

Use scopes when helpful: `feat(mcp):`, `fix(deps):`, `refactor(core):`.
For breaking changes, add `!`: `feat!: remove deprecated API`.
PR titles follow the same convention (squash merges use the PR title as commit message).

## Error Handling

Use the `GgError` enum in `src/error.rs` for domain-specific errors. All errors should have user-friendly messages with actionable guidance.

## Pull Request Workflow

**Before merging any PR, you MUST:**

1. **Wait for CI to be fully green** - All checks must pass (format, clippy, test)
2. **Wait for Claude review feedback** - The `claude-review` check must complete
3. **Address any feedback** - If Claude leaves comments/suggestions, address them before merging
4. **Only then merge** - Use `gh pr merge <number> --squash --delete-branch`

This applies to all PRs, including those created by subagents.

## Change Discipline

- A bug fix needs an ordinary-use reproduction. Crash-window findings are labelled and batched into a design, not fixed one seam at a time.
- A PR that inverts or deletes an existing test expectation is not a patch-release `fix:`; it needs `!` or a minor bump, and the doc change in the same PR.
- A PR that adds a persisted marker or record field must state what clears it and add it to the marker resolver in `crates/gg-core/src/recovery.rs`.
- No merge without a human approval.
- Behaviour differences from the baseline release must be listed in `crates/gg-cli/tests/differential/expected-differences.toml` with a reason.

## Documentation & Agent Skills

**All user-facing changes MUST update the relevant documentation.** Update the
agent skill only when the change affects agent decisions, safety boundaries, or
multi-command workflows.

### Documentation (`docs/`)

- New features, commands, or flags → update the relevant mdBook page in `docs/src/`
- Changed behavior or defaults → update both the command reference and any guides that mention it
- Removed features → remove from docs and add migration note if needed

Documentation lives in `docs/` (mdBook). Build locally with `mdbook build docs` or `mdbook serve docs`.

The docs should read as a guide, not a parameter dump. Explain *what you can do* and *why*, with real-world examples. The command reference pages can be more exhaustive, but even those should have practical examples.

### Agent skill (`skills/gg/`)

There is a single unified agent skill at `skills/gg/` that covers both GitHub and GitLab workflows. It is also published as a Claude Code plugin (manifest at `.claude-plugin/plugin.json`).

The unified `gg` skill is an operational router, not a duplicate command
manual. Update it only when agent decisions, safety boundaries, or
multi-command workflows change.

- New/renamed flags: update Clap help and mdBook; no skill change by default.
- Agent-wide authority or routing changes: update `skills/gg/SKILL.md`.
- Phase-specific workflow changes: update only the owning file in
  `skills/gg/references/`.
- JSON fields: update the skill only when an agent decision depends on them.
- Native-client protocols: update `skills/gg/references/native-clients.md`.
- Human tutorials and exhaustive command examples: update mdBook, not the
  skill.

Keep references one hop from `SKILL.md` and avoid duplicating complete flag
catalogs or JSON schemas.

The skill is provider-agnostic by default. GitLab-specific behavior (merge
trains, `--auto-merge`, and `glab` commands) belongs in the owning syncing,
landing, or native-client reference.

### README.md

Keep the README in sync with major feature changes, especially the feature list and usage examples.

## Code Style

- Follow standard Rust conventions
- Use `thiserror` for error definitions
- Prefer `git2` library over subprocess git calls when possible
- Use `glab` CLI for GitLab API operations (authentication handled externally)
- Keep functions focused and small
- Add doc comments for public APIs
