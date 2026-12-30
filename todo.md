# TODO

Direction: the agent runtime you can safely hand untrusted tools and untrusted
prompts. Every tool and provider is a WASM component that never sees an API key
and can only reach what its config allows. Make that visible, enforceable, and
the reason to pick zaun.

Focus: background agents that are secure and auditable. Nobody is watching a
background run, so what it may do is fixed before it starts, and the audit log
is how you find out what happened. Agents are the unit of capability: no separate grant
system; for narrower access, define a narrower agent.
An agent can use only the tools in its list, and every tool is sandboxed.

## Next: finish moving tools to OCI registries

`zaun tools add` installs from a registry, and the release workflow publishes
to GHCR (#116). In order, what's left:

1. **Release `weather` 0.1.1 as a trial**, the workflow's first real run. Make
   the package public, install it, check that its SHA-256 is the one CI built,
   read it with `wkg oci pull`, and run an agent with it.
2. **Release the rest:** `edit-file`, `files`, `hacker-news`, `job-boards`,
   `rustdocs`, `search` and `write-file` 0.1.1, and `email` 0.1.0. Push tags one
   at a time and make each package public. Then regenerate `tools/catalog.toml`
   with their references.
3. **Check who built a tool.** A digest says a file didn't change, not who made
   it. The workflow already signs a build attestation; `tools add` should check
   it.
   - Verified: show the workflow and commit, and save the signer in the config.
     Unsigned: warn, and allow it. Invalid, or couldn't be checked: refuse, so
     blocking the check can't make a tool pass as unsigned.
   - Check the certificate, the transparency log and that it's for this
     manifest digest. `--signer` requires a given one, for scripts.
   - The signer isn't part of agent versions, like `source`.
   - First try `sigstore-verify` on a real attestation with every check on. It
     uses aws-lc-rs and zaun uses ring, and Wasmtime panics on tools' HTTPS
     requests if rustls has both; `components_can_use_tls` catches that.
4. **`zaun tools update [NAME…] [--check] [--yes]`**, for tools with a `source`.
   - Take the highest stable version, and show how its access differs. Ask about
     each new host, secret and directory; what was declined stays declined.
     `--yes` updates only tools whose access doesn't grow.
   - Keep the config's own settings, limits and comments.
   - Refuse a version whose signer is missing or isn't the saved one.
   - Say which agents use the tool, as their schedules pause until approved.
5. **Registries only.** Remove installing from URLs and `url` catalog entries;
   tools already installed keep working. Stop creating GitHub releases, and drop
   the workflow's `contents: write`. Decide whether plain HTTP to localhost
   stays.
6. **Delete the old GitHub releases**, the eight `v0.1.0` ones and their tags,
   once every tool installs from GHCR and the catalog has no URLs. This can't be
   undone and breaks old install commands, so list them and ask first. Keep the
   tags that published to GHCR.

Not planned: a `tools push` command (`wkg` does it), or registries that need a
login. The lock file is for later; see [housekeeping.md](housekeeping.md).
