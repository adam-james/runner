//! `zaun tools update`: move tools that came from a registry to their newest
//! version, without giving them anything that wasn't approved.
//!
//! Each version says what it asks for in its manifest. Comparing the new one
//! with the installed one's and the config tells what's already allowed, what
//! was turned down (asked for before, but not in the config), and what's new.
//! Only the last is asked about. A request that differs from the one that was
//! turned down, such as for another secret, is new.

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use host::install::{Grant, printable};
use semver::Version;
use toml_edit::TableLike;

use crate::attest;
use crate::install::{self, color, highlight};
use crate::oci::{Reference, Registry};

pub struct Update {
    /// Without any, every tool that came from a registry.
    pub names: Vec<String>,
    /// Only say what there is.
    pub check: bool,
    pub yes: bool,
    /// The workflow to accept instead of the saved one.
    pub signer: Option<String>,
    /// Accept a version without an attestation. Not with `yes`: somebody has
    /// to agree to it.
    pub unsigned: bool,
    pub config: PathBuf,
    pub store: PathBuf,
    /// The daemon's, which no tool may be given.
    pub data_dir: PathBuf,
}

pub async fn update(update: Update) -> Result<()> {
    if !update.check && !update.yes && !std::io::stdin().is_terminal() {
        bail!("not a terminal, so nobody to ask; pass --check or --yes");
    }
    update_asking(update, install::ask).await
}

/// `update`, with `ask` to answer its questions. Updates each tool on its
/// own, so one that can't be doesn't stop the rest.
pub async fn update_asking(
    update: Update,
    mut ask: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    if (update.signer.is_some() || update.unsigned) && update.names.len() != 1 {
        bail!("--signer and --unsigned are for one tool; name it");
    }
    let config = parse_config(&read(&update.config)?)?;
    let names = if update.names.is_empty() {
        let names = from_registries(&config);
        if names.is_empty() {
            println!(
                "No tools in {} came from a registry.",
                update.config.display()
            );
            return Ok(());
        }
        names
    } else {
        let mut seen = BTreeSet::new();
        let names = update.names.iter();
        names.filter(|n| seen.insert(*n)).cloned().collect()
    };
    let mut updated = Vec::new();
    let mut failed = 0;
    for name in &names {
        match one(&update, name, &mut ask).await {
            Ok(true) => updated.push(name.as_str()),
            Ok(false) => {}
            Err(error) => {
                failed += 1;
                eprintln!("{}", printable(&format!("{name}: not updated: {error:#}")));
            }
        }
    }
    if !updated.is_empty() {
        println!(
            "\nUpdated {}. Load it with `zaun config reload`.",
            updated.join(", ")
        );
        let agents = agents_using(&config, &updated);
        if !agents.is_empty() {
            println!(
                "This changes the agents that use it: {}. Their schedules pause until you run \
                 `zaun schedules approve ID`.",
                agents.join(", ")
            );
        }
    }
    if failed > 0 {
        bail!("{failed} of {} couldn't be updated", names.len());
    }
    Ok(())
}

/// Updates one tool, if there's a newer version and it's wanted.
async fn one(
    update: &Update,
    name: &str,
    ask: &mut impl FnMut(&str) -> Result<bool>,
) -> Result<bool> {
    let text = read(&update.config)?;
    let config = parse_config(&text)?;
    let table = tool(&config, name)?.clone();
    let field = |key: &str| table.get(key).and_then(|value| value.as_str());
    let source = field("source").context("it has no `source`, so it isn't from a registry")?;
    let source = Reference::parse(source)?;
    let current = source.tag().with_context(|| {
        format!("{source} names one upload, not a version, so there's no newer one")
    })?;
    let Ok(current) = Version::parse(current) else {
        bail!("its version '{current}' isn't like 1.2.3, so newer ones can't be told");
    };

    let tags = Registry::new(&source)?.tags().await?;
    let Some(newest) = newest(&current, &tags) else {
        println!("{name} {current} is the newest version.");
        return Ok(false);
    };
    if update.check {
        println!("{name} {current} -> {newest}");
        return Ok(false);
    }

    // What it asked for when what's in the config was decided.
    let before = {
        let (path, sha256) = (field("path"), field("sha256"));
        let (path, sha256) = path
            .zip(sha256)
            .context("it has no `path` and `sha256`, so what's installed isn't known")?;
        let bytes = std::fs::read(path)
            .ok()
            .filter(|bytes| {
                host::install::normalize_digest(sha256)
                    .is_ok_and(|sha256| sha256 == host::install::digest(bytes))
            })
            .with_context(|| {
                format!(
                    "its file {path} is missing or changed, so what you turned down isn't \
                     known; remove it from the config and add it again"
                )
            })?;
        host::install::requested(&bytes).map_err(|e| anyhow::anyhow!("{e}"))?
    };

    let to = source.with_tag(&newest.to_string());
    let registry = Registry::new(&to)?;
    let pulled = registry.pull().await?;
    // Before anything in it runs, which `inspect` does to ask what it is.
    let bundles = registry.attestations(&pulled.manifest_digest).await?;
    let builds = attest::builds(&pulled.manifest_digest, &bundles)?;
    let build = accept(update, field("signer"), builds)?;

    let digest = host::install::digest(&pulled.bytes);
    let path = install::stored_path(&update.store, &digest)?;
    let request = host::install::inspect(name, &path, pulled.bytes.clone(), &update.data_dir)
        .await
        .map_err(|e| anyhow::anyhow!("{to}: {e}"))?;
    let after = host::install::requested(&pulled.bytes).map_err(|e| anyhow::anyhow!("{e}"))?;

    println!("\nTool '{name}' {current} -> {newest} from {to}");
    let summary = install::summary(
        &request,
        &digest,
        "not checked; pinned once updated",
        true,
        build.as_ref(),
    );
    print!("{}", highlight(&summary, color()));

    let listed = |table: &toml::Table| -> Result<Access> {
        let listed = host::install::listed(table).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Access::new(listed.0, listed.1))
    };
    let now = host::install::configured(&table).map_err(|e| anyhow::anyhow!("{e}"))?;
    let now = Access::new(now.0, now.1);
    let mut plan = Plan::new(
        &listed(&before)?,
        &now,
        &Access::new(request.allowed_hosts.clone(), request.grants.clone()),
    );
    plan.notes.extend(limits(&before, &table, &after));
    if let Some(saved) = field("signer") {
        match &build {
            Some(build) if build.signer == saved => {}
            Some(build) => plan.notes.push(format!(
                "Its signer changes from {saved} to {}",
                build.signer
            )),
            None => plan.notes.push(format!(
                "Its signer {saved} is removed, so later versions won't be compared with it"
            )),
        }
    }
    println!("{}", printable(&plan.to_string()));
    if update.yes && !plan.asks.is_empty() {
        bail!("it wants more access; run it without --yes to decide");
    }

    let mut users = install::env_users(&text)?;
    for tables in users.values_mut() {
        tables.retain(|table| *table != format!("tools.{name}"));
    }
    users.retain(|_, tables| !tables.is_empty());
    let approved = plan.approve(&now, |question| {
        let (request, question) = match question {
            Ask::Host(host) => (
                format!("Network: {host}"),
                format!("Let it connect to {host}?"),
            ),
            Ask::Grant(grant) => install::describe(grant, &users),
        };
        println!("\n{}", highlight(&printable(&request), color()));
        ask(&printable(&question))
    })?;
    if !update.yes && !ask(&format!("\nUpdate tool '{name}'?"))? {
        println!("Not updated.");
        return Ok(false);
    }

    // Read again: it may have been edited while the questions were open.
    let text = read(&update.config)?;
    if tool(&parse_config(&text)?, name)? != &table {
        bail!("its table in the config changed in the meantime; try again");
    }
    let source = if source.digest().is_some() {
        to.with_digest(&pulled.manifest_digest)?
    } else {
        to
    };
    let new = apply(
        &text,
        name,
        &[
            ("path", Some(path.to_string_lossy().into_owned())),
            ("sha256", Some(digest.clone())),
            ("source", Some(source.to_string())),
            ("signer", build.map(|build| build.signer)),
        ],
        &approved,
    )?;
    // Together they may not fit, such as a second host with a `base_url`.
    host::install::configured(tool(&parse_config(&new)?, name)?)
        .map_err(|e| anyhow::anyhow!("the daemon wouldn't load it with what you allowed: {e}"))?;
    install::store(&path, &digest, &pulled.bytes)?;
    install::replace(&update.config, &new)?;
    let env: BTreeSet<_> = approved
        .headers
        .values()
        .flatten()
        .flat_map(install::env_of)
        .collect();
    if !env.is_empty() {
        let env: Vec<_> = env.into_iter().collect();
        println!("Set where the daemon runs: {}", env.join(", "));
    }
    Ok(true)
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))
}

fn parse_config(text: &str) -> Result<toml::Table> {
    toml::from_str(text).context("parsing config")
}

fn tool<'a>(config: &'a toml::Table, name: &str) -> Result<&'a toml::Table> {
    config
        .get("tools")
        .and_then(|tools| tools.get(name))
        .and_then(|tool| tool.as_table())
        .context("the config has no tool with that name")
}

fn from_registries(config: &toml::Table) -> Vec<String> {
    let tools = config.get("tools").and_then(|tools| tools.as_table());
    tools
        .into_iter()
        .flatten()
        .filter(|(_, tool)| tool.get("source").is_some())
        .map(|(name, _)| name.clone())
        .collect()
}

fn agents_using(config: &toml::Table, tools: &[&str]) -> Vec<String> {
    let agents = config.get("agents").and_then(|agents| agents.as_table());
    agents
        .into_iter()
        .flatten()
        .filter(|(_, agent)| {
            let used = agent.get("tools").and_then(|used| used.as_array());
            used.into_iter()
                .flatten()
                .any(|used| used.as_str().is_some_and(|used| tools.contains(&used)))
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// The highest version above `current` that isn't a pre-release.
fn newest(current: &Version, tags: &[String]) -> Option<Version> {
    tags.iter()
        .filter_map(|tag| Version::parse(tag).ok())
        .filter(|version| version.pre.is_empty() && version > current)
        .max()
}

/// The build to go by, if who made it is who made the installed version, or
/// who the options say.
fn accept(
    update: &Update,
    saved: Option<&str>,
    builds: Vec<attest::Build>,
) -> Result<Option<attest::Build>> {
    if update.unsigned && builds.is_empty() {
        if update.yes {
            bail!("nothing says who built this version; run it without --yes to accept that");
        }
        return Ok(None);
    }
    let given = update.signer.as_deref();
    let given = given.map(attest::normalize_signer).transpose()?;
    let Some(expected) = given.as_deref().or(saved) else {
        if update.yes {
            bail!(
                "the config has no `signer` for it, so nobody would check who built this \
                 version; run it without --yes, or pass --signer"
            );
        }
        return attest::choose(builds, None);
    };
    let unsigned = builds.is_empty();
    attest::choose(builds, Some(expected)).with_context(|| {
        let accept = if unsigned { "--unsigned" } else { "--signer" };
        match given {
            Some(_) => "not the --signer you gave".to_string(),
            None => format!("not built by who built the last one; {accept} would accept it"),
        }
    })
}

/// Settings the new version suggests that the config doesn't have. They stay
/// as they are, since they're the user's limits on it.
fn limits(before: &toml::Table, now: &toml::Table, after: &toml::Table) -> Vec<String> {
    let show = |value: Option<&toml::Value>| value.map_or("unset".into(), |v| v.to_string());
    ["timeout_secs", "max_memory_mb", "fresh_per_call"]
        .into_iter()
        .filter(|key| after.get(*key) != before.get(*key) && after.get(*key) != now.get(*key))
        .map(|key| {
            format!(
                "It now suggests {key} = {}; yours stays {}",
                show(after.get(key)),
                show(now.get(key))
            )
        })
        .collect()
}

/// What a tool may reach, or asks to.
#[derive(Clone, Debug, Default)]
struct Access {
    hosts: Vec<String>,
    /// By lowercase name, which is how HTTP compares them.
    headers: BTreeMap<String, Grant>,
    dir: Option<Dir>,
}

#[derive(Clone, Debug, PartialEq)]
struct Dir {
    dir: String,
    resolved: Option<String>,
    writable: bool,
}

impl Access {
    fn new(hosts: Vec<String>, grants: Vec<Grant>) -> Self {
        let mut access = Self {
            hosts,
            ..Self::default()
        };
        for grant in grants {
            match grant {
                Grant::Header { ref name, .. } => {
                    access.headers.insert(name.to_ascii_lowercase(), grant);
                }
                Grant::Dir {
                    dir,
                    resolved,
                    writable,
                } => {
                    access.dir = Some(Dir {
                        dir,
                        resolved,
                        writable,
                    });
                }
            }
        }
        access
    }
}

fn has(hosts: &[String], host: &str) -> bool {
    hosts.iter().any(|have| have.eq_ignore_ascii_case(host))
}

/// A header's value and hosts.
fn parts(header: &Grant) -> (&str, &[String]) {
    match header {
        Grant::Header { value, hosts, .. } => (value, hosts),
        Grant::Dir { .. } => unreachable!("only headers are kept by name"),
    }
}

/// Whether `wanted` gives nothing that `have` doesn't: the same value, to no
/// other hosts.
fn covers(have: &Grant, wanted: &Grant) -> bool {
    let ((value, hosts), (wanted, to)) = (parts(have), parts(wanted));
    value == wanted && to.iter().all(|host| has(hosts, host))
}

/// Something new a version wants.
#[derive(Clone, Debug, PartialEq)]
enum Ask {
    Host(String),
    Grant(Grant),
}

/// What becomes of a tool's access: what changes without asking, which is
/// only ever less, and what to ask.
#[derive(Debug, Default)]
struct Plan {
    less: Change,
    asks: Vec<Ask>,
    /// What stays as it is although the new version asks for something else.
    notes: Vec<String>,
}

/// Edits to a tool's table.
#[derive(Clone, Debug, Default)]
struct Change {
    add_hosts: Vec<String>,
    drop_hosts: Vec<String>,
    /// By lowercase name; `None` removes one.
    headers: BTreeMap<String, Option<Grant>>,
    /// `Some(None)` removes it.
    dir: Option<Option<Dir>>,
}

impl Plan {
    /// `before` is what the installed version asks for, `now` what the config
    /// allows, and `after` what the new version asks for.
    fn new(before: &Access, now: &Access, after: &Access) -> Self {
        let mut plan = Self::default();
        for host in after.hosts.iter().filter(|host| !has(&now.hosts, host)) {
            if has(&before.hosts, host) {
                plan.notes.push(format!("Still left out: network {host}"));
            } else {
                plan.asks.push(Ask::Host(host.clone()));
            }
        }
        for (key, header) in &after.headers {
            let (value, hosts) = parts(header);
            match now.headers.get(key) {
                None if before.headers.get(key).is_some_and(|b| covers(b, header)) => {
                    plan.notes.push(format!("Still left out: header {key}"));
                }
                None => plan.asks.push(Ask::Grant(header.clone())),
                // Theirs, or the user's own version of what it asked before.
                Some(have) if parts(have) == (value, hosts) => {}
                Some(_) if before.headers.get(key).map(parts) == Some((value, hosts)) => {}
                Some(have) if covers(have, header) => {
                    plan.less.headers.insert(key.clone(), Some(header.clone()));
                }
                Some(_) => plan.asks.push(Ask::Grant(header.clone())),
            }
        }
        for key in before.headers.keys() {
            if !after.headers.contains_key(key) && now.headers.contains_key(key) {
                plan.less.headers.insert(key.clone(), None);
            }
        }
        plan.less.drop_hosts = now
            .hosts
            .iter()
            .filter(|host| has(&before.hosts, host) && !has(&after.hosts, host))
            .cloned()
            .collect();
        plan.dir(before.dir.as_ref(), now.dir.as_ref(), after.dir.as_ref());
        plan
    }

    fn dir(&mut self, before: Option<&Dir>, now: Option<&Dir>, after: Option<&Dir>) {
        let (now, after) = match (now, after) {
            (Some(_), None) if before.is_some() => {
                self.less.dir = Some(None);
                return;
            }
            (_, None) => return,
            (None, Some(after)) => {
                if before.is_some_and(|before| {
                    before.dir == after.dir && (before.writable || !after.writable)
                }) {
                    self.notes
                        .push(format!("Still left out: files in {}", after.dir));
                } else {
                    self.asks.push(Ask::Grant(after.grant()));
                }
                return;
            }
            (Some(now), Some(after)) => (now, after),
        };
        // A directory the user picked stays, wherever it asks for.
        let own = before.is_none_or(|before| before.dir != now.dir);
        let place = if own { now } else { after };
        let moves = place.dir != now.dir;
        let could_write = before.is_some_and(|before| before.writable);
        let at = |writable: bool| Dir {
            writable,
            ..place.clone()
        };
        if moves {
            // Apart, so that changing files can be turned down again.
            self.asks
                .push(Ask::Grant(at(now.writable && after.writable).grant()));
            if after.writable && !now.writable {
                self.asks.push(Ask::Grant(at(true).grant()));
            }
        } else if after.writable && !now.writable {
            if could_write {
                self.notes
                    .push(format!("Still left out: changing files in {}", place.dir));
            } else {
                self.asks.push(Ask::Grant(at(true).grant()));
            }
        } else if now.writable && !after.writable && could_write {
            self.less.dir = Some(Some(at(false)));
        }
    }

    /// Every edit, with the asks that `ask` agrees to. What it doesn't agree
    /// to stays as it is in the config.
    fn approve(&self, now: &Access, mut ask: impl FnMut(&Ask) -> Result<bool>) -> Result<Change> {
        let mut change = self.less.clone();
        // Someone who won't let it read a directory won't let it change it.
        let mut refused_dir = None;
        for question in &self.asks {
            if let Ask::Grant(header @ Grant::Header { name, .. }) = question {
                let allowed = |host: &String| has(&now.hosts, host) || has(&change.add_hosts, host);
                if let Some(host) = parts(header).1.iter().find(|host| !allowed(host)) {
                    println!(
                        "\n{}",
                        printable(&format!(
                            "Left out: header {name}, as {host} isn't allowed."
                        ))
                    );
                    continue;
                }
            }
            if let Ask::Grant(Grant::Dir { dir, .. }) = question
                && refused_dir.as_ref() == Some(dir)
            {
                continue;
            }
            if !ask(question)? {
                if let Ask::Grant(Grant::Dir { dir, .. }) = question {
                    refused_dir = Some(dir.clone());
                }
                println!("Left as it was.");
                continue;
            }
            match question {
                Ask::Host(host) => change.add_hosts.push(host.clone()),
                Ask::Grant(Grant::Dir {
                    dir,
                    resolved,
                    writable,
                }) => {
                    change.dir = Some(Some(Dir {
                        dir: dir.clone(),
                        resolved: resolved.clone(),
                        writable: *writable,
                    }));
                }
                Ask::Grant(header @ Grant::Header { name, .. }) => {
                    let key = name.to_ascii_lowercase();
                    change.headers.insert(key, Some(header.clone()));
                }
            }
        }
        // A host that a header still goes to has to stay.
        let kept = |key: &String, header: &Grant| match change.headers.get(key) {
            Some(changed) => changed.clone(),
            None => Some(header.clone()),
        };
        let used: Vec<String> = now
            .headers
            .iter()
            .filter_map(|(key, header)| kept(key, header))
            .flat_map(|header| parts(&header).1.to_vec())
            .collect();
        change.drop_hosts.retain(|host| !has(&used, host));
        Ok(change)
    }
}

impl Dir {
    fn grant(&self) -> Grant {
        Grant::Dir {
            dir: self.dir.clone(),
            resolved: self.resolved.clone(),
            writable: self.writable,
        }
    }
}

/// What changes, a line each.
impl std::fmt::Display for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut lines = Vec::new();
        for ask in &self.asks {
            lines.push(match ask {
                Ask::Host(host) => format!("Wants more: network {host}"),
                Ask::Grant(Grant::Header { name, hosts, .. }) => {
                    format!("Wants more: header {name} to {}", hosts.join(", "))
                }
                Ask::Grant(Grant::Dir { dir, writable, .. }) => {
                    let change = if *writable { "change" } else { "read" };
                    format!("Wants more: {change} files in {dir}")
                }
            });
        }
        for host in &self.less.drop_hosts {
            lines.push(format!("No longer needs: network {host}"));
        }
        for (name, header) in &self.less.headers {
            lines.push(match header {
                None => format!("No longer needs: header {name}"),
                Some(header) => {
                    format!(
                        "Header {name} now only goes to {}",
                        parts(header).1.join(", ")
                    )
                }
            });
        }
        match &self.less.dir {
            None => {}
            Some(None) => lines.push("No longer needs: files".into()),
            Some(Some(dir)) => {
                lines.push(format!("No longer needs: changing files in {}", dir.dir))
            }
        }
        if lines.is_empty() {
            lines.push("Its access stays the same".into());
        }
        lines.extend(self.notes.iter().cloned());
        write!(f, "  {}", lines.join("\n  "))
    }
}

/// The config `text` with a tool's `fields` set, or removed if `None`, and
/// its access changed. Everything else, comments included, stays.
fn apply(
    text: &str,
    name: &str,
    fields: &[(&str, Option<String>)],
    change: &Change,
) -> Result<String> {
    let mut config: toml_edit::DocumentMut = text.parse().context("parsing config")?;
    let table = config
        .get_mut("tools")
        .and_then(|tools| tools.as_table_like_mut())
        .and_then(|tools| tools.get_mut(name))
        .and_then(|tool| tool.as_table_like_mut())
        .context("the config has no tool with that name")?;
    for (key, value) in fields {
        match value {
            Some(value) => set(table, key, value.as_str().into()),
            None => {
                table.remove(key);
            }
        }
    }

    if table.get("allowed_hosts").is_none() && !change.add_hosts.is_empty() {
        set(table, "allowed_hosts", toml_edit::Array::new().into());
    }
    if let Some(hosts) = table
        .get_mut("allowed_hosts")
        .and_then(|h| h.as_array_mut())
    {
        hosts.retain(|host| {
            !host
                .as_str()
                .is_some_and(|host| has(&change.drop_hosts, host))
        });
        for host in &change.add_hosts {
            hosts.push(host);
        }
        // Not the space that was after a comma.
        if let Some(first) = hosts.get_mut(0)
            && first
                .decor()
                .prefix()
                .and_then(|prefix| prefix.as_str())
                .is_some_and(|prefix| prefix == " ")
        {
            first.decor_mut().set_prefix("");
        }
        if hosts.is_empty() {
            table.remove("allowed_hosts");
        }
    }

    for (key, header) in &change.headers {
        if table.get("headers").is_none() && header.is_some() {
            let mut headers = toml_edit::Table::new();
            headers.set_implicit(true);
            table.insert("headers", toml_edit::Item::Table(headers));
        }
        let Some(headers) = table.get_mut("headers").and_then(|h| h.as_table_like_mut()) else {
            continue;
        };
        let have = headers
            .iter()
            .map(|(name, _)| name.to_string())
            .find(|name| name.eq_ignore_ascii_case(key));
        match (header, have) {
            (Some(header), have) => {
                let name = have.unwrap_or_else(|| key.clone());
                if headers.get(&name).is_none() {
                    headers.insert(&name, toml_edit::Item::Table(toml_edit::Table::new()));
                }
                let entry = headers
                    .get_mut(&name)
                    .and_then(|entry| entry.as_table_like_mut())
                    .with_context(|| format!("header '{name}' in the config isn't a table"))?;
                let (value, hosts) = parts(header);
                set(entry, "value", value.into());
                let hosts: toml_edit::Array = hosts.iter().map(String::as_str).collect();
                set(entry, "hosts", hosts.into());
            }
            (None, Some(name)) => {
                headers.remove(&name);
            }
            (None, None) => {}
        }
        if headers.is_empty() {
            table.remove("headers");
        }
    }

    if let Some(dir) = &change.dir {
        match dir {
            Some(dir) => {
                set(table, "dir", dir.dir.as_str().into());
                if dir.writable {
                    set(table, "dir_writable", true.into());
                } else {
                    table.remove("dir_writable");
                }
            }
            None => {
                table.remove("dir");
                table.remove("dir_writable");
            }
        }
    }
    Ok(config.to_string())
}

/// Sets `key`, keeping a comment after the value it had.
fn set(table: &mut dyn TableLike, key: &str, mut value: toml_edit::Value) {
    match table.get_mut(key).and_then(|item| item.as_value_mut()) {
        Some(old) => {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
        None => {
            table.insert(key, toml_edit::value(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, value: &str, hosts: &[&str]) -> Grant {
        Grant::Header {
            name: name.into(),
            value: value.into(),
            hosts: hosts.iter().map(|host| host.to_string()).collect(),
            env_vars: host::install::env_vars(value).unwrap(),
        }
    }

    fn dir(dir: &str, writable: bool) -> Grant {
        Grant::Dir {
            dir: dir.into(),
            resolved: None,
            writable,
        }
    }

    fn access(hosts: &[&str], grants: &[Grant]) -> Access {
        let hosts = hosts.iter().map(|host| host.to_string()).collect();
        Access::new(hosts, grants.to_vec())
    }

    fn all(plan: &Plan, now: &Access, answer: bool) -> Change {
        plan.approve(now, |_| Ok(answer)).unwrap()
    }

    #[test]
    fn the_newest_stable_version_is_taken() {
        let newest = |current: &str, tags: &[&str]| {
            let tags: Vec<_> = tags.iter().map(|tag| tag.to_string()).collect();
            newest(&Version::parse(current).unwrap(), &tags).map(|version| version.to_string())
        };
        let tags = [
            "0.9.0",
            "0.10.0",
            "1.0.0-rc.1",
            "latest",
            "sha256-ab",
            "0.2.0",
        ];
        assert_eq!(newest("0.2.0", &tags).as_deref(), Some("0.10.0"));
        assert_eq!(newest("0.10.0", &tags), None);
        assert_eq!(newest("2.0.0", &tags), None);
        assert_eq!(newest("1.0.0-rc.1", &["1.0.0"]).as_deref(), Some("1.0.0"));
    }

    #[test]
    fn only_what_is_new_is_asked_about() {
        let key = header("authorization", "Bearer ${KEY}", &["a"]);
        let before = access(&["a", "b"], &[key.clone(), dir("/d", true)]);
        // `b`, the key and changing files were turned down.
        let now = access(&["a"], &[dir("/d", false)]);
        let after = access(&["a", "b", "c"], &[key, dir("/d", true)]);
        let plan = Plan::new(&before, &now, &after);
        assert_eq!(plan.asks, [Ask::Host("c".into())]);
        assert_eq!(plan.notes.len(), 3, "{plan}");

        let change = all(&plan, &now, true);
        assert_eq!(change.add_hosts, ["c"]);
        assert!(change.headers.is_empty() && change.dir.is_none());
        assert!(all(&plan, &now, false).add_hosts.is_empty());

        // The same again asks for nothing.
        let plan = Plan::new(&before, &now, &before);
        assert!(plan.asks.is_empty(), "{plan}");
    }

    #[test]
    fn a_request_that_differs_from_the_one_turned_down_is_asked_about() {
        let old = header("authorization", "Bearer ${OLD}", &["a"]);
        let before = access(&["a", "b"], &[old.clone(), dir("/old", false)]);
        let now = access(&["a", "b"], &[]);
        let same = Plan::new(&before, &now, &before);
        assert!(same.asks.is_empty() && same.notes.len() == 2, "{same}");

        for wanted in [
            header("authorization", "Bearer ${NEW}", &["a"]),
            header("authorization", "Bearer ${OLD}", &["a", "b"]),
            dir("/new", false),
            dir("/old", true),
        ] {
            let after = access(&["a", "b"], std::slice::from_ref(&wanted));
            let plan = Plan::new(&before, &now, &after);
            assert_eq!(plan.asks, [Ask::Grant(wanted)]);
            let change = all(&plan, &now, false);
            assert!(change.headers.is_empty() && change.dir.is_none());
        }

        // Asking for less than what was turned down isn't new.
        let before = access(
            &["a", "b"],
            &[header("x", "${K}", &["a", "b"]), dir("/d", true)],
        );
        let after = access(&["a"], &[header("x", "${K}", &["a"]), dir("/d", false)]);
        let plan = Plan::new(&before, &access(&["a", "b"], &[]), &after);
        assert!(plan.asks.is_empty(), "{plan}");
    }

    #[test]
    fn changing_files_somewhere_else_is_asked_about_on_its_own() {
        // Changing them in the old place was turned down.
        let before = access(&[], &[dir("/old", true)]);
        let now = access(&[], &[dir("/old", false)]);
        let plan = Plan::new(&before, &now, &access(&[], &[dir("/new", true)]));
        let (read, change) = (dir("/new", false), dir("/new", true));
        assert_eq!(
            plan.asks,
            [Ask::Grant(read.clone()), Ask::Grant(change.clone())]
        );
        let given = |answers: &[bool]| {
            let mut answers = answers.iter();
            let change = plan
                .approve(&now, |_| Ok(*answers.next().unwrap()))
                .unwrap();
            assert!(answers.next().is_none());
            change.dir.map(|dir| dir.unwrap().grant())
        };
        assert_eq!(given(&[true, true]), Some(change));
        assert_eq!(given(&[true, false]), Some(read));
        assert_eq!(given(&[false]), None);
    }

    #[test]
    fn a_header_that_changes_is_asked_about_unless_it_shrinks() {
        let old = header("Authorization", "Bearer ${KEY}", &["a", "b"]);
        let now = access(&["a", "b"], std::slice::from_ref(&old));
        for (new, asks) in [
            (header("authorization", "Bearer ${KEY}", &["a", "b"]), 0),
            (header("authorization", "Bearer ${KEY}", &["a"]), 0),
            (header("authorization", "Bearer ${OTHER}", &["a", "b"]), 1),
            (
                header("authorization", "Bearer ${KEY}", &["a", "b", "c"]),
                1,
            ),
        ] {
            let after = access(&["a", "b", "c"], std::slice::from_ref(&new));
            let before = access(&["a", "b", "c"], std::slice::from_ref(&old));
            let plan = Plan::new(&before, &now, &after);
            assert_eq!(plan.asks.len(), asks, "{plan}");
        }

        // One the user changed stays while the tool asks for the same.
        let own = access(&["a", "b"], &[header("authorization", "${MINE}", &["a"])]);
        let before = access(&["a", "b"], &[old]);
        let plan = Plan::new(&before, &own, &before);
        assert!(plan.asks.is_empty() && plan.less.headers.is_empty());
    }

    #[test]
    fn a_secret_is_not_offered_for_a_host_that_was_turned_down() {
        let now = access(&["a"], &[]);
        let after = access(&["a", "b"], &[header("x", "${KEY}", &["b"])]);
        let plan = Plan::new(&now, &now, &after);
        let mut asked = 0;
        let change = plan
            .approve(&now, |ask| {
                asked += 1;
                Ok(!matches!(ask, Ask::Host(_)))
            })
            .unwrap();
        assert_eq!(asked, 1);
        assert!(change.headers.is_empty());
    }

    #[test]
    fn a_directory_the_user_chose_stays() {
        let before = access(&[], &[dir("/theirs", false)]);
        let now = access(&[], &[dir("/mine", false)]);
        let plan = Plan::new(&before, &now, &access(&[], &[dir("/elsewhere", false)]));
        assert!(plan.asks.is_empty() && plan.less.dir.is_none(), "{plan}");
        let plan = Plan::new(&before, &now, &access(&[], &[dir("/elsewhere", true)]));
        assert_eq!(plan.asks, [Ask::Grant(dir("/mine", true))]);
        // One it asked for moves only if that's allowed.
        let plan = Plan::new(&before, &before, &access(&[], &[dir("/elsewhere", false)]));
        assert_eq!(plan.asks, [Ask::Grant(dir("/elsewhere", false))]);
        assert!(all(&plan, &before, false).dir.is_none());
    }

    #[test]
    fn what_is_no_longer_needed_is_removed() {
        let key = header("x", "${KEY}", &["a"]);
        let before = access(&["a", "b"], &[key.clone(), dir("/d", true)]);
        // `mine` is the user's own.
        let now = access(&["a", "b", "mine"], &[key.clone(), dir("/d", true)]);
        let plan = Plan::new(&before, &now, &access(&["b"], &[dir("/d", false)]));
        assert!(plan.asks.is_empty(), "{plan}");
        let change = all(&plan, &now, false);
        assert_eq!(change.drop_hosts, ["a"]);
        assert_eq!(change.headers.get("x"), Some(&None));
        assert!(!change.dir.unwrap().unwrap().writable);

        // Not a host that a header the user added still goes to.
        let now = access(&["a", "b"], &[header("own", "${OWN}", &["a"])]);
        let plan = Plan::new(&access(&["a", "b"], &[]), &now, &access(&["b"], &[]));
        assert!(all(&plan, &now, false).drop_hosts.is_empty());
    }

    #[test]
    fn the_rest_of_the_config_stays_as_it_was() {
        let text = r#"# mine
[tools.t]
path = "/old.wasm" # where it is
sha256 = "sha256:old"
source = "example.com/t:1.0.0"
allowed_hosts = ["a", "b"] # hosts
timeout_secs = 5 # short on purpose
fixed_input = { to = "me" }

[tools.t.headers.X]
value = "${OLD}" # key
hosts = ["a"]

# the agent
[agents.default]
provider = "p"
tools = ["t"]
"#;
        let change = Change {
            add_hosts: vec!["c".into()],
            drop_hosts: vec!["a".into()],
            headers: [
                ("x".to_string(), Some(header("x", "${NEW}", &["b"]))),
                ("y".to_string(), Some(header("y", "${Y}", &["c"]))),
            ]
            .into(),
            dir: Some(Some(Dir {
                dir: "/d".into(),
                resolved: None,
                writable: true,
            })),
        };
        let fields = [
            ("path", Some("/new.wasm".to_string())),
            ("signer", Some("s".to_string())),
        ];
        let new = apply(text, "t", &fields, &change).unwrap();
        for kept in [
            "# mine\n[tools.t]\npath = \"/new.wasm\" # where it is\n",
            "allowed_hosts = [\"b\", \"c\"] # hosts\ntimeout_secs = 5 # short on purpose\n",
            "[tools.t.headers.X]\nvalue = \"${NEW}\" # key\nhosts = [\"b\"]\n",
            "# the agent\n[agents.default]\nprovider = \"p\"\ntools = [\"t\"]\n",
        ] {
            assert!(new.contains(kept), "{kept}\n---\n{new}");
        }
        let config = parse_config(&new).unwrap();
        let table = tool(&config, "t").unwrap();
        let (hosts, grants) = host::install::configured(table).unwrap();
        assert_eq!(hosts, ["b", "c"]);
        assert_eq!(grants.len(), 3);
        assert_eq!(table["signer"].as_str(), Some("s"));

        // Written inline, and everything removed again.
        let text = "[tools]\nt = { path = \"p\", signer = \"s\", allowed_hosts = [\"a\"], headers = { x = { value = \"${K}\", hosts = [\"a\"] } }, dir = \"/d\" }\n";
        let change = Change {
            drop_hosts: vec!["a".into()],
            headers: [("x".to_string(), None)].into(),
            dir: Some(None),
            ..Change::default()
        };
        let new = apply(text, "t", &[("signer", None)], &change).unwrap();
        let config = parse_config(&new).unwrap();
        let keys: Vec<_> = tool(&config, "t").unwrap().keys().collect();
        assert_eq!(keys, ["path"]);
        // And added.
        let change = Change {
            add_hosts: vec!["a".into()],
            headers: [("x".to_string(), Some(header("x", "${K}", &["a"])))].into(),
            ..Change::default()
        };
        let new = apply(&new, "t", &[], &change).unwrap();
        let config = parse_config(&new).unwrap();
        host::install::configured(tool(&config, "t").unwrap()).unwrap();
    }

    #[test]
    fn a_new_signer_has_to_be_accepted() {
        const OLD: &str = "github.com/o/r/.github/workflows/w.yml";
        const NEW: &str = "github.com/o/r2/.github/workflows/w.yml";
        let build = |signer: &str| attest::Build {
            signer: signer.into(),
            commit: "c".into(),
            git_ref: "r".into(),
            run: None,
        };
        let options = |yes: bool, signer: Option<&str>, unsigned: bool| Update {
            names: vec!["t".into()],
            check: false,
            yes,
            signer: signer.map(Into::into),
            unsigned,
            config: PathBuf::new(),
            store: PathBuf::new(),
            data_dir: PathBuf::new(),
        };
        let plain = options(false, None, false);
        assert!(accept(&plain, Some(OLD), vec![build(OLD)]).is_ok());
        for (builds, hint) in [(vec![build(NEW)], "--signer"), (vec![], "--unsigned")] {
            let error = accept(&plain, Some(OLD), builds).unwrap_err();
            assert!(format!("{error:#}").contains(hint), "{error:#}");
        }
        let signer = options(false, Some(NEW), false);
        let accepted = accept(&signer, Some(OLD), vec![build(NEW)]).unwrap();
        assert_eq!(accepted.unwrap().signer, NEW);
        assert!(accept(&signer, Some(OLD), vec![]).is_err());
        // That's for one without any, not for anyone's.
        let unsigned = options(false, None, true);
        assert_eq!(accept(&unsigned, Some(OLD), vec![]).unwrap(), None);
        assert!(accept(&unsigned, Some(OLD), vec![build(NEW)]).is_err());

        // And somebody has to agree to it, saved signer or not.
        let unattended = options(true, None, true);
        for saved in [Some(OLD), None] {
            assert!(accept(&unattended, saved, vec![]).is_err(), "{saved:?}");
        }

        // Without a saved one, somebody has to look.
        assert!(accept(&plain, None, vec![build(NEW)]).unwrap().is_some());
        assert!(accept(&plain, None, vec![]).unwrap().is_none());
        assert!(accept(&options(true, None, false), None, vec![build(NEW)]).is_err());
        assert!(accept(&options(true, Some(NEW), false), None, vec![build(NEW)]).is_ok());
    }

    #[test]
    fn limits_stay_and_are_mentioned() {
        let table = |text: &str| toml::from_str::<toml::Table>(text).unwrap();
        let notes = limits(
            &table("timeout_secs = 10"),
            &table("timeout_secs = 5"),
            &table("timeout_secs = 60\nmax_memory_mb = 64"),
        );
        assert_eq!(
            notes,
            [
                "It now suggests timeout_secs = 60; yours stays 5",
                "It now suggests max_memory_mb = 64; yours stays unset"
            ]
        );
        let same = table("timeout_secs = 10");
        assert!(limits(&same, &table("timeout_secs = 5"), &same).is_empty());
    }

    #[test]
    fn the_agents_that_use_a_tool_are_named() {
        let config = parse_config(
            "[tools.t]\nsource = \"s\"\n[tools.u]\npath = \"p\"\n[agents.a]\ntools = [\"t\", \"u\"]\n[agents.b]\ntools = [\"u\"]\n[agents.c]\n",
        )
        .unwrap();
        assert_eq!(agents_using(&config, &["t"]), ["a"]);
        assert_eq!(from_registries(&config), ["t"]);
    }
}
