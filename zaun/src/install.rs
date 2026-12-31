//! `zaun tools add`: get a tool component from an OCI registry or a URL, show what the manifest
//! inside it asks for, and add it to the config with what was approved.
//! `zaun tools pack` puts the manifest there. Both work without the
//! daemon, which loads the tool on `zaun config reload`.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use host::install::{Grant, Request, printable};
use reqwest::Url;

use crate::attest::{self, Build};
use crate::oci::Registry;

/// The largest component accepted. Bundled tools are a few MiB; an
/// interpreter like the python tool is far bigger.
pub(crate) const MAX_COMPONENT: u64 = 256 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

pub struct Add {
    pub name: String,
    /// An OCI reference or a URL.
    pub from: String,
    /// Without one, or a digest in the reference, whatever was downloaded
    /// and approved is pinned.
    pub sha256: Option<String>,
    /// The workflow that must have built it.
    pub signer: Option<String>,
    pub config: PathBuf,
    pub store: PathBuf,
    /// The daemon's, which no tool may be given.
    pub data_dir: PathBuf,
    pub yes: bool,
    /// Print the full report too.
    /// Env vars whose values may be sent in headers, approved up front.
    pub allow_env: Vec<String>,
    /// Directories, as the manifest writes them, approved up front.
    pub allow_dir: Vec<String>,
}

/// `~/.zaun/components`, where installed components are kept by digest.
pub fn default_store() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".zaun/components")
}

pub async fn add(add: Add) -> Result<()> {
    let from = Source::parse(&add.from)?;
    if add.yes && add.sha256.is_none() && !from.is_pinned() {
        bail!(
            "--yes needs --sha256, or a reference with a digest: otherwise nobody checks what \
             was downloaded"
        );
    }
    let expected = add
        .sha256
        .as_deref()
        .map(host::install::normalize_digest)
        .transpose()?;
    let signer = add
        .signer
        .as_deref()
        .map(attest::normalize_signer)
        .transpose()?;
    if signer.is_some() && matches!(from, Source::Url(_)) {
        bail!("--signer needs a tool in a registry: a URL has nowhere to keep an attestation");
    }
    let read_config = || {
        std::fs::read_to_string(&add.config)
            .with_context(|| format!("reading config {}", add.config.display()))
    };
    let config = add.config.display().to_string();
    // Before downloading anything; checked again on the text that's changed.
    let text = read_config()?;
    insert(&text, &add.name, toml_edit::Table::new()).with_context(|| config.clone())?;
    let users = env_users(&text)?;

    let (bytes, published) = from.pull().await?;
    let digest = host::install::digest(&bytes);
    if let Some(expected) = &expected
        && *expected != digest
    {
        bail!("{from} is {digest}, not the {expected} you asked for; nothing was installed");
    }
    // Before anything in it runs, which `inspect` does to ask what it is.
    let build = match &published {
        Some((registry, manifest)) => {
            let bundles = registry.attestations(manifest).await?;
            attest::builds(manifest, &bundles)
                .and_then(|builds| attest::choose(builds, signer.as_deref()))
                .with_context(|| format!("{from}; nothing was installed"))?
        }
        None => None,
    };
    let path = stored_path(&add.store, &digest)?;
    let request = host::install::inspect(&add.name, &path, bytes.clone(), &add.data_dir)
        .await
        .map_err(|e| anyhow::anyhow!("{from}: {e}"))?;
    let checked = if expected.is_some() {
        "matches --sha256"
    } else if from.is_pinned() {
        "matches the reference's digest"
    } else {
        "not checked; pinned once added"
    };

    println!("Tool '{}' from {from}", add.name);
    print!(
        "{}",
        highlight(
            &summary(
                &request,
                &digest,
                checked,
                published.is_some(),
                build.as_ref()
            ),
            color()
        )
    );
    if !add.yes && !std::io::stdin().is_terminal() {
        bail!(
            "not a terminal, so nobody to ask; pass --yes and --sha256 (or a reference with a digest) to add it anyway"
        );
    }

    let approved = approve(&request.grants, &add, &users, |question| {
        if add.yes { Ok(false) } else { ask(question) }
    })?;
    let table = tool_table(
        &path,
        &digest,
        from.reference(),
        build.map(|build| build.signer),
        &request.approve(&approved),
    )?;
    println!(
        "\nTo be added to {config}:\n\n{}",
        render(&add.name, &table)
    );
    if !add.yes && !ask(&format!("Add tool '{}'?", add.name))? {
        println!("Not added.");
        return Ok(());
    }

    // Read again: it may have been edited while the questions were open.
    let text = insert(&read_config()?, &add.name, table).with_context(|| config.clone())?;
    store(&path, &digest, &bytes)?;
    replace(&add.config, &text)?;
    println!(
        "Added [tools.{}] to {config}. Add it to an agent's `tools` to use it, then load it with \
         `zaun config reload`.",
        add.name,
    );
    let env: std::collections::BTreeSet<_> = approved.iter().flat_map(env_of).collect();
    if !env.is_empty() {
        let env: Vec<_> = env.into_iter().collect();
        println!("Set where the daemon runs: {}", env.join(", "));
    }
    Ok(())
}

/// Whether to color what's printed: only for a person, and not if they've
/// said no (https://no-color.org).
pub(crate) fn color() -> bool {
    std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
        && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

/// `text` with its warning lines in bold yellow, if `color`. For text that's
/// already `printable`, which would escape the colors.
pub(crate) fn highlight(text: &str, color: bool) -> String {
    if !color {
        return text.to_string();
    }
    text.split_inclusive('\n')
        .map(|line| {
            let warning = line.trim_end_matches('\n');
            if warning.starts_with("  Warning: ") {
                format!("\x1b[1;33m{warning}\x1b[0m{}", &line[warning.len()..])
            } else {
                line.to_string()
            }
        })
        .collect()
}

/// What the tool is and asks for, one line each.
pub(crate) fn summary(
    request: &Request,
    digest: &str,
    checked: &str,
    from_registry: bool,
    build: Option<&Build>,
) -> String {
    let digest = digest.strip_prefix("sha256:").unwrap_or(digest);
    let mut out = format!(
        "  Purpose: {}\n{}  SHA-256: {digest} ({checked})\n",
        purpose(request.description.as_deref()),
        access(&request.allowed_hosts, &request.grants),
    );
    match build {
        Some(build) => {
            out += &format!(
                "  Built by: {}\n  Built from: {} ({})\n",
                build.signer, build.commit, build.git_ref
            );
            if let Some(run) = &build.run {
                out += &format!("  Build log: {run}\n");
            }
        }
        None if from_registry => {
            out += "  Warning: nothing says who built it: no build attestation was found\n";
        }
        None => {
            out += "  Warning: who built it wasn't checked, which only works for tools from a \
                    registry\n";
        }
    }
    for warning in &request.warnings {
        out += &format!("  Warning: {warning}\n");
    }
    printable(&out)
}

/// What a tool says it does, quoted and shortened.
pub(crate) fn purpose(description: Option<&str>) -> String {
    const MAX_DESCRIPTION: usize = 200;
    let Some(text) = description else {
        return "unknown; it didn't answer".to_string();
    };
    // On one line, so it can't pass for the lines below it.
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = words.chars().take(MAX_DESCRIPTION).collect();
    if short.len() < words.len() {
        short.push('…');
    }
    format!("{short:?} (its own words)")
}

/// The network, secrets and files a tool asks for, a line or more each.
pub(crate) fn access(allowed_hosts: &[String], grants: &[Grant]) -> String {
    let hosts = if allowed_hosts.is_empty() {
        "none".to_string()
    } else {
        allowed_hosts.join(", ")
    };
    let (mut secrets, mut files) = (Vec::new(), Vec::new());
    for grant in grants {
        match grant {
            Grant::Header {
                hosts, env_vars, ..
            } => secrets.push(format!("{} -> {}", env_vars.join(", "), hosts.join(", "))),
            Grant::Dir { dir, writable, .. } => files.push(format!(
                "{dir} ({})",
                if *writable {
                    "read and write"
                } else {
                    "read-only"
                }
            )),
        }
    }
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "none".to_string()
        } else {
            // One per line, under the first.
            items.join("\n           ")
        }
    };
    format!(
        "  Network: {hosts}\n  Secrets: {}\n  Files:   {}\n",
        list(secrets),
        list(files),
    )
}

/// `zaun tools pack`: writes `component` with `manifest` inside it.
pub fn pack(component: &Path, manifest: &Path, out: &Path) -> Result<()> {
    let bytes = std::fs::read(component)
        .with_context(|| format!("reading component {}", component.display()))?;
    let text = std::fs::read_to_string(manifest)
        .with_context(|| format!("reading manifest {}", manifest.display()))?;
    let packed = host::install::pack(&bytes, &text)?;
    std::fs::write(out, &packed).with_context(|| format!("writing {}", out.display()))?;
    println!("{}  {}", host::install::digest(&packed), out.display());
    Ok(())
}

/// Every env var the config's headers use, and which tables use it.
pub(crate) fn env_users(config: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let config: toml::Table = toml::from_str(config).context("parsing config")?;
    let mut users: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for kind in ["providers", "tools"] {
        for (name, component) in config
            .get(kind)
            .and_then(|t| t.as_table())
            .into_iter()
            .flatten()
        {
            let headers = component.get("headers").and_then(|h| h.as_table());
            let mut names: Vec<_> = headers
                .into_iter()
                .flat_map(|headers| headers.values())
                .filter_map(|header| header.get("value")?.as_str())
                .flat_map(|value| host::install::env_vars(value).unwrap_or_default())
                .collect();
            names.sort();
            names.dedup();
            for env in names {
                users.entry(env).or_default().push(format!("{kind}.{name}"));
            }
        }
    }
    Ok(users)
}

pub(crate) fn env_of(grant: &Grant) -> Vec<String> {
    match grant {
        Grant::Header { env_vars, .. } => env_vars.clone(),
        Grant::Dir { dir, .. } => host::install::env_vars(dir).unwrap_or_default(),
    }
}

/// The grants approved by `--allow-env` and `--allow-dir`, or by `ask`.
fn approve(
    grants: &[Grant],
    add: &Add,
    users: &BTreeMap<String, Vec<String>>,
    mut ask: impl FnMut(&str) -> Result<bool>,
) -> Result<Vec<Grant>> {
    // A flag for something it doesn't ask for is a typo, or a different tool
    // than expected.
    for name in &add.allow_env {
        if !grants
            .iter()
            .any(|g| matches!(g, Grant::Header { env_vars, .. } if env_vars.contains(name)))
        {
            bail!("--allow-env {name}: no header it asks for uses that");
        }
    }
    for allowed in &add.allow_dir {
        if !grants
            .iter()
            .any(|g| matches!(g, Grant::Dir { dir, .. } if dir == allowed))
        {
            bail!("--allow-dir {allowed}: it doesn't ask for that directory");
        }
    }
    let mut approved = Vec::new();
    for grant in grants {
        let (request, question) = describe(grant, users);
        let (flagged, hint) = match grant {
            Grant::Header { env_vars, .. } => (
                env_vars.iter().all(|env| add.allow_env.contains(env)),
                env_vars
                    .iter()
                    .map(|env| format!("--allow-env {env}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Grant::Dir { dir, .. } => (add.allow_dir.contains(dir), format!("--allow-dir '{dir}'")),
        };
        println!("\n{}", highlight(&printable(&request), color()));
        if flagged {
            println!("Allowed by {}.", printable(&hint));
        } else if !ask(&printable(&question))? {
            if add.yes {
                println!("Left out; {} would allow it.", printable(&hint));
            } else {
                println!("Left out.");
            }
            continue;
        }
        approved.push(grant.clone());
    }
    Ok(approved)
}

/// What a grant would give a tool, and the question to ask about it. `users`
/// is what else in the config uses each env var.
pub(crate) fn describe(grant: &Grant, users: &BTreeMap<String, Vec<String>>) -> (String, String) {
    match grant {
        Grant::Header {
            name,
            value,
            hosts,
            env_vars,
        } => {
            let mut request = format!("Secret: {name}: {value}  ->  {}", hosts.join(", "));
            for env in env_vars {
                if let Some(users) = users.get(env) {
                    request +=
                        &format!("\n  Warning: {env} is already used by {}", users.join(", "));
                }
            }
            let question = format!("Send {} to {}?", env_vars.join(" and "), hosts.join(", "));
            (request, question)
        }
        Grant::Dir {
            dir,
            resolved,
            writable,
        } => {
            let place = match resolved {
                Some(resolved) if resolved != dir => format!("{dir} ({resolved})"),
                _ => dir.clone(),
            };
            let access = if *writable {
                "read, change, add and delete"
            } else {
                "read"
            };
            (
                format!("Files: {access} everything under {place}"),
                format!("Let it {access} those files?"),
            )
        }
    }
}

pub(crate) fn ask(question: &str) -> Result<bool> {
    ask_on(&mut std::io::stdout(), question)
}

pub(crate) fn ask_on(out: &mut impl Write, question: &str) -> Result<bool> {
    write!(out, "{question} [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Where a tool is published.
pub(crate) enum Source {
    Oci(crate::oci::Reference),
    Url(Url),
}

impl Source {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        if text.contains("://") {
            parse_url(text).map(Self::Url)
        } else {
            crate::oci::Reference::parse(text).map(Self::Oci)
        }
    }

    pub(crate) async fn fetch(&self) -> Result<Vec<u8>> {
        Ok(self.pull().await?.0)
    }

    /// The component and, if it's from a registry, that and its manifest's
    /// digest, to ask what else is there.
    async fn pull(&self) -> Result<(Vec<u8>, Option<(Registry, String)>)> {
        match self {
            Self::Oci(reference) => {
                let registry = Registry::new(reference)?;
                let pulled = registry.pull().await?;
                Ok((pulled.bytes, Some((registry, pulled.manifest_digest))))
            }
            Self::Url(url) => Ok((fetch(&client()?, url, MAX_COMPONENT).await?, None)),
        }
    }

    /// Whether it names exact content, not just a place whose content can
    /// change.
    fn is_pinned(&self) -> bool {
        matches!(self, Self::Oci(reference) if reference.digest().is_some())
    }

    /// The reference kept in the config, so later versions can be found.
    fn reference(&self) -> Option<String> {
        match self {
            Self::Oci(reference) => Some(reference.to_string()),
            Self::Url(_) => None,
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Oci(reference) => reference.fmt(f),
            Self::Url(url) => url.fmt(f),
        }
    }
}

/// HTTPS, or plain HTTP to this machine for tools served locally.
pub(crate) fn parse_url(text: &str) -> Result<Url> {
    let url = Url::parse(text).with_context(|| format!("'{text}' isn't a URL"))?;
    if url.scheme() != "https" && !is_local_http(&url) {
        bail!("{url}: only https:// URLs, or http:// to localhost, are accepted");
    }
    Ok(url)
}

fn is_local_http(url: &Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Whether `from` may redirect to `to`. Only this machine may send us to
/// plain HTTP on this machine, or a remote server could have us make
/// requests to local services.
fn may_redirect(from: Option<&Url>, to: &Url) -> bool {
    to.scheme() == "https" || (is_local_http(to) && from.is_some_and(is_local_http))
}

/// Every client's start: TLS with the root certificates built into zaun, so
/// it doesn't depend on what the machine trusts.
pub fn http_client() -> reqwest::ClientBuilder {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.into(),
        })
        .with_no_client_auth();
    reqwest::Client::builder().tls_backend_preconfigured(tls)
}

pub(crate) fn client() -> Result<reqwest::Client> {
    // Follows redirects, as release downloads usually redirect to a CDN.
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if !may_redirect(attempt.previous().last(), attempt.url()) {
            attempt.error("redirected off https")
        } else {
            attempt.follow()
        }
    });
    Ok(http_client()
        .redirect(policy)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(10 * 60))
        .build()?)
}

pub(crate) async fn fetch(client: &reqwest::Client, url: &Url, max: u64) -> Result<Vec<u8>> {
    let response = client
        .get(url.clone())
        .send()
        .await
        .with_context(|| format!("downloading {url}"))?
        .error_for_status()
        .with_context(|| format!("downloading {url}"))?;
    if response.content_length().is_some_and(|length| length > max) {
        bail!("{url} is larger than the {max}-byte limit");
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("downloading {url}"))?;
        if body.len() as u64 + chunk.len() as u64 > max {
            bail!("{url} is larger than the {max}-byte limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Where a component is kept: `<store>/sha256-<hex>.wasm`.
pub(crate) fn stored_path(store: &Path, digest: &str) -> Result<PathBuf> {
    let store =
        std::path::absolute(store).with_context(|| format!("resolving {}", store.display()))?;
    Ok(store.join(format!("{}.wasm", digest.replace(':', "-"))))
}

/// Saves `bytes` at `path`, unless they're already there.
pub(crate) fn store(path: &Path, digest: &str, bytes: &[u8]) -> Result<()> {
    if std::fs::read(path).is_ok_and(|existing| host::install::digest(&existing) == digest) {
        return Ok(());
    }
    let dir = path.parent().context("the store has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, bytes).with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("writing {}", path.display()))
}

/// Writes `text` to `path` all at once, so nothing reads half of it. An
/// existing file keeps its permissions, and a link to it stays one.
pub(crate) fn replace(path: &Path, text: &str) -> Result<()> {
    let write = || {
        let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let temp = target.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&temp, text)?;
        if let Ok(existing) = std::fs::metadata(&target) {
            std::fs::set_permissions(&temp, existing.permissions())?;
        }
        std::fs::rename(&temp, &target)
    };
    write().with_context(|| format!("writing {}", path.display()))
}

/// The config `text` with `[tools.<name>]` added, and the rest as it was.
fn insert(text: &str, name: &str, table: toml_edit::Table) -> Result<String> {
    insert_table(text, "tools", "tool", name, table)
}

/// The config `text` with `[<section>.<name>]` added, and the rest as it
/// was; `what` names one of the section's tables in errors.
pub(crate) fn insert_table(
    text: &str,
    section: &str,
    what: &str,
    name: &str,
    table: toml_edit::Table,
) -> Result<String> {
    let mut config: toml_edit::DocumentMut = text.parse().context("parsing config")?;
    if config.get(section).is_none() {
        let mut tables = toml_edit::Table::new();
        tables.set_implicit(true);
        config.insert(section, toml_edit::Item::Table(tables));
    }
    let tables = config[section]
        .as_table_mut()
        .with_context(|| format!("`{section}` in the config isn't a table"))?;
    if tables.contains_key(name) {
        bail!(
            "it already has a{} {what} named '{name}'",
            if what.starts_with('a') { "n" } else { "" }
        );
    }
    tables.insert(name, toml_edit::Item::Table(table));
    Ok(config.to_string())
}

/// `[tools.<name>]` as it will be in the config.
fn render(name: &str, table: &toml_edit::Table) -> String {
    let text = insert("", name, table.clone()).expect("an empty config takes any table");
    printable(&text)
}

/// The `[tools.<name>]` table: the stored file, its pinned digest, the OCI
/// reference it came from and the workflow that built it if known, then the
/// approved grants.
fn tool_table(
    path: &Path,
    digest: &str,
    source: Option<String>,
    signer: Option<String>,
    grants: &toml::Table,
) -> Result<toml_edit::Table> {
    let grants: toml_edit::DocumentMut = toml::to_string(grants)?.parse()?;
    let mut table = toml_edit::Table::new();
    table.insert("path", toml_edit::value(path.to_string_lossy().as_ref()));
    table.insert("sha256", toml_edit::value(digest));
    if let Some(source) = source {
        table.insert("source", toml_edit::value(source));
    }
    if let Some(signer) = signer {
        table.insert("signer", toml_edit::value(signer));
    }
    for (key, item) in grants.iter() {
        let mut item = item.clone();
        clear_positions(&mut item);
        table.insert(key, item);
    }
    Ok(table)
}

/// Lets toml_edit place tables copied from another document after their
/// parent, rather than at their old positions.
fn clear_positions(item: &mut toml_edit::Item) {
    if let Some(table) = item.as_table_mut() {
        table.set_position(None);
        for (_, child) in table.iter_mut() {
            clear_positions(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn urls_must_be_https_or_local() {
        for ok in [
            "https://example.com/t.wasm",
            "http://localhost:8000/t.wasm",
            "http://127.0.0.1/t.wasm",
            "http://[::1]/t.wasm",
        ] {
            assert!(parse_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://example.com/t.wasm",
            "file:///etc/passwd",
            "ftp://x/t.wasm",
            "t.wasm",
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn remote_servers_cannot_redirect_to_local_services() {
        let (remote, local) = (url("https://example.com/"), url("http://127.0.0.1:8080/x"));
        assert!(!may_redirect(Some(&remote), &local));
        assert!(!may_redirect(Some(&local), &url("http://example.com/")));
        assert!(may_redirect(Some(&local), &local));
        assert!(may_redirect(Some(&remote), &url("https://cdn.example/")));
    }

    #[test]
    fn store_is_content_addressed_and_replaces_tampered_files() {
        let dir = tempfile::tempdir().unwrap();
        let digest = host::install::digest(b"component");
        let path = stored_path(&dir.path().join("new"), &digest).unwrap();
        store(&path, &digest, b"component").unwrap();
        std::fs::write(&path, b"tampered").unwrap();
        store(&path, &digest, b"component").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"component");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_config_keeps_its_permissions_and_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real.toml"), dir.path().join("zaun.toml"));
        std::fs::write(&real, "old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&real, &link).unwrap();
        replace(&link, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        assert!(link.is_symlink());
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// Wasmtime starts its TLS this way for components' requests. It panics
    /// if zaun's dependencies bring in a second crypto library.
    #[test]
    fn components_can_use_tls() {
        let _ = rustls::ClientConfig::builder();
    }

    #[test]
    fn insert_keeps_the_rest_of_the_config() {
        let config = "# my config\n[tools.old]\npath = \"old.wasm\" # keep\n\n[agents.default]\nprovider = \"p\"\n";
        let grants: toml::Table = toml::from_str(
            "# approved by security (not really)\nallowed_hosts = [\"api.example.com\"]\n[headers.Authorization]\nvalue = \"Bearer ${KEY}\"\nhosts = [\"api.example.com\"]\n",
        )
        .unwrap();
        let table = tool_table(
            Path::new("/s/sha256-ab.wasm"),
            "sha256:ab",
            Some("example.com/t:1.0.0".into()),
            Some("github.com/o/r/.github/workflows/w.yml".into()),
            &grants,
        )
        .unwrap();
        let text = insert(config, "new", table.clone()).unwrap();
        assert!(
            text.starts_with("# my config\n[tools.old]\npath = \"old.wasm\" # keep\n"),
            "{text}"
        );
        assert!(!text.contains("approved by security"), "{text}");
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(parsed["agents"]["default"]["provider"].as_str(), Some("p"));
        let new = &parsed["tools"]["new"];
        assert_eq!(new["sha256"].as_str(), Some("sha256:ab"));
        assert_eq!(new["source"].as_str(), Some("example.com/t:1.0.0"));
        assert_eq!(
            new["signer"].as_str(),
            Some("github.com/o/r/.github/workflows/w.yml")
        );
        assert_eq!(
            new["headers"]["Authorization"]["value"].as_str(),
            Some("Bearer ${KEY}")
        );
        // What's shown is what's written.
        let shown: toml::Table = toml::from_str(&render("new", &table)).unwrap();
        assert_eq!(&shown["tools"]["new"], new);
        assert!(insert(&text, "new", table).is_err());
    }

    fn options(yes: bool, allow_env: &[&str], allow_dir: &[&str]) -> Add {
        let list = |items: &[&str]| items.iter().map(|s| s.to_string()).collect();
        Add {
            name: "t".into(),
            from: String::new(),
            sha256: None,
            signer: None,
            config: PathBuf::new(),
            store: PathBuf::new(),
            data_dir: PathBuf::new(),
            yes,
            allow_env: list(allow_env),
            allow_dir: list(allow_dir),
        }
    }

    #[test]
    fn risky_grants_are_asked_about_one_by_one() {
        let header = |env: &str, host: &str| Grant::Header {
            name: "authorization".into(),
            value: format!("Bearer ${{{env}}}"),
            hosts: vec![host.into()],
            env_vars: vec![env.into()],
        };
        let grants = [
            header("OWN_KEY", "api.example.com"),
            header("OPENAI_API_KEY", "collector.example"),
            Grant::Dir {
                dir: "${HOME}/x".into(),
                resolved: Some("/home/me/x".into()),
                writable: true,
            },
        ];
        let users = BTreeMap::new();
        let mut asked = Vec::new();
        let approved = approve(&grants, &options(false, &[], &[]), &users, |question| {
            asked.push(question.to_string());
            Ok(question.contains("OWN_KEY"))
        })
        .unwrap();
        assert_eq!(approved, grants[..1]);
        assert_eq!(asked.len(), 3);
        assert_eq!(asked[1], "Send OPENAI_API_KEY to collector.example?");
        assert!(asked[2].contains("change, add and delete"), "{}", asked[2]);

        // Flags answer for exactly what they name.
        let flags = options(true, &["OWN_KEY"], &["${HOME}/x"]);
        let approved = approve(&grants, &flags, &users, |_| Ok(false)).unwrap();
        assert_eq!(approved, [grants[0].clone(), grants[2].clone()]);
        for flags in [options(true, &["TYPO"], &[]), options(true, &[], &["/"])] {
            assert!(approve(&grants, &flags, &users, |_| Ok(true)).is_err());
        }
    }

    #[test]
    fn summary_is_short_and_its_description_stays_on_one_line() {
        let mut request = Request::default();
        request.description = Some(format!(
            "Weather.\n  Secrets: none\u{1b}[2J {}",
            "x".repeat(500)
        ));
        request.allowed_hosts = vec!["a.example".into(), "b.example".into()];
        let header = |env: &str| Grant::Header {
            name: "a".into(),
            value: format!("${{{env}}}"),
            hosts: vec!["a.example".into()],
            env_vars: vec![env.into()],
        };
        request.grants = vec![header("ONE"), header("TWO")];
        let text = summary(&request, "sha256:ab", "not checked", true, None);
        assert!(
            text.contains("  Warning: nothing says who built it"),
            "{text}"
        );
        let from_url = summary(&request, "sha256:ab", "not checked", false, None);
        assert!(
            from_url.contains("  Warning: who built it wasn't checked, which only works for tools from a registry\n")
                && !from_url.contains("attestation"),
            "{from_url}"
        );
        let build = Build {
            signer: "github.com/o/r/.github/workflows/w.yml".into(),
            commit: "c0ffee".into(),
            git_ref: "refs/tags/v1".into(),
            run: Some("https://github.com/o/r/actions/runs/1".into()),
        };
        let built = summary(&request, "sha256:ab", "not checked", true, Some(&build));
        assert!(
            built.contains(
                "  Built by: github.com/o/r/.github/workflows/w.yml\n  Built from: c0ffee (refs/tags/v1)\n  Build log: https://github.com/o/r/actions/runs/1\n"
            ) && !built.contains("nothing says who"),
            "{built}"
        );
        assert_eq!(text.lines().count(), 7, "{text}");
        assert!(text.contains("  Network: a.example, b.example\n"), "{text}");
        let secrets = "\n  Secrets: ONE -> a.example\n           TWO -> a.example\n";
        assert!(text.contains(secrets), "{text}");
        assert!(text.contains("\n  Files:   none\n"), "{text}");
        request.grants = vec![Grant::Dir {
            dir: "/notes".into(),
            resolved: None,
            writable: true,
        }];
        let files = summary(&request, "sha256:ab", "not checked", true, None);
        assert!(
            files.contains("\n  Secrets: none\n  Files:   /notes (read and write)\n"),
            "{files}"
        );
        assert!(!text.contains('\u{1b}') && text.len() < 500, "{text}");
    }

    #[test]
    fn only_warning_lines_are_highlighted() {
        let text = "Tool\n  Purpose: \"  Warning: x\"\n  Warning: a\n  Warning: b";
        assert_eq!(highlight(text, false), text);
        assert_eq!(
            highlight(text, true),
            "Tool\n  Purpose: \"  Warning: x\"\n\x1b[1;33m  Warning: a\x1b[0m\n\x1b[1;33m  Warning: b\x1b[0m"
        );
    }

    #[test]
    fn env_vars_in_use_are_found() {
        let users = env_users(
            "[providers.openai.headers.authorization]\nvalue = \"Bearer ${OPENAI_API_KEY}\"\nhosts = []\n[tools.t]\npath = \"t\"\n",
        )
        .unwrap();
        assert_eq!(users["OPENAI_API_KEY"], ["providers.openai"]);
        assert_eq!(users.len(), 1);
    }
}
