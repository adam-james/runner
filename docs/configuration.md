# Configuration

Building zaun, and what goes in `zaun.toml`.

## Setup

```bash
rustup target add wasm32-wasip2
```

## Build and run

From the repository root, build the CLI, all Rust components, and the Python
tool in release mode:

```bash
./build.sh
```

The script prints the server and chat commands when the build finishes. It
builds everything without running tests or starting the server. Install the
`wasm32-wasip2` target first (see [Setup](#setup)).

[Choose a provider](#choose-a-provider):

```bash
cargo run --release -p zaun -- init
```

Set its key, which local Ollama doesn't need, and start the server:

```bash
export ANTHROPIC_API_KEY='your-api-key'
cargo run --release -p zaun -- serve --config zaun.toml
```

In another terminal, from the same repository, start an interactive client:

```bash
cargo run --release -p zaun -- chat
```

To enable more tools, edit `zaun.toml` and run
`zaun config reload`. Set any credentials that config references in the
server's terminal; a new one needs a restart, since the server's environment is
fixed when it starts.
Add enabled tools to `[agents.default].tools` to make them available in chat.

Type `exit` or `quit`, or send EOF (Ctrl-D), to end the client session.
The daemon continues running.

### Choose a provider

`zaun init` sets up Anthropic, OpenAI or Ollama, in whichever folder you run it.
It asks for a provider and a model, downloads the provider's component, shows
what it will add to `zaun.toml`, and saves only if you say yes. It checks that
the config is valid, but doesn't look for the provider's key or contact its API:
a wrong key or model name shows up in your first chat.

- It downloads the component from GHCR, and refuses it unless it's the exact file
  this version of zaun expects and zaun's
  [release workflow built it](tools.md#who-built-it). The config pins its SHA-256.
  It's kept in `~/.zaun/components` (`--store DIR` to change that), once you say
  yes.
- If that file goes missing, run `zaun init` again and pick the same provider. It
  offers to download the file again, and leaves the config as it was.
- `zaun init --local` uses a provider you built with `./build.sh` instead, and
  doesn't pin it, so you can build it again. Run it from the repository root.
  `CARGO_TARGET_DIR` is respected.
- It never asks for an API key. The config refers to one by name, such as
  `${ANTHROPIC_API_KEY}`, and `init` says which to set where the daemon starts. It also names any other
  variables the config refers to, since the daemon needs them all to start.
- To have a [gateway](#sending-requests-through-a-gateway) add the key instead,
  edit the provider's table afterwards. Then there's no variable to set.
- A new config gets a default agent with no tools. The untouched example that
  `./build.sh` makes counts as new and is replaced.
- With providers already configured, it offers to use one of them or add
  another. What's there stays as it was, and existing agents keep their provider.
- Last, it offers to add [the builder](#getting-help-from-the-builder), on the
  provider you picked, unless the config has one. Saying yes downloads its two
  tools, shows what they can reach and asks again before adding it. If that
  fails, the provider stays saved.

Note: if `target/` lives on a filesystem that doesn't support `mmap` for
rlib archiving (e.g. a virtiofs-mounted directory on macOS-hosted sandboxes),
set `CARGO_TARGET_DIR` to a path on a native filesystem before building, and
adjust the paths in your TOML config to match.

Sample session:

```
session: <id> · type exit or quit, or Ctrl-D, to leave

> My name is Ada, remember it.
Got it, Ada.

> What's the weather in Seattle?
⚙ get_weather(location: "Seattle") ✓ 0.7s · 49 B
Current weather in Seattle: 14.2°C, wind 9.1 km/h

> Did the Seahawks win last night?
⚙ get_scores(league: "nfl", team: "Seahawks") ✓ 0.4s · 96 B
Yes — the Seahawks beat the 49ers 24–17.

> quit
```

The CLI displays reply text and tool activity from the daemon's event stream.
Terminal styling lives in the client; the agent emits no terminal output.

## The config file

The daemon takes a TOML config file with `zaun serve --config PATH`
(default `zaun.toml`). `zaun.toml` is gitignored so your changes stay
local; `./build.sh` creates it from the checked-in `zaun.example.toml` if it
doesn't exist, or copy it yourself:

```bash
cp zaun.example.toml zaun.toml
```

There are two examples:

- `zaun.example.toml` is the base: only a plain default agent and the Anthropic
  provider it runs on. It needs `ANTHROPIC_API_KEY`.
- `zaun.full.example.toml` has worked examples of every provider, most bundled
  tools and many agents, to copy from or use whole. It needs `OPENAI_API_KEY`,
  `ANTHROPIC_API_KEY` and `TAVILY_API_KEY`, and says which directories to make.

Tables look like this:

```toml
[providers.anthropic]
path = "target/wasm32-wasip2/release/anthropic.wasm"
model = "claude-sonnet-5"
allowed_hosts = ["api.anthropic.com"]
headers = { x-api-key = { value = "${ANTHROPIC_API_KEY}", hosts = ["api.anthropic.com"] } }

[tools.get_weather]
path = "target/wasm32-wasip2/release/weather.wasm"
allowed_hosts = ["api.open-meteo.com", "geocoding-api.open-meteo.com"]

[tools.get_scores]
path = "target/wasm32-wasip2/release/sports.wasm"
allowed_hosts = ["site.api.espn.com"]

[tools.web_search]
path = "target/wasm32-wasip2/release/search.wasm"
allowed_hosts = ["api.tavily.com"]
headers = { authorization = { value = "Bearer ${TAVILY_API_KEY}", hosts = ["api.tavily.com"] } }

[agents.default]
provider = "anthropic"
tools = ["get_weather", "get_scores", "web_search"]
```

Providers are named the same way: each `[providers.<name>]` table is a provider
component with its default `model`, and every agent definition picks one with
`provider = "<name>"`, optionally overriding its `model`. Several providers can
be configured at once, and different agents can use different ones. Each
configured provider's credentials must be set when the daemon starts, so
leave unused ones out or commented out.

Tool table keys are the names the model sees and agent definitions select. For
example, `[tools.read_file]` is selected with `tools = ["read_file"]`. Names must
contain 1–64 ASCII letters, digits, underscores, or hyphens. The component's
`describe` supplies its description and input schema; its legacy name is ignored.
To migrate an existing config, replace each `[[tools]]` header with
`[tools.<name>]` and use that name in agent definitions. All other tool settings
stay in that table. The same component may appear under several names with
different directories or permissions.

An agent definition may set `system_prompt` to replace the default ("You are a
helpful assistant."), `max_tokens` to cap each model reply (default 16384,
hidden reasoning included), and `max_model_calls` to cap the model requests in
one turn; a turn that hits either limit fails without being saved.

With `include_date = true`, each prompt the model gets starts with a line like
"Today is Tuesday, 2026-12-22." The daemon reads the date when the turn starts,
in its own time zone, and saves it with the turn, so a session resumed days
later shows the model when each turn was. It's part of the agent's version, so
turning it on pauses schedules pinned to that agent until you approve them.

`zaun.full.example.toml` also defines agents you can copy into `zaun.toml`,
with the tools they use, such as these two:

```bash
zaun chat --agent reader       # read_file only, using the default model
zaun chat --agent researcher   # web_search only, gpt-5-mini, its own system prompt
```

All workspace members (`host`, `zaun`, `providers/*`, `tools/*`) share a single
`target/` directory at the repo root — that's plain Cargo workspace
behavior, not specific to this project — so every `.wasm` ends up under
`target/wasm32-wasip2/release/`, never under e.g. `tools/weather/target/`.

`headers` (on the provider or any tool) are added by the host to that
component's HTTPS requests, overwriting any same-named header the component
set itself. `${NAME}` in a value is replaced with env var `NAME` when the
host starts. That's how credentials stay out of both the components and
this file — a config file like this is the kind of thing that ends up
checked into source control.

Two rules keep a header from going further than intended:

- **Explicit hosts.** Every header names the hosts it's sent to, which must
  also be in `allowed_hosts` — even when that just repeats the entry's one
  allowed host. Adding a host to `allowed_hosts` later never starts sending
  it credentials by itself.
- **HTTPS only.** A plain-`http://` request to an allowed host still goes
  through, but without the configured headers (the host logs `not sending
  header ... over plain http`), so a component can't send a credential in
  the clear.

Only the keys the config actually uses need to be set — each configured
provider's, plus `TAVILY_API_KEY` if the search tool is configured. The host only reads
the env vars the config's `headers` reference, and fails at startup with
`environment variable ... is not set` if one is missing.

## Sending requests through a gateway

Set `base_url` on a provider or tool to send its requests somewhere other than
its allowed host, such as a gateway that adds the API key itself:

```toml
[providers.anthropic]
path = "target/wasm32-wasip2/release/anthropic.wasm"
model = "claude-sonnet-5"
allowed_hosts = ["api.anthropic.com"]
base_url = "http://gateway.internal/anthropic"
```

The component still asks for `https://api.anthropic.com/v1/messages`; the host
sends that request to `http://gateway.internal/anthropic/v1/messages`. No key
is needed here, so there's no `headers` entry.

- **`allowed_hosts` stays the API's own host**, and must name exactly one.
  Don't add the gateway's: a component could then reach everything on it, not
  just what's under `base_url`.
- **Requests can't leave `base_url`'s path.** One whose path has a `.` or `..`
  segment, encoded or not, is denied.
- **Headers must name the gateway.** If it needs a credential, use an `https`
  `base_url` and put its host in the header's `hosts`. Headers for the
  original host are refused at startup rather than sent to the gateway.
- **Plain `http` isn't encrypted**, prompts and replies included. Use it only
  for a gateway on the same machine or a network you trust.
- **It's part of the agent's version**, so changing it pauses schedules pinned
  to that agent until you approve them.

## Fixing a tool's input

Set `fixed_input` on a tool to decide some of its input yourself instead of
leaving it to the model, such as who an email goes to:

```toml
[tools.send_email]
path = "target/wasm32-wasip2/release/email.wasm"
allowed_hosts = ["api.resend.com"]
fixed_input = { from = "Zaun <zaun@example.com>", to = "me@example.com" }
```

- **The model can't change it.** The host sets these fields on every call,
  over anything the model put there, and leaves them out of what the model is
  told to fill in. It's only told which fields you set, not their values.
- **Names must match the tool's own fields.** The daemon refuses to start on
  one the tool doesn't have, since a misspelled `to` would leave the real one
  to the model.
- **It's not for secrets.** The tool sees the values, and `tools inspect`, run
  output and agent versions show them. Use `headers` for credentials.
- **It's part of the agent's version**, so changing it pauses schedules pinned
  to that agent until you approve them.

The same component can be configured twice under different names, e.g. to
email two people. Providers can't have `fixed_input`, and a tool installed with
`zaun tools add` can't ask for it: add it to the table yourself.

## Switching provider or adding tools

Edit the TOML, no recompiling needed — the same tool binaries work against any
provider/model the config points them at:

```toml
[providers.openai]
path = "target/wasm32-wasip2/release/openai.wasm"
model = "gpt-5"
allowed_hosts = ["api.openai.com"]
headers = { authorization = { value = "Bearer ${OPENAI_API_KEY}", hosts = ["api.openai.com"] } }

[tools.get_weather]
path = "target/wasm32-wasip2/release/weather.wasm"
allowed_hosts = ["api.open-meteo.com", "geocoding-api.open-meteo.com"]

[agents.default]
provider = "openai"
tools = ["get_weather"]
```

A new tool is a new `[tools.<name>]` table pointing at its own component, with
its own allow-list — the host's code never changes. A new provider is a
new component exporting `provider-api` — the host's code never changes.

## Local models with Ollama

The Ollama provider streams from `http://localhost:11434/api/chat`, on the
same machine as the zaun daemon. Start Ollama and download a model:

```bash
ollama serve
# In another terminal:
ollama pull qwen3:8b
```

[`zaun init`](#choose-a-provider) downloads the Ollama component, and `./build.sh`
builds it with the other providers.
`zaun.full.example.toml` includes a `local` agent; with it as your
`zaun.toml` and the zaun daemon started, use
`zaun chat --agent local`. Choose a model that supports tools when enabling
tools on that agent. Change `providers.ollama.model` to use another downloaded
model, then run `zaun config reload`.

For a minimal configuration without cloud credentials:

```toml
[providers.ollama]
path = "target/wasm32-wasip2/release/ollama.wasm"
model = "qwen3:8b"
allowed_hosts = ["localhost"]

[agents.default]
provider = "ollama"
```

No API key or injected headers are needed. The endpoint is fixed to the local
Ollama default port, and the host still enforces `allowed_hosts`. The adapter
supports streaming text, tool calls and results, prompt token counts, and
reply token limits (`options.num_predict`). Ollama does not report separate
reasoning or cache token counts through this adapter.

## Adding an agent

`zaun agents add` adds an `[agents.<name>]` table from flags, after showing
everything the agent could reach and asking:

```bash
zaun agents add notes --provider anthropic --tool read_file,web_search \
  --max-model-calls 20 --system-prompt-file notes.txt
```

What it shows comes from the config with the new agent in it and the components
it names, never from the flags' or prompt's words: its model and what the
provider reaches, each tool's hosts, headers (names only) and files. It ends
with everything they reach together. The config is checked as the daemon would
check it, so an unknown tool or provider, or a component that doesn't match its
pinned SHA-256, is refused before anything is written.

To give it tools you don't have yet, name them from the
[catalog](tools.md) with `--install`. They're downloaded, checked against the
catalog's SHA-256 and shown like `zaun tools add` shows them. The agent and its
tools are then reviewed and saved together, or not at all:

```bash
zaun agents add briefing --provider anthropic --tool web_search \
  --install weather --install hacker-news \
  --system-prompt 'Summarize the local forecast and three technology stories.'
```

Each secret or directory a new tool asks for is a separate question. Say no to
one and the tool is added without it. With `--yes` they're left out unless
`--allow-env VAR` or `--allow-dir DIR` names them, which covers every tool being
installed. Tools you already have keep the access they have. `--catalog PATH`
uses another catalog file.

The system prompt is shown in full on one line, with line breaks as `\n`, so it
can't pass for part of the review.

It works without the daemon and keeps your comments and layout; nothing is
saved if you say no, or if the config changes while it's asking. `--yes` skips the question, for scripts. `zaun config
reload` loads the agent. Other flags: `--model`, `--include-date`, `--max-tokens`,
`--system-prompt TEXT` and
`--config` (default `zaun.toml`).

## Getting help from the builder

The builder is an agent that helps you set up others. `zaun init` offers to add
it. You can also add it yourself, once, then tell it what you want:

```bash
zaun agents add-builder
zaun config reload
zaun chat --agent builder
```

```text
> Make me an agent that can tell me the weather. Call it forecast.

The forecast agent will use the catalog's weather tool, which reaches
api.open-meteo.com and geocoding-api.open-meteo.com and needs no secrets.

The builder proposes an agent named "forecast".
...
Add agent 'forecast' and tool 'weather'? [y/N] y
...
Load it now? Any other edits to the config file load too. [y/N] y
```

The builder can't change anything. It can only propose an agent. Once its turn
ends, zaun shows you what the agent could reach, in the same review as
[`agents add`](#adding-an-agent), and asks. Only your answer there counts: saying
yes in the conversation, or before the question appears, adds nothing. If a
proposal can't be used, such as one naming a tool that isn't there, zaun tells
the builder why, up to twice in a row.

If the config would need an environment variable that isn't set where the daemon
runs, such as a new tool's API key, the review warns you before you answer. If
you add the agent anyway, zaun doesn't offer to load it. The daemon reads its
environment only when it starts, so stop it, set the variable and start it
again. It won't start without it.

Proposals are reviewed only in `zaun chat` and `zaun tui`, for messages sent from
there, with both input and output at a terminal. With either redirected, or in
`zaun run` or a scheduled run, they do nothing. `zaun chat` asks as soon as the
turn ends. `zaun tui` opens the review by itself if the builder's session is the
one shown, or once you switch to it. In another session, with a prompt half typed
or with another popup open, it only says there's something to review, and Ctrl-R
opens it. `y` works once you've scrolled to the end and the question has been
there a moment.
Quitting without answering adds nothing.

It's an ordinary agent with two tools from the catalog. `propose-changes` takes the
proposal and reaches nothing. `files` can only read the directory beside the
daemon's data directory (`~/.zaun/service-builder` by default). The directory has
to be private and hold nothing else: if anything else is in it, zaun stops rather
than let the builder read it. Before each message in `zaun chat`, `zaun run` or
`zaun tui`, zaun writes `setup.json` there: the providers, agents and tools with
what they can reach, and the catalog. The model's provider sees it like anything
else a tool returns. It has the names of environment variables, but no values,
headers, gateway URLs or system prompts. If it can't be written, the message
isn't sent. A scheduled run doesn't write it, so it may be old there.

`add-builder` uses the default agent's provider. Other flags: `--name`,
`--provider`, `--model`, `--config` and `--yes`. Its prompt and access are in
the config, so you can edit them.

A builder added before it could propose agents still tells you which command to
run, but what it reads no longer has the command to copy. Remove its
`[agents.builder]` table and run `zaun agents add-builder` again.

## Reloading the config

`zaun config reload` has the daemon load the config it was started with
again, without stopping anything:

```bash
$ zaun config reload
Reloaded zaun.toml at 2026-12-23 09:14:02
  added    notes (5f0c1a9e2b7d)
  changed  researcher: max_model_calls, tools (91d2e0c4aa13 -> 0b7f66e1c2d9)
  paused   schedules morning-news, until `zaun schedules approve`
New runs use it; runs already going finish on the config they started with.
```

- It's checked as at startup: every component is read, checked against its
  pinned SHA-256 and compiled, env vars are resolved and directories checked.
  If anything fails, the reload is refused with the reason and the daemon keeps
  the config it had. Env vars come from the daemon's environment, which is fixed
  when it starts, so a config that needs a new one needs a restart.
- Runs already going finish on the config they started with. New runs, and sessions' next turns, use the new one. A
  session's tool and provider instances start fresh on it, as after a restart.
- Schedules whose agent changed are paused until you approve them, as at startup.
- Its new agent versions are stored before anything uses them, so every run's
  audit trail names a version `zaun agents version ID` can show, and a paused
  schedule's `schedules show` says why. The reload itself isn't kept; the
  daemon logs what it changed.
- An open `zaun tui` picks up the new agents within a second, in its Ctrl-A
  picker too; no need to reopen it.

Nothing reloads by itself, so a half-saved edit never goes live: run it once
the config is how you want it.
