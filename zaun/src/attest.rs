//! Who built a tool. A digest says a file is the one that was approved, not
//! where it came from; a build attestation, a signed statement kept beside
//! the tool in its registry, says which GitHub Actions workflow made it from
//! which commit.
//!
//! The signature is Sigstore's: a short-lived certificate names the workflow,
//! and a public log records that it was used. Both are checked against the
//! keys built into zaun, so nothing is asked of Sigstore's servers, but when
//! it changes its keys zaun has to be updated to accept what they sign.

use anyhow::{Context, Result, bail};
use sigstore_verify::trust_root::{SIGSTORE_PRODUCTION_TRUSTED_ROOT, TrustedRoot};
use sigstore_verify::types::{Bundle, Sha256Hash, SignatureContent};
use sigstore_verify::{VerificationPolicy, Verifier};

const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";
const PROVENANCE: &str = "https://slsa.dev/provenance/v1";

/// A build, as its verified attestation describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Build {
    /// The workflow, like `github.com/owner/repo/.github/workflows/w.yml`:
    /// the same for every version it builds.
    pub signer: String,
    pub commit: String,
    /// What it was built for, like `refs/tags/v1.0.0`.
    pub git_ref: String,
    /// The page of the run that built it, with its log while GitHub keeps it.
    pub run: Option<String>,
}

/// The builds that `bundles` prove made the manifest with this digest. Any
/// that can't be read or doesn't verify is an error, not a tool without one;
/// those that say something other than who built it are left out.
pub fn builds(manifest_digest: &str, bundles: &[Vec<u8>]) -> Result<Vec<Build>> {
    let mut builds = Vec::new();
    for bundle in bundles {
        let bundle = std::str::from_utf8(bundle)
            .context("it isn't text")
            .and_then(|text| Ok(Bundle::from_json(text)?))
            .context("reading its build attestation")?;
        if is_provenance(&bundle).context("reading its build attestation")? {
            builds
                .push(verify(manifest_digest, &bundle).context("checking its build attestation")?);
        }
    }
    Ok(builds)
}

/// Whether it claims to say how something was built. A plain signature
/// doesn't; a statement that doesn't say what it's about is an error.
fn is_provenance(bundle: &Bundle) -> Result<bool> {
    let SignatureContent::DsseEnvelope(envelope) = &bundle.content else {
        return Ok(false);
    };
    let statement: serde_json::Value =
        serde_json::from_slice(envelope.payload.as_bytes()).context("its statement isn't JSON")?;
    let kind = statement
        .get("predicateType")
        .and_then(|kind| kind.as_str())
        .filter(|kind| !kind.is_empty())
        .context("its statement has no predicateType")?;
    Ok(kind == PROVENANCE)
}

fn verify(manifest_digest: &str, bundle: &Bundle) -> Result<Build> {
    let hex = manifest_digest
        .strip_prefix("sha256:")
        .context("not a sha256 digest")?;
    let root = TrustedRoot::from_json(SIGSTORE_PRODUCTION_TRUSTED_ROOT)?;
    // Any signer: who it is gets shown, and compared by the caller.
    let policy = VerificationPolicy::any_identity().require_issuer(GITHUB_ISSUER);
    let verified = Verifier::new(&root)?.verify(Sha256Hash::from_hex(hex)?, bundle, &policy)?;
    if !(verified.certificate_verified() && verified.sct_verified() && verified.tlog_verified()) {
        bail!("not everything about its signature was checked");
    }
    let claims = &verified
        .certificate()
        .context("it has no certificate")?
        .ci_claims;
    let claim = |value: &Option<String>, what: &str| {
        value
            .clone()
            .with_context(|| format!("its certificate doesn't name the {what}"))
    };
    Ok(Build {
        signer: signer(
            &claim(&claims.source_repository_uri, "repository")?,
            &claim(&claims.build_config_uri, "workflow")?,
        )?,
        commit: claim(&claims.source_repository_digest, "commit")?,
        git_ref: claim(&claims.source_repository_ref, "branch or tag")?,
        run: claims.run_invocation_uri.clone(),
    })
}

/// The workflow that ran, without the ref it ran at. That's the repository's
/// own one, not the certificate's subject, which for a reusable workflow is
/// one that any repository can call.
fn signer(repository: &str, workflow: &str) -> Result<String> {
    let (path, _) = workflow
        .split_once('@')
        .with_context(|| format!("{workflow:?} doesn't say which ref it's from"))?;
    if !path
        .strip_prefix(repository)
        .is_some_and(|rest| rest.starts_with("/.github/workflows/"))
    {
        bail!("{workflow:?} isn't a workflow of {repository:?}");
    }
    normalize_signer(path)
}

/// A signer as the config has it, from that or a workflow's URL.
pub fn normalize_signer(text: &str) -> Result<String> {
    let signer = text.strip_prefix("https://").unwrap_or(text);
    let parts: Vec<_> = signer.split('/').collect();
    match parts[..] {
        ["github.com", owner, repo, ".github", "workflows", file]
            if ![owner, repo, file].contains(&"") && !file.contains('@') =>
        {
            Ok(signer.to_string())
        }
        _ => bail!(
            "'{text}' isn't a signer; write it as github.com/OWNER/REPO/.github/workflows/FILE"
        ),
    }
}

/// The build to go by: `expected`'s, if one is given, or the only signer's.
pub fn choose(builds: Vec<Build>, expected: Option<&str>) -> Result<Option<Build>> {
    if let Some(expected) = expected {
        let signers = signers(&builds);
        return match builds.into_iter().find(|build| build.signer == expected) {
            Some(build) => Ok(Some(build)),
            None if signers.is_empty() => {
                bail!("it has no build attestation, so nothing says {expected} built it")
            }
            None => bail!("it was built by {signers}, not {expected}"),
        };
    }
    if let Some(first) = builds.first()
        && builds.iter().any(|build| build.signer != first.signer)
    {
        bail!(
            "it has attestations from {}; pass --signer to say which to go by",
            signers(&builds)
        );
    }
    Ok(builds.into_iter().next())
}

fn signers(builds: &[Build]) -> String {
    let signers: std::collections::BTreeSet<_> =
        builds.iter().map(|build| build.signer.as_str()).collect();
    signers.into_iter().collect::<Vec<_>>().join(" and ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The attestation of `ghcr.io/adam-james/zaun/weather:0.1.1`, as the
    /// release workflow published it.
    pub(crate) const BUNDLE: &str = include_str!("../testdata/weather-0.1.1.sigstore.json");
    const DIGEST: &str = "sha256:12af88dda07991a935a8a63c176bdd5313c9426601b7acf80d98ca56411217cd";
    const SIGNER: &str = "github.com/adam-james/zaun/.github/workflows/release-tool.yml";

    fn check(digest: &str, bundle: &str) -> Result<Vec<Build>> {
        builds(digest, &[bundle.as_bytes().to_vec()])
    }

    /// The bundle with one thing in it changed.
    fn edited(edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut bundle = serde_json::from_str(BUNDLE).unwrap();
        edit(&mut bundle);
        bundle.to_string()
    }

    #[test]
    fn a_real_attestation_says_who_built_it() {
        let build = Build {
            signer: SIGNER.into(),
            commit: "462878e9c8f507f191e2e2eecb3ad0fac1c516be".into(),
            git_ref: "refs/tags/weather-v0.1.1".into(),
            run: Some(
                "https://github.com/adam-james/zaun/actions/runs/52847772102/attempts/2".into(),
            ),
        };
        assert_eq!(check(DIGEST, BUNDLE).unwrap(), [build]);
    }

    #[test]
    fn an_attestation_that_does_not_verify_is_refused() {
        let flip = |value: &mut serde_json::Value| {
            let text = value.as_str().unwrap();
            let (at, middle) = (text.len() / 2, text.as_bytes()[text.len() / 2]);
            let other = if middle == b'A' { "B" } else { "A" };
            *value = format!("{}{other}{}", &text[..at], &text[at + 1..]).into();
        };
        for (what, bundle) in [
            (
                "signature",
                edited(|b| flip(&mut b["dsseEnvelope"]["signatures"][0]["sig"])),
            ),
            (
                "certificate",
                edited(|b| flip(&mut b["verificationMaterial"]["certificate"]["rawBytes"])),
            ),
            (
                "log entry",
                edited(|b| b["verificationMaterial"]["tlogEntries"] = serde_json::json!([])),
            ),
            (
                "time",
                edited(|b| {
                    b["verificationMaterial"]["tlogEntries"][0]["integratedTime"] =
                        "1798673000".into();
                }),
            ),
            ("bundle", "{}".into()),
        ] {
            assert!(check(DIGEST, &bundle).is_err(), "{what}");
        }
        // Another tool's.
        let other = format!("sha256:{}", "ab".repeat(32));
        assert!(check(&other, BUNDLE).is_err());
    }

    #[test]
    fn a_statement_that_cannot_be_read_is_not_a_missing_one() {
        // "not json", {}, {"predicateType":1}, {"predicateType":""} and [].
        for payload in [
            "bm90IGpzb24=",
            "e30=",
            "eyJwcmVkaWNhdGVUeXBlIjoxfQ==",
            "eyJwcmVkaWNhdGVUeXBlIjoiIn0=",
            "W10=",
        ] {
            let bundle = edited(|b| b["dsseEnvelope"]["payload"] = payload.into());
            let error = check(DIGEST, &bundle).unwrap_err();
            assert!(format!("{error:#}").contains("statement"), "{error:#}");
        }
        // {"predicateType":"https://spdx.dev/Document"} is about something else.
        let payload = "eyJwcmVkaWNhdGVUeXBlIjoiaHR0cHM6Ly9zcGR4LmRldi9Eb2N1bWVudCJ9";
        let other = edited(|b| b["dsseEnvelope"]["payload"] = payload.into());
        assert_eq!(check(DIGEST, &other).unwrap(), []);
    }

    #[test]
    fn a_signer_is_the_repositorys_own_workflow() {
        let repo = "https://github.com/o/r";
        let own = "https://github.com/o/r/.github/workflows/w.yml@refs/tags/v1";
        assert_eq!(
            signer(repo, own).unwrap(),
            "github.com/o/r/.github/workflows/w.yml"
        );
        for other in [
            "https://github.com/o/r2/.github/workflows/w.yml@refs/tags/v1",
            "https://github.com/x/shared/.github/workflows/w.yml@refs/tags/v1",
            "https://github.com/o/r/.github/workflows/w.yml",
        ] {
            assert!(signer(repo, other).is_err(), "{other}");
        }
        assert_eq!(
            normalize_signer(&format!("https://{SIGNER}")).unwrap(),
            SIGNER
        );
        for bad in [
            "",
            "o/r",
            "github.com/o/r",
            "example.com/o/r/.github/workflows/w.yml",
        ] {
            assert!(normalize_signer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_expected_signer_must_be_one_of_them() {
        let build = |signer: &str| Build {
            signer: signer.into(),
            commit: "c".into(),
            git_ref: "r".into(),
            run: None,
        };
        let (a, b) = (build("a"), build("b"));
        assert_eq!(choose(vec![], None).unwrap(), None);
        assert_eq!(
            choose(vec![a.clone(), a.clone()], None).unwrap(),
            Some(a.clone())
        );
        assert!(choose(vec![a.clone(), b.clone()], None).is_err());
        assert_eq!(
            choose(vec![a.clone(), b.clone()], Some("b")).unwrap(),
            Some(b)
        );
        assert!(choose(vec![a], Some("b")).is_err());
        assert!(choose(vec![], Some("b")).is_err());
    }
}
