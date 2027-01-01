# Using zaun

Running the daemon, the CLI and TUI, sessions, schedules and notifications.

## Local service and CLI

Zaun runs as a persistent local daemon. The daemon owns execution;
closing a client leaves its runs going. CLI and future desktop clients use the
same authenticated local API. The host emits structured events; the CLI owns
terminal input and rendering.

[Build the components](configuration.md#build-and-run), then install the CLI:

```bash
cargo install --path zaun
zaun serve --config zaun.toml
```

Keep `serve` running in a separate terminal (or under your system's service
manager). Configuration paths are relative to the daemon's working directory.
The daemon requires an `[agents.default]` table listing the tools runs may use. Provider credentials come from the daemon's environment; clients do not need them.

```bash
zaun chat                         # new conversation
zaun chat --session research       # create or resume a named conversation
zaun run "Summarize today's news" --detach
zaun runs list
zaun runs inspect RUN_ID
zaun runs watch RUN_ID
zaun runs watch RUN_ID --after EVENT_ID --json
zaun runs cancel RUN_ID
zaun sessions list
zaun sessions create trip
zaun run --session trip "Plan a weekend in Seattle"
zaun agents list
zaun tools inspect web_search
zaun run --agent researcher "What changed in the latest Rust release?"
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

`zaun tui` is a full-screen client for the same daemon. The left side lists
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
| Ctrl-R | review what [the builder](configuration.md#getting-help-from-the-builder) proposes, if it isn't already open: y adds it, n doesn't, Esc leaves it for later |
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
`zaun run --session SESSION "next prompt" --detach`. A watcher shows
"Queued — waiting to run" until execution starts. `zaun sessions list` includes
`running_runs` and `queued_runs` counts for each session.
`--session` on `run` requires an existing session. `--agent` on `run` and `chat`
picks a named agent definition from the config's `[agents.<name>]` tables (see
`zaun.toml`); without it, existing sessions use their locked agent and new sessions use `default`.

The daemon runs up to four tasks concurrently (`serve --concurrency N`), while
serializing turns within a session. Runs have a ten-minute deadline by default;
set `run --deadline-secs N` or `chat --deadline-secs N` (1–86400 seconds). The
deadline starts when execution starts, excluding queue time. Text, usage, tool
activity, and status events are saved and replayable.

Service state lives in `~/.zaun/service` by default. Override it with
`--data-dir PATH` on any command or `ZAUN_DATA_DIR`. The directory is private
on macOS/Linux and contains SQLite state, a daemon lock, and a private connection
file with a generated local API token. Only one daemon can use a data directory.
The service registers sessions in SQLite when they are created, and keeps each
session's conversation history there too.

Queued work survives daemon restarts. Work that was running becomes
`interrupted`; Zaun never automatically retries it, because a tool may already
have changed external state. A turn is saved to its session's conversation only
together with its run's completion, so an interrupted, failed, or cancelled run
leaves the conversation as it was. Local background work requires the machine to
be awake and the daemon running.

See [service architecture and roadmap](service.md) for the API and the
roadmap.

## Sessions

Each session's conversation is saved in the daemon's SQLite database after
every completed turn, and can be picked up later:

```bash
zaun chat                          # new session
zaun sessions list                 # list saved sessions
zaun chat --session trip           # create or resume a named session
```

Sessions lock to an agent at creation, before any runs are submitted.
`zaun sessions create NAME --agent AGENT` chooses that agent (default: `default`).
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

Agents can no longer start runs of other agents. A config that still sets
`delegates` on an agent is refused, leaving the database as it was. Once the
config loads, this version **permanently deletes** the child runs such agents made, with their
transcripts and audit trails, except that a child session you continued yourself
keeps its transcript and your runs. Older versions can't open the database
afterwards. To keep that history, stop the daemon and copy `state.sqlite3` (and
`state.sqlite3-wal`, if it's there) from the data directory before upgrading.

New sessions receive UUIDs. `chat --session ID` creates a named session if it
isn't saved yet, while `run --session ID` requires an existing session. IDs
use letters, digits, `-`, `_` and `.`, up to 64 characters, and cannot start
with a dot. Session listing uses the service's SQLite records.

## Schedules

A schedule runs a prompt once at a local time, or on a cron schedule, each
time in a fresh session, with nobody watching:

```bash
zaun schedules add --agent researcher --at 2026-10-29T07:00 --tz Europe/Warsaw "Morning brief"
zaun schedules add --agent researcher --cron "0 7 * * MON-FRI" --tz Europe/Warsaw "Morning brief"
zaun schedules add --in 2s "Say hello"   # or 5m, 1h30m: handy for testing
zaun schedules list
zaun schedules show ID      # the schedule and its history: what was done to it and what it ran
zaun schedules pause ID
zaun schedules resume ID
zaun schedules rm ID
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
zaun, so a change to a zone's rules needs a new build.

A schedule is pinned to the [agent version](security.md#audit-log) it was approved for. If
`zaun.toml` or a component changes it, the schedule pauses instead of running, so an edit made for chat can't
quietly widen what an unattended run can do. The check happens when the
daemon starts or [reloads its config](configuration.md#reloading-the-config), when the schedule
falls due, and again just before its run starts, so a run queued before a
restart or reload can't start under the new config.
`list` and `show` name the changed agents, and `approve` shows what changed
and asks before it pins the schedule to the current versions and makes it
active:

```
$ zaun schedules approve morning-news
ai_news changed since it was approved:
  hacker_news  no version  (file c4c9e37cf60f -> dd6463a038d5)
  web_search   0.1.0 -> 0.1.1  (file f54441c8886f -> a3d2bf680ad9)
    allowed_hosts: added "example.com"
Approve? [y/N]
```

- Version numbers come from the registry release a tool was installed from. A
  tool you built yourself has none, so it shows only its file's fingerprint.
  The approved version's are saved with the approval, so one approved before
  zaun kept them has none either.
- `imports` are the system interfaces a tool was built to use. A newer compiler
  can move them all to a newer version, shown as `same 17 interfaces, 0.2.9 ->
  0.2.12`; new ones are named. What a tool can reach is still up to the config.
- `zaun schedules changes ID` shows the same without asking. `--yes` approves
  without asking, and is needed when there's no terminal.
- If an agent changes again while the question is open, approving is refused.
- For everything a version allows, use `zaun agents version ID`; `zaun agents
  list` shows each agent's current one.

A run that was refused because its agent changed doesn't use up the
schedule's time: once approved, it runs.

## Notifications

When a run ends, the daemon keeps a notification for you until you've read
it, so none are lost while no client is connected. Every top-level run counts:
scheduled, detached or in a chat. Zaun assumes nobody was watching, and a
chat shows only [what a tool was denied](security.md#audit-log), not a run's other alerts:

```bash
zaun notifications list         # unread ones, newest first; --all for read ones too
zaun notifications read 12      # or --all
```

```
#12 unread 2026-10-29 07:01  schedule brief: completed, 1 alert  (run 4c1e…)
    denied: the host denied 1 action
```

Which runs notify is a level: `all`, `problems` (the default: a run that
didn't complete, because it failed, was interrupted or was cancelled, or
that raised an alert) or `never`. So a clean chat turn stays quiet, and one with a
denied request doesn't. A schedule sets the level for its runs with `--notify`, changed with
`zaun schedules notify ID LEVEL`, and a single run can set its own with
`zaun run --notify LEVEL`, e.g. `all` for a long detached job:

```bash
zaun run --detach --notify all "Summarize this week's issues"
```

The host writes every notification itself, from the run's status, duration
and alerts and its schedule's status, and never includes the model's reply or
the run's error, so a prompt injection can't put a convincing fake message in
what looks like a system notice.

When the TUI is closed, the daemon saves notifications without sending a
desktop banner or playing a sound. If you are upgrading, remove the old
`[notifications]` table from your config before starting the daemon.
Upgrade the CLI and daemon together. Older clients send a retired query
parameter when listing notifications. The database upgrade to version 13
preserves notifications and read status. Older daemons cannot open it.

`zaun tui` shows how many are unread in its status bar, says when a new one
arrives, and lists the newest 100 with Ctrl-G. It also posts each new one
through its terminal (OSC 9), so in Ghostty, iTerm2, kitty or WezTerm,
clicking it goes to that window and tab. Other terminals ignore it. Enter on
an inbox item opens the run's session at that run and marks it read.
