//! Agents the default agent proposed with `propose_agent`, for the user to
//! approve. What's shown is worked out from the config with the agent in it,
//! as `runner agents add` does, each time it's asked for. Approving names the
//! exact text that was shown, so nothing else can be approved by mistake: if
//! the config has changed what it says since, it has to be read again.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use host::install::printable;
use host::propose::{Proposal, ProposedSchedule};
use serde::{Deserialize, Serialize};

use crate::agents;
use crate::db::AgentProposal;
use crate::service::ConfigReload;

/// A proposal as a client shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Detail {
    pub proposal: AgentProposal,
    /// What it would add and could reach, safe to print; `None` once it's
    /// decided, or if it can't be added.
    pub review: Option<Review>,
    /// Why a pending proposal can't be added as the config is now.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Review {
    pub text: String,
    /// `text`'s SHA-256, which approving it takes.
    pub digest: String,
}

/// What approving a proposal did.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approved {
    pub proposal: AgentProposal,
    pub reload: ConfigReload,
    pub schedule: Option<crate::db::Schedule>,
    /// The agent was added, but its schedule couldn't be.
    pub schedule_error: Option<String>,
}

pub(crate) struct Prepared {
    pub review: Review,
    /// The config as it was read, and with the agent added.
    pub before: String,
    pub after: String,
}

/// Checks `proposal` against the config file as it is now, and says what
/// approving it would do.
pub(crate) async fn prepare(config: &Path, proposal: &Proposal) -> Result<Prepared> {
    let name = &proposal.name;
    let provider = proposal
        .provider
        .clone()
        .context("the proposal names no provider")?;
    let before = tokio::fs::read_to_string(config)
        .await
        .with_context(|| format!("reading config {}", config.display()))?;
    let table = agents::agent_table(&agents::Add {
        name: name.clone(),
        provider,
        model: proposal.model.clone(),
        tools: proposal.tools.clone(),
        delegates: vec![],
        system_prompt: Some(proposal.system_prompt.clone()),
        include_date: proposal.include_date,
        max_tokens: None,
        max_model_calls: proposal.max_model_calls,
        inspect_components: false,
        read_audit_trails: false,
        config: PathBuf::new(),
        yes: false,
    })?;
    let after = agents::insert(&before, name, table.clone())?;
    let mut text = host::review::agent(&after, name)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(schedule) = &proposal.schedule {
        text += &describe(schedule)?;
    }
    if let Some(prompt) = &proposal.test_prompt {
        // Quoted, on one line, so it can't pass for the lines around it.
        text += &format!("\nTo try it, the proposal suggests: {prompt:?}\n");
    }
    text += &format!(
        "\nTo be added to {}:\n\n{}",
        config.display(),
        agents::insert("", name, table)?
    );
    let text = printable(&text);
    let digest = host::install::digest(text.as_bytes());
    Ok(Prepared {
        review: Review { text, digest },
        before,
        after,
    })
}

/// Checks a proposed schedule could be created now, and says what it'd do.
/// Not when it next fires, as that would change the text as time passes.
fn describe(schedule: &ProposedSchedule) -> Result<String> {
    let tz = schedule
        .tz
        .as_deref()
        .context("the schedule has no time zone")?;
    let when = match (&schedule.cron, &schedule.at) {
        (Some(cron), None) => {
            crate::schedule::next_occurrence(cron, tz, crate::db::now())?
                .with_context(|| format!("cron expression '{cron}' never fires"))?;
            format!("on cron {cron:?}")
        }
        (None, Some(at)) => {
            let (at, fires) = crate::schedule::fire_time(at, tz)?;
            if fires < crate::db::now() {
                bail!("its schedule's time, {at} in {tz}, has already passed");
            }
            format!("once, at {at}")
        }
        _ => bail!("give the schedule one of `cron` and `at`"),
    };
    let notify = notify(schedule);
    crate::notify::check_level(&notify)?;
    Ok(format!(
        "\nIt would also run by itself, with nobody watching:\n  When:       {when} in {tz}\n  \
         Prompt:     {:?}\n  Notifies:   {notify}\n",
        schedule.prompt
    ))
}

pub(crate) fn notify(schedule: &ProposedSchedule) -> String {
    schedule
        .notify
        .clone()
        .unwrap_or_else(crate::notify::default_level)
}

/// `runner proposals list`: a line each.
pub fn render(proposals: &[AgentProposal]) -> String {
    let mut out = String::new();
    for p in proposals {
        out += &format!(
            "{}  {:<10}  {}  (run {})\n",
            p.id,
            p.status,
            printable(&p.proposal.name),
            p.run_id
        );
    }
    out
}

/// What approving did, for the CLI and `chat`; `reload` is its rendering.
pub fn render_approved(approved: &Approved, reload: &str) -> String {
    let name = &approved.proposal.proposal.name;
    let mut out = format!("Added agent '{name}'.\n{reload}");
    if let Some(schedule) = &approved.schedule {
        out += &format!(
            "Scheduled as {}, next at {} in {}.\n",
            schedule.id, schedule.at, schedule.tz
        );
    }
    if let Some(error) = &approved.schedule_error {
        out += &format!("It isn't scheduled: {}\n", printable(error));
    }
    out + &format!("Try it: runner chat --agent {name}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(cron: Option<&str>, at: Option<&str>) -> ProposedSchedule {
        ProposedSchedule {
            prompt: "go\nNotifies: never".into(),
            cron: cron.map(Into::into),
            at: at.map(Into::into),
            tz: Some("UTC".into()),
            notify: None,
        }
    }

    #[test]
    fn a_schedule_is_checked_and_its_prompt_kept_on_one_line() {
        let text = describe(&schedule(Some("0 7 * * *"), None)).unwrap();
        assert!(text.contains(r#"on cron "0 7 * * *" in UTC"#), "{text}");
        assert!(text.contains(r#""go\nNotifies: never""#), "{text}");
        assert!(text.ends_with("Notifies:   problems\n"), "{text}");
        for (cron, at) in [
            (None, None),
            (Some("0 7 * * *"), Some("2999-01-01T07:00")),
            (Some("nope"), None),
            (None, Some("2020-01-01T07:00")),
        ] {
            assert!(describe(&schedule(cron, at)).is_err(), "{cron:?} {at:?}");
        }
    }
}
