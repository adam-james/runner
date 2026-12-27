use crate::ComponentConfig;
use wasmparser::{Parser, Payload};
use wasmtime::{Error, Result};

/// Run only `describe`, in a fresh sandbox with no configured capabilities.
/// Fuel bounds CPU-bound guests, including component initialization; the timer
/// also bounds guests waiting on WASI. Failures must not hide the static report.
pub(crate) async fn purpose(bytes: &[u8]) -> Option<String> {
    let bytes = bytes.to_vec();
    describe_within_limits(async {
        tokio::task::spawn_blocking(move || -> Result<_> {
            let mut options = wasmtime::Config::new();
            options
                .wasm_component_model(true)
                .wasm_component_model_async(true)
                .consume_fuel(true);
            let engine = wasmtime::Engine::new(&options)?;
            let component = wasmtime::component::Component::new(&engine, bytes)?;
            let (pre, mut store) = bare_sandbox(&engine, &component)?;
            store.set_fuel(10_000_000)?;
            Ok((pre, store))
        })
        .await
        .map_err(|e| Error::msg(e.to_string()))?
    })
    .await
}

/// `purpose` for a component a runtime already compiled, on its engine. That
/// has no fuel, but its epochs make a CPU-bound guest yield to the timer.
pub(crate) async fn loaded_purpose(
    engine: &wasmtime::Engine,
    component: &wasmtime::component::Component,
) -> Option<String> {
    describe_within_limits(async {
        let (pre, mut store) = bare_sandbox(engine, component)?;
        crate::Runtime::control_store(&mut store);
        Ok((pre, store))
    })
    .await
}

type Pre = crate::tool_guest::ToolGuestPre<crate::SandboxState>;
type Store = wasmtime::Store<crate::SandboxState>;

/// A sandbox with no hosts, headers or files.
fn bare_sandbox(
    engine: &wasmtime::Engine,
    component: &wasmtime::component::Component,
) -> Result<(Pre, Store)> {
    let config: ComponentConfig = toml::from_str("path = ''\nmax_memory_mb = 64")?;
    let audit = crate::SandboxAudit::new(
        "tool",
        "inspection",
        None,
        &crate::audit::AuditCell::default(),
    );
    let store = crate::sandbox_store(engine, &config, &audit)?;
    let mut linker = wasmtime::component::Linker::new(engine);
    crate::linking::link(engine, &mut linker, component, &config)?;
    let pre = crate::tool_guest::ToolGuestPre::new(linker.instantiate_pre(component)?)?;
    Ok((pre, store))
}

async fn describe_within_limits(
    sandbox: impl Future<Output = Result<(Pre, Store)>>,
) -> Option<String> {
    let result = async {
        let (pre, mut store) = sandbox.await?;
        let instance = pre.instantiate_async(&mut store).await?;
        instance
            .local_agent_tool_api()
            .call_describe(&mut store)
            .await
    };
    match tokio::time::timeout(std::time::Duration::from_secs(5), result).await {
        Ok(Ok(description)) => Some(description.description),
        _ => None,
    }
}

/// The outer component's import names.
pub(crate) fn imports(bytes: &[u8]) -> Result<Vec<String>> {
    let mut depth = 0usize;
    let mut names = Vec::new();
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|e| Error::msg(format!("parsing component: {e}")))? {
            Payload::Version { .. } => depth += 1,
            Payload::End(_) => depth -= 1,
            Payload::ComponentImportSection(reader) if depth == 1 => {
                for import in reader {
                    let import = import.map_err(|e| Error::msg(e.to_string()))?;
                    names.push(import.name.name.to_string());
                }
            }
            _ => {}
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_describe_keeps_static_inspection_available() {
        assert_eq!(purpose(&wat_component()).await, None);
    }

    #[test]
    fn imports_are_the_outer_components_only() {
        assert_eq!(
            imports(&wat_component()).unwrap(),
            ["wasi:cli/environment@0.2.0"]
        );
    }

    fn wat_component() -> Vec<u8> {
        wat::parse_str(
            r#"(component
                (import "wasi:cli/environment@0.2.0" (instance))
                (core module
                    (import "env" "get" (func))
                    (func (export "run"))
                    (memory (export "memory") 0)))"#,
        )
        .unwrap()
    }
}
