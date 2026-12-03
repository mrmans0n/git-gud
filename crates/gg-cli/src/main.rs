//! git-gud (gg) - A stacked-diffs CLI tool for GitHub and GitLab
//!
//! Entry point for the CLI application.

use std::process::exit;

use clap::{Parser, Subcommand};
use console::style;

#[derive(Parser, Debug)]
#[command(
    name = "gg",
    author = "Nacho Lopez",
    version,
    about = "A stacked-diffs CLI tool for GitHub and GitLab",
    long_about = None
)]
struct Cli {
    /// Add a native-client token to an operation record, if this command creates one
    #[arg(
        long,
        global = true,
        value_name = "ID",
        value_parser = parse_client_operation_id
    )]
    _client_operation_id: Option<String>,

    #[clap(subcommand)]
    command: Option<Commands>,
}

const MAX_CLIENT_OPERATION_ID_LEN: usize = 128;

fn parse_client_operation_id(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err("client operation id must not be empty".to_string());
    }
    if value.len() > MAX_CLIENT_OPERATION_ID_LEN {
        return Err(format!(
            "client operation id must be at most {MAX_CLIENT_OPERATION_ID_LEN} characters"
        ));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        return Err(
            "client operation id may contain only ASCII letters, digits, '-', '_', '.', and ':'"
                .to_string(),
        );
    }

    Ok(value.to_string())
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Create a new stack or switch to an existing one
    #[command(name = "co", alias = "sw", alias = "checkout", alias = "switch")]
    Checkout {
        /// Stack name to create or switch to
        stack_name: Option<String>,

        /// Base branch to use (default: main/master/trunk)
        #[arg(short, long)]
        base: Option<String>,

        /// Create or reuse a git worktree for this stack
        #[arg(long = "worktree", short = 'w', alias = "wt")]
        worktree: bool,
    },

    /// List current stack or all stacks
    #[command(name = "ls", alias = "list")]
    List {
        /// Show all stacks, not just current
        #[arg(short, long)]
        all: bool,

        /// Refresh PR/MR status from remote
        #[arg(short, long)]
        refresh: bool,

        /// Skip refreshing PR/MR status from remote
        #[arg(long, conflicts_with_all = ["refresh", "remote"])]
        no_refresh: bool,

        /// List remote stacks (branches on origin not yet checked out locally)
        #[arg(long)]
        remote: bool,

        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },

    /// Show a smartlog-style view of the current stack
    #[command(name = "log")]
    Log {
        /// Output structured JSON
        #[arg(long)]
        json: bool,

        /// Refresh PR/MR status from remote
        #[arg(short, long)]
        refresh: bool,
    },

    /// Sync stack with remote (push branches and create/update PRs/MRs)
    #[command(name = "sync", alias = "diff")]
    Sync {
        /// Create new PRs/MRs as drafts
        #[arg(short, long)]
        draft: bool,

        /// Output structured JSON
        #[arg(long)]
        json: bool,

        /// Output streaming NDJSON (one event per line; flushed after each)
        #[arg(long = "jsonl", conflicts_with = "json")]
        jsonl: bool,

        /// Skip checking whether base is behind origin/<base>
        #[arg(long)]
        no_rebase_check: bool,

        /// Keep remaining commits unchanged when their parent landed and the next review merges cleanly
        #[arg(long, conflicts_with = "no_rebase_check")]
        rebase_if_needed: bool,

        /// Force push even if remote is ahead
        #[arg(short, long)]
        force: bool,

        /// Update PR/MR descriptions to match commit messages
        #[arg(long)]
        update_descriptions: bool,

        /// Update PR/MR titles to match commit messages
        #[arg(long)]
        update_title: bool,

        /// Run lint before sync
        #[arg(short, long, conflicts_with = "no_lint")]
        lint: bool,

        /// Disable lint before sync (overrides config default)
        #[arg(long = "no-lint", conflicts_with = "lint")]
        no_lint: bool,

        /// Sync only up to this commit (position, GG-ID, or SHA)
        #[arg(short, long)]
        until: Option<String>,

        /// Skip the pre-push hook for pushes performed by this sync
        #[arg(long = "no-verify")]
        no_verify: bool,
    },

    /// Move to a specific commit in the stack
    #[command(name = "mv", alias = "move")]
    Move {
        /// Position (1-indexed), entry ID, or commit SHA
        target: String,
    },

    /// Move to the first commit in the stack
    #[command(name = "first")]
    First,

    /// Move to the last commit in the stack (stack head)
    #[command(name = "last")]
    Last,

    /// Move to the previous commit in the stack
    #[command(name = "prev", alias = "previous")]
    Prev,

    /// Move to the next commit in the stack
    #[command(name = "next")]
    Next,

    /// Squash staged changes into the current commit
    #[command(name = "sc", aliases = ["squash", "amend"])]
    Squash {
        /// Squash all changes (staged and unstaged)
        #[arg(short, long)]
        all: bool,

        /// Squash staged changes only, ignoring defaults.unstaged_action
        #[arg(long, conflicts_with = "all")]
        staged_only: bool,

        /// Override the immutability check and rewrite merged/base commits anyway
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,
    },

    /// Drop (remove) commits from the stack
    #[command(name = "drop", aliases = ["abandon"])]
    Drop {
        /// Commits to drop: position (1-indexed), short SHA, or GG-ID
        targets: Vec<String>,
        /// Override the immutability check and rewrite merged/base commits
        /// anyway. Implies `--yes`.
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,
        /// Skip the confirmation prompt without bypassing the immutability
        /// guard. Use this for non-interactive callers that still want
        /// merged/base commits protected.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Reorder commits in the stack
    #[command(name = "reorder")]
    Reorder {
        /// New order as positions (1-indexed) or SHAs, e.g., "3,1,2" or "3 1 2"
        /// Position 1 = bottom of stack (closest to base)
        #[arg(short, long, value_name = "ORDER")]
        order: Option<String>,

        /// Disable TUI, use text editor instead
        #[arg(long)]
        no_tui: bool,

        /// Override the immutability check and rewrite merged/base commits anyway
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,
    },

    /// Split a commit into two
    #[command(name = "split")]
    Split {
        /// Target commit: position (1-indexed), short SHA, or GG-ID
        #[arg(short, long, value_name = "TARGET")]
        commit: Option<String>,

        /// Message for the new (first) commit
        #[arg(short, long, value_name = "MESSAGE")]
        message: Option<String>,

        /// Don't prompt for the remainder commit message
        #[arg(long)]
        no_edit: bool,

        /// Disable TUI, use sequential prompt instead
        #[arg(long)]
        no_tui: bool,

        /// Override the immutability check and rewrite merged/base commits anyway
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,

        /// Describe the target commit's split hunks as JSON
        #[arg(
            long,
            requires = "json",
            group = "structured_split",
            conflicts_with_all = ["plan_json", "message", "no_edit", "no_tui", "files"]
        )]
        describe: bool,

        /// Apply a previously described split plan from JSON
        #[arg(
            long,
            value_name = "PATH",
            requires = "json",
            group = "structured_split",
            conflicts_with_all = ["describe", "message", "no_edit", "no_tui", "files"]
        )]
        plan_json: Option<std::path::PathBuf>,

        /// Emit machine-readable output for --describe or --plan-json
        #[arg(long, requires = "structured_split")]
        json: bool,

        /// Files to include in the new commit
        #[arg(value_name = "FILES")]
        files: Vec<String>,
    },

    /// Split the current stack into two independent stacks
    #[command(
        name = "unstack",
        long_about = "Split the current stack into two independent stacks. The selected entry and its descendants become a new stack; lower entries remain in the original stack. This is named `unstack` to avoid colliding with `gg split`, which splits commits."
    )]
    Unstack {
        /// First entry for the new stack: position (1-indexed), short SHA, or GG-ID
        #[arg(short, long, value_name = "TARGET")]
        target: Option<String>,

        /// Name for the new stack (default: <current-stack>-2, incrementing as needed)
        #[arg(short, long, value_name = "STACK_NAME")]
        name: Option<String>,

        /// Disable the interactive picker; requires --target
        #[arg(long)]
        no_tui: bool,

        /// Override the immutability check and rewrite merged/base commits anyway
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Create or reuse a managed worktree for the new stack
        #[arg(long = "worktree", short = 'w', alias = "wt")]
        worktree: bool,

        /// Leave this worktree on the lower stack without creating an upper worktree
        #[arg(long, conflicts_with = "worktree")]
        keep_current: bool,
    },

    /// Land (merge) approved PRs/MRs starting from the first commit
    #[command(name = "land", alias = "merge")]
    Land {
        /// Land all approved PRs/MRs in sequence
        #[arg(short, long)]
        all: bool,

        /// Output structured JSON
        #[arg(long)]
        json: bool,

        /// Output streaming NDJSON (one event per line; flushed after each)
        #[arg(long = "jsonl", conflicts_with = "json")]
        jsonl: bool,

        /// (GitLab only) Request auto-merge ("merge when pipeline succeeds") instead of merging immediately
        #[arg(long)]
        auto_merge: bool,

        /// Disable squash when merging (default: squash enabled)
        #[arg(long = "no-squash")]
        no_squash: bool,

        /// Wait for CI to pass and approvals before merging
        #[arg(short, long)]
        wait: bool,

        /// Land commits only up to this target (position, GG-ID, or SHA)
        #[arg(short, long)]
        until: Option<String>,

        /// Automatically clean up stack after landing all PRs/MRs
        #[arg(short, long, conflicts_with = "no_clean")]
        clean: bool,

        /// Disable automatic cleanup after landing (overrides config default)
        #[arg(long = "no-clean", conflicts_with = "clean")]
        no_clean: bool,

        /// (GitHub only) Use admin privileges to bypass branch protection approval requirements
        #[arg(long)]
        admin: bool,

        /// Don't rebase and force-push remaining branches after each merge (avoids re-triggering CI; best with --no-squash)
        #[arg(long = "no-rebase")]
        no_rebase: bool,

        /// After each merge, rebase remaining branches only if the merged commit was rewritten (squashed/rebased) or the next PR/MR can't merge as-is
        #[arg(long = "rebase-if-needed", conflicts_with = "no_rebase")]
        rebase_if_needed: bool,
    },

    /// Clean up merged stacks
    #[command(name = "clean", alias = "wp")]
    Clean {
        /// Clean all merged stacks without prompting
        #[arg(short, long)]
        all: bool,

        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },

    /// Rebase the stack onto the updated base branch
    #[command(name = "rebase")]
    Rebase {
        /// Target branch to rebase onto (default: base branch)
        target: Option<String>,

        /// Override the immutability check and rewrite merged/base commits anyway
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,
    },

    /// Continue a paused operation (rebase, etc.)
    #[command(name = "continue")]
    Continue,

    /// Abort a paused operation (rebase, etc.)
    #[command(name = "abort")]
    Abort,

    /// Run lint commands on each commit in the stack
    #[command(name = "lint")]
    Lint {
        /// Stop at this commit position (default: current)
        #[arg(short, long)]
        until: Option<usize>,

        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },

    /// Run a command on each commit in the stack
    #[command(name = "run")]
    Run {
        /// Command to run on each commit (use quotes for commands with args)
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,

        /// Stage and amend file changes into each commit
        #[arg(long, group = "mode")]
        amend: bool,

        /// Discard file changes after each commit
        #[arg(long, group = "mode")]
        discard: bool,

        /// Continue running on remaining commits after a failure
        #[arg(long)]
        keep_going: bool,

        /// Stop at this commit position (default: current)
        #[arg(short, long)]
        until: Option<usize>,

        /// Number of parallel jobs (0 = auto, 1 = sequential, default: 1)
        #[arg(short, long, default_value = "1")]
        jobs: usize,

        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },

    /// Set up git-gud config for this repository
    #[command(name = "setup")]
    Setup {
        /// Configure all options (grouped by category)
        #[arg(long)]
        all: bool,
    },

    /// Absorb staged changes into the appropriate commits
    #[command(name = "absorb")]
    Absorb {
        /// Show what would be done without making changes
        #[arg(long)]
        dry_run: bool,

        /// Automatically rebase after creating fixup commits
        #[arg(short, long)]
        and_rebase: bool,

        /// Absorb whole files rather than individual hunks
        #[arg(short, long)]
        whole_file: bool,

        /// Create at most one fixup per commit
        #[arg(long)]
        one_fixup_per_commit: bool,

        /// Do not limit the search to 10 commits back. Searches all commits in the stack.
        #[arg(short = 'n', long = "no-limit")]
        no_limit: bool,

        /// Squash fixup commits directly instead of creating fixup! commits for later rebase.
        #[arg(short = 's', long)]
        squash: bool,

        /// Override the immutability check and rewrite merged/base commits anyway
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,
    },

    /// Generate shell completions
    #[command(name = "completions")]
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },

    /// Generate shell integration for parent-shell features
    #[command(name = "init")]
    Init {
        /// Shell to generate integration for
        #[arg(value_enum)]
        shell: gg_core::commands::init::Shell,
    },

    /// Arrange commits in the stack: reorder and/or drop interactively (alias for reorder)
    #[command(name = "arrange")]
    Arrange {
        /// New order as positions (1-indexed) or SHAs, e.g., "3,1,2" or "3 1 2"
        /// Position 1 = bottom of stack (closest to base)
        #[arg(short, long, value_name = "ORDER")]
        order: Option<String>,

        /// Disable TUI, use text editor instead
        #[arg(long)]
        no_tui: bool,

        /// Override the immutability check and rewrite merged/base commits anyway
        #[arg(short = 'f', long = "force", alias = "ignore-immutable")]
        force: bool,
    },

    /// Reconcile state changed outside gg: settle leftover recovery markers
    /// and adopt stacks pushed without `gg sync`
    #[command(name = "reconcile")]
    Reconcile {
        /// Show what would be done, including what each leftover recovery
        /// marker resolves to, without making changes
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Skip the confirmation prompts (metadata normalization, which
        /// rebases the stack, and `--discard-pending`). Use this for
        /// non-interactive callers (CI, MCP) that intentionally want the
        /// reconcile operation to proceed.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Also remove recovery markers whose outcome the forge cannot
        /// settle, printing what each one abandons. Nothing remote is
        /// changed. With --json, requires --yes.
        #[arg(long, conflicts_with = "dry_run")]
        discard_pending: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Show actionable inbox triage across all stacks
    #[command(name = "inbox")]
    Inbox {
        /// Include merged/clean items
        #[arg(short, long)]
        all: bool,

        /// Output structured JSON
        #[arg(long)]
        json: bool,

        /// Output streaming NDJSON (one event per line; flushed after each)
        #[arg(long = "jsonl", conflicts_with = "json")]
        jsonl: bool,
    },

    /// Repair stack ancestry after manual history changes (amend, cherry-pick, rebase)
    #[command(name = "restack")]
    Restack {
        /// Show what would be done without making changes
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Repair only from this commit upward (position, SHA, or GG-ID)
        #[arg(long)]
        from: Option<String>,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },

    /// Undo the last local-only gg operation (see `gg undo --list`)
    #[command(name = "undo")]
    Undo {
        /// List recent operations and their undoable status instead of undoing.
        #[arg(long)]
        list: bool,

        /// Specific operation id to undo (defaults to most-recent-undoable).
        #[arg(value_name = "OPERATION_ID")]
        operation_id: Option<String>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Limit for `--list` (default 100, matches the op-log cap). Has no
        /// effect unless `--list` is also passed.
        #[arg(long, default_value_t = 100, requires = "list")]
        limit: usize,
    },
}

fn main() {
    let cli = Cli::parse();
    let mut streaming_command: Option<&'static str> = None;

    let (result, json_mode, jsonl) = match cli.command {
        // No command = show stacks (like `gg ls`)
        None => (
            gg_core::commands::ls::run(false, false, false, false, false),
            false,
            false,
        ),

        Some(Commands::Checkout {
            stack_name,
            base,
            worktree,
        }) => (
            gg_core::commands::checkout::run(stack_name, base, worktree),
            false,
            false,
        ),
        Some(Commands::List {
            all,
            refresh,
            no_refresh,
            remote,
            json,
        }) => (
            gg_core::commands::ls::run(all, refresh, remote, json, no_refresh),
            json,
            false,
        ),
        Some(Commands::Log { json, refresh }) => {
            (gg_core::commands::log::run(json, refresh), json, false)
        }
        Some(Commands::Sync {
            draft,
            json,
            jsonl,
            no_rebase_check,
            rebase_if_needed,
            force,
            update_descriptions,
            update_title,
            lint,
            no_lint,
            until,
            no_verify,
        }) => {
            if jsonl {
                streaming_command = Some("sync");
            }

            // Determine run_lint based on flags and config
            let run_lint = if lint {
                // --lint explicitly passed
                true
            } else if no_lint {
                // --no-lint explicitly passed
                false
            } else {
                // No explicit flag, use config default
                match gg_core::git::open_repo()
                    .and_then(|repo| gg_core::config::Config::load_with_global(repo.commondir()))
                {
                    Ok(cfg) => cfg.get_sync_auto_lint(),
                    Err(_) => false, // If we can't load config, default to false
                }
            };

            (
                gg_core::commands::sync::run(
                    draft,
                    json,
                    jsonl,
                    no_rebase_check,
                    rebase_if_needed,
                    force,
                    update_descriptions,
                    update_title,
                    run_lint,
                    until,
                    no_verify,
                ),
                json || jsonl,
                jsonl,
            )
        }
        Some(Commands::Move { target }) => (gg_core::commands::nav::move_to(&target), false, false),
        Some(Commands::First) => (gg_core::commands::nav::first(), false, false),
        Some(Commands::Last) => (gg_core::commands::nav::last(), false, false),
        Some(Commands::Prev) => (gg_core::commands::nav::prev(), false, false),
        Some(Commands::Next) => (gg_core::commands::nav::next(), false, false),
        Some(Commands::Squash {
            all,
            staged_only,
            force,
        }) => (
            gg_core::commands::squash::run(all, staged_only, force),
            false,
            false,
        ),
        Some(Commands::Drop {
            targets,
            force,
            yes,
            json,
        }) => (
            gg_core::commands::drop_cmd::run(gg_core::commands::drop_cmd::DropOptions {
                targets,
                force,
                yes,
                json,
            }),
            json,
            false,
        ),
        Some(Commands::Reorder {
            order,
            no_tui,
            force,
        }) => (
            gg_core::commands::reorder::run(gg_core::commands::reorder::ReorderOptions {
                order,
                no_tui,
                force,
            }),
            false,
            false,
        ),
        Some(Commands::Split {
            commit,
            message,
            no_edit,
            no_tui,
            force,
            describe,
            plan_json,
            json,
            files,
        }) => (
            gg_core::commands::split::run(gg_core::commands::split::SplitOptions {
                target: commit,
                files,
                message,
                no_edit,
                no_tui,
                force,
                describe,
                plan_json: plan_json.clone(),
                json,
            }),
            describe || plan_json.is_some(),
            false,
        ),
        Some(Commands::Unstack {
            target,
            name,
            no_tui,
            force,
            json,
            worktree,
            keep_current,
        }) => (
            gg_core::commands::unstack::run(gg_core::commands::unstack::UnstackOptions {
                target,
                name,
                no_tui,
                force,
                json,
                worktree,
                keep_current,
            }),
            json,
            false,
        ),
        Some(Commands::Land {
            all,
            json,
            jsonl,
            auto_merge,
            no_squash,
            wait,
            until,
            clean,
            no_clean,
            admin,
            no_rebase,
            rebase_if_needed,
        }) => {
            if jsonl {
                streaming_command = Some("land");
            }

            // Load config once for resolving defaults
            let land_cfg = gg_core::git::open_repo()
                .and_then(|repo| gg_core::config::Config::load_with_global(repo.commondir()))
                .ok();

            let auto_clean = if clean {
                true
            } else if no_clean {
                false
            } else {
                land_cfg
                    .as_ref()
                    .is_some_and(|cfg| cfg.get_land_auto_clean())
            };

            let admin = admin || land_cfg.as_ref().is_some_and(|cfg| cfg.get_land_admin());

            (
                gg_core::commands::land::run(gg_core::commands::land::LandOptions {
                    land_all: all,
                    json,
                    jsonl,
                    squash: !no_squash,
                    wait,
                    auto_clean,
                    auto_merge_flag: auto_merge,
                    until,
                    admin,
                    no_rebase,
                    rebase_if_needed,
                }),
                json || jsonl,
                jsonl,
            )
        }
        Some(Commands::Clean { all, json }) => {
            (gg_core::commands::clean::run(all, json), json, false)
        }
        Some(Commands::Rebase { target, force }) => {
            (gg_core::commands::rebase::run(target, force), false, false)
        }
        Some(Commands::Continue) => (gg_core::commands::rebase::continue_rebase(), false, false),
        Some(Commands::Abort) => (gg_core::commands::rebase::abort_rebase(), false, false),
        Some(Commands::Lint { until, json }) => (
            gg_core::commands::lint::run(until, json, json).map(|_| ()),
            json,
            false,
        ),
        Some(Commands::Run {
            command,
            amend,
            discard,
            keep_going,
            until,
            jobs,
            json,
        }) => {
            let change_mode = if amend {
                gg_core::commands::run::ChangeMode::Amend
            } else if discard {
                gg_core::commands::run::ChangeMode::Discard
            } else {
                gg_core::commands::run::ChangeMode::ReadOnly
            };

            match gg_core::commands::run::execute(gg_core::commands::run::RunOptions {
                commands: vec![gg_core::commands::run::RunCommand::Argv(command)],
                change_mode,
                until,
                stop_on_error: !keep_going,
                json,
                emit_json_output: json,
                header_label: None,
                jobs,
                progress: None,
            }) {
                Ok(true) => (Ok(()), json, false),
                // `execute` has already emitted the JSON run payload (when
                // `json` is true) and/or the terminal output (when not).
                // Exiting directly with code 1 avoids the generic error path
                // appending a second `{"error":...}` document to stdout,
                // which would break JSON consumers expecting one object.
                Ok(false) => exit(1),
                Err(e) => (Err(e), json, false),
            }
        }
        Some(Commands::Setup { all }) => (gg_core::commands::setup::run(all), false, false),
        Some(Commands::Absorb {
            dry_run,
            and_rebase,
            whole_file,
            one_fixup_per_commit,
            no_limit,
            squash,
            force,
        }) => (
            gg_core::commands::absorb::run(gg_core::commands::absorb::AbsorbOptions {
                dry_run,
                and_rebase,
                whole_file,
                one_fixup_per_commit,
                no_limit,
                squash,
                force,
            }),
            false,
            false,
        ),
        Some(Commands::Arrange {
            order,
            no_tui,
            force,
        }) => (
            gg_core::commands::reorder::run(gg_core::commands::reorder::ReorderOptions {
                order,
                no_tui,
                force,
            }),
            false,
            false,
        ),
        Some(Commands::Completions { shell }) => {
            (gg_core::commands::completions::run(shell), false, false)
        }
        Some(Commands::Init { shell }) => (gg_core::commands::init::run(shell), false, false),
        Some(Commands::Reconcile {
            dry_run,
            yes,
            discard_pending,
            json,
        }) => (
            gg_core::commands::reconcile::run(gg_core::commands::reconcile::ReconcileOptions {
                dry_run,
                yes,
                discard_pending,
                json,
            }),
            json,
            false,
        ),
        Some(Commands::Inbox { all, json, jsonl }) => {
            if jsonl {
                streaming_command = Some("inbox");
            }
            (
                gg_core::commands::inbox::run(gg_core::commands::inbox::InboxOptions {
                    all,
                    json,
                    jsonl,
                }),
                json || jsonl,
                jsonl,
            )
        }
        Some(Commands::Restack {
            dry_run,
            from,
            json,
        }) => (
            gg_core::commands::restack::run(gg_core::commands::restack::RestackOptions {
                dry_run,
                from,
                json,
            }),
            json,
            false,
        ),
        Some(Commands::Undo {
            list,
            operation_id,
            json,
            limit,
        }) => (
            gg_core::commands::undo::run(gg_core::commands::undo::UndoCliOptions {
                list,
                operation_id,
                json,
                limit,
            }),
            json,
            false,
        ),
    };

    if let Err(e) = result {
        // `GgError::Silenced` means the command already emitted a detailed
        // human diagnostic; we just need to exit non-zero without prepending
        // a second generic "error: ..." line.
        if matches!(e, gg_core::error::GgError::Silenced) {
            exit(1);
        }
        if json_mode {
            if jsonl {
                let command =
                    streaming_command.expect("streaming command must be tracked in JSONL mode");
                gg_core::output::StreamingJson::emit_and_exit(
                    &gg_core::output::StreamingErrorResponse {
                        version: gg_core::output::OUTPUT_VERSION,
                        command,
                        status: "error",
                        event: "error",
                        message: e.to_string(),
                    },
                    1,
                );
            }
            gg_core::output::print_json_error(&e.to_string());
        } else {
            eprintln!("{} {}", style("error:").red().bold(), e);
        }
        exit(1);
    }
}
