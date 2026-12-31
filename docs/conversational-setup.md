# Conversational setup

Proposal for after the [OCI migration](../todo.md#next-finish-moving-tools-to-oci-registries).
`zaun setup` would let someone describe an agent, review what it could do,
and start using it without editing TOML. The same command would help someone
returning to an existing installation understand and change it.

## First conversation

Start with an installed Zaun and a working provider. The proposed command
runs in the local terminal. In this example the user has a provider called
`anthropic` and hasn't installed the weather tool.

```text
$ zaun setup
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

1. **Find a match.** Give the built-in setup agent read-only operations to
   search the catalog and inspect configured provider names, agents, tools
   and grants. Return only the fields each operation needs. Treat descriptions
   and other tool-supplied text as untrusted data. Keep raw TOML, credentials,
   environment values and unrelated conversations out of the model context.
2. **Propose.** The model returns a structured request with an agent name,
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

Reuse the normal provider and conversation loop where possible. Only an
interactive setup session gets the proposal operations. Ordinary agents,
scheduled runs and tools cannot invoke them. The setup agent has no shell,
configuration writer, approval operation or ability to grant itself access.

Keep an audit record of what was proposed, approved or declined, what was
saved and whether reload succeeded. Include the agent, tool digest, signer
and grant decisions. Exclude secret values and raw conversation text.

## First-run setup and later work

A conversation needs a provider. For the first implementation, use an
existing one and point users without one to [provider configuration](configuration.md).
Next, add a short local prompt to choose a provider and model, check connectivity
and collect any required key outside chat. Explain where the daemon expects
the key. Never ask the user to paste credentials into the conversation.

Later, let people ask which agents can access a service, diagnose a denied
request, change an existing agent or propose a schedule. Show every affected
agent before changing a shared tool. Keep schedule approval separate.
Binary installation, recipes and a full setup wizard can wait.

## How to test the first version

Use a scripted provider and local registry so tests need no live account.

- Create `forecast`, reload, and verify it can call only the reviewed tool.
- Decline the final prompt or interrupt setup. Check that neither entry exists.
- Change the config during review or serve bytes with the wrong digest.
  Check that the original approval cannot apply the changed plan.
- Put an instruction to approve in a tool description. Verify the terminal
  still asks and the model never receives a test credential.
- Simulate a failed save and a failed reload separately. Verify that the
  reported state matches the file and the running daemon in each case.
