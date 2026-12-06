# Configuration

git-gud uses a layered configuration system:

1. **Global config**: `~/.config/gg/config.json` — shared defaults across all repos
2. **Local config**: `.git/gg/config.json` — per-repository settings

Local config always takes precedence over global config.

## Setup

Initialize or update local config with:

```bash
gg setup        # Quick mode: essential settings only
gg setup --all  # Full mode: all settings organized by category
```

For global config, manually create `~/.config/gg/config.json` with your preferred defaults.

## Example config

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
    "auto_add_gg_ids": true,
    "unstaged_action": "ask",
    "land_wait_timeout_minutes": 30,
    "land_admin": false,
    "land_auto_clean": false,
    "sync_auto_lint": false,
    "sync_auto_rebase": false,
    "sync_behind_threshold": 1,
    "sync_draft": false,
    "sync_update_descriptions": true,
    "sync_update_title": false,
    "worktree_base_path": "/tmp/gg-worktrees",
    "github": {
      "stacks_integration": "auto"
    },
    "gitlab": {
      "auto_merge_on_land": false
    }
  }
}
```

## `defaults` options

| Option | Type | What it controls | Default |
|---|---|---|---|
| `provider` | `string` | Provider (`github`/`gitlab`) for self-hosted or explicit override | Auto-detected |
| `base` | `string` | Default base branch for new stacks | Auto-detected |
| `branch_username` | `string` | Username prefix in stack/entry branch names | Auto-detected |
| `lint` | `string[]` | Commands used by `gg lint` / `gg sync --lint` | `[]` |
| `auto_add_gg_ids` | `boolean` | **Deprecated** compatibility field. gg always enforces GG metadata normalization, regardless of this value. | `true` |
| `unstaged_action` | `string` | Default behavior for `gg sc`/`gg amend` when unstaged changes exist: `ask`, `add`, `stash`, `continue`, or `abort` | `ask` |
| `land_wait_timeout_minutes` | `number` | Timeout for `gg land --wait` polling | `30` |
| `land_admin` | `boolean` | Use admin privileges to bypass approval requirements on land (GitHub only) | `false` |
| `land_auto_clean` | `boolean` | Auto-run cleanup after full landing | `false` |
| `sync_auto_lint` | `boolean` | Automatically run `gg lint` before `gg sync` | `false` |
| `sync_auto_rebase` | `boolean` | Automatically run `gg rebase` before `gg sync` when behind threshold is reached | `false` |
| `sync_behind_threshold` | `number` | Warn/rebase in `gg sync` when base is at least this many commits behind `origin/<base>` (`0` disables check) | `1` |
| `sync_draft` | `boolean` | Create new PRs/MRs as drafts by default | `false` |
| `sync_update_descriptions` | `boolean` | Update PR/MR descriptions on re-sync | `true` |
| `sync_update_title` | `boolean` | Update PR/MR titles on re-sync. A GitLab draft keeps its existing prefix if the commit subject has none. | `false` |
| `stack_nav_comments` | `boolean` | Post a managed navigation comment on each open PR/MR in a multi-entry stack, listing all entries with a 👉 marker on the current one. When set back to `false`, the next `gg sync` removes any previously-posted managed comments. Skipped for single-entry stacks and when `--until` limits a sync. | `false` |
| `worktree_base_path` | `string` | Base directory for managed worktrees | Parent of repo |
| `github.stacks_integration` | `off` \| `auto` \| `force` | GitHub Stacked PRs public-preview integration. `off` never inspects or updates it; `auto` attempts it when the optional `gh stack` extension and repository support are available; `force` uses the same safe behavior but reports unavailable capabilities as warnings. Ordinary GitHub sync works without the extension. | `auto` |
| `gitlab.auto_merge_on_land` | `boolean` | Default GitLab auto-merge behavior for `gg land` | `false` |

## Global Config

Store shared defaults in `~/.config/gg/config.json`. This is useful for:

- Organization-wide settings (e.g., always use drafts)
- Personal preferences that apply to all your repos
- Reducing repetitive setup across multiple repositories

Example global config:

```json
{
  "defaults": {
    "sync_draft": true,
    "land_auto_clean": true,
    "sync_behind_threshold": 5
  }
}
```

When `gg setup` runs in a new repo, these global defaults will be shown in prompts. You can accept them or override per-repo.

## Stack state

git-gud also stores stack-specific state in the local config file (for example PR/MR mappings by GG-ID). This is how it remembers which commit corresponds to which PR/MR over time.

## Schema versions

`gg` versions the state it writes so that mixing binaries never silently drops
data:

- `.git/gg/config.json` carries a top-level `schema_version`: `2`, or `3`
  while a remote change is pending (for example a queued branch deletion). A
  config without one is version `1` and is upgraded on the next save. gg
  v0.10.13 and older refuse to rewrite a version-3 config. The pending
  remote changes are queued branch deletions, the post-merge retargets and
  force-pushes `gg land` makes for the rest of the stack, and the two things
  `gg sync` can leave unfinished: a review creation whose response was lost,
  and the closing comment and close of a review a new review replaced. Older
  releases kept those two in `review_creation_intents` and
  `replacement_followups`. This gg reads those fields when it loads a config
  and writes them into the journal on its next save; it no longer writes the
  old fields, so a config with either one pending is schema 3 like the rest.
  Nothing changes in how they behave. A review creation is cleared when sync
  adopts or creates the review, finds none was created, or the forge rejects
  the create; `gg land` clears it when it lands that entry, `gg clean` when it
  removes the stack, and `gg reconcile --discard-pending` when you drop it. A
  follow-up is cleared when the old review is closed or merged. A queued deletion
  is cleared when it finishes or proves unnecessary: `gg clean` runs the
  deletions `gg land` queued, `gg sync` or `gg clean` of the stack runs the
  ones `gg drop` queued, and `gg reconcile --discard-pending` drops one you
  no longer want (the remote branch is then left in place). A post-merge
  retarget or push entry is cleared by the next `gg land` (or by the same run
  once it knows the outcome), by `gg reconcile`, or by
  `gg reconcile --discard-pending`.
  `gg land`'s direct merge is journaled too: the attempt is recorded just
  before the merge request is sent and stays until land has finished
  completing that review, so a lost response is settled from the forge. The
  next `gg land` or `gg reconcile` settles one left behind; a hand-edited entry
  that cannot be read is listed by `gg reconcile` as undetermined and stops
  `gg land` at startup (the error names `gg reconcile`) until you discard it
  with `gg reconcile --discard-pending`. Older releases kept this attempt in
  the stack's `direct_merge_attempt` field; this gg reads that field and moves
  it into the journal on its next save.
  `gg land`'s GitLab requests are journaled the same way, as two kinds:
  `gitlab_landing` (squash disable, pipeline start, auto-merge) and
  `gitlab_train_queue` (merge-train queue and requeue). A stack holds at most
  one of each. A queue, requeue or auto-merge entry is removed once the request
  has an outcome. A squash or pipeline entry stays as a completed hand-off
  until land has acted on its result (the squash checkpoint, or the MR being
  merged, closed or no longer queued). The next `gg land` or `gg reconcile`
  settles one left behind, and an unreadable one is listed as undetermined
  until you discard it with `gg reconcile --discard-pending`. Removing a stack
  with `gg clean` also drops that stack's GitLab entries. Older releases
  kept these in the stack's `gitlab_landing_attempt` and
  `gitlab_merge_train_queue_attempt` fields; this gg reads them and moves them
  into the journal on its next save.
- Each operation record in `.git/gg/operations/` carries its own
  `schema_version`, and each record is written at the lowest version its
  content needs: `2` for a single-step command (`gg co`, `gg drop`, ...), which
  older releases read and undo normally, and `3` for a command recorded in
  several checkpoints (a multi-step `gg sync`, `gg land` or `gg clean`) or one
  that records a review retarget or squash-setting change.

The versions change only when an older `gg` would lose or misread what a newer
one writes, not on every release; patch releases that share a schema work
together freely.

If a file was written by a newer `gg` than the one you are running, commands
that only read state (`gg ls`, `gg log`, `gg undo --list`,
`gg reconcile --dry-run`) still work, but any command that would rewrite that
file stops before changing anything, with:

```text
.git/gg/config.json was written by a newer gg (schema 3, this gg supports 2). Upgrade gg to modify this repository.
```

Upgrade `gg` (on every machine and tool that shares the repository) before
running mutating commands again. Releases before v0.10.12 do not perform this
check. They list schema-3 records but treat them as not undoable, so a plain
`gg undo` run by an older release skips a newer multi-step command and reverts
the newest record it does understand.

## PR/MR templates

You can customize descriptions by creating `.git/gg/pr_template.md`.

Supported placeholders:

- `{{title}}`
- `{{description}}`
- `{{stack_name}}`
- `{{commit_sha}}`

Example:

```markdown
## Summary

{{description}}

---

**Stack:** `{{stack_name}}`
**Commit:** `{{commit_sha}}`
```
