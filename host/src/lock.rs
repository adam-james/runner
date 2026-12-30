//! `zaun.lock`: which component each tool with a `source` is. The config
//! says where a tool comes from and what it may do, which people decide;
//! this says which file that turned out to be, which zaun works out.
//! `zaun tools add` writes it, and nothing here downloads.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wasmtime::{Error, Result, bail};

use crate::{ComponentConfig, ZaunConfig, install};

/// Bumped when an older zaun would misread the file.
const FORMAT: u32 = 1;
const HEADER: &str = "# Written by zaun: which component each tool in the config is. Keep it with the\n\
                      # config, and don't edit it.\n";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    version: u32,
    /// By name, as in the config.
    #[serde(default)]
    pub tools: BTreeMap<String, Locked>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Locked {
    /// The config's `source` when this was written.
    pub source: String,
    /// The digest of the registry's manifest, which signatures cover.
    pub manifest: String,
    /// The component's own digest.
    pub sha256: String,
}

impl Default for Lock {
    fn default() -> Self {
        Self {
            version: FORMAT,
            tools: BTreeMap::new(),
        }
    }
}

/// The lock file of the config at `config`: `zaun.lock` for `zaun.toml`.
pub fn path_for(config: &Path) -> PathBuf {
    config.with_extension("lock")
}

/// Where the component with this digest is kept: `<store>/sha256-<hex>.wasm`.
/// Absolute, as agent versions record it.
pub fn stored_path(store: &Path, sha256: &str) -> Result<PathBuf> {
    // Also keeps a digest from being a path out of the store.
    let sha256 = install::normalize_digest(sha256)?;
    let store = std::path::absolute(store)
        .map_err(|e| Error::msg(format!("resolving {}: {e}", store.display())))?;
    Ok(store.join(format!("{}.wasm", sha256.replace(':', "-"))))
}

impl Lock {
    /// The lock file at `path`; an empty one if there's none.
    pub fn read(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => bail!("reading {}: {e}", path.display()),
        };
        Self::parse(&text).map_err(|e| Error::msg(format!("{}: {e}", path.display())))
    }

    fn parse(text: &str) -> Result<Self> {
        // On its own first, as another format may have other fields.
        #[derive(serde::Deserialize)]
        struct Version {
            version: u32,
        }
        let error = |e: toml::de::Error| Error::msg(format!("parsing it: {e}"));
        let Version { version } = toml::from_str(text).map_err(error)?;
        if version != FORMAT {
            bail!("it's in format {version}, and this zaun reads only {FORMAT}");
        }
        toml::from_str(text).map_err(error)
    }

    pub fn render(&self) -> String {
        let text = toml::to_string(self).expect("a lock is serializable");
        format!("{HEADER}{text}")
    }

    /// Sets `path` and `sha256` of a tool that has a `source` instead of a
    /// `path`. One with a `path` stays as it is.
    pub(crate) fn resolve(
        &self,
        name: &str,
        tool: &mut ComponentConfig,
        store: &Path,
    ) -> Result<()> {
        if !tool.path.is_empty() {
            return Ok(());
        }
        let Some(source) = &tool.source else {
            bail!("it needs a `path` or a `source`");
        };
        if tool.sha256.is_some() {
            bail!("`sha256` is for tools with a `path`; the lock file pins one with a `source`");
        }
        let again = format!(
            "to install it again, remove [tools.{name}] from the config and run \
             `zaun tools add {name} {source}`"
        );
        let Some(locked) = self.tools.get(name) else {
            bail!("the lock file has no entry for it; {again}");
        };
        if locked.source != *source {
            bail!(
                "its source is {source}, but the lock file has the component from {}; {again}",
                locked.source
            );
        }
        let path = stored_path(store, &locked.sha256)
            .map_err(|e| Error::msg(format!("in the lock file: {e}")))?;
        if !path.is_file() {
            bail!(
                "its component isn't at {}; if it's in another directory, pass --store, or {again}",
                path.display()
            );
        }
        tool.path = path.to_string_lossy().into_owned();
        tool.sha256 = Some(locked.sha256.clone());
        Ok(())
    }
}

/// The config `text` with each tool's component found, which is what
/// everything but a listing of its tools should start from.
pub(crate) fn config(text: &str, lock: &Lock, store: &Path) -> Result<ZaunConfig> {
    let mut config = parse(text)?;
    for (name, tool) in &mut config.tools {
        lock.resolve(name, tool, store)
            .map_err(|e| Error::msg(format!("[tools.{name}]: {e}")))?;
    }
    Ok(config)
}

/// The config `text`, with tools' components still to be `resolve`d.
pub(crate) fn parse(text: &str) -> Result<ZaunConfig> {
    let config: ZaunConfig =
        toml::from_str(text).map_err(|e| Error::msg(format!("parsing config: {e}")))?;
    for (name, provider) in &config.providers {
        if provider.component.path.is_empty() {
            bail!("[providers.{name}]: it needs a `path`");
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "ghcr.io/o/t:1.0.0";

    fn lock(sha256: &str) -> Lock {
        let locked = Locked {
            source: SOURCE.into(),
            manifest: install::digest(b"manifest"),
            sha256: sha256.into(),
        };
        Lock {
            tools: [("t".to_string(), locked)].into(),
            ..Lock::default()
        }
    }

    fn error(result: Result<ZaunConfig>) -> String {
        result.err().unwrap().to_string()
    }

    #[test]
    fn a_source_is_found_in_the_store_as_a_path_would_be() {
        let store = tempfile::tempdir().unwrap();
        let sha256 = install::digest(b"component");
        let path = stored_path(store.path(), &sha256).unwrap();
        std::fs::write(&path, b"component").unwrap();

        let rest = "allowed_hosts = [\"example.com\"]";
        let source = format!("[tools.t]\nsource = \"{SOURCE}\"\n{rest}");
        // As `tools add` wrote it before there was a lock file.
        let pinned = format!(
            "[tools.t]\npath = {path:?}\nsha256 = \"{sha256}\"\nsource = \"{SOURCE}\"\n{rest}"
        );
        let version = |text: &str, lock: &Lock| {
            let config = config(text, lock, store.path()).unwrap();
            let tool = &config.tools["t"];
            crate::check_sha256(tool, &sha256).unwrap();
            assert!(crate::check_sha256(tool, &install::digest(b"other")).is_err());
            let kind = crate::inspect::ComponentKind::Tool;
            let caps = crate::inspect::Capabilities::from_imports(vec![], kind, "t", tool);
            serde_json::to_value(caps).unwrap()
        };
        // So that moving to the lock file doesn't pause schedules.
        assert_eq!(
            version(&source, &lock(&sha256)),
            version(&pinned, &Lock::default())
        );
    }

    #[test]
    fn a_source_that_cannot_be_found_exactly_is_refused() {
        let store = tempfile::tempdir().unwrap();
        let sha256 = install::digest(b"component");
        let text = format!("[tools.t]\nsource = \"{SOURCE}\"");
        let again = format!("`zaun tools add t {SOURCE}`");

        let missing = error(config(&text, &Lock::default(), store.path()));
        assert!(
            missing.starts_with("[tools.t]: the lock file has no entry"),
            "{missing}"
        );
        assert!(missing.contains(&again), "{missing}");

        let gone = error(config(&text, &lock(&sha256), store.path()));
        assert!(gone.contains("--store") && gone.contains(&again), "{gone}");

        std::fs::write(stored_path(store.path(), &sha256).unwrap(), b"component").unwrap();
        assert!(config(&text, &lock(&sha256), store.path()).is_ok());
        let moved = text.replace("1.0.0", "2.0.0");
        let moved = error(config(&moved, &lock(&sha256), store.path()));
        assert!(
            moved.contains("the component from ghcr.io/o/t:1.0.0"),
            "{moved}"
        );

        let outside = error(config(&text, &lock("../../evil"), store.path()));
        assert!(outside.contains("isn't a SHA-256"), "{outside}");
        let twice = error(config(
            &format!("{text}\nsha256 = \"{sha256}\""),
            &lock(&sha256),
            store.path(),
        ));
        assert!(
            twice.contains("`sha256` is for tools with a `path`"),
            "{twice}"
        );
    }

    #[test]
    fn every_component_needs_a_place() {
        let refused = |text| error(config(text, &Lock::default(), Path::new("/")));
        assert!(refused("[tools.t]\nallowed_hosts = []").contains("a `path` or a `source`"));
        // Only tools are installed from registries.
        let provider = "[providers.p]\nmodel = \"m\"\nsource = \"ghcr.io/o/p:1\"";
        assert!(refused(provider).contains("[providers.p]: it needs a `path`"));
    }

    #[test]
    fn the_file_reads_back_and_other_formats_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_for(&dir.path().join("mine.toml"));
        assert!(path.ends_with("mine.lock"));
        assert_eq!(Lock::read(&path).unwrap(), Lock::default());

        let lock = lock(&install::digest(b"component"));
        std::fs::write(&path, lock.render()).unwrap();
        assert_eq!(Lock::read(&path).unwrap(), lock);

        for (bad, want) in [
            ("version = 2\nother = 1", "format 2"),
            ("", "missing field `version`"),
            ("version = 1\nother = 1", "unknown field"),
        ] {
            std::fs::write(&path, bad).unwrap();
            let error = Lock::read(&path).unwrap_err().to_string();
            assert!(error.contains(want), "{error}");
        }
    }
}
