# An agent is a folder

Design proposal. None of the commands and formats below exist yet; the current
CLI uses the [service](service.md).

One folder defines one agent. `zaun run` executes it and exits when it's done,
with no daemon, registration or listening socket. The OS decides when to start
a process. Zaun decides what that process may let a component do.

The folder is the *definition*. What runs is that folder, a provider set up on
this machine, and this user's approval of the two together. Cloning a folder
brings neither of the others.

## How this fits with today's Zaun

- **A second way to load an agent, not a second runtime.** Folder runs use the
  same host, sandbox, audit trail, review and database code as the daemon.
- **The daemon becomes optional.** It stays the better choice for unattended
  work that needs schedules, notifications or the TUI. It later loads the same
  folders, under the same approval rules.
- **Folders eventually replace the shared `zaun.toml` pools.** Two ways to
  define an agent are only for the transition.
- **This replaces the plan to commit `zaun.toml` and `zaun.lock`** as a
  project's manifest, in [housekeeping](../housekeeping.md). It keeps that
  plan's lock file and its rule that each machine approves for itself.

## A morning forecast

```sh
zaun init ./forecast
cd forecast
zaun tools install weather
zaun inspect .
zaun run . "Will I need a coat in Warsaw tomorrow?"
```

Init picks a local provider and creates a minimal agent. Install reviews the
component and what it asks for, copies the verified bytes in, and updates the
manifest and lock file. Inspect works offline and without credentials. It shows
the model, each component's origin and digest, network destinations, credential
bindings, mounts, limits, the agent's version, and what changed since it was
last approved.

```text
forecast/
  agent.toml
  instructions.md
  zaun.lock
  tools/
    weather.wasm
  workspace/
  .zaun/
    runs/<run-id>/artifacts/
```

Commit the manifest, instructions, lock file and tools. Init makes Git ignore
`workspace` and `.zaun`. The workspace is scratch space that persists between
runs. Artifacts are one run's output files. A tool gets neither by default.

```toml
# agent.toml
format = 1
provider = "anthropic"
model = "claude-sonnet-5"
instructions = "instructions.md"
prompt = "Give me today's Warsaw forecast and recommend what to wear."

[limits]
deadline_secs = 600
max_tokens = 16384
max_model_calls = 20

[tools.get_weather]
path = "tools/weather.wasm"
allowed_hosts = ["api.open-meteo.com", "geocoding-api.open-meteo.com"]
timeout_secs = 30
```

Listing a tool enables it; with no tool tables the model has no tools. Paths
start from the folder, wherever the command runs. Zaun doesn't search parent
directories or load scripts, `.env` files or plugins. `prompt` is the optional
default task; instructions apply to every task.

`model` is what the author expects. Without it, the provider's local default is
used. A local override is allowed, and inspect and the review show both.

The limits are today's: a deadline for the whole run, a cap on each reply, and a
cap on model calls. Folder agents get a default for `max_model_calls`, as a cron
job has nobody to stop it. A cap on a run's total tokens would be new, and is
worth adding before recommending unattended use.

## Credentials and files

The weather tool needs neither. This one needs both:

```toml
[tools.web_search]
path = "tools/search.wasm"
allowed_hosts = ["api.tavily.com"]
headers = { authorization = { credential = "tavily", hosts = ["api.tavily.com"] } }

[tools.write_report]
path = "tools/write-file.wasm"
dir = "artifacts"
dir_writable = true
```

A folder names a credential but can't say where it comes from. The user binds
it in `~/.config/zaun/config.toml`, outside any agent:

```toml
[credentials.tavily]
value = "Bearer ${TAVILY_API_KEY}"
hosts = ["api.tavily.com"]

[providers.anthropic]
path = "/home/me/.zaun/components/sha256-….wasm"
model = "claude-sonnet-5"
allowed_hosts = ["api.anthropic.com"]
headers = { x-api-key = { value = "${ANTHROPIC_API_KEY}", hosts = ["api.anthropic.com"] } }
```

A credential goes only to hosts that both files list. An unbound credential, or
a host the binding doesn't list, stops the run before it starts. So a cloned
folder can't choose an environment variable or redirect a key.

`dir` takes a path inside the folder. `workspace` and `artifacts` are special:
the persistent scratch space, and the current run's output directory. Only
those two can be writable. No tool can mount the folder itself, `.zaun` or the
private state directory. Directories outside the folder are left for later.

Everything in the workspace and artifacts is untrusted data. The workspace also
lets text injected into one run influence a later, approved one. Inspect and
the review warn when an agent has a writable workspace along with network
access or a credential.

## Versions and approval

An agent's **version** is a hash of everything that decides what it may do, as
[today](security.md#audit-log). Folder agents need some changes to what it
covers:

- **Add credential bindings:** the credential's name, the environment variables
  it reads and the hosts it goes to, never values.
- **Add the default task** and the deadline.
- **Use folder-relative paths** and the symbolic `workspace` and `artifacts`.
  Hashing absolute paths would change the version on every machine.
- **Leave out the folder's name,** so a rename changes nothing.
- **Hash a canonical encoding.** Today's ID depends on JSON field order, which
  a dependency's build features can change.

Provider components are identified by digest, not by where they're stored.

The first point is also a gap in today's schedules. A version records a
header's name and hosts but not which variable fills it, so changing
`${KEY_A}` to `${KEY_B}` doesn't pause anything. Fix that separately and first.
It changes every version, and schedules should pause for approval once: the
database never recorded which variable was approved, so there's nothing to
migrate from.

**Approval belongs to a version and an OS user,** not a path. An identical copy
or a new release directory needs no second review, and any change that matters
does. Lock files and folders never carry approval.

An approval has one of two scopes:

| Scope | Allows without asking |
| --- | --- |
| Default task (the default) | Only the manifest's `prompt` |
| Any task (`--any-task`) | Any task, including one from stdin |

The second is a larger grant, since whoever supplies the input can steer the
agent with everything it has. The review says so.

Every run looks for a saved approval. Without one that covers it, Zaun asks if
there's a terminal, and the user can allow this run only or save the approval.
Otherwise it exits 3. `--no-prompt` never asks, even at a terminal.

To approve on a server, container or CI runner, review elsewhere and name the
exact version:

```sh
zaun inspect ./forecast                            # on your machine; prints the version
zaun approve ./forecast --version sha256:3f9a…     # on the server; refuses any other
```

The version only matches if the server's provider, model and credential
bindings do too. Where the home directory doesn't persist, run the second
command each time it starts.

## Tools from registries

Keep the [existing distribution contract](tools.md#installing-a-tool): the CNCF
Wasm OCI layout that `wkg` publishes, the same registry client, attestation
checks and update review. The lock file starts from the one on the `zaun-lock`
branch, plus the signer.

- **Install** takes a catalog name or an OCI reference. `zaun.lock` records the
  reference, its manifest digest, the component's SHA-256 and the verified
  signer, if any. The digests say which file it is, not who made it.
- **Restore** is `zaun tools install` with no name. It fetches missing tools by
  locked digest, even if the tag has moved, and verifies them again. A signer
  named in a cloned lock file is a claim, not proof.
- **Run** checks local bytes against the lock file and fails if they're missing
  or different. It never downloads anything.
- **Update** keeps today's rules for new permissions, changed signers and
  unsigned releases. A changed component is a new version, so it needs approval.

Providers aren't published yet and have to be built from this repo, which would
leave a standalone `zaun init` with nothing to install. Publish them to GHCR
first, and install them through the same review.

## Commands

| Command | Behavior |
| --- | --- |
| `zaun init DIR` | Create an agent |
| `zaun tools install [NAME]` | Add a tool, or restore the locked ones |
| `zaun inspect [DIR]` | Show what it is, what it may do, and its version |
| `zaun approve [DIR]` | Review and save an approval |
| `zaun run [DIR]` | Run the default task in a fresh session |
| `zaun run DIR "Question"` | Run this task instead |
| `zaun run DIR -` | Read one UTF-8 task from stdin until EOF |
| `zaun runs [DIR]` | List runs with IDs, times, outcomes and alerts |
| `zaun logs DIR ID` | Show a run's events and audit records |
| `zaun prune [DIR]` | Delete old runs and their artifacts |

A missing directory means the current one. A lone argument to `run` is always a
directory, never a task. An empty or missing task fails before anything is sent
to a provider.

This changes what `zaun run`, `runs` and `chat` mean. Commands that talk to the
daemon move under `zaun service`, e.g. `zaun service run "…"`. `zaun init`
without a directory still sets up a provider.

### Output and exit codes

Stdout gets only the final answer, once it's saved. With `--json` it gets one
object with the run ID, answer, alerts and artifact paths. Everything else goes
to stderr.

| Code | Meaning | Retry? |
| --- | --- | --- |
| 0 | Completed | |
| 1 | Failed before any tool call started | Safe, though model calls may have cost money |
| 2 | Invalid input or configuration | After fixing it |
| 3 | Approval required | After approving it |
| 4 | Busy | Later |
| 5 | Completed and saved, but the answer couldn't be delivered | No; read it with `zaun logs` |
| 6 | Failed after a tool call started | Check first; it may have had an effect |
| 7 | Completed with alerts, with `--fail-on-alert` | No; review it |
| 130 | Interrupted from the keyboard | Check first |

A process that's killed can't choose its code, so wrappers should treat any
other status like 6. `zaun runs` shows what was recorded.

Alerts are the host's own, from today's [run summary](security.md#audit-log),
such as a blocked request or a gap in the audit trail. There's no daemon to send
a notification, so they always go to stderr, where cron can mail them.

## Private state

```text
~/.local/state/zaun/
  approvals/<version>.json
  agents/<hash-of-canonical-path>/
    state.sqlite3
    locks/
```

Each folder gets its own SQLite database for runs, events, audit records and
transcripts. It's a library and a file, so it needs no daemon, and today's
`Database` already saves a turn and its final status in one transaction. Files
would mean building that again: session pointers, partial lines and recovery at
every step between them.

Sharing the code between processes needs three changes:

- **Claim a particular run.** The daemon's worker takes the oldest queued one.
- **Recover only dead runs.** Recovery now marks every running run as
  interrupted, which is right for one daemon but would hit another process's
  live run. Each process holds a lock on its run; recovery skips locked ones.
- **Take the write lock at the start of a write transaction.** One that reads
  first and then writes can fail immediately if another process wrote in between.

The folder holds artifacts only, with no second copy of answers or run records.
Nothing in it is read as proof of approval, history or success. Deleting
`.zaun` deletes artifacts, not history: inspect says where that is and `zaun
prune` removes it. By default, prune keeps the last 30 runs.

History stays with the original path. A moved folder starts with none, and
`zaun prune` lists state whose folder is gone. Files are private to the user,
but other programs running as that user can change them. The trust boundary is
WASM, not the user's account.

## One run, end to end

1. **Load a snapshot** of the definition, provider, bindings and component
   bytes, refusing links that lead out of the folder. Check the lock file and
   compute the version.
2. **Check approval** for that version and task. What runs is the snapshot that
   was reviewed, even if the files change meanwhile.
3. **Take locks:** one for the run, and one for the workspace if any tool can
   write to it. If the workspace is in use, exit 4. Other runs can overlap.
4. **Record the run, then execute it** in process, within its limits. Ctrl-C
   cancels it. If a record can't be saved, the run stops.
5. **Save** the transcript and final status in one transaction.
6. **Deliver** the answer and alerts. A failure here doesn't change the run's
   outcome.

Runs that died are marked interrupted the next time their state is opened.
Nothing is replayed automatically.

### Record actions before they happen

Today the audit record for a tool call or request is written when it ends, and
saved asynchronously. If the process dies in between, there may be no sign that
the action was attempted.

Save a "started" record before each tool call and outbound request, and wait for
it to reach the disk. The record written at the end refers to it. A start with
no end means the outcome is unknown, which is an alert. The host's `EventSink`
can't report that something was saved, so its interface has to change. The
daemon should get this too.

## Composition and scheduling

```bash
# A trusted local script
set -euo pipefail
zaun run ./forecast --no-prompt > forecast.txt
zaun run ./editor --no-prompt - < forecast.txt > briefing.md
```

The editor takes its task from stdin, so it needs an any-task approval. Give it
no tools. The file lets it be retried alone; a pipe also works, but starts both
processes at once. An agent that can publish still needs an independent check
before it acts on untrusted text.

```cron
0 7 * * * /usr/local/bin/zaun run /srv/agents/forecast --no-prompt
```

Run it as the user that approved it, with its credentials in the environment.
The OS owns time zones, missed runs, retries and overlap. For those, or for
notifications, use the daemon's [schedules](service.md#schedules). Approval
covers the agent, not the script around it, and Zaun never runs a script it
finds in a folder.

## Plan

1. **Fix versions.** Cover credential bindings and use a canonical encoding.
   Test that changing only a header's variable pauses a schedule.
2. **Add the lock file** from the `zaun-lock` branch, and publish providers.
3. **Extract run execution** from the service: deadlines, cancellation, event
   draining and the final save. Add "started" records. The daemon's behavior
   otherwise stays the same.
4. **Ship one-shot folder runs:** the loader and the commands above. The loader
   translates a folder into the host's existing configuration with one agent.
5. **Let the daemon load folders,** so schedules and the TUI can use them.
6. **Add chat and resumed sessions.** A session continues only if the agent's
   version still matches, or the user agrees to continue with the new one.
7. **Export existing agents** to folders. Copy only the tools each one uses,
   and refuse anything a folder can't express. Keep the old database for
   history, and pause an agent's old schedule before enabling its replacement.
   Retire the `zaun.toml` pools once nothing needs them.

The first release is step 4. It leaves out chat, delegation between agents,
packaging a whole agent as an OCI artifact, and a workflow language.

### What to test in the first release

- It works with no daemon or service database, from another directory.
- Kill it before and after each save, and between an action's start and end.
  Saved answers survive, and unknown outcomes are reported.
- Two processes share one agent's state without marking each other's runs as
  interrupted.
- The same folder has the same version on two machines with matching setups.
  Changing a binding, component, mount or the default task changes it.
- A default-task approval refuses any other task.
- Hostile folders: links out of the folder, mounts of `.zaun`, unbound
  credentials, and credentials sent to hosts the binding doesn't list.
- Tools: one published with `wkg`, a moved tag, changed local bytes, a different
  signer, and a registry that's offline.
- Each exit code, including a closed stdout.

## Open questions

- Is 20 the right default for `max_model_calls`?
- Should an approval expire?
