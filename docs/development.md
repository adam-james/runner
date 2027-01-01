# Development

How the pieces fit together, where they live, and how to test them.

## How it fits together

A sandboxed agent runner. Model providers and tools are WASM components, and a
persistent local daemon wires them together. The host is the only thing that
ever touches API keys or decides which provider/model/tools are in use.

- The **agent loop** is the host's own code: for each turn it loads the
  session, sends the conversation to the agent's provider, runs the tool calls
  the model asks for, and saves the session. An agent definition in the config
  picks its provider, model, tools, and system prompt.
- A **provider** translates a `chat` call into one vendor's API (Anthropic,
  OpenAI, …). It gets `wasi:http`, but can only reach the hosts its config
  allow-lists, and never sees an API key: the host adds the credential
  headers to its outbound requests on the way out.
- A **tool** is the same deal: `wasi:http` restricted to its own
  allow-list, plus any headers the config injects.

Swapping provider, model, or tools is a config change; none of the
components need recompiling.

Replies stream: text is printed as the model generates it. That's built on
WASI 0.3 (Component Model async): `chat` is an `async func` returning a
`stream<string>` of text pieces plus a `future` of the complete response,
across the host/provider boundary. Tools are plain
synchronous WASI 0.2 components. Everything still builds for the
`wasm32-wasip2` Rust target; the async parts come from the `wasip3` crate.

## Layout

- `wit/messages.wit` — the conversation itself (messages and their content
  blocks: text, tool uses, tool results), shared by the host and providers.
- `wit/types.wit` — the types around a `chat` call (`chat-request`/
  `chat-response`, errors, and `chat-stream`: a reply in progress) shared
  by the host and providers.
- `wit/provider.wit` — the provider/host interface. A provider exports an
  async `chat(model, tools, request)` returning a `chat-stream`; the host
  fills in `model` and `tools` from the agent definition and reads the
  stream's text as it arrives.
- `wit/tool.wit` — the tool/host interface. A tool exports `describe()`
  (name, description, JSON input schema) and `call(input-json)`. The host
  calls `describe()` once at startup to learn what's available and to build
  the provider's native tool-calling schema; `call()` runs it.
- `zaun/` — local daemon, durable run queue, HTTP/SSE API, and CLI client.
- `host/` — runtime library. Loads the providers and tools from a TOML config
  file, restricts each provider/tool's outbound
  `wasi:http` to its own allow-list, injects configured headers
  (credentials) into those requests, and runs them under Wasmtime. Its turn
  loop calls the agent's provider, emits typed text, usage, and tool events,
  feeds tool results back to the model, and saves the session after a
  completed turn. It has no provider-specific code, and all terminal
  interaction lives in the CLI.
- `providers/anthropic/`, `providers/openai/` — the provider components,
  for the Messages API and Chat Completions API respectively. Each sends a
  streaming request over WASI 0.3's `wasi:http/client`, forwards text
  deltas as they arrive, and rebuilds the full response (including tool
  calls) from the server-sent events.
- `tools/weather/` — the first tool. Geocodes a location name and fetches
  current conditions from Open-Meteo (free, keyless), plus an hourly
  forecast for up to the next 48 hours if asked for `hours`.
- `tools/sports/` — the second tool. Scores and schedules for a league on a
  given day (NFL, NBA, MLB, NHL, EPL, …) from ESPN's public scoreboard API
  (keyless), optionally filtered to one team. Reads the wall clock
  (`wasi:clocks`) to resolve "today", "yesterday", etc. in US Eastern time.
- `tools/search/` — web search via Tavily. The first tool that needs an
  API key; like the providers, it never sees it — the host injects the
  `authorization` header from the config's `headers`.
- `tools/email/` — `send_email`: sends one email via Resend, whose API key it
  never sees. Pair it with `fixed_input`. See [Email](tools.md#email).
- `tools/hacker-news/` — `hacker_news`: recent Hacker News stories, most
  points first, with article and discussion links, from Algolia's public
  search API (keyless). Titles only. See [AI news](tools.md#ai-news).
- `tools/files/` — `read_file`: reads a text file with numbered lines, a
  page at a time for long ones, or lists a directory. It sees only its
  config's `dir`, read-only, mounted as `/`. See [Files](tools.md#files).
- `tools/write-file/`, `tools/edit-file/` — `write_file` writes a whole
  text file (creating parent directories), and `edit_file` replaces an
  exact piece of one. Both need a `dir` with `dir_writable`. See
  [Files](tools.md#files).
- `tools/propose-changes/` — `propose_changes`: how the builder agent will
  propose a new agent. It only checks the proposal's shape, and reaches
  nothing. See [Conversational setup](conversational-setup.md#how-a-proposal-reaches-the-terminal).
- `tools/rustdocs/` — `rust_docs`: a crate's docs, or one item's, from
  docs.rs (doc.rust-lang.org for `std`, `core` and `alloc`), as text. See
  [Rust docs](tools.md#rust-docs).
- `tools/python/` — runs Python the model writes. The component is
  CPython plus `app.py`, built into a `tool-api` component by
  [componentize-py](https://github.com/bytecodealliance/componentize-py).
  The crate here (`build-python`) is the native program that does that
  build, using componentize-py as a library, so it needs no Python
  install. Python can't be compiled to WASM by itself, so
  this is one interpreter component that takes each script as its input,
  rather than a new component per script. See [Python](tools.md#python).

## Running the tests

The standard tests use deterministic execution without API keys. The additional
runtime tests use the real turn loop and SQLite transcripts with a fixture
provider and tool, and also exercise CLI/daemon processes and crash recovery:

```bash
cargo test -p host -p zaun
cargo build -p test-provider -p test-tool --target wasm32-wasip2
cargo test -p zaun --test runtime -- --ignored
cargo clippy -p host -p zaun --all-targets -- -D warnings
```

Fixtures are test components and should not be included in normal configs.
