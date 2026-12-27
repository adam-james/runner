# TODO

Direction: the agent runtime you can safely hand untrusted tools and untrusted
prompts. Every tool and provider is a WASM component that never sees an API key
and can only reach what its config allows. Make that visible, enforceable, and
the reason to pick runner.

Focus: background agents that are secure and auditable. Nobody is watching a
background run, so what it may do is fixed before it starts, and the audit log
is how you find out what happened. Agents are the unit of capability: no separate grant
system; for narrower access, define a narrower agent.

## Next: an agent can use only the tools in its list

Three config keys give an agent tools built into the host, outside its `tools`
list and the sandbox, that see beyond the agent itself. Remove them, so every
tool an agent has is listed and sandboxed. The CLI already does the same for
you. One PR each, in this order:

- `read_audit_trails`, with the `run_auditor` example: use `runner runs audit` and `runner runs summary`
- `inspect_components`, with the `security_auditor` example: use `runner tools inspect`
- `search_tools`, with the default agent's builder prompt: use `runner tools search`. This drops the builder agent in section 1

`include_date` stays for now: it grants no access, and scheduled agents use it.

## 1. Build agents without writing code

Describe the agent you want; runner finds the tools, puts it together, and asks
you to approve it. A builder only proposes: the host shows what the agent could
reach, from the config rather than the builder's words, and saves nothing until
you say yes. Every agent is still fixed and reviewed before it runs.

- ~~`runner agents add`: create an agent from a name, prompt, provider and tools; show everything it could reach and ask before saving~~ done: what it reaches, from the config and component imports (README "Adding an agent")
- ~~load config changes without restarting the daemon, so adding an agent doesn't interrupt running work~~ done: `runner config reload`, checked as at startup (README "Reloading the config")
- ~~tool search: installed tools first, then a catalog file with each tool's description, permissions, URL and SHA-256~~ done: `runner tools search`, with this repo's released tools built in (README "Finding a tool")
- a builder agent with two host tools; it can suggest a test prompt and a schedule too
  - ~~one to search for tools~~ done: `search_tools = true` (README "Finding a tool")
  - ~~the builder is the example configs' default agent~~ done: it gives you the commands to run
  - one to propose an agent, so you approve it instead of running commands
- ~~release the other useful bundled tools, so there's something to find~~ done: files, write-file, edit-file, search, rustdocs, hacker-news and job-boards, with weather (not python: `tools/release.sh` can't build it yet)

## 2. Use other people's tools safely

- component registry: content-addressed components with capability manifests
  - ~~`runner tools add <source>` shows a permission prompt before install~~ done: from a URL, with the manifest inside the component (`runner tools pack`) and secrets and directories approved one by one (README "Installing a tool from a URL")
  - a hosted registry or OCI images, if fetching by URL isn't enough
- a tool to write tools: agent writes a tool, it compiles to a component, runs with no network/filesystem by default, and goes live only after its permissions are approved

## 3. Portability and determinism

- portable agents: bundle prompt, tools, and permissions into one artifact that runs with the same guarantees anywhere
- record/replay (also a strong audit tool for background runs): capture a run's provider responses and HTTP traffic and replay exactly, for debugging, evals, and regression tests (builds on the deterministic test harness)

## Service foundation

Implemented: local daemon and CLI, durable run queue and event replay, cancellation,
deadlines, session serialization, and restart recovery. Next milestones and API:
[docs/service.md](docs/service.md).
