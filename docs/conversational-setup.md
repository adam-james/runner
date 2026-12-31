# Conversational setup

[Next on the roadmap](../todo.md#next-conversational-setup) are two commands
with separate jobs. Run `zaun init` to get a working provider. Then use
`zaun chat --agent builder` to describe the agent you want. Once the provider
works, you can return to the builder directly.

## 1. Configure a provider with `zaun init`

This proposed command runs locally and needs no model to guide it. On a
fresh installation, it walks through [provider configuration](configuration.md)
before starting a conversation.

```text
$ zaun init
Provider (Anthropic, OpenAI, Ollama)? Anthropic
Model? Recommended
Anthropic API key (hidden): ••••••••
Connection verified. Saved zaun.toml.
Start the daemon and chat with the builder? [Y/n] y
```

- Offer a model that supports tool calls and let the user choose another.
  Check the selected provider and model before saving. If the check fails,
  offer a retry and leave the existing configuration intact.
- Use an existing environment variable when available. Otherwise collect
  any required key at a hidden terminal prompt. Save only the environment
  reference in TOML. A key entered here can be passed to a daemon started
  by this command. Explain how to supply it on the next start. A running
  daemon needs a restart to pick up new environment variables.
- On a fresh config, create a default agent with no tools and offer the
  predefined builder. Show what will be saved. Declining chat leaves a
  usable configuration.
- On repeat runs, reuse a single configured provider. If several exist,
  offer a choice starting with the default agent's provider. Allow adding
  another provider without replacing existing entries or changing other
  agents. If `builder` is already taken, offer another name and show the
  corresponding chat command.

## 2. Chat with the builder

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

Here the user has
finished `init` and has the daemon running.

```text
$ zaun chat --agent builder
> Make me an agent that can tell me the weather.

I found a weather tool in the built-in catalog. What should I call the agent?
> forecast

Zaun is ready to change zaun.toml

  Create agent   forecast
  Provider       anthropic (configured default model)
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

## How a request becomes a change

1. **Find a match.** Use the builder's read-only tools to
   search the catalog and inspect configured provider names, agents, tools
   and grants. Return only the fields each operation needs. Treat descriptions
   and other tool-supplied text as untrusted data. Keep raw TOML, credentials,
   environment values and unrelated conversations out of the model context.
2. **Propose.** The builder calls `propose_changes` with an agent name,
   provider name and tool selection. Use existing tools when the user chooses
   them and show their effective grants. If a name is taken, ask before
   choosing another. The first version never overwrites an existing entry.
3. **Prepare.** Zaun resolves the catalog entry and uses the same checks as
   [tools add](tools.md). Check the catalog digest and build provenance before
   inspection. Derive permissions from the downloaded component's manifest.
   Show the verified build details or the applicable warning. A failed check
   stops the proposal. Reuse the validation in [agents add](configuration.md#adding-an-agent)
   to check the proposed agent against the combined configuration.
4. **Review.** Show the target config, exact tool identity, agent settings,
   and effective access. Preserve the CLI's individual grant decisions. If a
   grant is declined, show the resulting plan before final approval. Cancel,
   EOF or a rejected plan leaves the installed tools and config unchanged.
5. **Apply.** Recheck that the config and selected artifacts still match the
   review. If they changed, prepare a fresh review. Store the verified bytes
   and replace the config once, preserving unrelated settings and comments.
   A failed write must never leave a configured tool without its agent or an
   agent pointing at a missing file.
6. **Activate.** Offer [config reload](configuration.md#reloading-the-config) separately. Reload
   can activate other pending edits too, so disclose them or leave reload to
   the user if their scope is unknown. If reload fails, explain that the file
   was saved and the daemon still uses its earlier config. Offer
   `zaun chat --agent forecast` only once the new agent is available.

Calling the two existing CLI commands in sequence would save the tool before
the user had reviewed the agent. Extract just enough preparation and validation
from each to review and save the pair together.

## Who can approve

Only the person at an interactive terminal can approve a proposal. The
host checks that the agent has the proposal tool and that the session is
interactive. A scheduled run cannot use it, even if it runs the builder.
No tool can answer the approval prompt. The builder has no shell or direct
write access to the config and cannot change its own grants.

Keep an audit record of what was proposed, approved or declined, what was
saved and whether reload succeeded. Include the agent, tool digest, signer
and grant decisions. Exclude secret values and raw conversation text.

## Later work

Let people ask which agents can access a service, diagnose a denied
request, change an existing agent or propose a schedule. Show every affected
agent before changing a shared tool. Keep schedule approval separate.
Binary installation, recipes and a full setup wizard can wait.

## How to test the first version

Use a scripted provider and local registry so tests need no live account.

- Start without a config. Verify that a failed provider check saves nothing,
  then retry and reach the builder. Check that the key stays out of TOML,
  model-visible content, transcripts and audit records.
- Run `init` again with one provider, then several. Preserve existing agents,
  including a user-defined agent named `builder`.
- Try to submit a proposal from a scheduled run and to change the builder's
  own grants. Verify that the host refuses both.
- Create `forecast`, reload, and verify it can call only the reviewed tool.
- Decline the final prompt or interrupt the builder. Check that neither entry exists.
- Change the config during review or serve bytes with the wrong digest.
  Check that the original approval cannot apply the changed plan.
- Put an instruction to approve in a tool description. Verify the terminal
  still asks and the model never receives a test credential.
- Simulate a failed save and a failed reload separately. Verify that the
  reported state matches the file and the running daemon in each case.
