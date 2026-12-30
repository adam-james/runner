# Security and audit log

How keys stay out of the sandbox, what the audit log records, and how to check
the sandboxing yourself.

## API keys never enter the sandbox

No provider or tool ever holds a credential. Header values like
`Bearer ${TAVILY_API_KEY}` are resolved by the host from the daemon's
environment and added to a component's outbound request on its way out,
and only when that request goes to a host the header's `hosts` list names.
The component can't read them, can't send them anywhere else, and can't
reach hosts outside its `allowed_hosts` at all. A component that's
compromised, or tricked by a prompt injection, has no key to leak.

A provider or tool with a [`base_url`](configuration.md#sending-requests-through-a-gateway)
has its requests sent there instead. The component still names its allowed
host, and that's what the allow-list checks; the audit log records both, the
second as `sent_to`.

An allowed host limits where a tool can connect, not what a model can make it
do there. Where that matters, such as who an email goes to, set the field with
[`fixed_input`](configuration.md#fixing-a-tools-input): the host enforces it, so
a prompt injection can't change it. The audit log records which fields were
set on each call, not their values.

To see what a component can do before relying on it:

```bash
zaun tools list
zaun tools inspect web_search          # add --json for the same as JSON
zaun providers inspect anthropic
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

## Audit log

Every run keeps a security audit trail: what its provider and tools did, and
what the host allowed or denied. Read it with:

```bash
zaun runs audit RUN_ID          # a table, one line per record
zaun runs audit RUN_ID --json   # one JSON record per line
zaun sessions audit SESSION_ID  # every run in the session, a run at a time
zaun runs summary RUN_ID        # what the run did, at a glance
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
errors, like a missing file, are ordinary failures and aren't recorded.

Records are metadata only. They never include prompts, tool input or
output, request paths or bodies, header values, or error text; credentials
appear only as counts of headers added or held back.

`runs summary` is the quick check for a run nobody watched, such as a
schedule's. The host works it out from the run's audit records, with no model
involved: what each component was
allowed (its grants, from the agent version the run used, so they show even
when its sandbox was made in an earlier run of the session), each host a
component asked for with how many requests were allowed and denied, the records the host denied,
actions that didn't end normally (a trap, a timeout, an interrupted turn),
credential headers held back, and problems with the trail itself. It leaves
out the run's error text, which for a failed turn is the agent's own message
and a prompt injection could steer. Hosts and tool names stay JSON-quoted.

A denial during a tool call also shows under that call, in `chat`, `run`,
`runs watch` and the TUI, whatever the tool said about it:

```
⚙ get_weather(location: "Paris") ✓ 0.7s · 49 B
  ⚠ zaun blocked 1 action: request to "evil.example"
```

The model isn't told; it gets only the tool's result.

A summary leads with its alerts, what needs a person's attention:

- `denied`: the host denied something, such as a request to a host the
  component isn't allowed or memory past its limit.
- `trail`: the audit trail is incomplete (see trail problems), so the rest of
  the summary may be too. Raised once the run has ended, since one
  still running always looks unfinished.

```
run 4c1e… (agent researcher, schedule brief): completed
1 turn, 41.220s
actions: http.request 9, provider.chat 4, sandbox.create 2, tool.call 3, turn.finished 1, turn.started 1

alerts (1):
  denied: the host denied 1 action

grants:
  agent researcher: provider "anthropic": can reach api.anthropic.com; gets an x-api-key header there; no filesystem access
  agent researcher: tool "web_search": can reach api.tavily.com; gets an authorization header there; no filesystem access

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
agent was allowed when the run started, kept after `zaun.toml` changes. It
holds the provider and model, each tool's allowed hosts, any `base_url` and `fixed_input`, header names and the
hosts they go to (never values), directory, limits and component digest, plus
limits and a hash of the system prompt. Its id is the
snapshot's SHA-256, so any change to the config or a component's bytes makes a
new version. `agents list` shows each agent's current one, and
[schedules](usage.md#schedules) are pinned to them.

```bash
zaun agents version sha256:3f9a…   # what runs of that version were allowed, as JSON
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
directory (`~/.zaun/service` by default, with the local API token and
database) or sits inside it.
