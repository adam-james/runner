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

## Conversational setup complete

We built [conversational setup](docs/conversational-setup.md) in three steps.
What's left is under [later work](docs/conversational-setup.md#later-work).

1. Done: [`zaun init`](docs/configuration.md#choose-a-provider) configures a
   locally built provider.
2. Done: [`zaun agents add forecast --provider anthropic --install weather`](docs/configuration.md#adding-an-agent)
   reviews an agent and its new tools and saves them together.
3. `zaun chat --agent builder` uses ordinary sandboxed tools to propose
   changes. The local client reuses the review and save logic from step 2.
   Done for [new agents](docs/configuration.md#getting-help-from-the-builder),
   and `zaun init` offers to add the builder.

## OCI migration complete

All nine catalog tools install from GHCR. We verified each installation
against the catalog SHA-256 and the release workflow's signature. The eight
legacy GitHub releases and their tags have been removed.

- `zaun tools add` installs only from OCI registries. Plain HTTP is supported
  on localhost for testing.
- [Build verification](docs/tools.md#who-built-it) records the signer for
  [tool updates](docs/tools.md#updating).
- The release workflow publishes to GHCR and puts installation instructions
  in the run summary.

Use `wkg` to push tools. A `tools push` command and registries that require
login are out of scope. The lock file is deferred (see [housekeeping](housekeeping.md)).
