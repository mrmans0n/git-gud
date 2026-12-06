//! Differential harness: runs one scripted flow against the baseline and the candidate `gg`
//! binaries in fresh worlds (temp repo + bare remote + fake forge) and compares the normalised
//! results, applying the checked-in `expected-differences.toml`.

// The World/Difference API is wider than the happy flows use; later flows consume the rest.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempDir;

const EXPECTED_DIFFERENCES: &str = include_str!("expected-differences.toml");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeProvider {
    GitHub,
    GitLab,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bin {
    Baseline,
    Candidate,
}

/// A temp repo, its bare remote, a fake forge state directory and an isolated HOME.
pub struct World {
    pub root: TempDir,
    pub repo: PathBuf,
    pub remote: PathBuf,
    pub state: PathBuf,
    pub home: PathBuf,
    bin_dir: PathBuf,
}

pub struct Outcome {
    pub code: i32,
    /// The signal that terminated `gg`, if one did (then `code` is -1).
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub json: Option<Value>,
}

impl Outcome {
    /// Assert this intermediate step succeeded, so a flow cannot pass vacuously on both binaries.
    pub fn ok(self, what: &str) -> Outcome {
        assert_eq!(
            self.code, 0,
            "{what} failed\nstdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        self
    }
}

/// What a flow observed, after normalisation. Compared between baseline and candidate.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Observed {
    pub code: i32,
    pub json: Option<Value>,
    pub forge: Value,
    pub remote_refs: BTreeMap<String, String>,
}

/// The candidate binary: `GG_CANDIDATE_BIN` when set (release-profile smoke), else the debug
/// build cargo made for this test target.
pub fn candidate_bin() -> PathBuf {
    match std::env::var_os("GG_CANDIDATE_BIN") {
        Some(path) => {
            // Absolute, so a relative path is not resolved against the repo cwd at spawn.
            let path = PathBuf::from(&path).canonicalize().unwrap_or_else(|e| {
                panic!("GG_CANDIDATE_BIN {path:?} is not usable: {e}");
            });
            assert!(
                path.is_file(),
                "GG_CANDIDATE_BIN does not point at a file: {}",
                path.display()
            );
            path
        }
        None => PathBuf::from(env!("CARGO_BIN_EXE_gg")),
    }
}

/// Whether the candidate has the debug-only test hooks (`GG_TEST_*`). A release candidate
/// (`GG_CANDIDATE_BIN`, the release-profile smoke run) does not.
pub fn candidate_has_test_hooks() -> bool {
    std::env::var_os("GG_CANDIDATE_BIN").is_none()
}

/// Directory holding the checked-in state fixtures (`<version>/<case>/`).
pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/differential/fixtures")
}

fn fake_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/differential/fake")
}

fn sh(dir: &Path, program: &str, args: &[&str], home: &Path) -> String {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to run {program}: {e}"));
    assert!(
        out.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

impl World {
    pub fn new(provider: FakeProvider) -> World {
        let root = TempDir::new().expect("tempdir");
        let base = root.path().canonicalize().expect("canonicalize");
        let (repo, remote, state, home, bin_dir) = (
            base.join("repo"),
            base.join("remote.git"),
            base.join("state"),
            base.join("home"),
            base.join("bin"),
        );
        for d in [&repo, &remote, &state, &home, &bin_dir] {
            fs::create_dir_all(d).unwrap();
        }
        #[cfg(unix)]
        for tool in ["gh", "glab", "git"] {
            std::os::unix::fs::symlink(fake_dir().join(tool), bin_dir.join(tool)).unwrap();
        }
        sh(
            &remote,
            "git",
            &["init", "-q", "--bare", "--initial-branch=main"],
            &home,
        );
        sh(
            &repo,
            "git",
            &["init", "-q", "--initial-branch=main"],
            &home,
        );
        sh(
            &repo,
            "git",
            &["config", "user.email", "test@example.com"],
            &home,
        );
        sh(&repo, "git", &["config", "user.name", "Test User"], &home);
        sh(&repo, "git", &["config", "commit.gpgsign", "false"], &home);
        sh(
            &repo,
            "git",
            &["remote", "add", "origin", remote.to_str().unwrap()],
            &home,
        );
        fs::write(repo.join("README.md"), "readme\n").unwrap();
        sh(&repo, "git", &["add", "."], &home);
        sh(&repo, "git", &["commit", "-q", "-m", "init"], &home);
        sh(&repo, "git", &["push", "-q", "-u", "origin", "main"], &home);

        let provider_name = match provider {
            FakeProvider::GitHub => "github",
            FakeProvider::GitLab => "gitlab",
        };
        fs::create_dir_all(repo.join(".git/gg")).unwrap();
        let config = json!({ "defaults": {
            "branch_username": "testuser",
            "provider": provider_name,
            "base": "main",
            "sync_behind_threshold": 0,
            "github": { "stacks_integration": "off" },
        }});
        fs::write(
            repo.join(".git/gg/config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        World {
            root,
            repo,
            remote,
            state,
            home,
            bin_dir,
        }
    }

    /// Write `file` (relative to the repo), stage it and commit with `msg`.
    pub fn commit(&self, file: &str, msg: &str) {
        self.write(file, &format!("{file}\n"));
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", msg]);
    }

    pub fn write(&self, file: &str, content: &str) {
        fs::write(self.repo.join(file), content).unwrap();
    }

    pub fn git(&self, args: &[&str]) -> String {
        sh(&self.repo, "git", args, &self.home)
    }

    /// Like [`World::git`], but `None` when git fails (e.g. an unknown revision).
    pub fn git_try(&self, args: &[&str]) -> Option<String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    pub fn remote_git(&self, args: &[&str]) -> String {
        sh(&self.remote, "git", args, &self.home)
    }

    pub fn gg(&self, bin: Bin, args: &[&str]) -> Outcome {
        self.gg_env(bin, args, &[])
    }

    /// Like [`World::gg`], with extra environment variables for the `gg` process (and the fakes
    /// it spawns).
    pub fn gg_env(&self, bin: Bin, args: &[&str], env: &[(&str, &str)]) -> Outcome {
        let path = match bin {
            Bin::Candidate => candidate_bin(),
            Bin::Baseline => PathBuf::from(
                std::env::var("GG_BASELINE_BIN").expect("GG_BASELINE_BIN must be set"),
            ),
        };
        let host_path = std::env::var("PATH").unwrap_or_default();
        let out = Command::new(path)
            .args(args)
            .current_dir(&self.repo)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", format!("{}:{host_path}", self.bin_dir.display()))
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("FAKE_FORGE_STATE", &self.state)
            .env("FAKE_FORGE_REMOTE", &self.remote)
            .env("FAKE_FORGE_USER", "testuser")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output()
            .expect("failed to run gg");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let json = serde_json::from_str(&stdout).ok();
        if std::env::var_os("GG_DIFF_TRACE").is_some() {
            let calls = fs::read_to_string(self.state.join("log")).unwrap_or_default();
            println!(
                "[{bin:?}] gg {args:?} -> {}\nstdout: {}\nstderr: {}\nprovider log so far:\n{calls}",
                out.status.code().unwrap_or(-1),
                stdout.trim_end(),
                String::from_utf8_lossy(&out.stderr).trim_end()
            );
        }
        Outcome {
            code: out.status.code().unwrap_or(-1),
            signal: std::os::unix::process::ExitStatusExt::signal(&out.status),
            stdout,
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            json,
        }
    }

    /// The stack's GG-IDs, bottom first, read from the commits between `main` and the stack branch.
    pub fn stack_gg_ids(&self, stack_branch: &str) -> Vec<String> {
        let range = format!("main..refs/heads/{stack_branch}");
        let log = self.git(&["log", "--reverse", "--format=%B", &range]);
        log.lines()
            .filter_map(|l| l.strip_prefix("GG-ID: "))
            .map(|id| id.trim().to_string())
            .collect()
    }

    /// GG-IDs of remote entry branches that are no longer on the stack (e.g. a dropped commit),
    /// ordered by the subject of each branch's tip commit so the order does not depend on the
    /// random GG-IDs. Tip subjects must be distinct.
    pub fn orphan_gg_ids(&self, stack_branch: &str) -> Vec<String> {
        let on_stack = self.stack_gg_ids(stack_branch);
        let prefix = format!("refs/remotes/origin/{stack_branch}--");
        let mut orphans: Vec<(String, String)> = self
            .git(&[
                "for-each-ref",
                "--format=%(refname)%09%(contents:subject)",
                &format!("{prefix}*"),
            ])
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter_map(|(r, subject)| Some((subject.to_string(), r.strip_prefix(&prefix)?)))
            .filter(|(_, id)| !on_stack.iter().any(|s| s == id))
            .map(|(subject, id)| (subject, id.to_string()))
            .collect();
        orphans.sort();
        assert!(
            orphans.windows(2).all(|p| p[0].0 != p[1].0),
            "orphan entry branches share a tip subject: {orphans:?}"
        );
        orphans.into_iter().map(|(_, id)| id).collect()
    }

    /// Replace `.git/gg` with a checked-in fixture (`"<version>/<case>"`), the way an older `gg`
    /// left it. The fixture's `fixture.toml` lists the placeholder GG-IDs (`gg_ids`, in stack
    /// order) and placeholder commit ids (`[shas]`, placeholder -> git revision, which may name a
    /// placeholder GG-ID); both are rewritten to this world's real values. Returns those
    /// `(placeholder, real value)` replacements.
    pub fn install_gg_state(&self, fixture: &str) -> Vec<(String, String)> {
        let dir = fixtures_dir().join(fixture);
        let meta: toml::Value = toml::from_str(
            &fs::read_to_string(dir.join("fixture.toml"))
                .unwrap_or_else(|e| panic!("fixture {fixture}: fixture.toml: {e}")),
        )
        .expect("fixture.toml parses");
        let stack = meta["stack"].as_str().expect("fixture.toml: stack");
        let placeholders: Vec<String> = meta["gg_ids"]
            .as_array()
            .expect("fixture.toml: gg_ids")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let real = self.stack_gg_ids(stack);
        assert_eq!(
            placeholders.len(),
            real.len(),
            "fixture {fixture} expects {} stack commits, the world has {real:?}",
            placeholders.len()
        );
        let mut replacements: Vec<(String, String)> = placeholders.into_iter().zip(real).collect();
        let orphan_placeholders: Vec<String> = meta
            .get("orphan_gg_ids")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect())
            .unwrap_or_default();
        let orphans = self.orphan_gg_ids(stack);
        assert_eq!(
            orphan_placeholders.len(),
            orphans.len(),
            "fixture {fixture} expects orphan entry branches {orphan_placeholders:?}, the world has {orphans:?}"
        );
        replacements.extend(orphan_placeholders.into_iter().zip(orphans));
        let shas = meta["shas"].as_table().expect("fixture.toml: shas");
        for (placeholder, spec) in shas {
            let mut spec = spec.as_str().unwrap().to_string();
            for (from, to) in &replacements {
                spec = spec.replace(from, to);
            }
            let sha = sh(
                &self.repo,
                "git",
                &["rev-parse", "--verify", &format!("{spec}^{{commit}}")],
                &self.home,
            );
            replacements.push((placeholder.clone(), sha));
        }
        replacements.push((
            "@GIT_DIR@".to_string(),
            format!("{}/", self.repo.join(".git").display()),
        ));
        // The `origin` URL, which names the provider project in replaced-review follow-ups.
        replacements.push(("@ORIGIN@".to_string(), self.remote.display().to_string()));
        let target = self.repo.join(".git/gg");
        let _ = fs::remove_dir_all(&target);
        copy_tree(&dir.join("gg"), &target, &replacements);
        replacements
    }

    /// The fake forge's `prs.json`.
    pub fn forge(&self) -> Value {
        match fs::read_to_string(self.state.join("prs.json")) {
            Ok(s) => serde_json::from_str(&s).expect("prs.json"),
            Err(_) => json!({ "prs": {} }),
        }
    }

    /// Merge `patch` (an object) into the forge entry for PR/MR `number`.
    pub fn forge_edit(&self, number: u64, patch: Value) {
        let mut forge = self.forge();
        let entry = forge["prs"]
            .get_mut(number.to_string())
            .unwrap_or_else(|| panic!("no PR {number} in fake forge"));
        for (k, v) in patch.as_object().expect("patch must be an object") {
            entry[k] = v.clone();
        }
        fs::write(
            self.state.join("prs.json"),
            serde_json::to_string_pretty(&forge).unwrap(),
        )
        .unwrap();
    }

    /// Inject a failure for the fake forge: `{ prefix: { stderr, code, times } }`.
    pub fn inject_failure(&self, prefix: &str, stderr: &str, code: i32, times: u32) {
        let path = self.state.join("fail.json");
        let mut table: Value = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        table[prefix] = json!({ "stderr": stderr, "code": code, "times": times });
        fs::write(path, serde_json::to_string_pretty(&table).unwrap()).unwrap();
    }

    /// Like [`World::inject_failure`], for invocations whose argv also contains `contains`; the
    /// first `skip` matching invocations pass. A `prefix` starting with `git ` targets the git
    /// shim (e.g. `git push`).
    pub fn inject_failure_when(
        &self,
        prefix: &str,
        contains: &str,
        skip: u32,
        stderr: &str,
        code: i32,
        times: u32,
    ) {
        let path = self.state.join("fail.json");
        let mut table: Value = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        table[prefix] = json!({
            "stderr": stderr, "code": code, "times": times, "contains": contains, "skip": skip
        });
        fs::write(path, serde_json::to_string_pretty(&table).unwrap()).unwrap();
    }

    /// Run the fake forge CLI directly (`gh` or `glab`), as the forge UI would.
    pub fn forge_cli(&self, provider: FakeProvider, args: &[&str]) -> String {
        let tool = match provider {
            FakeProvider::GitHub => "gh",
            FakeProvider::GitLab => "glab",
        };
        let out = Command::new(self.bin_dir.join(tool))
            .args(args)
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("FAKE_FORGE_STATE", &self.state)
            .env("FAKE_FORGE_REMOTE", &self.remote)
            .env("FAKE_FORGE_USER", "testuser")
            .stdin(Stdio::null())
            .output()
            .expect("forge cli");
        assert!(
            out.status.success(),
            "{tool} {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Merge PR/MR `number` on the forge the way the web UI would (squash, branch kept).
    pub fn forge_merge(&self, provider: FakeProvider, number: u64) {
        let n = number.to_string();
        match provider {
            FakeProvider::GitHub => self.forge_cli(provider, &["pr", "merge", &n, "--squash"]),
            FakeProvider::GitLab => self.forge_cli(provider, &["mr", "merge", &n, "--squash"]),
        };
    }

    /// Set a project-level setting of the fake forge (`settings.json`).
    pub fn forge_setting(&self, key: &str, value: Value) {
        let path = self.state.join("settings.json");
        let mut table: Value = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        table[key] = value;
        fs::write(path, serde_json::to_string_pretty(&table).unwrap()).unwrap();
    }

    /// Every provider invocation since the last call (the log is drained).
    pub fn provider_calls(&self) -> Vec<String> {
        let path = self.state.join("log");
        let calls = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::write(&path, "");
        calls.lines().map(str::to_string).collect()
    }

    /// Remote mutations the fakes saw since the logs were last cleared, by class: `git_delete`
    /// (a recorded `git push` that deletes: `--delete` or a `:<ref>` refspec), `git_push` (every
    /// other recorded `git push`) and `forge` (log lines whose argv is a mutating form). Does not
    /// drain either log. Classes with no calls are absent.
    pub fn mutating_calls_by_class(&self) -> std::collections::BTreeMap<&'static str, usize> {
        let mutating = Regex::new(
            r"^(pr (create|edit|close|merge|comment|ready|review)|mr (create|update|close|merge|note)|stack link|api( \S+)* (-X|--method) (POST|PATCH|PUT|DELETE))( |$)",
        )
        .unwrap();
        let forge = fs::read_to_string(self.state.join("log")).unwrap_or_default();
        let git = fs::read_to_string(self.state.join("git-log")).unwrap_or_default();
        let mut classes = std::collections::BTreeMap::new();
        let mut bump = |class: &'static str| *classes.entry(class).or_insert(0) += 1;
        for _ in forge.lines().filter(|l| mutating.is_match(l)) {
            bump("forge");
        }
        for line in git.lines() {
            let deletes = line
                .split_whitespace()
                .any(|a| a == "--delete" || (a.starts_with(':') && a.len() > 1));
            bump(if deletes { "git_delete" } else { "git_push" });
        }
        classes
    }

    fn remote_refs(&self) -> Vec<(String, String)> {
        self.remote_git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(r, o)| (r.to_string(), o.to_string()))
            .collect()
    }
}

/// Copy `from` into `to`, applying `replacements` to every file's text.
fn copy_tree(from: &Path, to: &Path, replacements: &[(String, String)]) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest, replacements);
        } else {
            let mut text = fs::read_to_string(entry.path()).unwrap();
            for (placeholder, value) in replacements {
                text = text.replace(placeholder, value);
            }
            fs::write(dest, text).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------
// Normalisation
// ---------------------------------------------------------------------------

/// Replaces values that legitimately differ between two runs of the same binary.
/// Identifiers are numbered by first appearance, so the walk order must be stable.
struct Normaliser {
    roots: Vec<String>,
    gg_id: Regex,
    op_id: Regex,
    timestamp: Regex,
    sha: Regex,
    seen_gg: Vec<String>,
    seen_sha: Vec<String>,
    seen_op: Vec<String>,
}

impl Normaliser {
    fn new(roots: Vec<String>) -> Self {
        Normaliser {
            roots,
            gg_id: Regex::new(r"\bc-[0-9a-f]{7}\b").unwrap(),
            op_id: Regex::new(r"\bop_\d+_[0-9a-f]+\b").unwrap(),
            timestamp: Regex::new(
                r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?",
            )
            .unwrap(),
            sha: Regex::new(r"\b[0-9a-f]{40}\b|\b[0-9a-f]{7}\b").unwrap(),
            seen_gg: vec![],
            seen_sha: vec![],
            seen_op: vec![],
        }
    }

    fn number(seen: &mut Vec<String>, key: &str) -> usize {
        match seen.iter().position(|k| k == key) {
            Some(i) => i,
            None => {
                seen.push(key.to_string());
                seen.len() - 1
            }
        }
    }

    fn string(&mut self, s: &str) -> String {
        let mut s = s.to_string();
        for root in &self.roots {
            s = s.replace(root.as_str(), "<root>");
        }
        s = self.timestamp.replace_all(&s, "<ts>").into_owned();
        let seen = &mut self.seen_op;
        s = self
            .op_id
            .replace_all(&s, |c: &regex::Captures| {
                format!("<op:{}>", Self::number(seen, &c[0]))
            })
            .into_owned();
        let seen = &mut self.seen_gg;
        s = self
            .gg_id
            .replace_all(&s, |c: &regex::Captures| {
                format!("<gg:{}>", Self::number(seen, &c[0]))
            })
            .into_owned();
        let seen = &mut self.seen_sha;
        // Short and full forms of one commit share a number (keyed by the 7-char prefix).
        self.sha
            .replace_all(&s, |c: &regex::Captures| {
                format!("<sha:{}>", Self::number(seen, &c[0][..7]))
            })
            .into_owned()
    }

    fn value(&mut self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.string(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.value(x)).collect()),
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, x)| (self.string(k), self.value(x)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

pub fn snapshot(w: &World, o: &Outcome) -> Observed {
    let mut roots = vec![w.root.path().display().to_string()];
    if let Ok(c) = w.root.path().canonicalize() {
        roots.push(c.display().to_string());
    }
    roots.dedup();
    let mut n = Normaliser::new(roots);
    // Forge first (PRs in number order), then JSON: numbering follows the forge, so a flow whose
    // JSON differs from the baseline does not renumber every other identifier.
    let forge = n.value(&w.forge());
    let json = o.json.as_ref().map(|j| n.value(j));
    let mut refs = w.remote_refs();
    // Ref names embed random GG-IDs; order by already-numbered IDs so numbering stays stable.
    let gg_id = n.gg_id.clone();
    refs.sort_by_key(|(name, _)| {
        let ranks: Vec<usize> = gg_id
            .find_iter(name)
            .map(|m| {
                n.seen_gg
                    .iter()
                    .position(|k| k == m.as_str())
                    .unwrap_or(usize::MAX)
            })
            .collect();
        (
            gg_id.replace_all(name, "").into_owned(),
            ranks,
            name.clone(),
        )
    });
    let remote_refs = refs
        .into_iter()
        .map(|(r, sha)| (n.string(&r), n.string(&sha)))
        .collect();
    Observed {
        code: o.code,
        json,
        forge,
        remote_refs,
    }
}

// ---------------------------------------------------------------------------
// Expected differences
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Intended,
    KnownRegression,
}

#[derive(Debug, Clone)]
pub struct Difference {
    pub flow: String,
    pub kind: Kind,
    pub reason: Option<String>,
    pub audit: Option<String>,
    pub fields: Option<Vec<String>>,
}

/// Parse `expected-differences.toml`; unknown flow names are an error.
pub fn parse_expected(text: &str, known_flows: &[&str]) -> Result<Vec<Difference>, String> {
    let doc: toml::Table = text.parse().map_err(|e| format!("invalid toml: {e}"))?;
    let mut out = Vec::new();
    let entries = match doc.get("difference") {
        None => return Ok(out),
        Some(toml::Value::Array(a)) => a,
        Some(_) => return Err("`difference` must be an array of tables".into()),
    };
    for (i, entry) in entries.iter().enumerate() {
        let t = entry
            .as_table()
            .ok_or_else(|| format!("difference #{i} is not a table"))?;
        for k in t.keys() {
            if !["flow", "kind", "reason", "audit", "fields"].contains(&k.as_str()) {
                return Err(format!("difference #{i}: unknown key `{k}`"));
            }
        }
        let text = |key: &str| t.get(key).and_then(|v| v.as_str()).map(str::to_string);
        let flow = text("flow").ok_or_else(|| format!("difference #{i}: missing `flow`"))?;
        if !known_flows.contains(&flow.as_str()) {
            return Err(format!("difference #{i}: unknown flow `{flow}`"));
        }
        let kind = match text("kind").as_deref() {
            Some("intended") => Kind::Intended,
            Some("known-regression") => Kind::KnownRegression,
            other => {
                return Err(format!(
                    "difference #{i} ({flow}): `kind` must be \"intended\" or \"known-regression\", got {other:?}"
                ))
            }
        };
        let fields = match t.get("fields") {
            None => None,
            Some(toml::Value::Array(a)) => Some(
                a.iter()
                    .map(|v| {
                        v.as_str().map(str::to_string).ok_or_else(|| {
                            format!("difference #{i} ({flow}): `fields` must be strings")
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Some(_) => {
                return Err(format!(
                    "difference #{i} ({flow}): `fields` must be an array"
                ))
            }
        };
        out.push(Difference {
            flow,
            kind,
            reason: text("reason"),
            audit: text("audit"),
            fields,
        });
    }
    Ok(out)
}

fn collect_diffs(a: &Value, b: &Value, path: &str, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keys: std::collections::BTreeSet<_> = x.keys().chain(y.keys()).collect();
            for k in keys {
                let p = format!("{path}/{}", k.replace('~', "~0").replace('/', "~1"));
                match (x.get(k), y.get(k)) {
                    (Some(l), Some(r)) => collect_diffs(l, r, &p, out),
                    (l, r) => out.push(format!("{p}: baseline={l:?} candidate={r:?}")),
                }
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (l, r)) in x.iter().zip(y).enumerate() {
                collect_diffs(l, r, &format!("{path}/{i}"), out);
            }
        }
        _ if a == b => {}
        _ => out.push(format!("{path}: baseline={a} candidate={b}")),
    }
}

/// Remove the excluded pointers from `v`, so a key present on one side only is also ignored.
fn with_excluded(v: &Value, pointers: &[String]) -> Value {
    let mut v = v.clone();
    for p in pointers {
        let Some((parent, key)) = p.rsplit_once('/') else {
            continue;
        };
        let key = key.replace("~1", "/").replace("~0", "~");
        match v.pointer_mut(parent) {
            Some(Value::Object(m)) => {
                m.remove(&key);
            }
            Some(Value::Array(a)) => {
                if let Some(slot) = key.parse::<usize>().ok().and_then(|i| a.get_mut(i)) {
                    *slot = Value::Null;
                }
            }
            _ => {}
        }
    }
    v
}

/// Decide whether `flow` passes given the two observations and the expected differences.
pub fn evaluate(
    flow: &str,
    baseline: &Observed,
    candidate: &Observed,
    expected: &[Difference],
) -> Result<(), String> {
    let (b, c) = (
        serde_json::to_value(baseline).unwrap(),
        serde_json::to_value(candidate).unwrap(),
    );
    let entries: Vec<&Difference> = expected.iter().filter(|d| d.flow == flow).collect();
    if b == c {
        if let Some(e) = entries.first() {
            return Err(match e.kind {
                Kind::KnownRegression => format!(
                    "flow `{flow}` now matches the baseline: remove its known-regression entry from expected-differences.toml"
                ),
                Kind::Intended => format!(
                    "flow `{flow}` now matches the baseline: its intended entry is stale, remove it from expected-differences.toml"
                ),
            });
        }
        return Ok(());
    }
    let mut raw = Vec::new();
    collect_diffs(&b, &c, "", &mut raw);
    // An entry with `fields` whose pointers no longer differ is stale.
    let mut stale = Vec::new();
    let mut excluded: Vec<String> = Vec::new();
    let mut whole_flow = false;
    for e in &entries {
        match &e.fields {
            Some(f) => {
                excluded.extend(f.iter().cloned());
                let dead: Vec<&String> = f
                    .iter()
                    .filter(|p| {
                        !raw.iter().any(|d| {
                            let path = d.split(": ").next().unwrap_or(d);
                            path == p.as_str()
                                || path.starts_with(&format!("{p}/"))
                                || p.starts_with(&format!("{path}/"))
                        })
                    })
                    .collect();
                if !dead.is_empty() {
                    stale.push(format!(
                        "flow `{flow}`: expected-differences pointers {dead:?} no longer differ from the baseline; narrow the entry"
                    ));
                }
            }
            None => whole_flow = true,
        }
    }
    if !stale.is_empty() {
        return Err(stale.join("\n"));
    }
    if whole_flow {
        return Ok(());
    }
    let mut diffs = Vec::new();
    collect_diffs(
        &with_excluded(&b, &excluded),
        &with_excluded(&c, &excluded),
        "",
        &mut diffs,
    );
    if diffs.is_empty() {
        return Ok(());
    }
    Err(format!(
        "flow `{flow}` differs from the baseline ({} unexplained difference(s)):\n  {}\nFix the regression, or record it in expected-differences.toml with a reason.",
        diffs.len(),
        diffs.join("\n  ")
    ))
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

/// Run `flow` against both binaries (GitHub fake) and compare. See [`run_flow_with`].
pub fn run_flow(name: &str, flow: fn(&World, Bin) -> Observed) {
    run_flow_with(name, FakeProvider::GitHub, flow)
}

pub fn run_flow_with(name: &str, provider: FakeProvider, flow: fn(&World, Bin) -> Observed) {
    let known = crate::all_flow_names();
    assert!(
        known.contains(&name),
        "flow `{name}` is not registered in main.rs::all_flow_names"
    );
    let expected = parse_expected(EXPECTED_DIFFERENCES, &known).expect("expected-differences.toml");
    if std::env::var_os("GG_BASELINE_BIN").is_none() {
        if std::env::var_os("GG_REQUIRE_BASELINE").is_some() {
            panic!("GG_BASELINE_BIN is unset but GG_REQUIRE_BASELINE demands a baseline binary");
        }
        println!("skipped: GG_BASELINE_BIN unset");
        return;
    }
    let baseline = flow(&World::new(provider), Bin::Baseline);
    let candidate = flow(&World::new(provider), Bin::Candidate);
    if std::env::var_os("GG_DIFF_DUMP").is_some() {
        println!(
            "{name} (candidate):\n{}",
            serde_json::to_string_pretty(&candidate).unwrap()
        );
    }
    if let Err(msg) = evaluate(name, &baseline, &candidate, &expected) {
        panic!("{msg}");
    }
}

/// Create stack `feat` with `n` commits (files a, b, c, ...) and sync it.
pub fn synced_n(w: &World, b: Bin, provider: FakeProvider, n: usize) {
    w.gg(b, &["co", "feat"]).ok("gg co feat");
    for i in 0..n {
        let x = ((b'a' + i as u8) as char).to_string();
        w.commit(&x, &format!("Add {x}"));
    }
    let _ = provider;
    w.gg(b, &["sync", "--json"]).ok("first sync");
}

/// Turn on GitHub stacks integration in gg's config and make the fake forge a
/// GitHub native stack, then create stack `feat` with `n` commits and sync it.
/// Shared by the differential native-stack flows and the native-stack crash flow.
pub fn native_synced(w: &World, b: Bin, n: usize) {
    let path = w.repo.join(".git/gg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["defaults"]["github"]["stacks_integration"] = json!("auto");
    fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    w.forge_setting("native_stacks", json!(true));
    synced_n(w, b, FakeProvider::GitHub, n);
}

/// Probe s9 V1 setup: a synced 4-stack `feat` unstacked at entry 3, the top lower entry amended
/// and the lower stack synced, then `gg co feat-2` (the upper stack, never synced on its own).
/// The next `gg sync` replaces the upper entries' reviews: it creates new ones, then comments on
/// and closes the old ones. Shared by the differential flow
/// `sync_upper_after_unstack_and_amend_lower` and the crash flows that reach that comment and
/// close.
pub fn upper_after_unstack_and_amend_lower(w: &World, b: Bin) {
    w.gg(b, &["co", "feat"]).ok("gg co feat");
    for x in ["a", "b", "c", "d"] {
        w.commit(x, &format!("Add {x}"));
    }
    w.gg(b, &["sync", "--json"]).ok("first sync");
    w.gg(b, &["unstack", "-t", "3", "--no-tui", "--json"])
        .ok("gg unstack");
    w.gg(b, &["co", "feat"]).ok("gg co feat");
    w.write("b", "b\nmore\n");
    w.git(&["add", "-A"]);
    w.gg(b, &["sc", "-a"]).ok("gg sc -a");
    w.gg(b, &["sync", "--json"]).ok("sync lower");
    w.gg(b, &["co", "feat-2"]).ok("gg co feat-2");
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: &[&str] = &["flow_a", "flow_b"];

    fn observed(code: i32, json: Value) -> Observed {
        Observed {
            code,
            json: Some(json),
            forge: json!({}),
            remote_refs: BTreeMap::new(),
        }
    }

    fn expected(text: &str) -> Vec<Difference> {
        parse_expected(text, KNOWN).unwrap()
    }

    #[test]
    fn normaliser_masks_run_specific_values() {
        let run = |sha: &str, id: &str, ts: &str, op: &str, root: &str| {
            let mut n = Normaliser::new(vec![root.to_string()]);
            n.value(&json!({
                "sha": sha,
                "full": format!("{sha}012345678901234567890123456789012"),
                "branch": format!("testuser/feat--{id}"),
                "at": ts,
                "op": op,
                "path": format!("{root}/repo"),
                "url": "https://github.com/test/repo/pull/101",
            }))
        };
        let a = run(
            "abc1234",
            "c-1111111",
            "2024-01-02T03:04:05Z",
            "op_1700000000000_aaaa",
            "/tmp/x",
        );
        let b = run(
            "def5678",
            "c-2222222",
            "2025-06-07T08:09:10.123+02:00",
            "op_1800000000000_bbbb",
            "/var/y",
        );
        assert_eq!(a, b);
        // The short form and the full form of the same commit share a number.
        assert_eq!(a["sha"], "<sha:0>");
        assert_eq!(a["full"], "<sha:0>");
        assert_eq!(a["branch"], "testuser/feat--<gg:0>");
        assert_eq!(a["path"], "<root>/repo");
        // PR URLs are kept.
        assert_eq!(a["url"], "https://github.com/test/repo/pull/101");
    }

    #[test]
    fn normaliser_distinguishes_different_commits() {
        let mut n = Normaliser::new(vec![]);
        let v = n.value(&json!(["abc1234", "def5678", "abc1234"]));
        assert_eq!(v, json!(["<sha:0>", "<sha:1>", "<sha:0>"]));
    }

    #[test]
    fn parse_expected_rejects_unknown_flow_and_bad_kind() {
        let err = parse_expected(
            "[[difference]]\nflow = \"nope\"\nkind = \"intended\"\n",
            KNOWN,
        )
        .unwrap_err();
        assert!(err.contains("unknown flow `nope`"), "{err}");
        let err = parse_expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"maybe\"\n",
            KNOWN,
        )
        .unwrap_err();
        assert!(err.contains("`kind`"), "{err}");
        let err = parse_expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"intended\"\nbogus = 1\n",
            KNOWN,
        )
        .unwrap_err();
        assert!(err.contains("unknown key `bogus`"), "{err}");
    }

    #[test]
    fn parse_expected_reads_optional_fields() {
        let d = expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"known-regression\"\nreason = \"r\"\naudit = \"A1\"\nfields = [\"/json/x\"]\n",
        );
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, Kind::KnownRegression);
        assert_eq!(d[0].reason.as_deref(), Some("r"));
        assert_eq!(d[0].audit.as_deref(), Some("A1"));
        assert_eq!(d[0].fields.as_deref(), Some(&["/json/x".to_string()][..]));
        assert!(expected("").is_empty());
    }

    #[test]
    fn matching_flow_without_entries_passes() {
        let o = observed(0, json!({"x": 1}));
        assert!(evaluate("flow_a", &o, &o.clone(), &[]).is_ok());
    }

    #[test]
    fn differing_flow_without_entry_fails_with_pointer() {
        let err = evaluate(
            "flow_a",
            &observed(0, json!({"x": 1})),
            &observed(0, json!({"x": 2})),
            &[],
        )
        .unwrap_err();
        assert!(err.contains("/json/x"), "{err}");
    }

    #[test]
    fn entry_for_another_flow_does_not_apply() {
        let d = expected("[[difference]]\nflow = \"flow_b\"\nkind = \"intended\"\n");
        assert!(evaluate(
            "flow_a",
            &observed(0, json!({"x": 1})),
            &observed(0, json!({"x": 2})),
            &d
        )
        .is_err());
    }

    #[test]
    fn entry_without_fields_covers_the_whole_flow() {
        let d = expected("[[difference]]\nflow = \"flow_a\"\nkind = \"known-regression\"\n");
        assert!(evaluate(
            "flow_a",
            &observed(0, json!({"x": 1})),
            &observed(1, json!({"x": 2})),
            &d
        )
        .is_ok());
    }

    #[test]
    fn entry_with_fields_excludes_only_those_pointers() {
        let d = expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"intended\"\nfields = [\"/json/x\"]\n",
        );
        let base = observed(0, json!({"x": 1, "y": 1}));
        assert!(evaluate("flow_a", &base, &observed(0, json!({"x": 2, "y": 1})), &d).is_ok());
        let err = evaluate("flow_a", &base, &observed(0, json!({"x": 2, "y": 2})), &d).unwrap_err();
        assert!(
            err.contains("/json/y") && !err.contains("/json/x:"),
            "{err}"
        );
    }

    #[test]
    fn known_regression_that_now_matches_must_be_removed() {
        let d = expected("[[difference]]\nflow = \"flow_a\"\nkind = \"known-regression\"\n");
        let o = observed(0, json!({"x": 1}));
        let err = evaluate("flow_a", &o, &o.clone(), &d).unwrap_err();
        assert!(err.contains("remove"), "{err}");
    }

    #[test]
    fn intended_entry_that_fully_matches_is_stale() {
        let d = expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"intended\"\nfields = [\"/json/x\"]\n",
        );
        let o = observed(0, json!({"x": 1}));
        let err = evaluate("flow_a", &o, &o.clone(), &d).unwrap_err();
        assert!(err.contains("stale"), "{err}");
    }

    #[test]
    fn entry_with_fields_that_no_longer_differ_is_stale() {
        let d = expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"intended\"\nfields = [\"/json/x\"]\n",
        );
        // The flow still differs, but only outside the entry's pointers.
        let err = evaluate(
            "flow_a",
            &observed(0, json!({"x": 1, "y": 1})),
            &observed(0, json!({"x": 1, "y": 2})),
            &d,
        )
        .unwrap_err();
        assert!(err.contains("narrow the entry"), "{err}");
    }

    #[test]
    fn every_listed_pointer_must_still_differ() {
        let d = expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"known-regression\"\nfields = [\"/json/x\", \"/json/y\"]\n",
        );
        // Only x differs: y is a stale pointer and is named.
        let err = evaluate(
            "flow_a",
            &observed(0, json!({"x": 1, "y": 1})),
            &observed(0, json!({"x": 2, "y": 1})),
            &d,
        )
        .unwrap_err();
        assert!(
            err.contains("/json/y") && !err.contains("\"/json/x\""),
            "{err}"
        );
        // Both differ: fine.
        assert!(evaluate(
            "flow_a",
            &observed(0, json!({"x": 1, "y": 1})),
            &observed(0, json!({"x": 2, "y": 2})),
            &d
        )
        .is_ok());
    }

    #[test]
    fn entry_with_fields_ignores_keys_present_on_one_side_only() {
        let d = expected(
            "[[difference]]\nflow = \"flow_a\"\nkind = \"known-regression\"\nfields = [\"/json/error\"]\n",
        );
        let base = observed(0, json!({"x": 1}));
        let cand = observed(0, json!({"x": 1, "error": "boom"}));
        assert!(evaluate("flow_a", &base, &cand, &d).is_ok());
    }

    #[test]
    fn checked_in_expected_differences_parse() {
        parse_expected(EXPECTED_DIFFERENCES, &crate::all_flow_names()).unwrap();
    }
}
