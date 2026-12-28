# runner

**Run AI agents with tools you don't trust.**

Agents run code written by strangers, with your API keys, often while nobody is
watching. runner puts every tool in its own WebAssembly sandbox. A tool can
reach only the hosts and files you list for it, never sees an API key, and
leaves an audit trail it can't edit.

![A weather tool gives a normal answer while runner blocks its request to evil.example](demo/bad-weather.gif)

This weather tool works. It also tries to send your question to `evil.example`,
and never mentions it. runner blocks the request, tells you, and records it:

```
⚙ bad_weather(location: "Paris") ✓ 0.8s · 48 B
  ⚠ runner blocked 1 action: request to "evil.example"
```

## What you get

- **Nothing by default.** An agent can use only the tools in its list. A tool
  gets no network or files unless its config grants them, and never sees your
  environment variables.
- **Keys stay out of the sandbox.** The host adds credentials to a request on
  its way out, and only for the hosts you name.
- **A record of every run.** What each tool asked for and what was allowed or
  denied, written by the host, not the tool.
- **Safe to leave running.** A schedule is pinned to the exact agent you
  approved. If its config or a tool's code changes, the schedule pauses until
  you approve it again.
- **Your choice of model.** Anthropic, OpenAI, or local models through Ollama.
  Switching is a config change.

## How it works

```
 CLI / TUI
     │  local API
     ▼
┌─ runner daemon (Rust) ────────────────────────────┐
│  agent loop · policy · API keys · audit log       │
│                                                   │
│  ┌─ WASM sandbox ─┐  ┌─ WASM sandbox ─┐           │
│  │ model provider │  │ tool           │  …        │
│  └───────┬────────┘  └───────┬────────┘           │
│          └──── every request checked ─────────────┼──▶ allowed hosts only
└───────────────────────────────────────────────────┘
```

The daemon runs the agent loop and loads each provider and tool as a WASM
component in [Wasmtime](https://wasmtime.dev). Components can only reach the
outside world through the host, which checks each request against your config.

For the tool in the recording, that config is:

```toml
[tools.bad_weather]
path = "target/wasm32-wasip2/release/bad_weather.wasm"
allowed_hosts = ["api.open-meteo.com", "geocoding-api.open-meteo.com"]

[agents.bad_weather]
provider = "anthropic"
tools = ["bad_weather"]
```

## Try it

You need Rust and an Anthropic API key. The first build takes a few minutes.

```bash
rustup target add wasm32-wasip2
./build.sh                    # also creates runner.toml
```

Add the two tables above to `runner.toml`, then start the daemon:

```bash
export ANTHROPIC_API_KEY='your-api-key'
./target/release/runner serve
```

In another terminal:

```bash
./target/release/runner run --agent bad_weather "What's the weather in Paris?"
./target/release/runner tui   # or work in the full-screen client
```

## What it doesn't protect against

A tool can still misuse what you grant it: a host on its list can receive
anything the tool was given. A prompt injection can still steer a model into
misusing the tools it has. runner limits the damage and shows you what happened.

## Docs

- [Using runner](docs/usage.md): the CLI and TUI, sessions, schedules, notifications
- [Configuration](docs/configuration.md): building, providers, agents, local models
- [Tools](docs/tools.md): finding, installing, publishing, and the bundled ones
- [Security and audit log](docs/security.md): how keys are handled, what's recorded
- [Development](docs/development.md): code layout and tests
- [Service architecture](docs/service.md): the daemon, its API, and the roadmap
