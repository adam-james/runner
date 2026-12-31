# Conversational setup

The [roadmap](../todo.md#next-conversational-setup) splits this proposal into
three PRs. First configure a provider, then make it possible to install tools
and create an agent in one review. Finally let a builder agent propose the
same change through chat. Each step works on its own.

## 1. Configure a provider with `zaun init`

For the first version, [run `./build.sh`](configuration.md#build-and-run)
first. Providers are local WebAssembly components and aren't published to
GHCR yet. If the selected component is missing, show the expected path and
build instructions. The build script also creates an example `zaun.toml`
when none exists. Replace it if it's unchanged, so its provider's key isn't
needed for another one. Otherwise treat it as an existing config.

`init` guides the user through provider configuration locally, before chat.

```text
$ zaun init
Providers:
  1. Anthropic
  2. OpenAI
  3. Ollama (local, no API key)
Which one? [1] 1
Error: provider 'anthropic' needs ANTHROPIC_API_KEY, which isn't set. Set it in
your shell and run `zaun init` again. No changes saved.
```

- Never ask for a key in the terminal or in chat. Name the variable the
  provider uses, such as `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`. If it is
  missing or empty, stop before testing the connection or writing changes.
  Require only the variables that provider's own table refers to. Local
  Ollama needs none, nor does a provider behind a gateway that adds the key.
- When the variable is set, use it for the connection check without printing
  its value. Save only the reference (for example, `${ANTHROPIC_API_KEY}`)
  in TOML. Remind the user to set the variable wherever the daemon starts.
  A running daemon needs a restart to pick up a changed value.
- Offer a model that supports tool calls and let the user choose another.
  Check the selected provider and model before saving. If the check fails,
  offer a retry and leave the existing configuration intact.
- On a fresh config, create a default agent with no tools. Show all proposed
  edits before saving. On repeat runs, offer to reuse a single provider or
  choose among several, starting with the default agent's provider. Allow
  adding another without replacing existing entries or changing other agents.

## 2. Review an agent and its tools together

Give the operation a CLI of its own so it can be used and tested without a
model or a running daemon.

```bash
zaun agents add forecast --provider anthropic --install weather
```

Make `--install` repeatable from the first version. Combine catalog entries
with installed tools selected by `--tool`. For example, if `web_search` is
already installed, this command adds two tools and gives the agent all three.

```bash
zaun agents add briefing --provider anthropic --tool web_search \
  --install weather --install hacker-news \
  --system-prompt 'Summarize the local forecast and three technology stories.'
```

Prepare the agent and all new tools in memory, then run the
[shared review](#shared-review-and-save) once. Reuse installed tools with
their existing grants. Reject duplicate selections and name collisions
before writing anything. If an installation would replace an existing tool,
suggest selecting it with `--tool` instead.

## 3. Chat with the builder

Once the builder ships, let `init` offer to configure it and start a chat.
If the name `builder` is taken, offer another name and show the matching
chat command. Users can also return to the builder directly.

Ship the builder as a predefined agent with a system prompt and a small
tool list. It uses the same provider, conversation loop, WebAssembly tool
interfaces and audit trail as other agents. Its name confers no privileges.
The host enforces the grants on its tools.

| Proposed tool | What the builder can do |
| --- | --- |
| `list_providers` | See configured provider names and models |
| `list_agents` | See agent names and their tool assignments |
| `search_tools` | Find installed tools and catalog entries |
| `inspect_tool` | Explain requested or currently granted access |
| `propose_changes` | Submit a structured proposal for the terminal to review |

### How the tools see the setup

Before each builder turn, the local client reads the selected config and
catalog and writes a summary into a dedicated private directory outside the
daemon's data directory. Replace the summary atomically. Refresh it after a
save too. If refresh fails, tell the user and stop the turn so the builder
doesn't rely on stale information. Label saved settings that may still need
a reload.

Include only provider names and models, agent names and tool assignments,
catalog descriptions, and requested or configured grants. Omit raw TOML,
header values, expanded environment variables, prompts and conversations.
Treat descriptions as untrusted data. Give the read tools the ordinary
read-only `dir` grant for that directory alone. They need no host API for
reading configuration.

### How a proposal reaches the terminal

`propose_changes` is an ordinary WASM tool with no file or network grants.
Its input names the agent and provider, with separate lists for installed
tools (`tools`) and catalog entries (`install`). The builder can write
instructions in an optional `system_prompt`. The following proposal matches
the briefing command above.

```json
{
  "name": "briefing",
  "provider": "anthropic",
  "tools": ["web_search"],
  "install": ["weather", "hacker-news"],
  "system_prompt": "Summarize the local forecast and three technology stories."
}
```

The tool can validate the input shape. Only the client can apply the change.

During a live builder chat the local client captures the structured input
from the proposal tool's `tool_started` event. After the matching successful
`tool_finished` and a completed turn, it offers the [same review](#shared-review-and-save)
as the CLI. Accept only calls from the configured proposal tool in this live
run. Ignore assistant prose, failed calls and replayed events. Validate the
request against the current config and catalog. Never execute model-provided
shell commands.

A scheduled run can call the tool, but without a person reviewing the
proposal in a live terminal nothing changes. Replaying the run later cannot
trigger a review.

### Example conversation

```text
$ zaun chat --agent builder
> Make me an agent that can tell me the weather.

I found a weather tool in the built-in catalog. What should I call the agent?
> forecast

Zaun is ready to change zaun.toml

  Create agent   forecast
  Provider       anthropic (configured default model)
  System prompt  "Ask for a location, then report the local forecast."
  Tools          weather only

  Install        ghcr.io/adam-james/zaun/weather:0.1.1
  Built by       github.com/adam-james/zaun/.github/workflows/release-tool.yml
  SHA-256        b94656633114d11d915a7ffb21a5fa1fa0684282adef42ca48d8449182aef20e
  Network        api.open-meteo.com
                 geocoding-api.open-meteo.com
  Tool secrets   none
  Files          none
  Timeout        30 seconds

Apply both changes? [y/N] y
Saved. Reload the running daemon? [y/N] y
Loaded. Start a chat with forecast? [Y/n]
```

The agent asks clarifying questions. Zaun prints the review from the actual
configuration changes and collects approval in a separate terminal prompt.
Typing “yes” in the conversation cannot approve a change.

## Shared review and save

The local CLI owns these steps for both the direct command and builder chat.

1. **Prepare.** Zaun resolves each catalog entry and uses the same checks as
   [tools add](tools.md). Check the catalog digest and build provenance before
   inspection. Derive permissions from the downloaded component's manifest.
   Show the verified build details or the applicable warning. A failed check
   stops the proposal. Reuse the validation in [agents add](configuration.md#adding-an-agent)
   to check the proposed agent against the combined configuration.
2. **Review.** Show the target config, agent settings, each tool's identity
   and grants, and the combined access. Distinguish reused tools from new
   installations. Show the full effective system prompt, including the default
   when omitted. Use the same review for `--system-prompt`, the contents of
   `--system-prompt-file` and builder proposals. Treat instructions as untrusted
   text. Quote them and visibly escape control characters, including line
   breaks, so they cannot imitate review fields or terminal prompts. Save
   the original reviewed text. Preserve individual grant decisions. If a
   grant is declined, show the resulting plan before final approval. Cancel,
   EOF or a rejected plan leaves the installed tools and config unchanged.
3. **Apply.** Recheck that the config and selected artifacts still match the
   review. If they changed, prepare a fresh review. Store the verified bytes
   and replace the config once, preserving unrelated settings and comments.
   A failed write must never leave a configured tool without its agent or an
   agent pointing at a missing file.
4. **Activate.** Offer [config reload](configuration.md#reloading-the-config) separately. Reload
   can activate other pending edits too, so disclose them or leave reload to
   the user if their scope is unknown. If reload fails, explain that the file
   was saved and the daemon still uses its earlier config. Offer
   `zaun chat --agent forecast` only once the new agent is available.

Only a person at the terminal can approve a proposal. The builder has
no shell, config writer or approval operation. The client rejects attempts
to alter the builder's own grants. The local client records the proposal,
the user's decision, what was saved and whether reload succeeded.
Include the agent, tool digest, signer
and grant decisions. Exclude secret values and raw conversation text.

## Later work

Let people ask which agents can access a service, diagnose a denied
request, change an existing agent or propose a schedule. Show every affected
agent before changing a shared tool. Keep schedule approval separate.
Publishing provider components to GHCR, binary installation, recipes and a
full setup wizard can wait.

## How to test the first version

Use a scripted provider and local registry so tests need no live account.

- **PR 1.** Start with a missing component, a failed connection and a
  cancelled save. Each leaves the config unchanged. Retry with a working
  provider. For a missing or empty key, verify that `init` names the variable
  and exits without prompting for a key or saving changes. Set the variable
  and verify that only its reference reaches TOML and its value stays out of
  output, transcripts and logs. Cover local Ollama without a key, the example
  config and multiple providers.
- **PR 2.** Run the direct command without a model. Decline the final prompt
  or interrupt the command and check that neither entry exists. Accept,
  reload and verify that `forecast` can call only the reviewed tool.
  Mix an installed tool with two new ones. Fail verification of the second
  download and check that nothing was added and existing grants are intact.
  Test duplicates and collisions across both lists.
- **PR 3.** Compare the builder's review with the direct command for the
  same inputs. Preserve an existing agent named `builder`. Edit the config
  between turns and check that the read-only summary refreshes and excludes
  a test credential. Scheduled calls, failed calls and replayed events must
  leave the config and installed tools untouched. Reject self-grant changes.
- Compare inline, file and builder prompts containing newlines, fake approval
  text and terminal escapes. Check that the review shows every character
  safely, the saved prompt matches the original, and omission uses the default.
- Change the config during review or serve bytes with the wrong digest.
  Check that the original approval cannot apply the changed plan.
- Put an instruction to approve in a tool description. Verify the terminal
  still asks and the model never receives a test credential.
- Simulate a failed save and a failed reload separately. Verify that the
  reported state matches the file and the running daemon in each case.
