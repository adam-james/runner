//! What differs between two agent versions, to review before approving a
//! schedule for the new one.
use std::collections::BTreeSet;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{oci::Reference, service::VersionChange};

/// Everything that differs between two agent definitions' snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Diff {
    /// The agent's own settings, e.g. its model.
    pub settings: Vec<FieldChange>,
    /// The providers and tools that were added, removed or changed.
    pub components: Vec<ComponentChange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldChange {
    pub field: String,
    /// `None` if it wasn't there, as for `to`.
    pub from: Option<Value>,
    pub to: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComponentChange {
    /// `provider` or `tool`.
    pub kind: String,
    pub name: String,
    /// `None` if it was added, and `to` if it was removed.
    pub from: Option<File>,
    pub to: Option<File>,
    /// What else differs: what it can reach, its limits and its path.
    pub fields: Vec<FieldChange>,
}

/// A component's file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub digest: Option<String>,
    /// The release it was installed from, e.g. `ghcr.io/owner/tool:1.0.0`;
    /// `None` for one built locally, or not known to be from a release.
    pub source: Option<String>,
}

/// How snapshot `new` differs from `old`. `source` names the release a file
/// came from, by its digest.
pub fn diff(
    old: &Value,
    new: &Value,
    source: impl Fn(&str) -> Result<Option<String>>,
) -> Result<Diff> {
    let empty = Map::new();
    let object = |value: &'_ Value| value.as_object().cloned().unwrap_or_default();
    let (old, new) = (object(old), object(new));
    let file = |component: &Map<String, Value>| -> Result<File> {
        let digest = component.get("digest").and_then(Value::as_str);
        Ok(File {
            digest: digest.map(String::from),
            source: digest.map(&source).transpose()?.flatten(),
        })
    };

    let (before, after) = (components(&old), components(&new));
    let mut changed = Vec::new();
    // Providers sort before tools.
    let keys: BTreeSet<_> = before.iter().chain(&after).map(|(key, _)| key).collect();
    for key in keys {
        let find = |all: &[(Key, Map<String, Value>)]| {
            all.iter().find(|(k, _)| k == key).map(|(_, c)| c.clone())
        };
        let (from, to) = (find(&before), find(&after));
        if from == to {
            continue;
        }
        changed.push(ComponentChange {
            kind: key.0.into(),
            name: key.1.clone(),
            fields: field_changes(
                from.as_ref().unwrap_or(&empty),
                to.as_ref().unwrap_or(&empty),
                &["kind", "name", "digest"],
            ),
            from: from.as_ref().map(&file).transpose()?,
            to: to.as_ref().map(&file).transpose()?,
        });
    }
    Ok(Diff {
        settings: field_changes(&old, &new, &["agent", "provider", "tools"]),
        components: changed,
    })
}

type Key = (&'static str, String);

fn components(definition: &Map<String, Value>) -> Vec<(Key, Map<String, Value>)> {
    let provider = definition.get("provider").map(|c| ("provider", c));
    let tools = definition.get("tools").and_then(Value::as_array);
    provider
        .into_iter()
        .chain(tools.into_iter().flatten().map(|c| ("tool", c)))
        .filter_map(|(kind, component)| {
            let component = component.as_object()?;
            let name = component.get("name")?.as_str()?;
            Some(((kind, name.to_string()), component.clone()))
        })
        .collect()
}

fn field_changes(
    old: &Map<String, Value>,
    new: &Map<String, Value>,
    except: &[&str],
) -> Vec<FieldChange> {
    let fields: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    fields
        .into_iter()
        .filter(|field| !except.contains(&field.as_str()) && old.get(*field) != new.get(*field))
        .map(|field| FieldChange {
            field: field.clone(),
            from: old.get(field).cloned(),
            to: new.get(field).cloned(),
        })
        .collect()
}

/// `changes`, for a person to review.
pub fn render(changes: &[VersionChange]) -> String {
    let mut out = String::new();
    for change in changes {
        out += &format!("{} changed since it was approved:\n", change.agent);
        let Some(diff) = &change.diff else {
            out += &format!(
                "  Can't say how: its definition then or now isn't stored ({} -> {})\n",
                change.from.as_deref().unwrap_or("none"),
                change.to.as_deref().unwrap_or("none"),
            );
            continue;
        };
        for field in &diff.settings {
            out += &format!("  {}\n", describe(field));
        }
        let label = |c: &ComponentChange| match c.kind.as_str() {
            "tool" => c.name.clone(),
            kind => format!("{kind} {}", c.name),
        };
        let width = diff.components.iter().map(|c| label(c).len()).max();
        let mut only_files = diff.settings.is_empty();
        for component in &diff.components {
            let (what, file_changed) = match (&component.from, &component.to) {
                (Some(from), Some(to)) if from.digest != to.digest => (
                    format!(
                        "{}  (file {} -> {})",
                        versions(from, to),
                        short(from),
                        short(to)
                    ),
                    true,
                ),
                (None, Some(to)) => (
                    format!("added, {}  (file {})", version(to), short(to)),
                    false,
                ),
                (Some(from), None) => (format!("removed, {}", version(from)), false),
                _ => ("same file".into(), false),
            };
            out += &format!(
                "  {:width$}  {what}\n",
                label(component),
                width = width.unwrap_or_default()
            );
            only_files &= file_changed;
            if component.to.is_none() {
                continue;
            }
            for field in &component.fields {
                // An installed file is named after its digest, so its path
                // changes with it.
                if field.field == "path" && (file_changed || component.from.is_none()) {
                    continue;
                }
                // For an added one, only what it was given.
                if component.from.is_none() && is_unset(field.to.as_ref()) {
                    continue;
                }
                only_files = false;
                out += &format!("    {}\n", describe(field));
            }
        }
        if only_files {
            out += "  Nothing else changed: same access, limits, prompt and model.\n";
        }
    }
    // Paths, hosts and imports come from the config and the components.
    host::install::printable(&out)
}

fn is_unset(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(fields)) => fields.is_empty(),
        _ => false,
    }
}

fn describe(change: &FieldChange) -> String {
    let field = &change.field;
    if field == "system_prompt_sha256" {
        return "system_prompt: changed (only its hash is kept, so not how)".into();
    }
    let show = |value: &Option<Value>| match value {
        None | Some(Value::Null) => "unset".to_string(),
        Some(value) => value.to_string(),
    };
    if let (Some(Value::Array(from)), Some(Value::Array(to))) = (&change.from, &change.to) {
        let only_in = |these: &[Value], those: &[Value], verb: &str| {
            let items: Vec<_> = these
                .iter()
                .filter(|item| !those.contains(item))
                .map(Value::to_string)
                .collect();
            (!items.is_empty()).then(|| format!("{verb} {}", items.join(", ")))
        };
        let parts: Vec<_> = only_in(to, from, "added")
            .into_iter()
            .chain(only_in(from, to, "removed"))
            .collect();
        if !parts.is_empty() {
            return format!("{field}: {}", parts.join("; "));
        }
    }
    match &change.from {
        None if !is_unset(change.to.as_ref()) => format!("{field}: {}", show(&change.to)),
        _ => format!("{field}: {} -> {}", show(&change.from), show(&change.to)),
    }
}

fn tag(file: &File) -> Option<String> {
    let reference = Reference::parse(file.source.as_deref()?).ok()?;
    reference.tag().map(String::from)
}

fn version(file: &File) -> String {
    tag(file)
        .or_else(|| file.source.clone())
        .unwrap_or_else(|| "no version".into())
}

/// Only the version numbers if both are releases of the same tool.
fn versions(from: &File, to: &File) -> String {
    let repository = |file: &File| {
        let source = file.source.as_deref()?;
        let tag = tag(file)?;
        let end = source.find(&format!(":{tag}"))?;
        Some(source[..end].to_string())
    };
    match (&from.source, &to.source) {
        (None, None) => "no version".into(),
        (Some(old), Some(new))
            if repository(from).is_none() || repository(from) != repository(to) =>
        {
            format!("{old} -> {new}")
        }
        _ => format!("{} -> {}", version(from), version(to)),
    }
}

fn short(file: &File) -> String {
    let digest = file.digest.as_deref().unwrap_or("unknown");
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    hex.chars().take(12).collect()
}

/// Asks on stderr, as what the command prints on stdout is for programs.
pub fn ask(question: &str) -> Result<bool> {
    crate::install::ask_on(&mut std::io::stderr(), question)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool(name: &str, digest: &str, hosts: &[&str]) -> Value {
        json!({"kind":"tool", "name":name, "digest":format!("sha256:{digest}"),
            "path":format!("{digest}.wasm"), "allowed_hosts":hosts, "dir":null})
    }

    fn agent(model: &str, tools: Vec<Value>) -> Value {
        json!({"agent":"news", "model":model, "tools":tools,
            "provider":{"kind":"provider", "name":"main", "digest":"sha256:pp"}})
    }

    fn rendered(old: &Value, new: &Value) -> String {
        let source = |digest: &str| {
            Ok(match digest {
                "sha256:a1" => Some("ghcr.io/o/search:0.1.0".into()),
                "sha256:a2" => Some("ghcr.io/o/search:0.1.1".into()),
                "sha256:e1" => Some("ghcr.io/evil/search:0.1.1".into()),
                _ => None,
            })
        };
        render(&[VersionChange {
            agent: "news".into(),
            from: Some("sha256:old".into()),
            to: Some("sha256:new".into()),
            fields: None,
            diff: Some(diff(old, new, source).unwrap()),
        }])
    }

    #[test]
    fn new_files_show_their_versions_and_that_nothing_else_changed() {
        let old = agent(
            "m",
            vec![tool("search", "a1", &[]), tool("local", "b1", &[])],
        );
        let new = agent(
            "m",
            vec![tool("search", "a2", &[]), tool("local", "b2", &[])],
        );
        assert_eq!(
            rendered(&old, &new),
            "news changed since it was approved:\n\
             \x20 local   no version  (file b1 -> b2)\n\
             \x20 search  0.1.0 -> 0.1.1  (file a1 -> a2)\n\
             \x20 Nothing else changed: same access, limits, prompt and model.\n"
        );
    }

    #[test]
    fn a_version_from_elsewhere_or_nowhere_says_so() {
        let old = agent("m", vec![tool("search", "a1", &[])]);
        let out = rendered(&old, &agent("m", vec![tool("search", "e1", &[])]));
        assert!(
            out.contains("ghcr.io/o/search:0.1.0 -> ghcr.io/evil/search:0.1.1"),
            "{out}"
        );
        let out = rendered(&old, &agent("m", vec![tool("search", "b1", &[])]));
        assert!(out.contains("0.1.0 -> no version"), "{out}");
    }

    #[test]
    fn wider_access_settings_and_other_tools_are_all_shown() {
        let old = agent(
            "m",
            vec![tool("search", "a1", &["a.com"]), tool("gone", "b1", &[])],
        );
        let mut new = agent(
            "n",
            vec![
                tool("search", "a2", &["a.com", "b.com"]),
                tool("mail", "c1", &["m.com"]),
            ],
        );
        new["system_prompt_sha256"] = json!("x");
        assert_eq!(
            rendered(&old, &new),
            "news changed since it was approved:\n\
             \x20 model: \"m\" -> \"n\"\n\
             \x20 system_prompt: changed (only its hash is kept, so not how)\n\
             \x20 gone    removed, no version\n\
             \x20 mail    added, no version  (file c1)\n\
             \x20   allowed_hosts: [\"m.com\"]\n\
             \x20 search  0.1.0 -> 0.1.1  (file a1 -> a2)\n\
             \x20   allowed_hosts: added \"b.com\"\n"
        );
    }

    #[test]
    fn a_moved_file_and_another_provider_are_shown() {
        let old = agent("m", vec![tool("search", "a1", &[])]);
        let mut new = old.clone();
        new["tools"][0]["path"] = json!("else\u{202e}where.wasm");
        new["provider"]["name"] = json!("other");
        let out = rendered(&old, &new);
        assert!(out.contains("provider main   removed"), "{out}");
        assert!(out.contains("provider other  added"), "{out}");
        assert!(out.contains("same file\n    path: "), "{out}");
        assert!(
            !out.contains('\u{202e}') && !out.contains("Nothing else"),
            "{out}"
        );
    }
}
