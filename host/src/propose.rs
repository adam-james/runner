//! The `propose_agent` host tool: hands the user an agent definition to
//! approve. It saves nothing. The service keeps the proposal, works out
//! what the agent could reach from the config, as `runner agents add` does,
//! and adds it only once a person has seen that and said yes.
//!
//! A proposal can only name what's configured already. It has no field for a
//! host tool or a delegate, so one that asks for either is refused rather
//! than left for the user to notice.
use crate::delegation::Delegation;

/// The host tool the default agent gets with `propose_agents`.
pub(crate) const TOOL: &str = "propose_agent";

/// The most of a system prompt, and of any other prompt, in bytes.
const MAX_SYSTEM_PROMPT: usize = 32 * 1024;
const MAX_PROMPT: usize = 8 * 1024;

/// `max_model_calls` for a proposal that doesn't set one: an agent nobody
/// wrote by hand shouldn't loop until its deadline.
const MAX_MODEL_CALLS: u32 = 20;

/// An agent definition to approve, with what to try it on.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub name: String,
    /// A `[providers.<name>]` key; the proposing agent's own if omitted.
    pub provider: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    pub system_prompt: String,
    #[serde(default)]
    pub include_date: bool,
    pub max_model_calls: Option<u32>,
    /// A prompt that would show whether it works. Only shown, never run.
    pub test_prompt: Option<String>,
    /// Runs to schedule once the agent is added.
    pub schedule: Option<ProposedSchedule>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedSchedule {
    pub prompt: String,
    /// A cron expression; or `at`.
    pub cron: Option<String>,
    /// A local time, e.g. `2026-10-29T07:00`; or `cron`.
    pub at: Option<String>,
    /// An IANA time zone; the daemon's if omitted.
    pub tz: Option<String>,
    /// When its runs notify: `all`, `problems` or `never`.
    pub notify: Option<String>,
}

fn check(what: &str, text: &str, max: usize) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{what} is empty"));
    }
    if text.len() > max {
        return Err(format!("{what} is over {max} bytes"));
    }
    Ok(())
}

/// `provider` is the calling agent's own.
pub(crate) async fn call(
    context: Option<&dyn Delegation>,
    provider: &str,
    input: &str,
) -> Result<String, String> {
    // The reason names only fields and types, for the model to correct.
    let mut proposal: Proposal = serde_json::from_str(input)
        .map_err(|error| format!("invalid propose_agent arguments: {error}"))?;
    check("system_prompt", &proposal.system_prompt, MAX_SYSTEM_PROMPT)?;
    if let Some(prompt) = &proposal.test_prompt {
        check("test_prompt", prompt, MAX_PROMPT)?;
    }
    if let Some(schedule) = &proposal.schedule {
        check("the schedule's prompt", &schedule.prompt, MAX_PROMPT)?;
    }
    proposal
        .provider
        .get_or_insert_with(|| provider.to_string());
    proposal.max_model_calls.get_or_insert(MAX_MODEL_CALLS);
    let context = context.ok_or("proposing an agent requires the runner service")?;
    context.propose_agent(proposal).await
}

/// `providers` are the configured ones' names.
pub(crate) fn definitions(providers: &[&String]) -> Vec<crate::ToolDefinition> {
    use serde_json::json;
    vec![crate::ToolDefinition {
        name: TOOL.into(),
        description: "Propose a new agent for the user to approve. This saves nothing: after \
            your reply the user is shown the agent and everything it could reach, as the runner \
            works it out, and decides. You aren't told what they decide, so never say the agent \
            exists. It can only use tools already in the config, by name; the user has to \
            install a catalog tool first. It can't be given host tools or start other agents, \
            and it can't change an agent that exists. Proposing the same name again in this \
            conversation replaces the earlier proposal."
            .into(),
        input_schema_json: json!({"type":"object","properties":{
            "name":{"type":"string",
                "description":"Up to 64 letters, digits, '-', '_' or '.'."},
            "system_prompt":{"type":"string","maxLength":MAX_SYSTEM_PROMPT},
            "tools":{"type":"array","items":{"type":"string"},
                "description":"Configured tools' names. The fewest that do the job."},
            "provider":{"type":"string","enum":providers,
                "description":"Yours if omitted."},
            "model":{"type":"string",
                "description":"The provider's default if omitted. Set it only if the user asks."},
            "include_date":{"type":"boolean",
                "description":"Start each of its prompts with today's date."},
            "max_model_calls":{"type":"integer","minimum":1,
                "description":format!("Model requests one turn may make; {MAX_MODEL_CALLS} if omitted.")},
            "test_prompt":{"type":"string","maxLength":MAX_PROMPT,
                "description":"A short prompt the user can try it with."},
            "schedule":{"type":"object",
                "description":"Only if the user wants it to run by itself. Set cron or at.",
                "properties":{
                    "prompt":{"type":"string","maxLength":MAX_PROMPT},
                    "cron":{"type":"string",
                        "description":"To recur, e.g. \"0 7 * * MON-FRI\"."},
                    "at":{"type":"string",
                        "description":"To run once, a local time, e.g. \"2026-10-29T07:00\"."},
                    "tz":{"type":"string",
                        "description":"An IANA time zone; this computer's if omitted."},
                    "notify":{"type":"string","enum":["all","problems","never"],
                        "description":"When its runs notify the user; problems if omitted."}},
                "required":["prompt"],"additionalProperties":false}},
            "required":["name","system_prompt"],"additionalProperties":false})
        .to_string(),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::Reply;

    struct Fake;
    impl Delegation for Fake {
        fn delegate(&self, _: String, _: String, _: Option<u64>) -> Reply<'_> {
            unreachable!()
        }
        fn wait(&self, _: String) -> Reply<'_> {
            unreachable!()
        }
        fn propose_agent(&self, proposal: Proposal) -> Reply<'_> {
            Box::pin(async move { Ok(serde_json::to_string(&proposal).unwrap()) })
        }
    }

    #[tokio::test]
    async fn fills_in_the_callers_provider_and_a_limit() {
        let input = r#"{"name":"news","system_prompt":"Sum up the news."}"#;
        let proposal = call(Some(&Fake), "main", input).await.unwrap();
        let proposal: Proposal = serde_json::from_str(&proposal).unwrap();
        assert_eq!(proposal.provider.as_deref(), Some("main"));
        assert_eq!(proposal.max_model_calls, Some(MAX_MODEL_CALLS));
        assert!(proposal.tools.is_empty() && proposal.schedule.is_none());

        let error = call(None, "main", input).await.unwrap_err();
        assert!(error.contains("service"), "{error}");
    }

    #[tokio::test]
    async fn refuses_grants_a_proposal_cannot_ask_for() {
        for extra in [
            r#""delegates":["default"]"#,
            r#""inspect_components":true"#,
            r#""read_audit_trails":true"#,
            r#""search_tools":true"#,
            r#""propose_agents":true"#,
            r#""config":"/etc/passwd""#,
        ] {
            let input = format!(r#"{{"name":"a","system_prompt":"b",{extra}}}"#);
            let error = call(Some(&Fake), "main", &input).await.unwrap_err();
            assert!(error.contains("unknown field"), "{extra}: {error}");
        }
        let long = "a".repeat(MAX_SYSTEM_PROMPT + 1);
        for prompt in [" ", long.as_str()] {
            let input = serde_json::json!({"name":"a","system_prompt":prompt}).to_string();
            assert!(call(Some(&Fake), "main", &input).await.is_err());
        }
    }
}
