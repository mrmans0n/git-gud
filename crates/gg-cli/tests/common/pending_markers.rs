//! Read sync's review creation intents and replaced-review follow-ups (keyed
//! by GG-ID), Land's direct merge attempt and its GitLab landing requests out
//! of a `config.json` value in the per-stack shape v0.10.13 stored them in
//! (`stacks.<stack>.review_creation_intents` / `.replacement_followups` /
//! `.direct_merge_attempt` / `.gitlab_landing_attempt` /
//! `.gitlab_merge_train_queue_attempt`). gg keeps them in the
//! `pending_remote_changes` journal; a legacy marker a test wrote (and gg has
//! not rewritten yet) is added unless the journal already holds its entry,
//! which is how gg loads it.
//!
//! Each returns `null` when the stack has none, as the field was absent then.

use serde_json::{json, Map, Value};

/// The journal entries of `kind` owned by `stack`, by GG-ID.
fn journal<'a>(
    config: &'a Value,
    kind: &'a str,
    stack: &'a str,
) -> impl Iterator<Item = (String, &'a Value)> + 'a {
    config["pending_remote_changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |change| change["kind"] == kind && change["stack"] == stack)
        .map(|change| {
            (
                change["target"]["gg_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                change,
            )
        })
}

/// `markers` plus the legacy markers of `field` the journal does not hold.
fn with_legacy(config: &Value, stack: &str, field: &str, mut markers: Map<String, Value>) -> Value {
    for (gg_id, legacy) in config["stacks"][stack][field]
        .as_object()
        .into_iter()
        .flatten()
    {
        markers
            .entry(gg_id.clone())
            .or_insert_with(|| legacy.clone());
    }
    if markers.is_empty() {
        Value::Null
    } else {
        Value::Object(markers)
    }
}

/// The review creation intents of `stack`, by GG-ID.
pub fn review_creation_intents(config: &Value, stack: &str) -> Value {
    let intents = journal(config, "review_creation", stack)
        .map(|(gg_id, change)| {
            let mut intent = json!({
                "source_branch": change["target"]["source_branch"],
                "target_branch": change["target"]["target_branch"],
                "origin_operation_id": change["source_operation_id"],
            });
            if !change["target"]["replaces"].is_null() {
                intent["replaces"] = change["target"]["replaces"].clone();
            }
            if !change["expected"]["head_sha"].is_null() {
                intent["head_sha"] = change["expected"]["head_sha"].clone();
            }
            (gg_id, intent)
        })
        .collect();
    with_legacy(config, stack, "review_creation_intents", intents)
}

/// The replaced-review follow-ups of `stack`, by GG-ID, with the phase
/// rebuilt from the entry's step and state.
pub fn replacement_followups(config: &Value, stack: &str) -> Value {
    let followups = journal(config, "replacement_followup", stack)
        .map(|(gg_id, change)| {
            let target = &change["target"];
            let phase = match (target["step"].as_str(), change["state"].as_str()) {
                (Some("comment"), Some("planned")) => "comment_pending",
                (Some("comment"), Some("attempted")) => "comment_attempted",
                (Some("close"), Some("planned")) => "close_pending",
                (Some("close"), Some("attempted")) => "close_attempted",
                other => panic!("unexpected follow-up step and state {other:?}: {change}"),
            };
            let followup = json!({
                "provider": target["provider"],
                "project": target["project"],
                "old": target["old"],
                "replacement_number": target["replacement_number"],
                "replacement_url": target["replacement_url"],
                "replacement_source": target["replacement_source"],
                "replacement_target": target["replacement_target"],
                "operation_id": change["source_operation_id"],
                "phase": phase,
            });
            (gg_id, followup)
        })
        .collect();
    with_legacy(config, stack, "replacement_followups", followups)
}

/// The direct merge attempt of `stack`: its journal entry rebuilt into the
/// v0.10.13 shape, else the legacy field a test wrote.
pub fn direct_merge_attempt(config: &Value, stack: &str) -> Value {
    let journaled = config["pending_remote_changes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|change| change["kind"] == "direct_merge" && change["stack"] == stack);
    match journaled {
        Some(change) => {
            let target = &change["target"];
            json!({
                "provider": target["provider"],
                "number": target["number"],
                "url": target["url"],
                "source_branch": target["source_branch"],
                "head_sha": change["expected"]["head_sha"],
                "target_branch": target["target_branch"],
                "operation_id": change["source_operation_id"],
            })
        }
        None => config["stacks"][stack]["direct_merge_attempt"].clone(),
    }
}

/// The journal kind that holds each v0.10.13 GitLab landing field.
fn gitlab_kind(field: &str) -> &'static str {
    match field {
        "gitlab_landing_attempt" => "gitlab_landing",
        "gitlab_merge_train_queue_attempt" => "gitlab_train_queue",
        other => panic!("not a GitLab landing field: {other}"),
    }
}

/// The GitLab landing request of `stack` held in v0.10.13's `field`: its
/// journal entry rebuilt into that shape, else the legacy field a test wrote.
fn gitlab_slot(config: &Value, stack: &str, field: &str) -> Value {
    let kind = gitlab_kind(field);
    let journaled = config["pending_remote_changes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|change| change["kind"] == kind && change["stack"] == stack);
    let Some(change) = journaled else {
        return config["stacks"][stack][field].clone();
    };
    let target = &change["target"];
    let mut slot = json!({
        "mr_number": target["mr_number"],
        "action": target["action"],
        "operation_id": change["source_operation_id"],
        "state": if target["handoff"] == "completed" { "completed" } else { "attempted" },
    });
    for (key, value) in [
        ("target_project_id", &target["target_project_id"]),
        ("source_project_id", &target["source_project_id"]),
        ("source_branch", &target["source_branch"]),
        ("source_oid", &change["expected"]["source_oid"]),
        ("target_branch", &target["target_branch"]),
        ("pipeline_id", &target["pipeline_id"]),
    ] {
        if !value.is_null() {
            slot[key] = value.clone();
        }
    }
    slot
}

/// The squash update, pipeline creation or auto-merge queue of `stack`
/// (v0.10.13's `gitlab_landing_attempt`).
pub fn gitlab_landing_attempt(config: &Value, stack: &str) -> Value {
    gitlab_slot(config, stack, "gitlab_landing_attempt")
}

/// The merge-train queue or requeue of `stack` (v0.10.13's
/// `gitlab_merge_train_queue_attempt`).
pub fn gitlab_merge_train_queue_attempt(config: &Value, stack: &str) -> Value {
    gitlab_slot(config, stack, "gitlab_merge_train_queue_attempt")
}

/// Replace the GitLab landing request of `stack` held in v0.10.13's `field`
/// (`gitlab_landing_attempt` or `gitlab_merge_train_queue_attempt`) with
/// `slot`, in that shape, as a test edits a marker gg wrote: the journal
/// entry goes and `slot` is written as the legacy field, which gg journals
/// again when it loads the config.
pub fn replace_gitlab_slot(config: &mut Value, stack: &str, field: &str, slot: Value) {
    let kind = gitlab_kind(field);
    if let Some(changes) = config["pending_remote_changes"].as_array_mut() {
        changes.retain(|change| change["kind"] != kind || change["stack"] != stack);
    }
    config["stacks"][stack][field] = slot;
}
