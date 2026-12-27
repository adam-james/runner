# TODO

Direction: the agent runtime you can safely hand untrusted tools and untrusted
prompts. Every tool and provider is a WASM component that never sees an API key
and can only reach what its config allows. Make that visible, enforceable, and
the reason to pick runner.

Focus: background agents that are secure and auditable. Nobody is watching a
background run, so what it may do is fixed before it starts, and the audit log
is how you find out what happened. Agents are the unit of capability: no separate grant
system; for narrower access, define a narrower agent.

## Next: an agent can use only the tools in its list

Three config keys give an agent tools built into the host, outside its `tools`
list and the sandbox, that see beyond the agent itself. Remove them, so every
tool an agent has is listed and sandboxed. The CLI already does the same for
you. One PR each, in this order:

- `read_audit_trails`, with the `run_auditor` example: use `runner runs audit` and `runner runs summary`
- `inspect_components`, with the `security_auditor` example: use `runner tools inspect`
- `search_tools`, with the default agent's builder prompt: use `runner tools search`. The default agent becomes a plain assistant

`include_date` stays for now: it grants no access, and scheduled agents use it.
