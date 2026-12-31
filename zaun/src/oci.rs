//! Tools in OCI registries, stored the way the CNCF's Wasm OCI artifact
//! layout says (https://tag-runtime.cncf.io/wgs/wasm/deliverables/wasm-oci-artifact/),
//! which `wkg` and other Wasm tooling read and write too: a manifest with a
//! Wasm config and one layer, the component file as it is. So the layer's
//! digest is the file's SHA-256, the one a config pins.
//!
//! Only what anyone may pull: no credentials are ever sent.

use std::fmt;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use http_body_util::{BodyExt, Limited};
use oci_client::client::{ClientConfig, ClientProtocol};
use oci_client::errors::OciDistributionError;
use oci_client::manifest::{OCI_IMAGE_MEDIA_TYPE, OciImageManifest};
use oci_client::secrets::RegistryAuth;
use oci_client::transport::{Body, BoxError, EffectiveUrl, NoRedirect, Request, Response};

use crate::install::{MAX_COMPONENT, client, http_client};

const CONFIG_MEDIA_TYPE: &str = "application/vnd.wasm.config.v0+json";
const LAYER_MEDIA_TYPE: &str = "application/wasm";
/// The largest manifest or token accepted.
const MAX_METADATA: u64 = 4 * 1024 * 1024;
/// What an attestation's type starts with; a version follows.
const BUNDLE_MEDIA_TYPE: &str = "application/vnd.dev.sigstore.bundle";
/// The most attestations read for one tool, however they're spread over
/// manifests.
const MAX_BUNDLES: usize = 16;

/// Where a tool is in a registry, e.g. `ghcr.io/owner/weather:0.1.0`, or
/// with `@sha256:<hex>` after or instead of the tag.
#[derive(Clone, Debug, PartialEq)]
pub struct Reference(oci_client::Reference);

impl Reference {
    /// Refuses what Docker would fill in, a registry or `:latest`: neither
    /// says which tool was meant.
    pub fn parse(text: &str) -> Result<Self> {
        const FORM: &str = "write it as REGISTRY/NAME:VERSION, like ghcr.io/owner/weather:0.1.0";
        if text.contains("://") {
            bail!("'{text}' is a URL, and tools only install from OCI registries; {FORM}");
        }
        let (registry, name) = text
            .split_once('/')
            .with_context(|| format!("'{text}' doesn't say which registry; {FORM}"))?;
        if registry != "localhost" && !registry.contains(['.', ':']) {
            bail!("'{text}' doesn't say which registry; {FORM}");
        }
        if !name.contains([':', '@']) {
            bail!("'{text}' doesn't say which version; {FORM}");
        }
        let reference: oci_client::Reference = text
            .parse()
            .map_err(|e| anyhow::anyhow!("'{text}' isn't an OCI reference ({e}); {FORM}"))?;
        if let Some(digest) = reference.digest()
            && !digest.starts_with("sha256:")
        {
            bail!("'{text}': only sha256 digests are accepted");
        }
        Ok(Self(reference))
    }

    pub fn digest(&self) -> Option<&str> {
        self.0.digest()
    }

    pub fn tag(&self) -> Option<&str> {
        self.0.tag()
    }

    /// Another version of it.
    pub fn with_tag(&self, tag: &str) -> Self {
        Self(oci_client::Reference::with_tag(
            self.0.registry().into(),
            self.0.repository().into(),
            tag.into(),
        ))
    }

    /// The same version, but only as this exact upload.
    pub fn with_digest(&self, digest: &str) -> Result<Self> {
        Self::parse(&format!("{self}@{digest}"))
    }

    /// Plain HTTP, but only to this machine.
    fn is_local(&self) -> bool {
        let registry = self.0.registry();
        let host = registry.split_once(':').map_or(registry, |(host, _)| host);
        matches!(host, "localhost" | "127.0.0.1")
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A component as pulled.
pub struct Pulled {
    pub bytes: Vec<u8>,
    /// The manifest's, which is what a signature or a `@sha256:` reference
    /// covers. `host::install::digest(&bytes)` is the component's own.
    pub manifest_digest: String,
}

/// The registry a reference is in, asked about that reference.
pub struct Registry {
    client: oci_client::Client,
    reference: Reference,
}

impl Registry {
    pub fn new(reference: &Reference) -> Result<Self> {
        let protocol = if reference.is_local() {
            ClientProtocol::Http
        } else {
            ClientProtocol::Https
        };
        let config = ClientConfig {
            protocol,
            // One component, not one per platform.
            platform_resolver: None,
            user_agent: "zaun",
            ..ClientConfig::default()
        };
        Ok(Self {
            client: oci_client::Client::new_with_transport(config, transport()?),
            reference: reference.clone(),
        })
    }

    /// Every tag it has there: its versions, and anything else.
    pub async fn tags(&self) -> Result<Vec<String>> {
        self.client
            .list_tags(&self.reference.0, &RegistryAuth::Anonymous, None, None)
            .await
            .map(|found| found.tags)
            .map_err(|e| explain(&self.reference, e))
    }

    pub async fn pull(&self) -> Result<Pulled> {
        let reference = &self.reference;
        let (raw, _) = self
            .client
            .pull_manifest_raw(
                &reference.0,
                &RegistryAuth::Anonymous,
                &[OCI_IMAGE_MEDIA_TYPE],
            )
            .await
            .map_err(|e| explain(reference, e))?;
        let manifest_digest = host::install::digest(&raw);
        if let Some(digest) = reference.digest()
            && digest != manifest_digest
        {
            bail!("{reference}: the registry sent {manifest_digest} instead");
        }
        let manifest: OciImageManifest = serde_json::from_slice(&raw)
            .with_context(|| format!("{reference} isn't a Wasm component"))?;
        let layer = layer(&manifest).with_context(|| reference.to_string())?;

        let mut stream = self
            .client
            .pull_blob_stream(&reference.0, layer)
            .await
            .with_context(|| format!("downloading {reference}"))?;
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.with_context(|| format!("downloading {reference}"))?;
            // `transport` limits it too, but not to what the manifest says.
            if bytes.len() + chunk.len() > layer.size as usize {
                bail!("{reference} is larger than its manifest says");
            }
            bytes.extend_from_slice(&chunk);
        }
        let digest = host::install::digest(&bytes);
        if digest != layer.digest {
            bail!(
                "{reference}: its component is {digest}, not the {} its manifest names",
                layer.digest
            );
        }
        Ok(Pulled {
            bytes,
            manifest_digest,
        })
    }

    /// The Sigstore bundles kept beside the manifest `pull` got. None is what
    /// the registry says, which can't be checked; failing to ask is an error.
    /// Asks with the token `pull` was given, so call that first.
    pub async fn attestations(&self, manifest_digest: &str) -> Result<Vec<Vec<u8>>> {
        let asking = || format!("asking the registry who built {}", self.reference);
        let subject = self.at(manifest_digest);
        let found = self
            .client
            .pull_referrers(&subject, None)
            .await
            .with_context(asking)?;
        let is_bundle = |kind: &str| kind.starts_with(BUNDLE_MEDIA_TYPE);
        let found: Vec<_> = found
            .manifests
            .into_iter()
            .filter(|entry| entry.artifact_type.as_deref().is_some_and(is_bundle))
            .collect();
        let limit = |count: usize| {
            if count > MAX_BUNDLES {
                bail!(
                    "{} has more than {MAX_BUNDLES} attestations",
                    self.reference
                );
            }
            Ok(())
        };
        limit(found.len())?;
        let mut bundles = Vec::new();
        for entry in found {
            let (raw, _) = self
                .client
                .pull_manifest_raw(
                    &self.at(&entry.digest),
                    &RegistryAuth::Anonymous,
                    &[OCI_IMAGE_MEDIA_TYPE],
                )
                .await
                .with_context(asking)?;
            let manifest: OciImageManifest = serde_json::from_slice(&raw).with_context(asking)?;
            let layers: Vec<_> = manifest
                .layers
                .iter()
                .filter(|layer| is_bundle(&layer.media_type))
                .collect();
            if layers.is_empty() {
                bail!("{}: an attestation is missing its bundle", self.reference);
            }
            // Before downloading any of them, as they're all kept in memory.
            limit(bundles.len() + layers.len())?;
            for layer in layers {
                let mut stream = self
                    .client
                    .pull_blob_stream(&subject, layer)
                    .await
                    .with_context(asking)?;
                let mut bundle = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.with_context(asking)?;
                    if (bundle.len() + chunk.len()) as u64 > MAX_METADATA {
                        bail!("{}: an attestation is too large", self.reference);
                    }
                    bundle.extend_from_slice(&chunk);
                }
                bundles.push(bundle);
            }
        }
        Ok(bundles)
    }

    /// Another manifest in the same place.
    fn at(&self, digest: &str) -> oci_client::Reference {
        self.reference.0.clone_with_digest(digest.to_string())
    }
}

/// Registries refuse to say whether something private exists, so say what a
/// refusal can mean.
fn explain(reference: &Reference, error: OciDistributionError) -> anyhow::Error {
    let refused = matches!(
        &error,
        OciDistributionError::AuthenticationFailure {
            status: 401 | 403,
            ..
        } | OciDistributionError::UnauthorizedError { .. }
    );
    let error = anyhow::Error::from(error);
    if refused {
        error.context(format!("{reference} doesn't exist or isn't public"))
    } else {
        error.context(format!("asking the registry for {reference}"))
    }
}

/// The one layer a component's manifest may have.
fn layer(manifest: &OciImageManifest) -> Result<&oci_client::manifest::OciDescriptor> {
    let kind = &manifest.config.media_type;
    if kind != CONFIG_MEDIA_TYPE {
        bail!("not a Wasm component: its config is {kind:?}, not {CONFIG_MEDIA_TYPE:?}");
    }
    let [layer] = &manifest.layers[..] else {
        bail!(
            "a component has one layer, but this has {}",
            manifest.layers.len()
        );
    };
    if layer.media_type != LAYER_MEDIA_TYPE {
        bail!(
            "not a Wasm component: its layer is {:?}, not {LAYER_MEDIA_TYPE:?}",
            layer.media_type
        );
    }
    if !u64::try_from(layer.size).is_ok_and(|size| size <= MAX_COMPONENT) {
        bail!(
            "its component is {} bytes; the limit is {MAX_COMPONENT}",
            layer.size
        );
    }
    Ok(layer)
}

/// Sends the registry client's requests with ours, so it follows redirects
/// only off to HTTPS or within this machine, and nothing it reads is unlimited.
fn transport() -> Result<
    impl tower::Service<Request, Response = Response, Error = BoxError, Future: Send + 'static>
    + Clone
    + Send
    + Sync
    + 'static,
> {
    let follow = client()?;
    let direct = http_client()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(60))
        .build()?;
    Ok(tower::service_fn(move |request: Request| {
        // A token must come from the server that was asked for it.
        let client = match request.extensions().get::<NoRedirect>() {
            Some(_) => direct.clone(),
            None => follow.clone(),
        };
        send(client, request)
    }))
}

async fn send(client: reqwest::Client, request: Request) -> Result<Response, BoxError> {
    let limit = if request.uri().path().contains("/blobs/") {
        MAX_COMPONENT
    } else {
        MAX_METADATA
    };
    let (parts, body) = request.into_parts();
    let body = body.collect().await?.to_bytes();
    let request = reqwest::Request::try_from(http::Request::from_parts(parts, body))?;
    // A redirect's URL can hold a signature that grants access to the file.
    let response = client
        .execute(request)
        .await
        .map_err(reqwest::Error::without_url)?;
    let url: http::Uri = response.url().as_str().parse()?;
    let mut response: http::Response<reqwest::Body> = response.into();
    response.extensions_mut().insert(EffectiveUrl(url));
    Ok(response.map(|body| Body::wrap(Limited::new(body, limit as usize))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_say_which_registry_and_version() {
        let digest = format!("sha256:{}", "ab".repeat(32));
        for ok in [
            "ghcr.io/owner/weather:0.1.0".to_string(),
            "localhost:5000/weather:0.1.0".into(),
            format!("ghcr.io/owner/weather@{digest}"),
            format!("ghcr.io/owner/weather:0.1.0@{digest}"),
        ] {
            assert_eq!(Reference::parse(&ok).unwrap().to_string(), ok);
        }
        for bad in [
            "weather",
            "weather:0.1.0",
            "owner/weather:0.1.0",
            "ghcr.io/owner/weather",
            "ghcr.io/owner/weather:",
            "ghcr.io/owner/weather:$(id)",
            "ghcr.io/owner/weather:1 --yes",
            "ghcr.io/owner/weather@sha256:ab",
        ] {
            assert!(Reference::parse(bad).is_err(), "{bad}");
        }
        for url in ["https://example.com/w.wasm", "http://localhost:5000/w:1"] {
            let error = Reference::parse(url).unwrap_err().to_string();
            assert!(
                error.contains("only install from OCI registries"),
                "{error}"
            );
        }
        let sha512 = format!("ghcr.io/o/w@sha512:{}", "ab".repeat(64));
        assert!(Reference::parse(&sha512).is_err());
    }

    #[test]
    fn only_this_machine_is_asked_over_plain_http() {
        for (text, local) in [
            ("localhost/w:1", true),
            ("127.0.0.1:5000/w:1", true),
            ("localhost.example.com/w:1", false),
            ("example.com:80/w:1", false),
        ] {
            assert_eq!(Reference::parse(text).unwrap().is_local(), local, "{text}");
        }
    }

    /// A registry with one component, `w`, that wants a token like real ones
    /// do and sends downloads elsewhere. `edit` changes its manifest.
    struct Fake {
        manifest: Vec<u8>,
        /// What the download gives, whatever the manifest says.
        blob: Vec<u8>,
        /// Where a download is sent, if not to this server's `/cdn`.
        cdn: Option<String>,
        /// Kept beside it, where registries like GHCR do.
        attestation: Option<Vec<u8>>,
        /// How many times its manifest lists it.
        copies: usize,
        /// How many times it was downloaded.
        downloads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// What asking for what's beside it gives; 404 is "not here, see the
        /// tag for it".
        referrers: u16,
    }

    const COMPONENT: &[u8] = b"component";

    impl Fake {
        fn new(edit: impl FnOnce(&mut serde_json::Value)) -> Self {
            let mut manifest = serde_json::json!({
                "schemaVersion": 2,
                "mediaType": OCI_IMAGE_MEDIA_TYPE,
                "config": {
                    "mediaType": CONFIG_MEDIA_TYPE,
                    "digest": host::install::digest(b"{}"),
                    "size": 2,
                },
                "layers": [{
                    "mediaType": LAYER_MEDIA_TYPE,
                    "digest": host::install::digest(COMPONENT),
                    "size": COMPONENT.len(),
                }],
            });
            edit(&mut manifest);
            Self {
                manifest: serde_json::to_vec(&manifest).unwrap(),
                blob: COMPONENT.into(),
                cdn: None,
                attestation: None,
                copies: 1,
                downloads: Default::default(),
                referrers: 404,
            }
        }

        /// The attestation's manifest, and the index that lists it.
        fn beside(&self) -> Option<(Vec<u8>, Vec<u8>)> {
            const KIND: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";
            let bundle = self.attestation.as_ref()?;
            let layer = serde_json::json!({
                "mediaType": KIND,
                "digest": host::install::digest(bundle),
                "size": bundle.len(),
            });
            let manifest = serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 2,
                "mediaType": OCI_IMAGE_MEDIA_TYPE,
                "config": {
                    "mediaType": "application/vnd.oci.empty.v1+json",
                    "digest": host::install::digest(b"{}"),
                    "size": 2,
                },
                "layers": vec![layer; self.copies],
            }))
            .unwrap();
            let entry = |kind: &str| {
                serde_json::json!({
                    "mediaType": OCI_IMAGE_MEDIA_TYPE,
                    "digest": host::install::digest(&manifest),
                    "size": manifest.len(),
                    "artifactType": kind,
                })
            };
            let index = serde_json::json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.index.v1+json",
                // Something else kept there is left alone.
                "manifests": [entry("application/spdx+json"), entry(KIND)],
            });
            Some((manifest, serde_json::to_vec(&index).unwrap()))
        }

        /// Serves it, returning `<registry>/w`.
        async fn serve(self) -> String {
            use axum::http::{HeaderMap, StatusCode, Uri, header};
            use axum::response::{IntoResponse, Redirect};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let registry = address.clone();
            let fake = std::sync::Arc::new(self);
            let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
                let (fake, registry) = (fake.clone(), registry.clone());
                async move {
                    let path = uri.path();
                    if path == "/token" {
                        return axum::Json(serde_json::json!({ "token": "t" })).into_response();
                    }
                    let authorized = headers.get(header::AUTHORIZATION);
                    if path == "/cdn" {
                        return fake.blob.clone().into_response();
                    }
                    if authorized.is_none_or(|value| value != "Bearer t") {
                        let challenge = format!(
                            "Bearer realm=\"http://{registry}/token\",service=\"s\",scope=\"x\""
                        );
                        return (
                            StatusCode::UNAUTHORIZED,
                            [(header::WWW_AUTHENTICATE, challenge)],
                        )
                            .into_response();
                    }
                    if path.starts_with("/v2/w/referrers/") {
                        return StatusCode::from_u16(fake.referrers)
                            .unwrap()
                            .into_response();
                    }
                    let subject = host::install::digest(&fake.manifest).replace(':', "-");
                    if path == format!("/v2/w/manifests/{subject}") {
                        let Some((_, index)) = fake.beside() else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let kind = "application/vnd.oci.image.index.v1+json";
                        return ([(header::CONTENT_TYPE, kind)], index).into_response();
                    }
                    if let (Some((manifest, _)), Some(bundle)) = (fake.beside(), &fake.attestation)
                    {
                        if path.ends_with(&host::install::digest(&manifest)) {
                            let kind = [(header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)];
                            return (kind, manifest).into_response();
                        }
                        if path.ends_with(&host::install::digest(bundle)) {
                            fake.downloads
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            return bundle.clone().into_response();
                        }
                    }
                    if path.starts_with("/v2/w/manifests/") {
                        let kind = [(header::CONTENT_TYPE, OCI_IMAGE_MEDIA_TYPE)];
                        return (kind, fake.manifest.clone()).into_response();
                    }
                    if path.starts_with("/v2/w/blobs/") {
                        let cdn = fake.cdn.clone();
                        return Redirect::temporary(
                            &cdn.unwrap_or(format!("http://{registry}/cdn")),
                        )
                        .into_response();
                    }
                    StatusCode::NOT_FOUND.into_response()
                }
            });
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            format!("{address}/w")
        }
    }

    async fn pull(reference: &str) -> Result<Pulled> {
        Registry::new(&Reference::parse(reference)?)?.pull().await
    }

    async fn refusal(fake: Fake) -> String {
        let name = fake.serve().await;
        let Err(error) = pull(&format!("{name}:0.1.0")).await else {
            panic!("pulled");
        };
        format!("{error:#}")
    }

    #[tokio::test]
    async fn a_component_is_pulled_by_version_or_digest() {
        let fake = Fake::new(|_| {});
        let digest = host::install::digest(&fake.manifest);
        let name = fake.serve().await;
        for reference in [
            format!("{name}:0.1.0"),
            format!("{name}@{digest}"),
            format!("{name}:0.1.0@{digest}"),
        ] {
            let pulled = pull(&reference).await.unwrap();
            assert_eq!(pulled.bytes, COMPONENT);
            assert_eq!(pulled.manifest_digest, digest);
        }
        let other = format!("{name}@sha256:{}", "ab".repeat(32));
        assert!(pull(&other).await.is_err());
    }

    async fn attestations(fake: Fake) -> Result<Vec<Vec<u8>>> {
        let reference = Reference::parse(&format!("{}:0.1.0", fake.serve().await))?;
        let registry = Registry::new(&reference)?;
        let pulled = registry.pull().await?;
        registry.attestations(&pulled.manifest_digest).await
    }

    #[tokio::test]
    async fn attestations_are_found_beside_a_component() {
        let bundle = crate::attest::tests::BUNDLE.as_bytes().to_vec();
        let mut fake = Fake::new(|_| {});
        fake.attestation = Some(bundle.clone());
        assert_eq!(attestations(fake).await.unwrap(), [bundle]);
        assert!(attestations(Fake::new(|_| {})).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_attestation_limit_covers_every_layer() {
        for (copies, want) in [(0, None), (MAX_BUNDLES, Some(MAX_BUNDLES)), (17, None)] {
            let mut fake = Fake::new(|_| {});
            fake.attestation = Some(b"bundle".to_vec());
            fake.copies = copies;
            let downloads = fake.downloads.clone();
            let found = attestations(fake).await;
            assert_eq!(found.ok().map(|bundles| bundles.len()), want, "{copies}");
            // Refused before downloading any.
            let downloads = downloads.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(downloads, want.unwrap_or(0), "{copies}");
        }
    }

    /// Or blocking the question would make a tool pass as one without any.
    #[tokio::test]
    async fn not_finding_out_about_attestations_is_an_error() {
        for status in [403, 429, 500] {
            let mut fake = Fake::new(|_| {});
            fake.referrers = status;
            assert!(attestations(fake).await.is_err(), "{status}");
        }
    }

    #[tokio::test]
    async fn only_a_wasm_component_is_accepted() {
        let error = refusal(Fake::new(|m| {
            m["config"]["mediaType"] = "application/vnd.oci.image.config.v1+json".into();
        }))
        .await;
        assert!(error.contains("not a Wasm component"), "{error}");
        let error = refusal(Fake::new(|m| {
            m["layers"][0]["mediaType"] = "application/vnd.oci.image.layer.v1.tar".into();
        }))
        .await;
        assert!(error.contains("not a Wasm component"), "{error}");
        let error = refusal(Fake::new(|m| {
            let layer = m["layers"][0].clone();
            m["layers"].as_array_mut().unwrap().push(layer);
        }))
        .await;
        assert!(error.contains("has 2"), "{error}");
    }

    #[tokio::test]
    async fn a_component_must_be_what_its_manifest_says() {
        let mut fake = Fake::new(|_| {});
        fake.blob = b"c0mponent".into();
        let error = refusal(fake).await;
        assert!(error.to_lowercase().contains("digest"), "{error}");

        let error = refusal(Fake::new(|m| m["layers"][0]["size"] = 3.into())).await;
        assert!(error.contains("larger than its manifest says"), "{error}");
        for size in [MAX_COMPONENT as i64 + 1, -1] {
            let error = refusal(Fake::new(|m| m["layers"][0]["size"] = size.into())).await;
            assert!(error.contains("the limit is"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_download_cannot_be_sent_to_a_plain_http_server() {
        let mut fake = Fake::new(|_| {});
        fake.cdn = Some("http://cdn.example/w?signature=s3cret".into());
        let error = refusal(fake).await;
        assert!(error.contains("redirected off https"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }
}
