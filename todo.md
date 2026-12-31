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

1. ~~Release `weather` 0.1.1 as a trial.~~ Done: it's public, installs with the
   SHA-256 CI built, `wkg oci pull` reads it, and an agent has run it.
2. ~~Release the rest.~~ Done: all nine tools are on GHCR, and the catalog has
   them.
3. ~~Check who built a tool.~~ Done: `tools add` checks the build attestation,
   and saves the workflow as the tool's `signer`. See
   [Who built it](docs/tools.md#who-built-it).
4. ~~`zaun tools update`.~~ Done: see [Updating](docs/tools.md#updating).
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

## After OCI: conversational setup

Once registry-only distribution and the legacy release cleanup are complete,
build [conversational setup](docs/conversational-setup.md). Start with one
request in `zaun setup` that installs a catalog tool and creates an agent.
The user reviews both changes together before Zaun saves anything.
