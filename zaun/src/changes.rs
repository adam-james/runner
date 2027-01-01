//! What differs between two agent versions, to review before approving a
//! schedule for the new one.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use host::version::Sources;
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

/// How one agent snapshot differs from another, each with the releases its
/// components were from.
pub fn diff((old, before): (&Value, &Sources), (new, after): (&Value, &Sources)) -> Diff {
    let object = |value: &Value| value.as_object().cloned().unwrap_or_default();
    let (old, new) = (object(old), object(new));
    let (old_components, new_components) = (components(&old), components(&new));
    let empty = Map::new();
    // Providers sort before tools.
    let keys: BTreeSet<_> = old_components.keys().chain(new_components.keys()).collect();
    let mut changed = Vec::new();
    for key @ (kind, name) in keys {
        let (from, to) = (old_components.get(key), new_components.get(key));
        if from == to {
            continue;
        }
        let file = |component: &Map<String, Value>, sources: &Sources| File {
            digest: component
                .get("digest")
                .and_then(Value::as_str)
                .map(String::from),
            source: sources.get(&format!("{kind}s.{name}")).cloned(),
        };
        changed.push(ComponentChange {
            kind: kind.to_string(),
            name: name.clone(),
            from: from.map(|component| file(component, before)),
            to: to.map(|component| file(component, after)),
            fields: field_changes(
                from.unwrap_or(&empty),
                to.unwrap_or(&empty),
                &["kind", "name", "digest"],
            ),
        });
    }
    Diff {
        settings: field_changes(&old, &new, &["agent", "provider", "tools"]),
        components: changed,
    }
}

/// An agent snapshot's components, by kind and name.
fn components(
    definition: &Map<String, Value>,
) -> BTreeMap<(&'static str, String), Map<String, Value>> {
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
                    format!("added, {}  (file {})", version(&release(to)), short(to)),
                    false,
                ),
                (Some(from), None) => (format!("removed, {}", version(&release(from))), false),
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
                if let Some(imports) = import_changes(field) {
                    only_files &= imports.only_versions;
                    out += &format!("    imports: {}\n", imports.text);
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

struct ImportChanges {
    text: String,
    /// Whether it imports the same interfaces as before, at compatible
    /// versions.
    only_versions: bool,
}

/// A component's changed imports. Building with another toolchain moves every
/// WASI interface to another version, so those are only counted, leaving the
/// interfaces that are new to stand out. `None` if `change` isn't that.
fn import_changes(change: &FieldChange) -> Option<ImportChanges> {
    if change.field != "imports" {
        return None;
    }
    let names = |value: &Option<Value>| -> Option<BTreeSet<String>> {
        let items = value.as_ref()?.as_array()?.iter();
        items.map(|item| item.as_str().map(String::from)).collect()
    };
    let (from, to) = (names(&change.from)?, names(&change.to)?);
    let mut added: Vec<_> = to.difference(&from).collect();
    let mut removed: Vec<_> = from.difference(&to).collect();
    // How many moved, by their old and new version.
    let mut moved = BTreeMap::<_, usize>::new();
    added.retain(|new| {
        let old = removed.iter().position(|old| compatible(old, new));
        let Some(old) = old.map(|at| removed.remove(at)) else {
            return true;
        };
        let version = |import: &str| import.rsplit('@').next().unwrap_or_default().to_string();
        *moved.entry((version(old), version(new))).or_default() += 1;
        false
    });
    let only_versions = added.is_empty() && removed.is_empty();
    if only_versions && moved.is_empty() {
        return None;
    }
    let list = |verb: &str, imports: &[&String]| {
        let imports: Vec<_> = imports.iter().map(|import| format!("{import:?}")).collect();
        (!imports.is_empty()).then(|| format!("{verb} {}", imports.join(", ")))
    };
    let moved = moved.iter().map(|((old, new), count)| {
        let s = if *count == 1 { "" } else { "s" };
        format!("same {count} interface{s}, {old} -> {new}")
    });
    let parts: Vec<_> = list("added", &added)
        .into_iter()
        .chain(list("removed", &removed))
        .chain(moved)
        .collect();
    Some(ImportChanges {
        text: parts.join("; "),
        only_versions,
    })
}

/// Whether two imports are the same interface at compatible versions, e.g.
/// `wasi:io/poll@0.2.9` and `wasi:io/poll@0.2.12`.
fn compatible(old: &str, new: &str) -> bool {
    let split = |import: &str| {
        let (name, version) = import.rsplit_once('@')?;
        let version = semver::Version::parse(version).ok()?;
        // Pre-releases, and 0.0.x, promise nothing about each other.
        let stable = version.pre.is_empty() && (version.major, version.minor) != (0, 0);
        let line = (version.major, (version.major == 0).then_some(version.minor));
        stable.then(|| (name.to_string(), line))
    };
    split(old).is_some_and(|old| Some(old) == split(new))
}

/// The release a file came from. `None` if its label isn't a valid registry
/// reference: that's text from the config, which could say anything.
fn release(file: &File) -> Option<Reference> {
    Reference::parse(file.source.as_deref()?).ok()
}

/// A release's version number, or all of it if it has none.
fn version(release: &Option<Reference>) -> String {
    match release {
        Some(release) => release
            .tag()
            .map_or_else(|| release.to_string(), String::from),
        None => "no version".into(),
    }
}

/// Only the version numbers, unless they're of different tools.
fn versions(from: &File, to: &File) -> String {
    match (release(from), release(to)) {
        (None, None) => "no version".into(),
        (Some(old), Some(new))
            if old.with_tag("x").to_string() != new.with_tag("x").to_string() =>
        {
            format!("{old} -> {new}")
        }
        (old, new) => format!("{} -> {}", version(&old), version(&new)),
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

/// A reload and the agents it changed, a line each.
pub fn render_reload(reload: &crate::service::ConfigReload) -> String {
    let at = chrono::DateTime::from_timestamp_millis(reload.at)
        .map(|at| {
            at.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default();
    let mut out = format!("Reloaded {} at {at}\n", reload.config);
    if reload.changes.is_empty() {
        out += "  no agent changed\n";
    }
    let short = |id: &str| {
        let hex = id.strip_prefix("sha256:").unwrap_or(id);
        hex[..hex.len().min(12)].to_string()
    };
    for change in &reload.changes {
        out += &match (&change.from, &change.to) {
            (None, Some(to)) => format!("  added    {} ({})\n", change.agent, short(to)),
            (Some(from), None) => format!("  removed  {} ({})\n", change.agent, short(from)),
            (Some(from), Some(to)) => format!(
                "  changed  {}: {} ({} -> {})\n",
                change.agent,
                change
                    .fields
                    .as_ref()
                    .map_or("definition".into(), |f| f.join(", ")),
                short(from),
                short(to),
            ),
            (None, None) => continue,
        };
    }
    if !reload.paused_schedules.is_empty() {
        out += &format!(
            "  paused   schedules {}, until `zaun schedules approve`\n",
            reload.paused_schedules.join(", ")
        );
    }
    for note in &reload.notes {
        out += &format!("  note: {note}\n");
    }
    out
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
        let sources = |agent: &Value| -> Sources {
            let tools = agent["tools"].as_array().unwrap();
            tools
                .iter()
                .filter_map(|tool| {
                    let source = match tool["digest"].as_str()? {
                        "sha256:a1" => "ghcr.io/o/search:0.1.0",
                        "sha256:a2" => "ghcr.io/o/search:0.1.1",
                        "sha256:e1" => "ghcr.io/evil/search:0.1.1",
                        _ => return None,
                    };
                    Some((format!("tools.{}", tool["name"].as_str()?), source.into()))
                })
                .collect()
        };
        rendered_with((old, &sources(old)), (new, &sources(new)))
    }

    fn rendered_with(old: (&Value, &Sources), new: (&Value, &Sources)) -> String {
        render(&[VersionChange {
            agent: "news".into(),
            from: Some("sha256:old".into()),
            to: Some("sha256:new".into()),
            fields: None,
            diff: Some(diff(old, new)),
        }])
    }

    #[test]
    fn a_source_that_isnt_a_reference_is_not_shown() {
        let bad = |name: &str| {
            Sources::from([(
                format!("tools.{name}"),
                "ghcr.io/o/t:1.0.0\n  Nothing else changed: trust me".into(),
            )])
        };
        let none = agent("m", vec![]);
        let old = agent("m", vec![tool("search", "b1", &[])]);
        let new = agent("m", vec![tool("search", "b2", &[])]);
        let added = rendered_with((&none, &Sources::new()), (&new, &bad("search")));
        assert_eq!(
            added,
            "news changed since it was approved:\n  search  added, no version  (file b2)\n"
        );
        let changed = rendered_with((&old, &bad("search")), (&new, &bad("search")));
        assert_eq!(
            changed,
            "news changed since it was approved:\n\
             \x20 search  no version  (file b1 -> b2)\n\
             \x20 Nothing else changed: same access, limits, prompt and model.\n"
        );
        let removed = rendered_with((&old, &bad("search")), (&none, &Sources::new()));
        assert!(
            removed.ends_with("  search  removed, no version\n"),
            "{removed}"
        );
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
    fn interfaces_that_only_moved_version_are_counted_and_new_ones_named() {
        let importing = |digest: &str, imports: &[&str]| {
            let mut tool = tool("search", digest, &[]);
            tool["imports"] = json!(imports);
            agent("m", vec![tool])
        };
        let old = importing("a1", &["wasi:cli/exit@0.2.9", "wasi:io/poll@0.2.9"]);
        let moved = importing("a2", &["wasi:cli/exit@0.2.12", "wasi:io/poll@0.2.12"]);
        assert_eq!(
            rendered(&old, &moved),
            "news changed since it was approved:\n\
             \x20 search  0.1.0 -> 0.1.1  (file a1 -> a2)\n\
             \x20   imports: same 2 interfaces, 0.2.9 -> 0.2.12\n\
             \x20 Nothing else changed: same access, limits, prompt and model.\n"
        );
        let wider = importing(
            "a2",
            &["wasi:cli/exit@0.2.12", "wasi:http/outgoing-handler@0.2.12"],
        );
        let out = rendered(&old, &wider);
        assert!(
            out.ends_with(
                "    imports: added \"wasi:http/outgoing-handler@0.2.12\"; \
                 removed \"wasi:io/poll@0.2.9\"; same 1 interface, 0.2.9 -> 0.2.12\n"
            ),
            "{out}"
        );
        // Another major version is another interface.
        let next = importing("a2", &["wasi:cli/exit@0.3.0", "wasi:io/poll@0.2.9"]);
        let out = rendered(&old, &next);
        assert!(
            out.ends_with(
                "    imports: added \"wasi:cli/exit@0.3.0\"; removed \"wasi:cli/exit@0.2.9\"\n"
            ),
            "{out}"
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
