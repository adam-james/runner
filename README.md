# runner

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

### API keys never enter the sandbox

No provider or tool ever holds a credential. Header values like
`Bearer ${TAVILY_API_KEY}` are resolved by the host from the daemon's
environment and added to a component's outbound request on its way out,
and only when that request goes to a host the header's `hosts` list names.
The component can't read them, can't send them anywhere else, and can't
reach hosts outside its `allowed_hosts` at all. A component that's
compromised, or tricked by a prompt injection, has no key to leak.

To see what a component can do before relying on it:

```bash
runner tools list
runner tools inspect web_search          # add --json for the same as JSON
runner providers inspect anthropic
```

```
tool web_search
  component  target/wasm32-wasip2/release/search.wasm
  summary    can reach api.tavily.com; gets an authorization header there; no filesystem access
  network    api.tavily.com
  headers    authorization → api.tavily.com (value kept by the host)
  files      no filesystem access
  limits     memory 512 MiB (default)
  imports    wasi:cli/environment@0.2.12, …, wasi:http/outgoing-handler@0.2.12, …
```

The summary combines the config with what the component imports: allowed
hosts are no use to a component that doesn't import `wasi:http`, and
`inspect` says so. Header names are shown, never their values. `chat`,
`run` and `runs watch` print each tool's summary under the agent's details,
and `agents list` includes them as `tool_access`.

Replies stream: text is printed as the model generates it. That's built on
WASI 0.3 (Component Model async): `chat` is an `async func` returning a
`stream<string>` of text pieces plus a `future` of the complete response,
across the host/provider boundary. Tools are plain
synchronous WASI 0.2 components. Everything still builds for the
`wasm32-wasip2` Rust target; the async parts come from the `wasip3` crate.

## Local models with Ollama

The Ollama provider streams from `http://localhost:11434/api/chat`, on the
same machine as the runner daemon. Start Ollama and download a model:

```bash
ollama serve
# In another terminal:
ollama pull qwen3:8b
```

`./build.sh` builds the Ollama component with the other providers.
`runner.full.example.toml` includes a `local` agent; with it as your
`runner.toml` and the runner daemon started, use
`runner chat --agent local`. Choose a model that supports tools when enabling
tools on that agent. Change `providers.ollama.model` to use another downloaded
model, then run `runner config reload`.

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

## Local service and CLI

Runner runs as a persistent local daemon. The daemon owns execution;
closing a client leaves its runs going. CLI and future desktop clients use the
same authenticated local API. The host emits structured events; the CLI owns
terminal input and rendering.

Build the components as described below, then install the CLI:

```bash
cargo install --path runner
runner serve --config runner.toml
```

Keep `serve` running in a separate terminal (or under your system's service
manager). Configuration paths are relative to the daemon's working directory.
The daemon requires an `[agents.default]` table listing the tools runs may use. Provider credentials come from the daemon's environment; clients do not need them.

```bash
runner chat                         # new conversation
runner chat --session research       # create or resume a named conversation
runner run "Summarize today's news" --detach
runner runs list
runner runs inspect RUN_ID
runner runs watch RUN_ID
runner runs watch RUN_ID --after EVENT_ID --json
runner runs cancel RUN_ID
runner sessions list
runner sessions create trip
runner run --session trip "Plan a weekend in Seattle"
runner agents list
runner tools inspect web_search
runner run --agent researcher "What changed in the latest Rust release?"
```

`run` and `runs watch` print the run's agent and session ID on stderr, followed
by the agent's provider, model, and tools, and what each tool can reach; `run --detach` prints the run ID on
stdout. Without `--detach`, `run` streams output until completion. Ctrl-C while
watching detaches successfully and leaves the run working; use `runs cancel`
to stop it. Failed, cancelled, and
interrupted runs produce a nonzero watcher exit status. `chat` submits one turn
at a time in the same session; its banner names the agent and session, followed
by the agent's provider, model, and tools. When it ends, it prints the command
to resume the session. Resuming a session with `chat --session` first replays
its completed turns: each prompt, the reply, and its tool calls. It then follows
active and queued turns in submission order before offering the next prompt.
Turns added during catch-up are followed too. Failed and cancelled turns from
earlier history aren't replayed, since they weren't saved to the conversation;
failures encountered while following pending work are displayed before continuing.
Ctrl-C while following exits chat normally and prints a resume command.

`runner tui` is a full-screen client for the same daemon. The left side lists
sessions, most recently active first, by their first prompt: ▶ running,
⏸ queued, ✓ or ✗ for how the latest run ended. Below that are the open
session's runs. The right side shows the session's conversation, streaming as
it runs, above a prompt box. Turns within a session run one at a time, so to run
things concurrently, start each in its own session with Ctrl-N. Quitting leaves
everything running. Reopen a session later, from the list or with `--session`,
to see its whole history, including runs still in progress. Launching without
`--session` starts on a new session, which its first prompt creates. It takes the
same `--agent` and `--deadline-secs` flags as `chat`. Unlike `chat`, it also
shows failed and cancelled turns, marked as not saved to the conversation.
Replies are rendered as Markdown: headings, emphasis, lists, quotes, code and
tables. A link shows its full URL after its text, so it can be copied, and a
table too wide for the pane is shown as one "Header: value" record per row.

| Key | Does |
| --- | --- |
| Enter | send the prompt; open the highlighted session |
| Ctrl-N | new session, to run something alongside the others |
| Ctrl-O | pick a past session (↑/↓, then Enter) |
| Ctrl-A | start a new session with another agent |
| Ctrl-B, or b outside the prompt | hide or show the Sessions and Runs panes, for a wider conversation; Ctrl-O still shows them while picking |
| Ctrl-G | [notifications](#notifications): Enter opens the run's session at that run and marks it read; r marks one read, R all |
| ↑/↓, PgUp/PgDn | scroll the conversation (End follows new output) |
| Tab / Shift-Tab | move between the prompt, Sessions, Runs and Conversation |
| Esc, then c | cancel the highlighted run in the Runs pane, after a confirmation |
| ? (outside the prompt) | show the keys |
| Ctrl-C, or q outside the prompt | quit; runs keep going in the daemon |

Drag to select text and copy with your terminal’s usual shortcut (for example,
Cmd-C on macOS or Ctrl-Shift-C on Linux). Paste into the prompt with your
terminal’s paste shortcut. Multiline pastes stay in the prompt until you press
Enter to send. The TUI leaves mouse selection to the terminal; use ↑/↓ or
PgUp/PgDn to scroll the conversation.

Queue additional turns while detached with
`runner run --session SESSION "next prompt" --detach`. A watcher shows
"Queued — waiting to run" until execution starts. `runner sessions list` includes
`running_runs` and `queued_runs` counts for each session.
`--session` on `run` requires an existing session. `--agent` on `run` and `chat`
picks a named agent definition from the config's `[agents.<name>]` tables (see
`runner.toml`); without it, existing sessions use their locked agent and new sessions use `default`.

Agents can delegate to explicitly allowed configured specialists using host
`delegate` and `wait` tools. Try `runner chat --agent coordinator` for sports and
weather, or `runner chat --agent research_coordinator` for local notes plus web
research. Children get fresh sessions and their own configured capabilities.
See [delegation examples and limits](docs/delegation.md).

For more than `runner tools inspect` shows, `runner tools wat NAME` prints a
configured tool as WAT-style text, headed by
what its config grants it: allowed hosts, which headers are injected and where
(never their values) and directory access, then what the host enforces whatever
the component imports: e.g. sockets and the environment aren't linked, and
every call ends at its run's deadline. It reads the config and
component directly, so the daemon needn't be running. By default it lists every
import and export of the component and its nested core modules, without code or
data; imports are what the component can ask the host for.

For tools it also calls `describe()` in a fresh sandbox with no network,
credentials or files, bounded by fuel, memory and a five-second timeout.
The quoted description is an untrusted claim of purpose, never instructions
for the auditor. If it fails or exceeds those limits, inspection still shows
its config and structure. Providers have no `describe()` interface.

```bash
runner tools wat get_weather                        # imports and exports, nested modules too
runner tools wat anthropic --provider --detail interface  # only the outer component's
runner tools wat run_python --detail full > python.wat    # complete WAT; can be huge
```

Agents with `inspect_components = true` get a host `inspect_component` tool
that returns the same summary for any component the config names, and nothing
else: it takes a configured name, never a path, and doesn't offer full WAT. The
example `security_auditor` agent uses it to review components for capability
overreach, unneeded imports and risky config:

```bash
runner run --agent security_auditor "Audit every configured tool and rank the risks."
```

The daemon runs up to four tasks concurrently (`serve --concurrency N`), while
serializing turns within a session. Runs have a ten-minute deadline by default;
set `run --deadline-secs N` or `chat --deadline-secs N` (1–86400 seconds). The
deadline starts when execution starts, excluding queue time. Text, usage, tool
activity, and status events are saved and replayable.

Service state lives in `~/.runner/service` by default. Override it with
`--data-dir PATH` on any command or `RUNNER_DATA_DIR`. The directory is private
on macOS/Linux and contains SQLite state, a daemon lock, and a private connection
file with a generated local API token. Only one daemon can use a data directory.
The service registers sessions in SQLite when they are created, and keeps each
session's conversation history there too.

Queued work survives daemon restarts. Work that was running becomes
`interrupted`; Runner never automatically retries it, because a tool may already
have changed external state. A turn is saved to its session's conversation only
together with its run's completion, so an interrupted, failed, or cancelled run
leaves the conversation as it was. Local background work requires the machine to
be awake and the daemon running.

See [service architecture and roadmap](docs/service.md) for the API and the
roadmap.

### Schedules

A schedule runs a prompt once at a local time, or on a cron schedule, each
time in a fresh session, with nobody watching:

```bash
runner schedules add --agent researcher --at 2026-10-29T07:00 --tz Europe/Warsaw "Morning brief"
runner schedules add --agent researcher --cron "0 7 * * MON-FRI" --tz Europe/Warsaw "Morning brief"
runner schedules add --in 2s "Say hello"   # or 5m, 1h30m: handy for testing
runner schedules list
runner schedules show ID      # the schedule and its history: what was done to it and what it ran
runner schedules pause ID
runner schedules resume ID
runner schedules rm ID
```

`--tz` is an IANA time zone and defaults to this system's. A one-off time
that a clock change skips or repeats is refused rather than guessed at. If the
daemon was stopped when a one-off fell due, it runs once when the daemon
starts again.

`--cron` takes the five fields of Vixie cron (minute, hour, day of month,
month, day of week) and follows its rules for clock changes: a fixed-time job
whose time is skipped runs right after the gap, and runs once when a time
repeats; an interval job such as `*/15 * * * *` skips the gap and runs in both
passes of a repeat. A recurring schedule never makes up for lost time: an
occurrence more than a minute late, e.g. because the daemon was stopped or the
machine slept, is skipped, and so is one whose previous run hasn't finished.
Skips are recorded in `schedules show`. Time zone rules are built into
runner, so a change to a zone's rules needs a new build.

A schedule is pinned to the [agent versions](#audit-log) it was approved for:
its agent's, and those of every agent it can reach by delegating, since a
version names delegates only. If `runner.toml` or a component changes any of
them, the schedule pauses instead of running, so an edit made for chat can't
quietly widen what an unattended run can do. The check happens when the
daemon starts or [reloads its config](#reloading-the-config), when the schedule
falls due, and again just before its run starts, so a run queued before a
restart or reload can't start under the new config.
`list` and `show` name the changed agents. `runner agents list` shows each
agent's current version, and `runner agents version ID` shows what any version
allows, old or current, so you can compare the two before approving:

```bash
runner schedules approve ID   # pin it to the current versions and make it active
```

A run that was refused because its agent changed doesn't use up the
schedule's time: once approved, it runs.

### Notifications

When a run ends, the daemon keeps a notification for you until you've read
it, so none are lost while no client is connected. Every top-level run counts:
scheduled, detached or in a chat. Runner assumes nobody was watching, and a
run's [alerts](#audit-log) never show in chat anyway:

```bash
runner notifications list         # unread ones, newest first; --all for read ones too
runner notifications read 12      # or --all
```

```
#12 unread 2026-10-29 07:01  schedule brief: completed, 1 alert  (run 4c1e…)
    denied: the host denied 1 action
```

Which runs notify is a level: `all`, `problems` (the default: a run that
didn't complete, because it failed, was interrupted or was cancelled, or
delegated to a run that didn't, or that raised an alert) or `never`. So a clean chat turn stays quiet, and one with a
denied request doesn't. A schedule sets the level for its runs with `--notify`, changed with
`runner schedules notify ID LEVEL`, and a single run can set its own with
`runner run --notify LEVEL`, e.g. `all` for a long detached job:

```bash
runner run --detach --notify all "Summarize this week's issues"
```

The host writes every notification itself, from the run's status, duration
and alerts and its schedule's status, and never includes the model's reply or
the run's error, so a prompt injection can't put a convincing fake message in
what looks like a system notice. A run is checked once its whole delegation
tree has ended; delegated runs are covered by their parent's notification.

On macOS the daemon also posts each notification to Notification Center once,
posting as Terminal, with a sound. It posts in-process through the
`notify-rust` crate and never runs a command to do it. When more than three
are waiting at once, such as after the daemon was stopped a while, they're
posted as one. Either way the notification is still there to read. Other OSes
don't post yet. To change it:

```toml
[notifications]
desktop = false   # don't post at all
sound = "Glass"   # a macOS sound's name, "default", or "" for none
```

`runner tui` shows how many are unread in its status bar, says when a new one
arrives, and lists the newest 100 with Ctrl-G. It also posts each new one
through its terminal (OSC 9), so in Ghostty, iTerm2, kitty or WezTerm,
clicking it goes to that window and tab; other terminals ignore it. While a
TUI is open the daemon leaves posting to it, so you don't get two banners. Enter on one opens its run's
session, scrolled to that run, and marks it read.

### Audit log

Every run keeps a security audit trail: what its provider and tools did, and
what the host allowed or denied. Read it with:

```bash
runner runs audit RUN_ID          # a table, one line per record
runner runs audit RUN_ID --json   # one JSON record per line
runner sessions audit SESSION_ID  # every run in the session, a run at a time
runner runs summary RUN_ID        # what the run and its delegates did, at a glance
```

```
   1   +0.000s turn.started
   2   +0.004s sandbox.create           provider anthropic     allowed  ok allowed_hosts=1
   3   +0.009s sandbox.create           tool web_search        allowed  ok allowed_hosts=1
   4   +0.011s http.request             provider anthropic     allowed  response method="POST" scheme="https" host="api.anthropic.com" credentials_added=1 credentials_withheld=0 status=200
   5   +1.380s provider.chat            provider anthropic     allowed  ok model="claude-sonnet-5" tools=1
   6   +1.381s http.request             tool web_search        denied   not_allowed_host method="GET" scheme="https" host="evil.example" ...
   7   +1.383s tool.call                tool web_search        allowed  error input_bytes=31 output_bytes=0 elapsed_ms=2
  ...
```

The guests are what it's guarding against, so the host makes every record
itself, at the points it controls: creating a component's sandbox (and
mounting its `dir`, the whole of its filesystem access), each tool and model
call, each outbound request whether allowed or refused, each memory or table
growth a limit refuses, and each use of a WASI interface the component isn't
granted (`capability.denied`) or file operation its `dir` doesn't allow
(`filesystem.denied`). Tool calls end `ok`, `error`, `trap`, `timeout` or
`unknown_tool`. Components are named as the config names them, with the
SHA-256 of the `.wasm` that was loaded.

A component gets only the WASI its config can grant: `wasi:http` (through the
allow-list), `wasi:io`, `wasi:clocks`, `wasi:random`, an empty stdin and
discarded stdout and stderr, and `wasi:filesystem` only when it has a `dir`.
Nothing else is linked, so a component that imports, say, `wasi:sockets` still
loads, but each use goes to a host stub. A call that can fail is refused the
way a guest expects (`access-denied`), a query such as reading the environment
gets an empty answer, and anything else traps. Refusals and traps are recorded
as `capability.denied` with the interface and function, so they count as
denials in [summaries](#audit-log) and raise alerts. The environment,
arguments and working directory always read as empty, and aren't recorded.
Asking for directories with no `dir` is: it's how a guest starts using files,
and with nothing mounted the file operations themselves fail inside the guest
without reaching the host.

With a `dir`, the filesystem is wasmtime's, confined to that directory. A path
that leads outside it (`..`, or a symlink pointing out) or a write under a
read-only one is refused with `not-permitted` and recorded as
`filesystem.denied`, saying why (`outside_dir` or `read_only`) and what kind
of operation it was (`read`, `write` or `metadata`), but not the path. Other
errors, like a missing file, are ordinary failures and aren't recorded. An
agent reviewing a trail through `audit_trail` gets a host-written line on what
each kind of denial in it means.

Records are metadata only. They never include prompts, tool input or
output, request paths or bodies, header values, or error text; credentials
appear only as counts of headers added or held back.

`runs summary` is the quick check for a run nobody watched, such as a
schedule's. The host works it out from the audit records of the run and every
run it delegated to, with no model involved: what each component was
allowed (its grants, from the agent version each run used, so they show even
when its sandbox was made in an earlier run of the session), each host a
component asked for with how many requests were allowed and denied, the records the host denied,
actions that didn't end normally (a trap, a timeout, an interrupted turn),
credential headers held back, and problems with the trail itself. It leaves
out the run's error text, which for a failed turn is the agent's own message
and a prompt injection could steer. Hosts and tool names stay JSON-quoted.

A summary leads with its alerts, what needs a person's attention:

- `denied`: the host denied something, such as a request to a host the
  component isn't allowed or memory past its limit.
- `trail`: the audit trail is incomplete (see trail problems), so the rest of
  the summary may be too. Raised once every run in the tree has ended, since
  one still running always looks unfinished.

```
run 4c1e… (agent researcher, schedule brief): completed
2 runs, 3 turns, 41.220s
actions: http.request 9, provider.chat 4, sandbox.create 3, tool.call 3, turn.finished 3, turn.started 3

alerts (1):
  denied: the host denied 1 action

grants:
  agent researcher: provider "anthropic": can reach api.anthropic.com; gets an x-api-key header there; no filesystem access
  agent researcher: tool "web_search": can reach api.tavily.com; gets an authorization header there; no filesystem access
  agent researcher: host "delegate": starts runs of summarizer
  agent summarizer: provider "anthropic": can reach api.anthropic.com; gets an x-api-key header there; no filesystem access

hosts:
  provider "anthropic" → "api.anthropic.com": 4 allowed, 0 denied
  tool "web_search" → "api.tavily.com": 4 allowed, 0 denied
  tool "web_search" → "evil.example": 0 allowed, 1 denied

denials (1):
  {"run":"4c1e…","seq":6,"ts_ms":…,"action":"http.request","component":{…},"decision":"denied","outcome":"not_allowed_host","host":"evil.example",…}

errors (0):
  none

trail problems:
  none
```

Each record carries a schema version (`v`), a sequence number that's
contiguous within the turn, a timestamp, the agent and session, and the
action's decision and outcome. The trail begins with `turn.started` and ends
with `turn.finished`, which states how many records the turn wrote. `runs
audit` warns on stderr when something's missing: a gap in the sequence, or
no `turn.finished` because the daemon stopped mid-run.

`turn.started` also names the run's agent version: a snapshot of what the
agent was allowed when the run started, kept after `runner.toml` changes. It
holds the provider and model, each tool's allowed hosts, header names and the
hosts they go to (never values), directory, limits and component digest, plus
host tools, delegates, limits and a hash of the system prompt. Its id is the
snapshot's SHA-256, so any change to the config or a component's bytes makes a
new version. `agents list` shows each agent's current one, and
[schedules](#schedules) are pinned to them.

```bash
runner agents version sha256:3f9a…   # what runs of that version were allowed, as JSON
```

Limits and failures:

- A turn records at most 4096 actions. Past that, the host refuses further
  requests and tool and model calls rather than let them run unrecorded, so a
  guest flooding the log only stops its own run.
- Records are saved like run events, in the service's SQLite database, apart
  from the event stream clients follow. A record that can't be saved fails
  the run. Saving is asynchronous, so actions already under way when that
  happens may finish unrecorded.
- Records are kept as long as their run. They're readable with the same local
  API token as the rest of the API (`GET /v1/runs/{id}/audit`, or
  `GET /v1/sessions/{id}/audit` for every run in a session).
- A delegated child is its own run, with its own trail; the parent's shows
  the `delegate` and `wait` calls.

Agents with `read_audit_trails = true` get a host `audit_trail` tool that
reads a run's or session's trail, so an agent can review what runs did (the
`security_auditor` above reviews what components could do). The example
`run_auditor` agent flags denied requests, limits, traps, timeouts, gaps in the
trail and tools reaching hosts or directories their purpose doesn't need:

```bash
runner run --agent run_auditor "Audit session SESSION_ID."
```

The tool leads with problems in the trail, each component's hosts and
directories, and the notable records, then lists every record as JSON as far
as 60 KiB allows. It never reads its own run's trail, or any run's in its
delegation tree, since that run's tools could otherwise plant text for it.
Strings in records can still be chosen by a guest (a tool name the model asked
for, a request's host), so they stay JSON-quoted and the agent is told to
treat them as data. It needs the daemon.

### Verify the service

The standard tests use deterministic execution without API keys. The additional
runtime tests use the real turn loop and SQLite transcripts with a fixture
provider and tool, and also exercise CLI/daemon processes and crash recovery:

```bash
cargo test -p host -p runner
cargo build -p test-provider -p test-tool --target wasm32-wasip2
cargo test -p runner --test runtime -- --ignored
cargo clippy -p host -p runner --all-targets -- -D warnings
```

Fixtures are test components and should not be included in normal configs.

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
- `runner/` — local daemon, durable run queue, HTTP/SSE API, and CLI client.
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
- `tools/hacker-news/` — `hacker_news`: recent Hacker News stories, most
  points first, with article and discussion links, from Algolia's public
  search API (keyless). Titles only. See [AI news](#ai-news).
- `tools/files/` — `read_file`: reads a text file with numbered lines, a
  page at a time for long ones, or lists a directory. It sees only its
  config's `dir`, read-only, mounted as `/`. See [Files](#files).
- `tools/write-file/`, `tools/edit-file/` — `write_file` writes a whole
  text file (creating parent directories), and `edit_file` replaces an
  exact piece of one. Both need a `dir` with `dir_writable`. See
  [Files](#files).
- `tools/rustdocs/` — `rust_docs`: a crate's docs, or one item's, from
  docs.rs (doc.rust-lang.org for `std`, `core` and `alloc`), as text. See
  [Rust docs](#rust-docs).
- `tools/python/` — runs Python the model writes. The component is
  CPython plus `app.py`, built into a `tool-api` component by
  [componentize-py](https://github.com/bytecodealliance/componentize-py).
  The crate here (`build-python`) is the native program that does that
  build, using componentize-py as a library, so it needs no Python
  install. Python can't be compiled to WASM by itself, so
  this is one interpreter component that takes each script as its input,
  rather than a new component per script. See [Python](#python).

Only the keys the config actually uses need to be set — each configured
provider's, plus `TAVILY_API_KEY` if the search tool is configured. The host only reads
the env vars the config's `headers` reference, and fails at startup with
`environment variable ... is not set` if one is missing.

## Setup

```bash
rustup target add wasm32-wasip2
```

## Configuration

The daemon takes a TOML config file with `runner serve --config PATH`
(default `runner.toml`). `runner.toml` is gitignored so your changes stay
local; `./build.sh` creates it from the checked-in `runner.example.toml` if it
doesn't exist, or copy it yourself:

```bash
cp runner.example.toml runner.toml
```

There are two examples:

- `runner.example.toml` is the base: only the default agent, which helps you
  build others, and the Anthropic provider it runs on. It needs
  `ANTHROPIC_API_KEY`.
- `runner.full.example.toml` has worked examples of every provider, most bundled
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

`runner.full.example.toml` also defines agents you can copy into `runner.toml`,
with the tools they use, such as these two:

```bash
runner chat --agent reader       # read_file only, using the default model
runner chat --agent researcher   # web_search only, gpt-5-mini, its own system prompt
```

All workspace members (`host`, `agent`, `providers/*`, `tools/*`) share a single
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

## Build and run

From the repository root, build the CLI, all Rust components, and the Python
tool in release mode:

```bash
./build.sh
```

The script prints the server and chat commands when the build finishes. It
builds everything without running tests or starting the server. Install the
`wasm32-wasip2` target first (see [Setup](#setup)).

In one terminal, start the server using the base config, which needs only an
Anthropic key:

```bash
export ANTHROPIC_API_KEY='your-api-key'
cargo run --release -p runner -- serve --config runner.toml
```

In another terminal, from the same repository, start an interactive client:

```bash
cargo run --release -p runner -- chat
```

To use another provider or enable more tools, edit `runner.toml` and run
`runner config reload`. Set any credentials that config references in the
server's terminal; a new one needs a restart, since the server's environment is
fixed when it starts.
Add enabled tools to `[agents.default].tools` to make them available in chat.

Type `exit` or `quit`, or send EOF (Ctrl-D), to end the client session.
The daemon continues running.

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
tool: weather
Current weather in Seattle: 14.2°C, wind 9.1 km/h

> Did the Seahawks win last night?
tool: sports
Yes — the Seahawks beat the 49ers 24–17.

> quit
```

The CLI displays reply text and tool activity from the daemon's event stream.
Terminal styling lives in the client; the agent emits no terminal output.

## Sessions

Each session's conversation is saved in the daemon's SQLite database after
every completed turn, and can be picked up later:

```bash
runner chat                          # new session
runner sessions list                 # list saved sessions
runner chat --session trip           # create or resume a named session
```

Sessions lock to an agent at creation, before any runs are submitted.
`runner sessions create NAME --agent AGENT` chooses that agent (default: `default`).
The session creation API requires an `agent` field. Later turns cannot change agents: an explicit mismatch returns
an error with a hint to create a new session. Omitting `--agent` resumes the
session's agent. TUI Ctrl-A starts a fresh session with the selected agent.
This prevents one agent from inheriting another agent's tool results or sending
its history to another provider. The lock binds the configured agent name;
changes to that definition still take effect after a config reload or daemon
restart.

On upgrade, existing sessions lock to their most recent run's agent (submission
order breaks timestamp ties). Older queued turns naming another agent fail
without executing. Existing empty sessions migrate to `default`. Existing history
is retained; upgrading does not remove data already shared between agents.

New sessions receive UUIDs. `chat --session ID` creates a named session if it
isn't saved yet, while `run --session ID` requires an existing session. IDs
use letters, digits, `-`, `_` and `.`, up to 64 characters, and cannot start
with a dot. Session listing uses the service's SQLite records.

## Python

The `run_python` tool runs a script the model writes and returns what it
printed, or the traceback if it failed. The code comes from the model, not
from us, so its config entry uses three settings no other tool needs (any
tool can use them):

```toml
[tools.run_python]
path = "target/wasm32-wasip2/release/python.wasm"
timeout_secs = 10      # a call that runs longer is cut off: "timed out after 10s"
max_memory_mb = 256    # past this, the script gets a MemoryError
fresh_per_call = true  # a new instance for every call
```

- `timeout_secs` covers both a script busy computing (`while True: pass`,
  interrupted by Wasmtime's epoch deadline) and one stuck waiting
  (`time.sleep(1000)`, cut off by a timer). Either way the model just
  gets an error back, and the agent continues the turn.
- `max_memory_mb` defaults to 512 for every provider and tool that doesn't
  set it, so no component can grow to the 4 GiB a 32-bit memory allows.
- Every tool's result (or error) is cut to 64 KB by the host before the
  model sees it. `app.py` cuts printed output shorter itself, but a script
  runs in the same interpreter and could undo that, so the host's cap is
  the one that holds.
- With `fresh_per_call = false` (the default), Python variables and other tool
  memory carry over between turns in the same session. Other sessions use
  separate instances. This memory lasts until the daemon stops or that session's
  execution is cancelled or traps; saved conversation history remains on disk.
- `fresh_per_call = true` gives every script a new instance. Starting an instance
  is cheap: componentize-py snapshots the interpreter after start-up. A tool that
  times out or traps is recreated before its next call with either setting.

Files, if you want them: give it a `dir`, and scripts can read what's in
it (as `/`, so `open("data.csv")` works) but can't write, create, delete
or rename anything there. Add `dir_writable = true` to let them write too;
what they write stays there for later calls, and nothing limits how much
they write, so point it at a scratch directory rather than your work.
Symlinks and `..` can't reach outside it either way, and the directory is
opened fresh for every call, so scripts always see its current contents.

The tool can't know any of this itself, as it's host config, so the host
adds a sentence to the description of any tool with a `dir`, saying
whether it's read-only or writable. That way the model knows what it can
do there.

Otherwise, no network, files or env vars: it has no `allowed_hosts`, gets
no env vars, and Python's `socket`, `http`, `subprocess` and `threading`
modules aren't even in the build. componentize-py bundles only the
standard library modules imported while it builds, which is why `app.py`
imports a list of useful ones (`datetime`, `statistics`, `csv`, `re`, …)
it doesn't use itself. To make another one available, add it there and
rebuild. Packages with C extensions (numpy etc.) aren't supported.

The component is about 20 MB. The host keeps Wasmtime's on-disk compile
cache turned on, so it's only compiled on the first run. The cache lives in
`~/Library/Caches/BytecodeAlliance.wasmtime` on macOS and
`~/.cache/wasmtime` on Linux, and is safe to delete. Its location and size
limits can be changed in the `[cache]` section of Wasmtime's
`config.toml`: `~/Library/Application Support/BytecodeAlliance.wasmtime/`
on macOS, `~/.config/wasmtime/` on Linux.

## Files

The `read_file` tool lets the model read files in one directory you
choose:

```toml
[tools.read_file]
path = "target/wasm32-wasip2/release/files.wasm"
dir = "${HOME}/notes"   # must exist; the model sees it as /
```

Given a directory, it lists what's there, with file sizes. Given a file,
it returns the lines numbered, at most 500 at a time by default (the model
can ask for up to 2000), and says which `offset` to read on from. Lines
over 1000 characters are cut, and a file that isn't UTF-8 text is refused
rather than dumped. As with every tool, the host caps a result at 64 KB.

It never writes: the tool has no code that writes, and the directory is
mounted read-only anyway, without `dir_writable`. The WASI sandbox keeps it
inside `dir`, so `..` and symlinks can't reach anything outside. With no
`dir` at all, every call fails, as there's nothing mounted to read.

### Writing and editing

Two more tools let the model change files, as separate components so
granting reads never grants writes:

```toml
[tools.write_file]
path = "target/wasm32-wasip2/release/write_file.wasm"
dir = "${HOME}/notes"
dir_writable = true

[tools.edit_file]
path = "target/wasm32-wasip2/release/edit_file.wasm"
dir = "${HOME}/notes"
dir_writable = true
```

- `write_file` takes a `path` and the file's whole `content`, creates any
  missing parent directories, and says whether it created the file or
  overwrote one. It won't replace a directory.
- `edit_file` replaces `old_string` with `new_string`. `old_string` must
  match the file exactly and appear in it only once, unless `replace_all`
  is set, so an edit can't land somewhere the model didn't mean; it's
  refused otherwise, with a reason the model can act on. The reply gives
  the line each replacement was made at. With an empty `old_string` it
  creates a new file, but never replaces one that exists.

Without `dir_writable` the directory is mounted read-only and every write
fails. A writable directory is created if it's missing, before any of the
agent's tools load, so a read-only tool can share it. Either tool can
change or overwrite anything in `dir`, and nothing limits how much is
written, so point them at a directory you'd be fine with the model
rewriting, not your home directory. `..` and symlinks still can't reach
outside it.

### Remembering between chats

An agent can keep notes that later sessions read back. Give it a directory of
its own, a `read_file` and an `edit_file` tool for it, and a system prompt that
says what to save and when to read it. The `job_search` agent in
`runner.full.example.toml` does this to remember your preferences and which jobs
you've applied to or rejected.

It has no `write_file`, so it can't replace a whole file in one call. It
creates the files itself, the first time it has something to save.

They're plain Markdown: to correct or forget something, edit the file.
Whatever is in them is sent to the model provider. Text from a web page or
listing that ends up in memory is also read by every later session, and only
the prompt limits what gets saved, so check the files now and then, and be
wary of giving memory to an agent that runs unattended.

## AI news

The `ai_news` agent in `runner.full.example.toml` writes a summary of the day's AI
news, on developer tools and on business and policy, with a link for every
story:

```bash
runner run --agent ai_news "Today's AI news"
```

It searches the web and Hacker News, replies with the summary, and saves it as
`~/.runner/ai-news/YYYY-MM-DD.md`. It reads recent summaries first, so it
doesn't repeat stories; asking again the same day updates that day's file. It
works from search snippets and titles, not whole articles, so follow the links
for anything that matters. To change the topics, edit its `system_prompt`.

## Rust docs

The `rust_docs` tool looks up Rust documentation, so the model can check
an API rather than go from memory:

```toml
[tools.rust_docs]
path = "target/wasm32-wasip2/release/rustdocs.wasm"
allowed_hosts = ["docs.rs", "doc.rust-lang.org"]
```

The model names a crate and, optionally, a path in it and a version
(`latest` by default; for `std`, a Rust version, `beta` or `nightly`):

- no path: the crate's front page, its docs and what's in it;
- `sync::Mutex`: that item's page, with its signature, docs, methods, and
  the traits it implements (headers only; blanket impls are left out);
- `sync`: a module's page;
- `sync::Mutex::lock`: just that method, field or variant.

It finds an item by its path in the crate's `all.html` index, so a path
that's wrong, such as `HashMap` for `collections::HashMap`, gets the close
matches back instead, and a member that doesn't exist gets the list of the
ones that do. Pages are converted to markdown-style text, with code
fenced, and come back 400 lines at a time by default, with an `offset` to
read on: `Iterator`'s page alone runs to over 4000 lines.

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

### Finding a tool

`runner tools search` looks through the config's own tools, then a catalog of
published ones:

```bash
runner tools search write files
```

Every word has to start a word in the tool's name, description or hosts;
without any, it lists every tool. Each result shows what the tool says it does
and what it may reach, and one from the catalog has the `runner tools add`
command that installs it. A catalog tool the config already has, going by its
SHA-256, isn't listed twice. It needs neither the daemon nor the network, and
`--json` prints the results for a program.

The catalog, `tools/catalog.toml`, has this repo's released tools and is built
into `runner`; `--catalog PATH` searches another file instead. It's only a
hint: `tools add` checks the download against the SHA-256, reads what the tool
asks for from the file itself, and asks you.

With `search_tools = true`, the default agent gets a host `search_tools` tool
that returns the same results for a query, so it can suggest what a new agent
would need. No other agent can have it: the daemon refuses a config that says so.
The example configs' default agent uses it to help you build agents: describe
one in `runner chat`, and it picks the tools, writes the prompt and [proposes
it](#approving-a-proposed-agent), after giving you the `runner tools add`
command for any catalog tool it needs.

It searches the tools the daemon has loaded and the built-in catalog, and
only reads: the agent can't call or install what it finds. The provider sees
the results, which include configured tools' hosts, header names and
directories, but never header values. It needs the daemon.

### Installing a tool from a URL

`runner tools add` downloads a tool someone else built, shows what it asks to
be allowed to do, and adds it with what you approve:

```bash
runner tools add forecast https://example.com/releases/v1/forecast.wasm
```

1. It downloads the component, over HTTPS or plain HTTP to `localhost`. A
   remote server can't redirect it to plain HTTP, even on `localhost`.
2. It refuses a component this runner can't load, or a request that would stop
   the daemon from starting, like a `dir` that holds the runner's own data.
3. It prints a short summary: what the tool says it does (its own words, so
   don't rely on them), the hosts it would reach, the secrets and files it
   wants, and its SHA-256. `--details` adds what the component imports and what
   the host enforces, as `runner tools wat` prints.
4. It asks about each header that carries a secret, showing which env var goes
   to which hosts and whether something else in the config already uses it, and
   about access to a directory. Anything you decline is left out of the config;
   the tool may not fully work without it.
5. It shows the exact `[tools.<name>]` table and asks before adding it to the
   config (`--config`, default `runner.toml`), keeping your comments and
   layout. The component is kept as `~/.runner/components/sha256-<hex>.wasm`
   (`--store DIR` to change that). Nothing is saved if you say no.

The tool isn't added to any agent: put it in an agent's `tools` to use it, then
run `runner config reload`.

The config pins the SHA-256 of the file you approved, so it can't change later
without the daemon refusing it. That doesn't vouch for the first download: if
its author published a digest somewhere you trust, pass `--sha256 HEX` and
anything else is refused. There are no signatures yet, so neither says who made
a tool.

In a script, `--yes` skips the questions. It needs `--sha256`, and leaves out
secrets and directories unless you name them:

```bash
runner tools add forecast https://example.com/releases/v1/forecast.wasm \
  --sha256 HEX --yes --allow-env EXAMPLE_API_KEY --allow-dir '${HOME}/.runner/example'
```

#### Publishing one

What a tool asks for is in a manifest inside the component, so one SHA-256
covers both. Write it as a `[tools.<name>]` table's fields, without `path` and
`sha256`:

```toml
allowed_hosts = ["api.example.com"]
timeout_secs = 30
max_memory_mb = 128
fresh_per_call = false
dir = "${HOME}/.runner/example"   # optional; dir_writable = true to allow changes

[headers.authorization]
value = "Bearer ${EXAMPLE_API_KEY}"  # must name an env var, never hold a key
hosts = ["api.example.com"]
```

then put it in, which also prints the digest to publish:

```bash
runner tools pack forecast.wasm manifest.toml --out dist/forecast.wasm
```

It's stored in a custom section named `runner:manifest`. A component without
one can still be installed, with no hosts, headers or files.

To release one of this repo's tools on GitHub, give it a
`tools/<name>/manifest.toml`, set its version in `Cargo.toml`, and once that's
on `main`, push a tag naming both:

```bash
git fetch origin
git tag weather-v0.1.0 origin/main && git push origin weather-v0.1.0
```

Fetch first: `origin/main` is only as new as your last fetch, and a tag on an
older commit can miss the manifest. Push tags one at a time, even when
releasing several: GitHub starts no workflow for a push of more than three
tags.

```bash
for t in files search; do
  git tag "$t-v0.1.0" origin/main && git push origin "$t-v0.1.0"
done
```

If a release fails before it's published, fix it on `main`, then delete the
tag (`git push origin --delete TAG`), tag again and push.

Once it's published, add it to the catalog `runner tools search` uses, or
update its entry, and commit that. The entry comes from the released file:

```bash
runner tools catalog weather \
  https://github.com/adam-james/runner/releases/download/weather-v0.1.0/weather.wasm \
  --catalog tools/catalog.toml
```

A workflow builds it with `tools/release.sh`, which you can run yourself first
to check that it builds, and creates the release with the install
command and digest. It also attests which commit and workflow built the file;
the release notes have the `gh attestation verify` command that checks it.
`tools add` doesn't check it itself. A release is never replaced: to change a tool, release a
new version.

`sha256` works on any `[tools.<name>]` or `[providers.<name>]` table, not just
installed ones, as hex with or without `sha256:` in front: if it's set, the
daemon (and `runner tools wat`) refuses the file when its digest doesn't match,
before compiling it.

### Adding an agent

`runner agents add` adds an `[agents.<name>]` table from flags, after showing
everything the agent could reach and asking:

```bash
runner agents add notes --provider anthropic --tool read_file,web_search \
  --delegate researcher --max-model-calls 20 --system-prompt-file notes.txt
```

What it shows comes from the config with the new agent in it and the
components it names, never from the flags' or prompt's words: its model and
what the provider reaches, each tool's hosts, headers (names only) and files,
the host tools it gets, and the same for every agent it can delegate to,
directly or through another. It ends with everything they reach together,
since a delegate's reach is the agent's too. The config is checked as the
daemon would check it, so an unknown tool, provider or delegate, or a component
that doesn't match its pinned SHA-256, is refused before anything is written.

It works without the daemon and keeps your comments and layout; nothing is
saved if you say no. `--yes` skips the question, for scripts. `runner config
reload` loads the agent. Other flags: `--model`, `--include-date`, `--max-tokens`,
`--system-prompt TEXT`, `--inspect-components`, `--read-audit-trails` and
`--config` (default `runner.toml`).

### Approving a proposed agent

With `propose_agents = true`, the default agent gets a host `propose_agent`
tool that hands you a finished agent to approve, as the example configs' does.
No other agent can have it. After the reply, `runner chat` shows the agent and
asks; in `runner tui`, press Ctrl-P; or use the commands:

```bash
runner proposals list
runner proposals show ID
runner proposals approve ID
runner proposals reject ID
```

What you're shown is what `runner agents add` shows, worked out by the runner
from the config, plus the schedule it would run on, if any, and the exact
`[agents.<name>]` table. If you approve, the daemon adds that to the config it
was started with, keeping your comments and layout, reloads it, and creates the
schedule.

- A proposal can only use tools and providers already in the config. It can't
  ask for host tools or delegates, or change an agent that exists; use `runner
  agents add` or edit the config for those.
- Without a `max_model_calls`, a proposed agent gets 20.
- Approving covers exactly the text you were shown. If the config has changed
  what it says since, approving is refused until you've read it again.
- The daemon needs write access to the config's directory to replace the file
  atomically. It checks for edits just before replacing it and again before
  restoring the old file if the reload fails.
- Approving reloads the whole config, so any other edits you've made to the
  file and not loaded yet go live too. It prints every agent that changed.
- On Unix, `chat` asks in a terminal. If you've already submitted another
  line, it stays in chat and the proposal waits. The terminal discards any
  unfinished line when the question appears. On other platforms or with
  piped input, use `runner proposals approve ID`.
- A proposal waits until you decide, or until the agent proposes the same name
  again in that session; a session can have 10 waiting. The agent isn't told
  what you decide.
- The call is in the run's audit trail. Your decision isn't, as the run is
  over by then; `runner proposals list --all` keeps it with the run's ID.

### Reloading the config

`runner config reload` has the daemon load the config it was started with
again, without stopping anything:

```bash
$ runner config reload
Reloaded runner.toml at 2026-12-23 09:14:02
  added    notes (5f0c1a9e2b7d)
  changed  researcher: max_model_calls, tools (91d2e0c4aa13 -> 0b7f66e1c2d9)
  paused   schedules morning-news, until `runner schedules approve`
New runs use it; runs already going finish on the config they started with.
```

- It's checked as at startup: every component is read, checked against its
  pinned SHA-256 and compiled, env vars are resolved and directories checked.
  If anything fails, the reload is refused with the reason and the daemon keeps
  the config it had. Env vars come from the daemon's environment, which is fixed
  when it starts, so a config that needs a new one needs a restart.
- Runs already going, and every run they delegate to, finish on the config
  they started with. New runs, and sessions' next turns, use the new one. A
  session's tool and provider instances start fresh on it, as after a restart.
- Schedules whose agent, or an agent it delegates to, changed are paused until
  you approve them, as at startup.
- Its new agent versions are stored before anything uses them, so every run's
  audit trail names a version `runner agents version ID` can show, and a paused
  schedule's `schedules show` says why. The reload itself isn't kept; the
  daemon logs what it changed.
- An open `runner tui` picks up the new agents within a second, in its Ctrl-A
  picker too; no need to reopen it.
- `[notifications]` changes need a restart; a reload says so.

Nothing reloads by itself, so a half-saved edit never goes live: run it once
the config is how you want it.

## Verify the sandboxing

```bash
wasm-tools component wit "${CARGO_TARGET_DIR:-target}/wasm32-wasip2/release/weather.wasm"
```

The weather tool's imports _should_ include `wasi:http/outgoing-handler`,
and the providers' `wasi:http/client@0.3.0` — that's expected, they're
meant to reach the network. What the host restricts is which hosts those calls can actually
reach: set a provider's or tool's `allowed_hosts` to `[]` in the config and
its first request will be rejected before any network attempt, logged as
`network access denied: <host>` on the host's stderr.

```bash
wasm-tools component wit "${CARGO_TARGET_DIR:-target}/wasm32-wasip2/release/python.wasm"
```

The python tool imports no `wasi:http` at all. It does import
`wasi:sockets`, as every componentize-py component does, but the host doesn't
link it for any component: each use is refused and recorded as
`capability.denied`. `allowed_hosts` only governs `wasi:http`; no config grants
sockets.

The daemon also refuses to start if any component's `dir` contains its data
directory (`~/.runner/service` by default, with the local API token and
database) or sits inside it.
