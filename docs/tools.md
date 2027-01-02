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
public, as `zaun` sends no credentials.

1. It downloads the component, over HTTPS, or plain HTTP from a registry on
   `localhost`. A remote server can't redirect it to plain HTTP, even on
   `localhost`.
2. It checks [who built it](#who-built-it).
3. It refuses a component zaun can't load, or a request that would stop
   the daemon from starting, like a `dir` that holds zaun's own data.
4. It prints a short summary: what the tool says it does (its own words, so
   don't rely on them), the hosts it would reach, the secrets and files it
   wants, its SHA-256, and who built it.
5. It asks about each header that carries a secret, showing which env var goes
   to which hosts and whether something else in the config already uses it, and
   about access to a directory. Anything you decline is left out of the config;
   the tool may not fully work without it.
6. It shows the exact `[tools.<name>]` table and asks before adding it to the
   config (`--config`, default `zaun.toml`), keeping your comments and
   layout. The component is kept as `~/.zaun/components/sha256-<hex>.wasm`
   (`--store DIR` to change that), and the table's `source` says which
   reference it came from and `signer` what built it; neither changes what the
   daemon runs. Nothing is saved if you say no.

The tool isn't added to any agent: put it in an agent's `tools` to use it, then
run `zaun config reload`.

The config pins the SHA-256 of the file you approved, so it can't change later
without the daemon refusing it. That doesn't vouch for the first download: if
its author published a digest somewhere you trust, pass `--sha256 HEX` and
anything else is refused. A version in a registry can be moved to another file,
but a digest can't: `ghcr.io/example/forecast@sha256:HEX` names one exact
upload. That HEX is the digest of the registry's manifest, which names the
file, so it isn't the one `--sha256` takes. Neither digest says who made a tool.

In a script, `--yes` skips the questions. It needs `--sha256` or a reference
with a digest, and leaves out secrets and directories unless you name them:

```bash
zaun tools add forecast ghcr.io/example/forecast:1.0.0 \
  --sha256 HEX --yes --allow-env EXAMPLE_API_KEY --allow-dir '${HOME}/.zaun/example'
```

### Who built it

A tool in a registry can have a build attestation beside it: a signed statement
of which GitHub Actions workflow built it, from which commit. `zaun tools add`
checks it before running anything in the tool, and shows what it says:

```
  Built by: github.com/example/forecast/.github/workflows/release.yml
  Built from: 462878e9c8f507f191e2e2eecb3ad0fac1c516be (refs/tags/v1.0.0)
  Build log: https://github.com/example/forecast/actions/runs/1234567890/attempts/1
```

The last is the run that built it. GitHub deletes old logs, so for an older
version it may have none.

- **Verified:** the signature, its certificate and its entry in Sigstore's
  public log are all good, and it's for this exact upload. The workflow is saved
  as the tool's `signer`. That says where the tool came from, not that it's
  safe: check that it's the repository you expected.
- **None:** it warns you, and you can still add it. A registry could also hide
  an attestation, so if you know there should be one, use `--signer`.
- **Not valid, or it couldn't find out:** it refuses, and nothing is installed.
  That includes build attestations from anything but GitHub Actions.

`--signer` refuses anything that workflow didn't build:

```bash
zaun tools add forecast ghcr.io/example/forecast:1.0.0 \
  --signer github.com/example/forecast/.github/workflows/release.yml
```

With `--yes` you still need `--sha256` or a digest too. Sigstore's keys are
built into zaun, so when Sigstore changes them, newer tools are refused until
you update zaun.

### Updating

`zaun tools update` moves tools that came from a registry to their newest
version. Name some, or leave the names out for all of them:

```bash
zaun tools update --check     # only say what's newer
zaun tools update forecast
zaun config reload
```

It takes the highest version that isn't a pre-release, even if that's a new
major version, and shows the same summary as `tools add`. Then it compares what
the new version asks for with what the installed one did:

- **What you allowed** stays allowed, and what the tool no longer asks for is
  removed.
- **What you turned down** stays out of the config, as long as the tool asks for
  the same thing or less.
- **Anything new**, such as another host, a secret or a directory, it asks about
  one by one. That includes a different secret or directory from the one you
  turned down. Say no and that part stays as it was.

Your own settings, limits and comments stay. If the new version suggests another
`timeout_secs`, `max_memory_mb` or `fresh_per_call`, it says so and leaves
yours.

It refuses a version that wasn't built by the saved [`signer`](#who-built-it).
If the project really moved, name the tool and pass `--signer WORKFLOW` to
accept the new one, or `--unsigned` for a version without an attestation, which
also removes the saved `signer`.

With `--yes` it doesn't ask, and updates only tools that want no more access and
have a `signer` to compare with, or get one from `--signer`. It can't be used
with `--unsigned`, which needs you to agree. If any tool
couldn't be updated, the rest still are, and it exits with an error.

An update changes the version of every agent that uses the tool, so it lists
them: their schedules pause at the reload until you run
`zaun schedules approve ID`.

### Publishing one

What a tool asks for is in a manifest inside the component, so one SHA-256
covers both. Write it as a `[tools.<name>]` table's fields, without `path` and
`sha256`:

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

`sha256` works on any `[tools.<name>]` or `[providers.<name>]` table, not just
installed ones, as hex with or without `sha256:` in front: if it's set, the
daemon refuses the file when its digest doesn't match,
before compiling it.

### Releasing this repo's tools

Release them one at a time. The tool needs a `tools/<name>/manifest.toml`, and
its version in `Cargo.toml` must be one that hasn't been released. With both on
`main`, set these for the commands below:

```bash
tool=files version=0.1.1
```

1. Check that it builds. This publishes nothing:

   ```bash
   git switch main && git pull
   tools/release.sh "$tool-v$version"
   ```

2. Push a tag naming the tool and version:

   ```bash
   git tag "$tool-v$version" origin/main && git push origin "$tool-v$version"
   ```

   The [release workflow](https://github.com/adam-james/zaun/actions/workflows/release-tool.yml)
   builds it again, pushes it to `ghcr.io/adam-james/zaun/<name>`, and attests
   which commit and workflow built it. Wait for it to pass. Its summary has the
   install command, with the SHA-256.

3. The first time a tool is released, make its package public: open it from the
   [packages page](https://github.com/adam-james?tab=packages), then **Package
   settings**, **Danger Zone**, **Change visibility**. Until then nobody else
   can install it. Later versions stay public.

4. Install it with the command in that run's summary, which includes the SHA-256
   CI built, so any other file is refused. Answer no at the end if you only want
   to check it.

5. Update its entry in the catalog `zaun tools search` uses, on a branch, and
   open a pull request. The entry comes from the published file:

   ```bash
   git switch -c "catalog-$tool"
   zaun tools catalog "$tool" "ghcr.io/adam-james/zaun/$tool:$version" \
     --catalog tools/catalog.toml
   ```

A published version is never replaced: to change a tool, release a new version.
If the workflow fails before pushing to the registry, fix it on `main`, delete
the tag (`git tag -d TAG && git push origin --delete TAG`), and tag again. If it
fails after, re-run the failed job; it carries on if the same file is already
there.

`tools add` checks who built the file; the run's summary also has the
`gh attestation verify` command that does.

### Releasing the providers

Providers in `providers/` are released the same way, with `provider-` in front of
the name, so `provider-openai-v0.1.0` publishes `providers/openai` to
`ghcr.io/adam-james/zaun/provider-openai`. Follow steps 1 to 3 above with, for
example:

```bash
tool=provider-openai version=0.1.0
```

A provider has no manifest, as what it may reach comes from the config. It isn't
in the tool catalog and `zaun tools add` doesn't install it. The run's summary
has its SHA-256 and the command that checks who built it.

`zaun init` downloads the ones in `providers/published.toml`. Once a new version
is out, change its `ref` and `sha256` there, and open a pull request. Configs that
have the old one keep it: `zaun tools update` doesn't cover providers yet.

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
