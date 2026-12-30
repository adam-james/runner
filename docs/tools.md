# Tools

Finding, installing and publishing tools, and the bundled ones that need explaining.

## Finding a tool

`zaun tools search` looks through the config's own tools, then a catalog of
published ones:

```bash
zaun tools search write files
```

Every word has to start a word in the tool's name, description or hosts;
without any, it lists every tool. Each result shows what the tool says it does
and what it may reach, and one from the catalog has the `zaun tools add`
command that installs it. A catalog tool the config already has, going by its
SHA-256, isn't listed twice. It needs neither the daemon nor the network, and
`--json` prints the results for a program.

The catalog, `tools/catalog.toml`, has this repo's released tools and is built
into `zaun`; `--catalog PATH` searches another file instead. It's only a
hint: `tools add` checks the download against the SHA-256, reads what the tool
asks for from the file itself, and asks you.

## Installing a tool

`zaun tools add` downloads a tool someone else built, shows what it asks to
be allowed to do, and adds it with what you approve:

```bash
zaun tools add forecast ghcr.io/example/forecast:1.0.0
```

That's where it is in an OCI registry, the kind that also holds container
images: the registry, the tool's name there, and a version. Neither the
registry nor the version is guessed if you leave it out. The tool must be
public, as `zaun` sends no credentials. An `https://` URL of a `.wasm` file
works too.

1. It downloads the component, over HTTPS or plain HTTP to `localhost`. A
   remote server can't redirect it to plain HTTP, even on `localhost`.
2. It refuses a component zaun can't load, or a request that would stop
   the daemon from starting, like a `dir` that holds zaun's own data.
3. It prints a short summary: what the tool says it does (its own words, so
   don't rely on them), the hosts it would reach, the secrets and files it
   wants, and its SHA-256.
4. It asks about each header that carries a secret, showing which env var goes
   to which hosts and whether something else in the config already uses it, and
   about access to a directory. Anything you decline is left out of the config;
   the tool may not fully work without it.
5. It shows the exact `[tools.<name>]` table and asks before adding it to the
   config (`--config`, default `zaun.toml`), keeping your comments and
   layout. The table's `source` says which reference it came from, and
   `zaun.lock` which file that was; see [below](#the-lock-file). The component
   is kept as `~/.zaun/components/sha256-<hex>.wasm`. Nothing is saved if you
   say no.

The tool isn't added to any agent: put it in an agent's `tools` to use it, then
run `zaun config reload`.

The SHA-256 of the file you approved is pinned, so it can't change later
without the daemon refusing it. That doesn't vouch for the first download: if
its author published a digest somewhere you trust, pass `--sha256 HEX` and
anything else is refused. A version in a registry can be moved to another file,
but a digest can't: `ghcr.io/example/forecast@sha256:HEX` names one exact
upload. That HEX is the digest of the registry's manifest, which names the
file, so it isn't the one `--sha256` takes. There are no signatures yet, so neither says who made
a tool.

In a script, `--yes` skips the questions. It needs `--sha256` or a reference
with a digest, and leaves out secrets and directories unless you name them:

```bash
zaun tools add forecast ghcr.io/example/forecast:1.0.0 \
  --sha256 HEX --yes --allow-env EXAMPLE_API_KEY --allow-dir '${HOME}/.zaun/example'
```

### The lock file

`zaun.toml` holds what you decide: where a tool comes from and what it may do.
`zaun.lock`, beside it, holds what `zaun tools add` worked out from that:

```toml
[tools.forecast]
source = "ghcr.io/example/forecast:1.0.0"   # as in the config
manifest = "sha256:..."                     # the registry's manifest
sha256 = "sha256:..."                       # the component itself
```

It's named after the config, so `work.toml` has `work.lock`. Keep the two
together, and don't edit it.

A tool in the config has either a `path`, for a file you built or installed
from a URL, or a `source`, which is looked up in the lock file. The daemon
never downloads one. It refuses to start, or to reload, if a tool with a
`source` isn't in the lock file, is there with another `source`, or its
component is missing or changed. To install it again, remove its table from
the config and run `zaun tools add`.

Neither file says where components are kept, since that depends on the machine.
If you use `--store DIR` instead of `~/.zaun/components`, give it to `zaun serve`
and `zaun agents add` too.

Tools added before there was a lock file have a `path`, `sha256` and `source`
in the config, and keep working. Moving one to the lock file doesn't change its
agents' versions, so their schedules go on.

### Publishing one

What a tool asks for is in a manifest inside the component, so one SHA-256
covers both. Write it as a `[tools.<name>]` table's fields, without `path`,
`source` and `sha256`:

```toml
allowed_hosts = ["api.example.com"]
timeout_secs = 30
max_memory_mb = 128
fresh_per_call = false
dir = "${HOME}/.zaun/example"   # optional; dir_writable = true to allow changes

[headers.authorization]
value = "Bearer ${EXAMPLE_API_KEY}"  # must name an env var, never hold a key
hosts = ["api.example.com"]
```

then put it in, which also prints the digest to publish:

```bash
zaun tools pack forecast.wasm manifest.toml --out dist/forecast.wasm
```

It's stored in a custom section named `zaun:manifest`; `runner:manifest`, from
before zaun was renamed, is still read. A component without one can still be
installed, with no hosts, headers or files.

Then push it to a registry with
[`wkg`](https://github.com/bytecodealliance/wasm-pkg-tools), or anything else
that writes the standard
[Wasm OCI layout](https://tag-runtime.cncf.io/wgs/wasm/deliverables/wasm-oci-artifact/):

```bash
wkg oci push ghcr.io/example/forecast:1.0.0 dist/forecast.wasm
```

Use a [semantic version](https://semver.org) without a `v` as the tag, and never
push another file to one you've published. On GitHub's registry, a new package
is private until you make it public in its settings.

To release one of this repo's tools, give it a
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

If a release fails before anything is published, fix it on `main`, then delete the
tag (`git push origin --delete TAG`), tag again and push.

Once it's published, add it to the catalog `zaun tools search` uses, or
update its entry, and commit that. The entry comes from the released file:

```bash
zaun tools catalog weather ghcr.io/adam-james/zaun/weather:0.1.1 \
  --catalog tools/catalog.toml
```

A workflow builds it with `tools/release.sh`, which you can run yourself first
to check that it builds, pushes it to `ghcr.io/adam-james/zaun/<name>`, and
creates a release with the install command and digest. It also attests which commit and workflow built the file;
the release notes have the `gh attestation verify` command that checks it.
`tools add` doesn't check it itself. A release is never replaced: to change a
tool, release a new version.

`sha256` works on any `[tools.<name>]` or `[providers.<name>]` table with a
`path`, as hex with or without `sha256:` in front: if it's set, the
daemon refuses the file when its digest doesn't match,
before compiling it.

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
`zaun.full.example.toml` does this to remember your preferences and which jobs
you've applied to, passed on or been rejected from.

It has no `write_file`, so it can't replace a whole file in one call. It
creates the files itself, the first time it has something to save.

They're plain Markdown: to correct or forget something, edit the file.
Whatever is in them is sent to the model provider. Text from a web page or
listing that ends up in memory is also read by every later session, and only
the prompt limits what gets saved, so check the files now and then, and be
wary of giving memory to an agent that runs unattended.

## AI news

The `ai_news` agent in `zaun.full.example.toml` writes a summary of the day's AI
news, on developer tools and on business and policy, with a link for every
story:

```bash
zaun run --agent ai_news "Today's AI news"
```

It searches the web and Hacker News, replies with the summary, and saves it as
`~/.zaun/ai-news/YYYY-MM-DD.md`. It reads recent summaries first, so it
doesn't repeat stories. Asking again the same day shows that day's summary
without searching; ask it to refresh the news to search again and update the
file, which is also the prompt to use in a schedule. It works from search
snippets and titles, not whole articles, so follow the links for anything that
matters. To change the topics, edit its `system_prompt`.

## Email

The `send_email` tool sends one email through [Resend](https://resend.com),
which needs an API key with Sending access:

```toml
[tools.send_email]
path = "target/wasm32-wasip2/release/email.wasm"
allowed_hosts = ["api.resend.com"]
timeout_secs = 30
headers = { authorization = { value = "Bearer ${RESEND_API_KEY}", hosts = ["api.resend.com"] } }
fixed_input = { from = "Zaun <onboarding@resend.dev>", to = "me@example.com" }
```

Always set `to` with [`fixed_input`](configuration.md#fixing-a-tools-input).
Without it the model chooses, so a web page the agent reads could have it
email your data to a stranger. Until you verify a domain with Resend, use the
`from` above; it delivers only to your Resend account's own address.

The body is Markdown, sent as both plain text and HTML. HTML in it is shown as
text and images as their descriptions, so opening the email loads nothing.
What it says is still up to the model, and through it to whatever it read.

If a send is retried, you won't get the email twice: Resend ignores an
identical email sent again within a day. Different emails aren't limited, so
use the agent's `system_prompt` to tell it when to send one, such as "only when
asked, and only once".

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
