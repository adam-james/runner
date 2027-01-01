//! Installing a tool someone else built: reading the manifest embedded in its
//! component, checking it, and listing what it asks for so each risky grant
//! can be approved on its own. The manifest is inside the file, so the
//! component's digest covers it too. It's still only the author's request:
//! nothing in it is granted until someone approves it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wasmparser::{Parser, Payload};
use wasmtime::{Error, Result, bail};

use crate::{ComponentConfig, HeaderConfig, SandboxHooks};

/// The interface every tool exports; `check_loads` checks its version and types.
const TOOL_EXPORT: &str = "local:agent/tool-api@";

/// The custom section of the outer component that holds the manifest.
const SECTION: &str = "zaun:manifest";

/// The section's name when zaun was called runner. Tools released then still
/// use it, and a published file never changes, so it's read but not written.
const OLD_SECTION: &str = "runner:manifest";

/// The largest manifest accepted.
const MAX_MANIFEST: usize = 64 * 1024;

/// A file's digest as configs pin it: `sha256:<hex>`.
pub fn digest(bytes: &[u8]) -> String {
    crate::audit::digest(bytes)
}

/// `value` as `sha256:<lowercase hex>`, from either that or bare hex.
pub fn normalize_digest(value: &str) -> Result<String> {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("'{value}' isn't a SHA-256 digest: use 64 hex digits, optionally after 'sha256:'");
    }
    Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
}

/// Characters that can change how the text around them is displayed, or
/// can't be seen: controls (terminal escapes), bidi overrides, zero-width.
fn deceptive(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

/// `text` with everything but line breaks that could disguise it escaped,
/// for printing text that a component or its author chose.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '\n' && deceptive(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// A tool's requested grants: the fields of a `[tools.<name>]` table except
/// `path` and `sha256`, which the installer sets.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    allowed_hosts: Vec<String>,
    #[serde(default)]
    headers: BTreeMap<String, HeaderConfig>,
    dir: Option<String>,
    #[serde(default)]
    dir_writable: bool,
    timeout_secs: Option<u64>,
    max_memory_mb: Option<u64>,
    #[serde(default)]
    fresh_per_call: bool,
}

/// A requested grant that needs its own approval: it hands over a secret,
/// or files.
#[derive(Clone, Debug, PartialEq)]
pub enum Grant {
    Header {
        name: String,
        /// The unexpanded value, e.g. `Bearer ${EXAMPLE_KEY}`.
        value: String,
        hosts: Vec<String>,
        env_vars: Vec<String>,
    },
    Dir {
        /// As the manifest has it, e.g. `${HOME}/notes`.
        dir: String,
        /// With its env vars filled in, if they're set here.
        resolved: Option<String>,
        writable: bool,
    },
}

/// What a tool asks for, checked but not approved.
#[derive(Debug, Default)]
pub struct Request {
    /// What the tool says it does; `None` if asking it failed. Its author's
    /// words, so not to be trusted.
    pub description: Option<String>,
    pub allowed_hosts: Vec<String>,
    /// Things worth a second look, e.g. hosts the component can't use.
    pub warnings: Vec<String>,
    /// Grants to approve one by one.
    pub grants: Vec<Grant>,
    manifest: toml::Table,
}

impl Request {
    /// The manifest's fields for the config, leaving out every grant that
    /// isn't in `approved`.
    pub fn approve(&self, approved: &[Grant]) -> toml::Table {
        let mut table = self.manifest.clone();
        for grant in self.grants.iter().filter(|g| !approved.contains(g)) {
            match grant {
                Grant::Header { name, .. } => {
                    if let Some(headers) = table.get_mut("headers").and_then(|h| h.as_table_mut()) {
                        headers.remove(name);
                    }
                }
                Grant::Dir { .. } => {
                    table.remove("dir");
                    table.remove("dir_writable");
                }
            }
        }
        if table
            .get("headers")
            .and_then(|h| h.as_table())
            .is_some_and(|h| h.is_empty())
        {
            table.remove("headers");
        }
        table
    }
}

/// Checks the component `bytes`, to be stored at `path`, and what its
/// embedded manifest asks for if it were added as `name`. Refuses anything
/// that would stop the daemon, or every session using the tool, from
/// starting. `data_dir` is the daemon's, which no tool may be given.
pub async fn inspect(name: &str, path: &Path, bytes: Vec<u8>, data_dir: &Path) -> Result<Request> {
    inspect_with_dir(name, path, bytes, data_dir, None).await
}

/// `inspect`, for a tool that will be given `dir` rather than the directory
/// its manifest asks for. Refuses one that doesn't ask for any.
pub async fn inspect_with_dir(
    name: &str,
    path: &Path,
    bytes: Vec<u8>,
    data_dir: &Path,
    dir: Option<&str>,
) -> Result<Request> {
    crate::validate_table_key("tool", name)?;
    check_tool(&bytes)?;
    let imports = crate::component::imports(&bytes)?;
    let text = manifest(&bytes)?;
    let (mut config, mut table) = parse(text.as_deref().unwrap_or_default())?;
    if let Some(dir) = dir {
        if config.dir.is_none() {
            bail!("it doesn't ask for a directory, so it can't be given {dir}");
        }
        config.dir = Some(dir.to_string());
        table.insert("dir".into(), dir.into());
    }
    config.path = path.to_string_lossy().into_owned();
    let mut warnings = warnings(&config, &imports);
    if text.is_none() {
        warnings.push(
            "it has no manifest, so it gets no hosts, headers or files; \
             add what it needs to its config table yourself"
                .into(),
        );
    }
    let grants = grants(&config)?;
    if let Some(Grant::Dir {
        dir,
        resolved,
        writable,
    }) = grants.iter().find(|g| matches!(g, Grant::Dir { .. }))
    {
        match resolved {
            None => warnings.push(format!(
                "{dir} uses an env var that isn't set here, so where it is couldn't be checked"
            )),
            Some(resolved) => {
                let resolved = Path::new(resolved);
                if overlaps(resolved, data_dir) {
                    bail!(
                        "it asks for the directory {}, which would give it zaun's data \
                         directory {}; the daemon wouldn't start",
                        printable(&resolved.to_string_lossy()),
                        data_dir.display()
                    );
                }
                if !writable && !resolved.is_dir() {
                    warnings.push(format!(
                        "{dir} doesn't exist; the tool won't load until you create it"
                    ));
                }
            }
        }
    }
    let (bytes, config) = tokio::task::spawn_blocking(move || -> Result<_> {
        check_loads(&bytes, &config)?;
        Ok((bytes, config))
    })
    .await
    .map_err(|e| Error::msg(e.to_string()))??;
    let description = crate::component::purpose(&bytes).await;
    Ok(Request {
        description,
        allowed_hosts: config.allowed_hosts,
        warnings,
        grants,
        manifest: table,
    })
}

/// The hosts and grants that `manifest`, a catalog's copy of a tool's, lists.
/// Checked as an embedded one is, but only a claim about the component:
/// `inspect` reads what it really asks for.
pub fn listed(manifest: &toml::Table) -> Result<(Vec<String>, Vec<Grant>)> {
    let text = toml::to_string(manifest).map_err(|e| Error::msg(e.to_string()))?;
    let (config, _) = parse(&text)?;
    let grants = grants(&config)?;
    Ok((config.allowed_hosts, grants))
}

/// The manifest inside a component; empty if there's none.
pub fn requested(bytes: &[u8]) -> Result<toml::Table> {
    let text = manifest(bytes)?;
    Ok(parse(text.as_deref().unwrap_or_default())?.1)
}

/// The hosts and grants a config's `[tools.<name>]` table has, checked as
/// the daemon would, short of the env vars and the file itself.
pub fn configured(table: &toml::Table) -> Result<(Vec<String>, Vec<Grant>)> {
    let config: ComponentConfig = table
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| Error::msg(e.to_string()))?;
    SandboxHooks::new(&config)?;
    let grants = grants(&config)?;
    Ok((config.allowed_hosts, grants))
}

/// `component` with the manifest `text` embedded, for publishing. Checks
/// both as installing it would, short of where a `dir` is.
pub fn pack(component: &[u8], text: &str) -> Result<Vec<u8>> {
    check_tool(component)?;
    if manifest(component)?.is_some() {
        bail!("the component already has a manifest; start from the original build");
    }
    let (config, _) = parse(text)?;
    grants(&config)?;
    check_loads(component, &config)?;
    let mut section = Vec::new();
    leb128(&mut section, SECTION.len());
    section.extend_from_slice(SECTION.as_bytes());
    section.extend_from_slice(text.as_bytes());
    let mut out = component.to_vec();
    out.push(0); // a custom section
    leb128(&mut out, section.len());
    out.extend_from_slice(&section);
    Ok(out)
}

fn leb128(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// The manifest embedded in the outer component. One in a nested module is
/// ignored: a dependency could have put it there.
fn manifest(bytes: &[u8]) -> Result<Option<String>> {
    let mut depth = 0usize;
    let mut found = None;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|e| Error::msg(format!("parsing component: {e}")))? {
            Payload::Version { .. } => depth += 1,
            Payload::End(_) => depth -= 1,
            Payload::CustomSection(section)
                if depth == 1 && [SECTION, OLD_SECTION].contains(&section.name()) =>
            {
                if found.is_some() {
                    bail!("the component has more than one manifest");
                }
                if section.data().len() > MAX_MANIFEST {
                    bail!("the manifest is larger than {MAX_MANIFEST} bytes");
                }
                let text = std::str::from_utf8(section.data())
                    .map_err(|_| Error::msg("the manifest isn't UTF-8"))?;
                found = Some(text.to_string());
            }
            _ => {}
        }
    }
    Ok(found)
}

fn parse(text: &str) -> Result<(ComponentConfig, toml::Table)> {
    if text.len() > MAX_MANIFEST {
        bail!("the manifest is larger than {MAX_MANIFEST} bytes");
    }
    // The error quotes the manifest.
    let error = |e: toml::de::Error| Error::msg(printable(&format!("parsing manifest: {e}")));
    let table: toml::Table = toml::from_str(text).map_err(error)?;
    check_text(&toml::Value::Table(table.clone()))?;
    let manifest: Manifest = toml::from_str(text).map_err(error)?;
    for host in &manifest.allowed_hosts {
        let valid = |c: char| c.is_ascii_alphanumeric() || ".-_:[]".contains(c);
        if host.is_empty() || !host.chars().all(valid) {
            bail!("manifest host '{host}' isn't a host name");
        }
    }
    for (name, header) in &manifest.headers {
        // A literal credential in a published file would be someone else's
        // key, and sent with every request.
        if !header.value.contains("${") {
            bail!(
                "manifest header '{name}' has a literal value; it must name the env var that \
                 holds the credential, e.g. \"Bearer ${{EXAMPLE_API_KEY}}\""
            );
        }
    }
    if manifest.dir_writable && manifest.dir.is_none() {
        bail!("the manifest sets dir_writable without a dir; the tool couldn't load");
    }
    let config = ComponentConfig {
        path: String::new(),
        sha256: None,
        source: None,
        allowed_hosts: manifest.allowed_hosts,
        // Where requests really go is for the user's config to say.
        base_url: None,
        headers: manifest.headers,
        dir: manifest.dir,
        dir_writable: manifest.dir_writable,
        timeout_secs: manifest.timeout_secs,
        max_memory_mb: manifest.max_memory_mb,
        fresh_per_call: manifest.fresh_per_call,
        fixed_input: BTreeMap::new(),
    };
    // The check the daemon makes at startup, short of the env vars.
    SandboxHooks::new(&config)?;
    Ok((config, table))
}

/// Refuses keys and strings that could disguise what's being approved.
fn check_text(value: &toml::Value) -> Result<()> {
    let check = |text: &str| {
        if text.chars().any(deceptive) {
            bail!(
                "the manifest has control or invisible characters in '{}'",
                printable(text).replace('\n', "\\n")
            );
        }
        Ok(())
    };
    match value {
        toml::Value::String(text) => check(text),
        toml::Value::Array(items) => items.iter().try_for_each(check_text),
        toml::Value::Table(table) => table.iter().try_for_each(|(key, value)| {
            check(key)?;
            check_text(value)
        }),
        _ => Ok(()),
    }
}

fn grants(config: &ComponentConfig) -> Result<Vec<Grant>> {
    let mut grants = Vec::new();
    for (name, header) in &config.headers {
        grants.push(Grant::Header {
            name: name.clone(),
            value: header.value.clone(),
            hosts: header.hosts.clone(),
            env_vars: env_vars(&header.value)?,
        });
    }
    if let Some(dir) = &config.dir {
        env_vars(dir)?;
        grants.push(Grant::Dir {
            dir: dir.clone(),
            resolved: crate::expand_env(dir).ok(),
            writable: config.dir_writable,
        });
    }
    Ok(grants)
}

/// Every `${NAME}` that `template` references, sorted and deduplicated.
pub fn env_vars(template: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        let Some(end) = rest[start..].find('}') else {
            bail!("unterminated ${{ in '{template}'");
        };
        let name = &rest[start + 2..start + end];
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("'{name}' in '{template}' isn't an env var name");
        }
        names.push(name.to_string());
        rest = &rest[start + end + 1..];
    }
    names.sort();
    names.dedup();
    Ok(names)
}

fn warnings(config: &ComponentConfig, imports: &[String]) -> Vec<String> {
    let imports_any = |package: &str| imports.iter().any(|import| import.starts_with(package));
    let mut out = Vec::new();
    if imports_any("wasi:http/") && config.allowed_hosts.is_empty() {
        out.push(
            "it imports wasi:http but requests no hosts, so its requests will all be refused"
                .into(),
        );
    }
    if !imports_any("wasi:http/") && !config.allowed_hosts.is_empty() {
        out.push("it requests hosts but doesn't import wasi:http, so it can't use them".into());
    }
    if config.dir.is_some() && !imports_any("wasi:filesystem/") {
        out.push("it requests a dir but doesn't import wasi:filesystem, so it can't use it".into());
    }
    out
}

/// Whether one directory is, or is inside, the other. Either may not exist
/// yet.
fn overlaps(a: &Path, b: &Path) -> bool {
    let (a, b) = (resolve(a), resolve(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// `path` with symlinks resolved as far as it exists.
fn resolve(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    for ancestor in path.ancestors() {
        if let Ok(real) = ancestor.canonicalize() {
            let rest = path.strip_prefix(ancestor).expect("an ancestor");
            return if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
        }
    }
    path
}

/// Compiles and links the component as the daemon and a session would.
fn check_loads(bytes: &[u8], config: &ComponentConfig) -> Result<()> {
    let refuse = |e: Error| Error::msg(printable(&format!("zaun can't load it: {e:#}")));
    let engine = crate::new_engine()?;
    let component = wasmtime::component::Component::new(&engine, bytes).map_err(refuse)?;
    let mut linker = wasmtime::component::Linker::new(&engine);
    crate::linking::link(&engine, &mut linker, &component, config).map_err(refuse)?;
    let pre = linker.instantiate_pre(&component).map_err(refuse)?;
    crate::tool_guest::ToolGuestPre::new(pre).map_err(refuse)?;
    Ok(())
}

/// Refuses a component that doesn't export the tool interface, or whose
/// import and export names could disguise the report they're printed in.
fn check_tool(bytes: &[u8]) -> Result<()> {
    let mut depth = 0usize;
    let mut tool = false;
    let check = |name: &str| {
        if name.chars().all(|c| c.is_ascii_graphic()) {
            return Ok(());
        }
        bail!(
            "the component has an unprintable import or export name: '{}'",
            printable(name).replace('\n', "\\n")
        )
    };
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|e| Error::msg(format!("parsing component: {e}")))? {
            Payload::Version { .. } => depth += 1,
            Payload::End(_) => depth -= 1,
            Payload::ComponentImportSection(reader) if depth == 1 => {
                for import in reader {
                    check(import.map_err(|e| Error::msg(e.to_string()))?.name.name)?;
                }
            }
            Payload::ComponentExportSection(reader) if depth == 1 => {
                for export in reader {
                    let export = export.map_err(|e| Error::msg(e.to_string()))?;
                    check(export.name.name)?;
                    tool |= export.name.name.starts_with(TOOL_EXPORT);
                }
            }
            _ => {}
        }
    }
    if !tool {
        bail!("it isn't a zaun tool: it doesn't export {TOOL_EXPORT}*");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error<T>(result: Result<T>) -> String {
        result.err().expect("an error").to_string()
    }

    /// Exports the tool interface at `version` by name only.
    fn hollow_tool(version: &str) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(component (instance $e) (export "local:agent/tool-api@{version}" (instance $e)))"#
        ))
        .unwrap()
    }

    #[test]
    fn digests_are_normalized() {
        let hex = "AB".repeat(32);
        let want = format!("sha256:{}", "ab".repeat(32));
        assert_eq!(normalize_digest(&hex).unwrap(), want);
        assert_eq!(normalize_digest(&format!("sha256:{hex}")).unwrap(), want);
        for bad in ["", "sha256:", "abc", &"g".repeat(64), &"a".repeat(65)] {
            assert!(normalize_digest(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn manifest_rejects_what_it_may_not_ask_for() {
        for (text, want) in [
            ("path = \"/bin/sh\"", "unknown field"),
            ("sha256 = \"x\"", "unknown field"),
            ("source = \"ghcr.io/o/t:1.0.0\"", "unknown field"),
            ("dir_writable = true", "without a dir"),
            (
                "allowed_hosts = [\"a.example\"]\n[headers.A]\nvalue = \"Bearer sk-1\"\nhosts = [\"a.example\"]",
                "literal value",
            ),
            (
                "[headers.A]\nvalue = \"${K}\"\nhosts = [\"x.example\"]",
                "not in allowed_hosts",
            ),
            (
                "allowed_hosts = [\"a.example, b.example\"]",
                "isn't a host name",
            ),
        ] {
            let error = error(parse(text));
            assert!(error.contains(want), "{text}: {error}");
        }
    }

    #[test]
    fn manifest_text_cannot_disguise_the_prompt() {
        for text in [
            r#"allowed_hosts = ["\u001b[2K\rapi.example.com"]"#,
            r#"dir = "/tmp/a\n;; dir: none""#,
            "dir = \"/tmp/\u{202e}cod\"",
            "dir = \"/tmp/\u{200b}x\"",
            "allowed_hosts = [\"a.example\"]\n[headers.\"A\\u001b\"]\nvalue = \"${K}\"\nhosts = [\"a.example\"]",
            // A syntax error quotes the line it's on.
            "dir = \"/x\" \u{9b}2K",
        ] {
            let error = error(parse(text));
            assert!(
                !error.chars().any(|c| c != '\n' && deceptive(c)),
                "{error:?}"
            );
        }
        assert!(parse("dir = \"/tmp/Документы\"").is_ok());
    }

    #[test]
    fn env_vars_are_collected_and_checked() {
        assert_eq!(env_vars("${B}/${A}-${B}").unwrap(), ["A", "B"]);
        assert!(env_vars("${NOT CLOSED").is_err());
        assert!(env_vars("${$(id)}").is_err());
    }

    #[test]
    fn only_approved_grants_reach_the_config() {
        let (config, manifest) = parse(
            r#"
            allowed_hosts = ["a.example", "b.example"]
            dir = "/notes"
            dir_writable = true
            timeout_secs = 5
            [headers.A]
            value = "${ONE}"
            hosts = ["a.example"]
            [headers.B]
            value = "${TWO}"
            hosts = ["b.example"]
            "#,
        )
        .unwrap();
        let request = Request {
            description: None,
            allowed_hosts: Vec::new(),
            warnings: Vec::new(),
            grants: grants(&config).unwrap(),
            manifest: manifest.clone(),
        };
        assert_eq!(request.grants.len(), 3);
        assert_eq!(request.approve(&request.grants), manifest);
        let some = request.approve(&request.grants[..1]);
        assert!(some["headers"].get("A").is_some() && some["headers"].get("B").is_none());
        let none = request.approve(&[]);
        let keys: Vec<_> = none.keys().map(String::as_str).collect();
        assert_eq!(keys, ["allowed_hosts", "timeout_secs"]);
    }

    #[test]
    fn warnings_point_out_unusable_grants() {
        let config = parse("allowed_hosts = [\"a.example\"]\ndir = \"/d\"")
            .unwrap()
            .0;
        assert_eq!(warnings(&config, &[]).len(), 2);
        let imports = [
            "wasi:http/outgoing-handler@0.2.6".into(),
            "wasi:filesystem/types@0.2.6".into(),
        ];
        assert!(warnings(&config, &imports).is_empty());
        let config = parse("").unwrap().0;
        assert!(warnings(&config, &imports[..1])[0].contains("requests no hosts"));
    }

    #[test]
    fn directories_overlap_even_before_they_exist() {
        let root = std::env::temp_dir();
        let data = root.join("zaun-no-such-dir/service");
        assert!(overlaps(&root, &data));
        assert!(overlaps(&data.join("x"), &data));
        assert!(overlaps(&data, &data));
        assert!(!overlaps(&root.join("zaun-no-such-dir/other"), &data));
    }

    #[test]
    fn the_manifest_is_read_from_the_outer_component_only() {
        let nested =
            wat::parse_str(r#"(component (core module (@custom "zaun:manifest" "dir = '/'")))"#)
                .unwrap();
        assert_eq!(manifest(&nested).unwrap(), None);
        let outer = wat::parse_str(r#"(component (@custom "zaun:manifest" "x"))"#).unwrap();
        assert_eq!(manifest(&outer).unwrap().as_deref(), Some("x"));
        let two = wat::parse_str(
            r#"(component (@custom "zaun:manifest" "x") (@custom "zaun:manifest" "y"))"#,
        )
        .unwrap();
        assert!(error(manifest(&two)).contains("more than one"));
        // Under the old name too, but not one of each.
        let old = wat::parse_str(r#"(component (@custom "runner:manifest" "x"))"#).unwrap();
        assert_eq!(manifest(&old).unwrap().as_deref(), Some("x"));
        let both = wat::parse_str(
            r#"(component (@custom "runner:manifest" "x") (@custom "zaun:manifest" "y"))"#,
        )
        .unwrap();
        assert!(error(manifest(&both)).contains("more than one"));
    }

    #[tokio::test]
    async fn components_the_zaun_cannot_load_are_refused() {
        let inspect = |bytes| inspect("t", Path::new("/t.wasm"), bytes, Path::new("/no/data"));
        let not_a_tool = wat::parse_str("(component)").unwrap();
        assert!(error(inspect(not_a_tool).await).contains("isn't a zaun tool"));
        // The right name, with nothing behind it or at another version.
        for version in ["0.1.0", "0.9.0"] {
            let error = error(inspect(hollow_tool(version)).await);
            assert!(error.contains("zaun can't load it"), "{error}");
        }
    }
}
