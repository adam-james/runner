# TODO

Direction: the agent runtime you can safely hand untrusted tools and untrusted
prompts. Every tool and provider is a WASM component that never sees an API key
and can only reach what its config allows. Make that visible, enforceable, and
the reason to pick runner.

Focus: background agents that are secure and auditable. Nobody is watching a
background run, so what it may do is fixed before it starts, and the audit log
is how you find out what happened. Agents are the unit of capability: no separate grant
system; for narrower access, define a narrower agent.

## 1. Build agents without writing code

Describe the agent you want; runner finds the tools, puts it together, and asks
you to approve it. A builder only proposes: the host shows what the agent could
reach, from the config rather than the builder's words, and saves nothing until
you say yes. Every agent is still fixed and reviewed before it runs.

- ~~`runner agents add`: create an agent from a name, prompt, provider and tools; show everything it could reach and ask before saving~~ done: what it and its delegates reach, from the config and component imports (README "Adding an agent")
- ~~load config changes without restarting the daemon, so adding an agent doesn't interrupt running work~~ done: `runner config reload`, checked as at startup (README "Reloading the config")
- ~~tool search: installed tools first, then a catalog file with each tool's description, permissions, URL and SHA-256~~ done: `runner tools search`, with this repo's released tools built in (README "Finding a tool")
- ~~a builder agent with two host tools; it can suggest a test prompt and a schedule too~~ done
  - ~~one to search for tools~~ done: `search_tools = true` (README "Finding a tool")
  - ~~the builder is the example configs' default agent~~ done
  - ~~one to propose an agent, so you approve it instead of running commands~~ done: `propose_agents = true`, for tools already in the config (README "Approving a proposed agent")
- install a catalog tool a proposed agent needs from the same approval; its secrets and directories still need approving one by one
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
