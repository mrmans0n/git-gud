# git-gud (gg)

Stacked diffs for GitHub and GitLab, from your terminal. Inspired by Gerrit, Phabricator/Arcanist, and Graphite.

[Documentation](https://mrmans0n.github.io/git-gud/) · [Install](#installation) · [Quick start](#quick-start) · [Commands](#commands)

> Prefer a GUI? [Alas](#alas-the-gui-for-git-gud) is the macOS app for git-gud.

<video src="https://github.com/user-attachments/assets/c6039fb6-2f6d-4f39-ab54-a3d0520895b6" width="100%" controls autoplay loop muted playsinline></video>

## Why stacked diffs?

Some changes are too big for one PR. You can send the 1000-line monster and hope somebody reviews it, or split it into dependent branches and rebase every one of them by hand each time the first one changes.

Stacked diffs fix that. You keep committing as usual, and each commit becomes its own Pull Request (GitHub) or Merge Request (GitLab) that targets the one before it. `gg` opens and updates the PRs/MRs, and rebases the rest of the stack when you amend an earlier commit.

- **Faster reviews.** A reviewer sees one small change at a time, not everything stacked below it.
- **No waiting around.** Keep building on top while the earlier commits are in review.
- **Clean history.** Each commit is one logical change.

`gg` drives the official `gh` and `glab` CLIs, so it works with the login you already have on either provider.

New to the workflow? Read [The Pragmatic Engineer's overview](https://newsletter.pragmaticengineer.com/p/stacked-diffs) or [Graphite's guide](https://graphite.com/guides/stacked-diffs). [Introducing git-gud](https://nlopez.io/introducing-git-gud-a-stacked-diffs-cli-for-github-and-gitlab/) has the story behind this tool.

## Installation

### Homebrew (macOS/Linux)

```bash
brew install mrmans0n/tap/gg-stack
```

### From crates.io

```bash
cargo install gg-stack
```

## Prerequisites

- Git 2.x+
- For **GitHub** repositories: [gh](https://cli.github.com/) - GitHub CLI
- For **GitLab** repositories: [glab](https://gitlab.com/gitlab-org/cli) - GitLab CLI

git-gud automatically detects your remote provider from the URL (`github.com` or `gitlab.com`) and uses the appropriate CLI tool.

> **Self-hosted instances**: For GitHub Enterprise or self-hosted GitLab (e.g., `gitlab.mycompany.com`), run `gg setup` to manually select your provider.

Authenticate with your provider before using git-gud:

```bash
# For GitHub
gh auth login

# For GitLab
glab auth login
```

## Quick start

A stack is a branch where every commit is its own PR/MR. Create one, commit to it with plain git, and let `gg` handle the rest.

```bash
# Create a new stack
gg co my-feature

# Make changes and commit (normal git workflow)
git add . && git commit -m "Add data model"
git add . && git commit -m "Add API endpoint"
git add . && git commit -m "Add UI component"

# View your stack
gg ls

# Sync with remote (creates PRs/MRs)
gg sync --draft

# Navigate within the stack
gg first          # Go to first commit
gg next           # Go to next commit
gg prev           # Go to previous commit
gg last           # Return to stack head

# After review feedback, modify a commit
gg mv 1           # Move to commit 1
# make changes...
gg sc             # Squash changes into current commit (or: gg amend)

# Land approved PRs/MRs
gg land --all

# Clean up merged stacks
gg clean
```

<details>
<summary>See a full session with output</summary>

```bash
# 1. Start a new feature
$ gg co user-auth
OK Created stack "user-auth" based on main

# 2. Develop incrementally
$ git add . && git commit -m "Add user model"
$ git add . && git commit -m "Add auth endpoints"
$ git add . && git commit -m "Add login UI"

# 3. Check your stack
$ gg ls
user-auth (3 commits, 0 synced) ↓2
  [1] abc1234 Add user model      (id: c-f9a1e2b) (not pushed)
  [2] def5678 Add auth endpoints  (id: c-7c1b9d0) (not pushed)
  [3] ghi9012 Add login UI        (id: c-98ab321) (not pushed) <- HEAD

# 4. Push to remote
$ gg sync --draft
OK Pushed nacho/user-auth--c-f9a1e2b -> MR !101 (draft)
   https://gitlab.com/user/repo/-/merge_requests/101
OK Pushed nacho/user-auth--c-7c1b9d0 -> MR !102 (draft)
   https://gitlab.com/user/repo/-/merge_requests/102
OK Pushed nacho/user-auth--c-98ab321 -> MR !103 (draft)
   https://gitlab.com/user/repo/-/merge_requests/103

# 5. Address review feedback on commit 1
$ gg mv 1
OK Moved to: [1] abc1234 Add user model

$ # make changes...
$ gg sc  # or: gg amend
OK Squashed into abc1234
OK Rebased 2 commits on top

# 6. Re-sync
$ gg sync
⚠ Your stack is 2 commits behind origin/main. PRs may show unrelated changes. Run 'gg rebase' first to update.
? Rebase before syncing? [Y/n]
OK Rebased stack onto main
OK Force-pushed nacho/user-auth--c-f9a1e2b
OK Force-pushed nacho/user-auth--c-7c1b9d0
OK Force-pushed nacho/user-auth--c-98ab321

# 7. Land when approved
$ gg land --all
OK Merged MR !101 into main
OK Merged MR !102 into main
OK Merged MR !103 into main

# 8. Clean up
$ gg clean
OK Deleted stack "user-auth" (all merged)
```

</details>

[Your first stack](https://mrmans0n.github.io/git-gud/guides/your-first-stack.html) walks through this step by step. The [full documentation](https://mrmans0n.github.io/git-gud/) has the guides, command reference, and configuration.

## Alas, the GUI for git-gud

Rather click than type? [Alas](https://alas.build) is the GUI for git-gud. It's a native macOS app from the same author for running coding agents across worktrees, and it uses `gg` for stacks. Publish a whole stack, or hold back the top, and Alas follows every PR/MR through CI and review, then lands the stack one entry at a time.

![Alas landing a four-PR stack, one entry at a time](https://raw.githubusercontent.com/mrmans0n/alas/HEAD/art/alas-ship.png)

```bash
brew install --cask mrmans0n/tap/alas
```

Alas needs macOS 15 Sequoia or later. The source is at [mrmans0n/alas](https://github.com/mrmans0n/alas).

## Commands

### Stack management

| Command | Description |
|---------|-------------|
| `gg co <name>` | Create a new stack, switch to existing, or checkout from remote |
| `gg ls` | List current stack commits with PR/MR status (shows `↓N` when base is behind `origin/<base>`) |
| `gg ls --all` | List all stacks in the repository |
| `gg ls --remote` | List remote stacks not checked out locally |
| `gg log` | Smartlog tree view of the current stack, with PR/MR status, CI badges, and `<- HEAD` marker |
| `gg log --json` | Machine-readable stack snapshot (same shape as `gg ls --json`, always refreshes PR/MR state) |
| `gg log --refresh` | Refresh PR/MR state from the provider before rendering the tree |
| `gg inbox` | Cross-stack triage view with progressive refresh and streaming output that groups PRs/MRs by action needed (ready, blocked, review, behind base, draft) |
| `gg clean` | Remove merged stacks and their remote branches |

### Syncing

| Command | Description |
|---------|-------------|
| `gg sync` | Push all commits and create/update PRs/MRs |
| `gg sync --draft` | Create new PRs/MRs as drafts |
| `gg sync --force` | Force push even if remote diverged |
| `gg sync --update-descriptions` | Update PR/MR titles and descriptions. Only the managed block is replaced; user edits outside the markers are preserved. Legacy PRs without markers skip the body update with a warning. |
| `gg sync --until <target>` | Sync only up to a specific commit (by position, GG-ID, or SHA) |
| `gg sync --no-rebase-check` | Skip checking whether the stack base is behind `origin/<base>` |

**Draft propagation:** If a commit title starts with `WIP:` or `Draft:` (case-insensitive), that PR/MR and all subsequent ones in the stack are created/kept as drafts automatically (even without `--draft`).

**Base-behind detection in sync:** Before pushing, `gg sync` checks whether your stack base is behind `origin/<base>`. If behind and above threshold, gg warns that PRs/MRs may include unrelated changes and offers to run `gg rebase` first. This check can be disabled per command with `--no-rebase-check`, disabled globally with `sync_behind_threshold: 0` (`sync.behind_threshold`), or automated with `sync_auto_rebase: true` (`sync.auto_rebase`).

### Navigation

| Command | Description |
|---------|-------------|
| `gg first` | Move to the first commit in the stack |
| `gg last` | Move to the last commit (stack head) |
| `gg prev` | Move to the previous commit |
| `gg next` | Move to the next commit |
| `gg mv <target>` | Move to a specific commit (by position, GG-ID, or SHA) |

### Editing

| Command | Description |
|---------|-------------|
| `gg sc` / `gg amend` | Squash staged changes into current commit |
| `gg sc --all` | Squash all changes (staged + unstaged) |
| `gg reorder` | Reorder commits interactively (TUI with `J`/`K` to move) |
| `gg split` | Split a commit into two (TUI hunk selection by default) |
| `gg unstack` | Split a stack into two independent stacks |
| `gg absorb` | Auto-distribute changes to appropriate commits |

### Landing

| Command | Description |
|---------|-------------|
| `gg land` | Merge the first approved PR/MR (squash by default) |
| `gg land --all` | Merge all approved PRs/MRs in sequence |
| `gg land --wait` | Wait for CI to pass and approvals before merging |
| `gg land --all --wait` | Wait and merge all PRs/MRs in sequence |
| `gg land --no-squash` | Merge using merge commit instead of squash |
| `gg land --no-rebase` | Skip rebasing remaining branches after each merge (avoids CI re-runs) |
| `gg land --rebase-if-needed` | Rebase remaining branches after a merge only if the merged commit was rewritten or the next PR/MR can't merge as-is |
| `gg land --auto-merge` | *(GitLab only)* Queue MR auto-merge ("merge when pipeline succeeds") instead of merging immediately |
| `gg land --until <target>` | Land only up to a specific commit (by position, GG-ID, or SHA) |
| `gg land --clean` | Automatically clean up stack after landing all PRs/MRs |
| `gg land --admin` | *(GitHub only)* Bypass branch protection approval requirements via admin merge |
| `gg land --no-clean` | Disable automatic cleanup (overrides config default) |
| `gg rebase` | Rebase stack onto updated base branch |

**Notes:**
- The `--wait` flag polls for CI status and approvals with a configurable timeout (default: 30 minutes). Configure with `land_wait_timeout_minutes` in `.git/gg/config.json`.
- On GitLab merge trains, approved MRs are queued with auto-merge as soon as they are approved, so GitLab adds them to the train when their pipeline passes instead of `gg` waiting for CI first. `--wait` treats a just-queued MR missing from the train listing as a transient state and keeps polling until the timeout or a terminal GitLab state.
- The `--auto-merge` flag is GitLab-only and requests "merge when pipeline succeeds" instead of an immediate merge. You can enable this behavior by default with `defaults.gitlab.auto_merge_on_land` in `.git/gg/config.json`.
- The `--clean` and `--no-clean` flags control automatic stack cleanup after landing all PRs/MRs. If neither is specified, the behavior is controlled by the `land_auto_clean` config option (default: `false`). Use `--clean` to enable cleanup for a single command, or `--no-clean` to override a `true` config default.
- The `--admin` flag is GitHub-only and uses `gh pr merge --admin` to bypass branch protection rules. Use `--wait --admin` to still wait for CI while skipping approval requirements. On GitLab, the flag is a no-op (a warning is printed). Enable by default with `land_admin` in `.git/gg/config.json`.

### Utilities

| Command | Description |
|---------|-------------|
| `gg setup` | Generate or update `.git/gg/config.json` interactively |
| `gg lint` | Run lint commands on each commit |
| `gg run [OPTIONS] -- <CMD>...` | Run an arbitrary command on each commit (read-only, `--amend`, `--discard`, `--jobs N`) |
| `gg reconcile` | Settle leftover recovery markers and reconcile stacks that were pushed without using `gg sync` |
| `gg reconcile --dry-run` | Show what reconcile would do, including what each leftover marker resolves to, without making changes |
| `gg reconcile --discard-pending` | Also abandon markers the forge cannot settle, printing what each one gives up |
| `gg restack` | Repair stack ancestry after manual history changes (amend, cherry-pick, rebase) |
| `gg restack --dry-run` | Show what restack would do without making changes |
| `gg continue` | Continue after resolving conflicts |
| `gg abort` | Abort current operation |
| `gg undo [OP_ID]` | Reverse the local ref/HEAD effects of the most recent mutating `gg` command (refuses on remote-touching ops) |
| `gg undo --list` | Show recent operations from the per-repo operation log |
| `gg init <shell>` | Generate shell integration for auto-cd |
| `gg completions <shell>` | Generate shell completions |

## Worktree support

`gg co` and `gg unstack --wt` support managed Git worktrees so you can develop a stack in its own checkout while keeping your original repository working tree untouched.

### Create a stack worktree

```bash
gg co my-feature --wt
# or
gg co my-feature --worktree
```

This creates (or reuses) a managed worktree for the stack and checks it out there.
To also move your shell into that worktree automatically, enable [shell integration](#shell-integration).

### Unstack into a worktree

```bash
gg unstack --target 3 --name upper-feature --wt
```

This keeps your current directory on the lower stack and creates or reuses a managed worktree for the new upper stack.

### Default worktree location

By default, git-gud creates worktrees next to your repository using:

`../<repo-name>.<stack-name>`

For example, if your repo is at `/code/my-repo`, stack `user-auth` is created at:

`/code/my-repo.user-auth`

You can customize the base directory with `defaults.worktree_base_path` in `.git/gg/config.json`.

```json
{
  "defaults": {
    "worktree_base_path": "/tmp/gg-worktrees"
  }
}
```

### Stack visibility and cleanup

- `gg ls` / `gg ls --all` shows `[wt]` for stacks that have an associated worktree.
- `gg clean` detects associated stack worktrees and removes them as part of cleanup (with confirmation unless `--all` is used).

### Typical worktree workflow

```bash
# 1) Create stack in a worktree
gg co user-auth --wt

# 2) Work inside the new worktree
cd ../my-repo.user-auth
git add . && git commit -m "Add user model"
git add . && git commit -m "Add auth endpoints"

# 3) Sync stacked branches / PRs/MRs
gg sync

# 4) Inspect stacks (worktree stacks are marked with [wt])
gg ls --all

# 5) After landing, clean stack + managed worktree
gg clean
```

## Working with remote stacks

You can continue working on stacks from another machine:

```bash
# List stacks that exist on remote but not locally
$ gg ls --remote
Remote stacks:
  ○ user-auth (3 commits) [#101, #102, #103]
  ○ api-refactor (2 commits)

# Check out a remote stack
$ gg co user-auth
→ Fetching remote stack user-auth...
OK Checked out remote stack user-auth

# Continue working normally
$ gg ls
$ gg sync
```

## Reconciling out-of-sync stacks

If you (or someone else) pushed commits without using `gg sync`, your stack may be out of sync:
- Commits missing GG-IDs
- PRs/MRs exist but aren't tracked in config

Use `gg reconcile` to fix this:

```bash
# Check what would be reconciled (safe, no changes made)
$ gg reconcile --dry-run
→ Analyzing stack my-feature (3 commits)...

→ 2 commits need GG-IDs:
  • abc1234 Add data model
  • def5678 Add API endpoint

→ 1 existing PRs found to map:
  • nacho/my-feature--c-9a8b7c6 → PR #42

→ Dry run complete. No changes made.

# Actually reconcile (will prompt before making changes)
$ gg reconcile
→ Analyzing stack my-feature (3 commits)...
→ 2 commits need GG-IDs
Add GG-IDs to commits? (requires rebase) [y/n]: y
OK Added GG-IDs to commits
OK Mapped c-9a8b7c6 → PR #42
OK Reconciliation complete!
```

**What reconcile does:**
1. **Normalizes GG metadata** (`GG-ID` + `GG-Parent`) on commits (via rebase)
2. **Finds existing PRs/MRs** for your entry branches and maps them in config

**When to use:**
- After pushing with `git push` instead of `gg sync`
- When inheriting a stack from another machine that got out of sync
- When PRs were created manually outside of git-gud

## Configuration

Configuration is stored in `.git/gg/config.json`. Run `gg setup` to generate it interactively:

```bash
gg setup        # Quick mode: essential settings (provider, base, username)
gg setup --all  # Full mode: all settings organized by category
```

Global defaults can be stored in `~/.config/gg/config.json` and apply to all repos.

Example config:

```json
{
  "defaults": {
    "provider": "gitlab",
    "base": "main",
    "branch_username": "your-username",
    "lint": [
      "cargo fmt --check",
      "cargo clippy -- -D warnings"
    ],
    "unstaged_action": "ask",
    "sync_draft": false,
    "sync_update_descriptions": true
  },
  "stacks": {
    "my-feature": {
      "base": "main",
      "mrs": {
        "c-abc1234": 123,
        "c-def5678": 124
      }
    }
  }
}
```

### Configuration options

All configuration options are in the `defaults` section (with provider-specific options nested under `defaults.gitlab`, etc):

| Option | Type | Description | Default |
|--------|------|-------------|---------|
| `provider` | `string` | Git hosting provider (`"github"` or `"gitlab"`). Required for self-hosted instances. | Auto-detect from URL |
| `base` | `string` | Default base branch for new stacks | Auto-detect (main/master/trunk) |
| `branch_username` | `string` | Username prefix for branch naming | Auto-detect via `gh whoami`/`glab whoami` |
| `lint` | `array` | Lint commands to run on each commit with `gg lint` | `[]` |
| `auto_add_gg_ids` | `boolean` | **Deprecated**. Kept for config compatibility; gg always auto-adds/normalizes GG metadata regardless of this value. | `true` |
| `unstaged_action` | `string` | Default behavior for `gg sc`/`gg amend` when unstaged changes exist: `"ask"` (prompt), `"add"` (stage all changes), `"stash"` (auto-stash), `"continue"` (ignore unstaged), `"abort"` (fail) | `"ask"` |
| `land_wait_timeout_minutes` | `number` | Timeout in minutes for `gg land --wait` | `30` |
| `land_admin` | `boolean` | *(GitHub only)* Use admin privileges to bypass approval requirements on `gg land` | `false` |
| `land_auto_clean` | `boolean` | Automatically clean up stack after landing all PRs/MRs | `false` |
| `sync_auto_lint` | `boolean` | Automatically run `gg lint` before `gg sync` | `false` |
| `sync_auto_rebase` (`sync.auto_rebase`) | `boolean` | Automatically run `gg rebase` before `gg sync` when base is behind threshold | `false` |
| `sync_behind_threshold` (`sync.behind_threshold`) | `number` | Warn/rebase in `gg sync` when base is at least this many commits behind `origin/<base>` (`0` disables check) | `1` |
| `stack_nav_comments` | `boolean` | Opt-in stack navigation comments. Each PR/MR in a stack gets a managed comment listing sibling PRs with a 👉 marker on the current one (GitHub `#N` or GitLab `!N`). | `false` |
| `worktree_base_path` | `string` | Base directory used by `gg co --wt` / `--worktree` and `gg unstack --wt` / `--worktree` for managed stack worktrees | Parent directory of current repository |
| `gitlab.auto_merge_on_land` | `boolean` | *(GitLab only)* Use "merge when pipeline succeeds" for `gg land` by default | `false` |

Example configuration:

```json
{
  "defaults": {
    "base": "main",
    "branch_username": "nacho",
    "lint": [
      "cargo fmt --check",
      "cargo clippy -- -D warnings"
    ],
    "auto_add_gg_ids": true,
    "unstaged_action": "ask",
    "land_wait_timeout_minutes": 60,
    "land_auto_clean": true,
    "sync_auto_lint": true,
    "sync_auto_rebase": false,
    "sync_behind_threshold": 1,
    "worktree_base_path": "/tmp/gg-worktrees",
    "gitlab": {
      "auto_merge_on_land": true
    }
  }
}
```

### PR/MR body ownership

PR/MR descriptions created by `gg sync` are wrapped in managed markers (`<!-- gg:managed:start/end -->`). On subsequent syncs with `--update-descriptions`, only the managed block is regenerated. Any text you add outside the markers (review checklists, notes) is preserved. PRs created before this feature have no markers and their body is left untouched on re-sync.

## GitHub Stacked PRs (public preview)

On supported GitHub repositories, a full `gg sync` can also reconcile the
native GitHub Stacked PRs map and UI. This is a GitHub public preview; git-gud
continues to own its local stack metadata and ordinary GitHub sync works
without the optional extension.

Install GitHub's official extension when you want this integration:

```sh
gh extension install github/gh-stack
```

Configure `defaults.github.stacks_integration` in `.git/gg/config.json` or
your global config:

| Value | Behavior |
|---|---|
| `off` | Never inspect or update GitHub Stacked PRs. |
| `auto` | Best-effort integration when the extension and repository support are available. |
| `force` | Uses the same safe integration as `auto`, but makes missing capabilities visible as warnings. |

The default is `auto`. `force` does not bypass extension-version, repository,
or create/append-only safety checks.

## How it works

### Branch naming

- **Stack branch**: `<username>/<stack-name>` (e.g., `nacho/my-feature`)
- **Per-commit branches**: `<username>/<stack-name>--<entry-id>` (e.g., `nacho/my-feature--c-abc1234`)

If a stack branch uses a different prefix than `branch_username`, `gg sync`,
`gg log`, and current-stack `gg ls` warn that discovery and saved PR/MR mappings
may be inaccurate until the branch is renamed.

### GG metadata trailers

Each commit gets stable metadata trailers that persist across rebases:

```
Add user authentication

Implement JWT-based auth with refresh tokens.

GG-ID: c-abc1234
GG-Parent: c-1234567
```

- `GG-ID` identifies the commit itself.
- `GG-Parent` points to the previous stack entry's `GG-ID`.
- The first stack entry has no `GG-Parent` trailer.

`gg sync` and `gg reconcile` normalize these trailers automatically.

### PR/MR dependencies

PRs/MRs are created with proper target branches:
- First commit targets the base branch (e.g., `main`)
- Subsequent commits target the previous commit's branch

This creates a chain of dependent PRs/MRs that can be reviewed and merged in order.

## AI agent integration: skills

git-gud includes [Agent Skills](https://agentskills.io) for AI coding agents with shell access. Codex, Claude Code, Cursor, Gemini CLI, and other compatible tools can use `gg` for stacked-diff workflows.

### Quick setup

```bash
# Install for your current project or agent
npx skills add mrmans0n/git-gud

# Or choose a specific agent
npx skills add mrmans0n/git-gud --agent codex
npx skills add mrmans0n/git-gud --agent claude-code
```

Claude Code users can also install from the plugin marketplace:

```bash
claude plugin marketplace add https://github.com/mrmans0n/git-gud
claude plugin install git-gud

# Or load a local checkout directly
claude --plugin-dir /path/to/git-gud
```

One unified skill is included, `gg`. It covers stacked diffs on GitHub (`gh` CLI) and GitLab (`glab` CLI, merge trains).

The [Agent Skills guide](https://mrmans0n.github.io/git-gud/guides/agent-skills.html) covers full setup, usage, and agent operating rules.

## AI agent integration: MCP server

git-gud includes an MCP (Model Context Protocol) server that lets AI assistants interact with your stacked-diffs workflows.

```json
{
  "mcpServers": {
    "git-gud": {
      "command": "gg-mcp",
      "env": { "GG_REPO_PATH": "/path/to/your/repo" }
    }
  }
}
```

**19 tools** available: stack inspection, PR status, sync, land, rebase, navigation, and more. See the [MCP Server docs](https://mrmans0n.github.io/git-gud/mcp-server.html) for details.

### MCP vs Agent Skills

| | **MCP Server** | **Agent Skills** |
|---|---|---|
| **Best for** | AI apps (Claude Desktop, Cursor, Windsurf) | Coding agents with shell access |
| **How it works** | Structured tool calls over JSON-RPC | Agent reads SKILL.md, runs `gg` CLI directly |
| **Setup** | Add `gg-mcp` to MCP client config | `npx skills add mrmans0n/git-gud` |
| **Output** | Typed JSON responses | Parses CLI text or `--json` output |

Use **MCP** when your AI client supports it. Use **Skills** when the agent has direct terminal access and you want zero extra setup.

## Shell integration

Shell integration lets `gg co <stack> --wt` move your current shell into the created or reused worktree. Add the matching line to your shell config:

```bash
# Bash
eval "$(gg init bash)"

# Zsh
eval "$(gg init zsh)"

# Fish
gg init fish | source
```

Without shell integration, `gg co --wt` still creates or reuses the worktree and prints its path, but your shell stays in the original checkout.

## Shell completions

Generate completions for your shell, then enable them in your shell config:

```bash
# Bash
mkdir -p ~/.local/share/bash-completion/completions
gg completions bash > ~/.local/share/bash-completion/completions/gg

# Add to ~/.bashrc (if bash-completion isn't already enabled)
# source /usr/share/bash-completion/bash_completion
# or on some distros:
# source /etc/bash_completion

# Zsh
mkdir -p ~/.zfunc
gg completions zsh > ~/.zfunc/_gg

# Add to ~/.zshrc
# fpath=(~/.zfunc $fpath)
# autoload -Uz compinit && compinit

# Fish
mkdir -p ~/.config/fish/completions
gg completions fish > ~/.config/fish/completions/gg.fish
```

## Troubleshooting

### "gh CLI not installed" / "glab is not installed"

Install the appropriate CLI for your provider:

```bash
# GitHub CLI (macOS)
brew install gh

# GitLab CLI (macOS)
brew install glab

# Other platforms
# GitHub: https://cli.github.com/
# GitLab: https://gitlab.com/gitlab-org/cli#installation
```

### "Not authenticated with GitHub/GitLab"

Run the appropriate auth command:
```bash
gh auth login    # For GitHub
glab auth login  # For GitLab
```

### "Not on a stack branch"

You're on a branch that doesn't follow the `<user>/<stack>` naming convention. Use `gg co <name>` to create or switch to a stack.

### "Merge commits are not supported"

Stacks must have linear history. Rebase your branch to remove merge commits:
```bash
git rebase main
```

## License

MIT License. See [LICENSE](LICENSE) for details.
