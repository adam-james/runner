use std::{collections::HashSet, future::Future, path::PathBuf, pin::Pin};

type Interrupt = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;
use zaun::{
    client::{Client, RunFailed},
    service,
    ui::{self, Ui},
};

#[derive(Parser)]
#[command(about = "Run sandboxed agents through a local service")]
struct Args {
    #[arg(long, global = true, default_value_os_t = default_data_dir())]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

fn default_data_dir() -> PathBuf {
    std::env::var_os("ZAUN_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into()))
                .join(".zaun/service")
        })
}

#[derive(Subcommand)]
enum Command {
    /// Set up a model provider: save it to the config, with a default agent
    /// if there's none. Asks before saving, and never for an API key: it names
    /// the variable to set. No daemon needed.
    Init {
        #[arg(long, default_value = "zaun.toml")]
        config: PathBuf,
    },
    /// Start the daemon in the foreground. Keep it running for detached jobs.
    Serve {
        #[arg(long, default_value = "zaun.toml")]
        config: String,
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
    },
    /// Submit one turn, optionally leaving it running without an attached client.
    Run {
        prompt: String,
        #[arg(long)]
        session: Option<String>,
        /// The agent to run; resumes the session agent, or `default` for a new session.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        detach: bool,
        #[arg(long, default_value_t = service::default_deadline())]
        deadline_secs: u64,
        /// When it notifies once it ends: all, problems (the default:
        /// failed, interrupted or cancelled, or with alerts) or never.
        #[arg(long, value_parser = zaun::notify::LEVELS.to_vec())]
        notify: Option<String>,
    },
    /// Start or continue an interactive conversation.
    Chat {
        #[arg(long)]
        session: Option<String>,
        /// The session agent; uses the saved agent, or `default` for a new session.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value_t = service::default_deadline())]
        deadline_secs: u64,
    },
    /// Full-screen client: sessions, their runs, and a conversation to chat in.
    Tui {
        #[arg(long)]
        session: Option<String>,
        /// The session agent; uses the saved agent, or `default` for a new session. Can be
        /// changed from inside.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value_t = service::default_deadline())]
        deadline_secs: u64,
    },
    Runs {
        #[command(subcommand)]
        command: Runs,
    },
    Sessions {
        #[command(subcommand)]
        command: Sessions,
    },
    Agents {
        #[command(subcommand)]
        command: Agents,
    },
    /// The daemon's config: load it again without a restart.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Prompts that run later, each pinned to the agent versions it was
    /// approved for. A schedule whose agent changes pauses until approved.
    Schedules {
        #[command(subcommand)]
        command: Schedules,
    },
    /// Host-written notifications for ended runs, kept by the daemon until read.
    Notifications {
        #[command(subcommand)]
        command: Notifications,
    },
    /// What configured tools can reach: network hosts, injected headers
    /// (names only), files and limits.
    Tools {
        #[command(subcommand)]
        command: Tools,
    },
    /// What configured model providers can reach, like `tools`.
    Providers {
        #[command(subcommand)]
        command: Components,
    },
}

#[derive(Subcommand)]
enum Components {
    /// Each one's name and a one-line summary of its access.
    List,
    /// One in full: hosts, headers, files, limits and its component's imports.
    Inspect {
        name: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Tools {
    #[command(flatten)]
    Components(Components),
    /// Download a tool component, show what the manifest inside it asks to
    /// be allowed, and add it to the config as `[tools.NAME]` with what you
    /// approve, pinned by its SHA-256. No daemon needed; add it to an agent's
    /// `tools` to use it, and `config reload` loads it.
    Add {
        /// The tool's name in the config, and what the model calls it.
        name: String,
        /// Where the component is: an OCI reference, like
        /// ghcr.io/owner/weather:0.1.0. Over HTTPS, or plain HTTP to
        /// localhost.
        from: String,
        /// The SHA-256 the component must have, as hex or `sha256:<hex>`.
        /// Without it, the file you approve is the one that's pinned.
        #[arg(long)]
        sha256: Option<String>,
        /// The GitHub Actions workflow that must have built it, like
        /// github.com/owner/repo/.github/workflows/release.yml. Without it,
        /// the one that did is shown.
        #[arg(long, value_name = "WORKFLOW")]
        signer: Option<String>,
        #[arg(long, default_value = "zaun.toml")]
        config: PathBuf,
        /// Where installed components are kept, named by digest.
        #[arg(long, default_value_os_t = zaun::install::default_store())]
        store: PathBuf,
        /// Add it without asking. Headers and directories are left out
        /// unless --allow-env and --allow-dir name them. Needs --sha256, or a
        /// reference with a digest (NAME@sha256:<hex>).
        #[arg(long)]
        yes: bool,
        /// Allow headers that send this env var. Repeatable.
        #[arg(long, value_name = "NAME")]
        allow_env: Vec<String>,
        /// Allow this directory, written as in the manifest.
        #[arg(long, value_name = "DIR")]
        allow_dir: Vec<String>,
    },
    /// Update tools added from a registry to their newest version, keeping
    /// what you've allowed and turned down. Asks about anything new a version
    /// wants. No daemon needed; `config reload` loads them.
    Update {
        /// Tools by their names in the config; without any, every one that
        /// came from a registry.
        names: Vec<String>,
        /// Only say which have newer versions.
        #[arg(long, conflicts_with_all = ["yes", "signer", "unsigned"])]
        check: bool,
        /// Update without asking, but only tools that want no more access
        /// and were built by the same workflow as before.
        #[arg(long)]
        yes: bool,
        /// Accept this workflow as the one that builds it from now on. Needs
        /// one NAME.
        #[arg(long, value_name = "WORKFLOW")]
        signer: Option<String>,
        /// Accept a version with nothing to say who built it, even if
        /// earlier ones had. Needs one NAME, and asks.
        #[arg(long, conflicts_with_all = ["signer", "yes"])]
        unsigned: bool,
        #[arg(long, default_value = "zaun.toml")]
        config: PathBuf,
        /// Where installed components are kept, named by digest.
        #[arg(long, default_value_os_t = zaun::install::default_store())]
        store: PathBuf,
    },
    /// Find a tool: the config's own first, then ones in a catalog that
    /// `tools add` can install, with what each may do. No daemon or network
    /// needed.
    Search {
        /// Words that must all be in a tool's name, description or hosts;
        /// without any, every tool.
        query: Vec<String>,
        #[arg(long, default_value = "zaun.toml")]
        config: PathBuf,
        /// Search this catalog file instead of the built-in one.
        #[arg(long, value_name = "PATH")]
        catalog: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Add a published tool to a catalog file, or update its entry, from
    /// the component itself: its description, manifest and SHA-256.
    Catalog {
        /// The tool's name in the catalog.
        name: String,
        /// Where the component is published: an OCI reference.
        from: String,
        /// The catalog file; created if missing.
        #[arg(long, value_name = "PATH")]
        catalog: PathBuf,
    },
    /// Put a manifest inside a tool component, so one SHA-256 covers both,
    /// and print it. For publishing a tool others can `tools add`.
    Pack {
        component: PathBuf,
        manifest: PathBuf,
        /// Where to write the component to publish.
        #[arg(long, short)]
        out: PathBuf,
    },
}

// Parsed once, so its size doesn't matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Agents {
    /// The agent definitions the daemon's config declares, with each one's
    /// current version.
    List,
    /// What runs of an agent version were allowed: the definition it
    /// snapshots, as JSON. Runs' audit trails name their version.
    Version { id: String },
    /// Add the builder, an agent that helps you set up others. It reads what
    /// your setup has and proposes agents, which `zaun chat` shows you and
    /// asks about. Shows what it could reach and asks first. No daemon needed.
    AddBuilder {
        #[arg(long, default_value = "builder")]
        name: String,
        /// A `[providers.NAME]` key; the default agent's if not given.
        #[arg(long)]
        provider: Option<String>,
        /// Overrides the provider's model.
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "zaun.toml")]
        config: PathBuf,
        /// Where installed components are kept.
        #[arg(long, value_name = "DIR", default_value_os_t = zaun::install::default_store())]
        store: PathBuf,
        /// Add it without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Add an agent definition to the config as `[agents.NAME]`, after
    /// showing everything it could reach, from the config and the
    /// components it names, and asking. No daemon needed; `config reload`
    /// loads the agent.
    Add {
        name: String,
        /// A `[providers.NAME]` key.
        #[arg(long)]
        provider: String,
        /// Overrides the provider's model.
        #[arg(long)]
        model: Option<String>,
        /// A `[tools.NAME]` key. Repeatable, or comma-separated.
        #[arg(long = "tool", value_name = "TOOL", value_delimiter = ',')]
        tools: Vec<String>,
        /// A tool to install from the catalog and give it, saved together
        /// with the agent. Repeatable, or comma-separated. See `tools search`.
        #[arg(long, value_name = "NAME", value_delimiter = ',')]
        install: Vec<String>,
        /// Install from this catalog file instead of the built-in one.
        #[arg(long, value_name = "PATH")]
        catalog: Option<PathBuf>,
        /// Where installed components are kept.
        #[arg(long, value_name = "DIR", default_value_os_t = zaun::install::default_store())]
        store: PathBuf,
        /// Let the tools being installed send this env var where they ask to,
        /// without asking. Repeatable.
        #[arg(long, value_name = "VAR")]
        allow_env: Vec<String>,
        /// Give the tools being installed this directory, as their manifests
        /// write it, without asking. Repeatable.
        #[arg(long, value_name = "DIR")]
        allow_dir: Vec<String>,
        /// Without one (or --system-prompt-file), the default prompt.
        #[arg(long, conflicts_with = "system_prompt_file")]
        system_prompt: Option<String>,
        #[arg(long, value_name = "PATH")]
        system_prompt_file: Option<PathBuf>,
        /// Start each prompt with the date.
        #[arg(long)]
        include_date: bool,
        #[arg(long)]
        max_tokens: Option<u32>,
        #[arg(long)]
        max_model_calls: Option<u32>,
        #[arg(long, default_value = "zaun.toml")]
        config: PathBuf,
        /// Add it without asking.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Load the config the daemon started with again, checked as at
    /// startup. If it loads, new runs use it; runs already going
    /// finish on the one they started with. If it doesn't, nothing changes.
    Reload {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Schedules {
    /// Run a prompt once, at a local time or after a delay, or on a cron
    /// schedule, each time in a fresh session.
    #[command(group(clap::ArgGroup::new("when").required(true).args(["at", "delay", "cron"])))]
    Add {
        prompt: String,
        /// When, e.g. 2026-10-29T07:00.
        #[arg(long)]
        at: Option<String>,
        /// How long from now instead, e.g. 2s, 5m or 1h30m.
        #[arg(long = "in", value_name = "DELAY", value_parser = zaun::schedule::parse_delay)]
        delay: Option<u64>,
        /// Recur on a cron expression instead, e.g. "0 7 * * MON-FRI":
        /// minute, hour, day of month, month, day of week, in --tz.
        #[arg(long)]
        cron: Option<String>,
        /// An IANA time zone, e.g. Europe/Warsaw; this system's if omitted.
        #[arg(long)]
        tz: Option<String>,
        #[arg(long, default_value = host::DEFAULT_AGENT)]
        agent: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long, default_value_t = service::default_deadline())]
        deadline_secs: u64,
        /// When its runs notify: all of them, only problems (failed,
        /// interrupted or cancelled, or with alerts), or never.
        #[arg(long, default_value = "problems", value_parser = zaun::notify::LEVELS.to_vec())]
        notify: String,
    },
    List,
    /// A schedule and its history: what was done to it and what it ran.
    Show {
        id: String,
    },
    Pause {
        id: String,
    },
    /// Resume a paused schedule whose agents haven't changed.
    Resume {
        id: String,
    },
    /// Pin a schedule to its agents' current versions and make it active,
    /// e.g. after a config change paused it. Shows what changed since it was
    /// last approved, and asks.
    Approve {
        id: String,
        /// Approve without asking.
        #[arg(long)]
        yes: bool,
    },
    /// What changed in a schedule's agents since it was approved, changing
    /// nothing.
    Changes {
        id: String,
    },
    Rm {
        id: String,
    },
    /// Change when a schedule's runs notify: all, problems or never.
    Notify {
        id: String,
        #[arg(value_parser = zaun::notify::LEVELS.to_vec())]
        level: String,
    },
}

#[derive(Subcommand)]
enum Notifications {
    /// Newest first: unread ones, or every one with --all.
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Mark a notification read, or every unread one with --all.
    #[command(group(clap::ArgGroup::new("which").required(true).args(["id", "all"])))]
    Read {
        id: Option<i64>,
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum Runs {
    List,
    Inspect {
        id: String,
    },
    Watch {
        id: String,
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long)]
        json: bool,
    },
    Cancel {
        id: String,
    },
    /// What the run's components did, and what the host allowed or denied.
    Audit {
        id: String,
        /// One JSON record per line, instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// What the run did, from its audit records: hosts reached, denials, errors and trail problems.
    Summary {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Sessions {
    List,
    Create {
        id: Option<String>,
        /// Agent this session will use for its lifetime.
        #[arg(long, default_value = host::DEFAULT_AGENT)]
        agent: String,
    },
    /// The audit records of every run in the session, a run at a time.
    Audit {
        id: String,
        /// One JSON record per line, instead of a table.
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if let Command::Serve {
        config,
        concurrency,
    } = args.command
    {
        use std::io::IsTerminal;
        use tracing_subscriber::EnvFilter;
        let (writer, _guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
            .buffered_lines_limit(4096)
            .lossy(true)
            .finish(std::io::stderr());
        tracing_subscriber::fmt()
            .with_env_filter(
                EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| EnvFilter::new("warn,host=info,zaun=info")),
            )
            .with_ansi(std::io::stderr().is_terminal())
            .with_writer(writer)
            .init();
        return service::serve(&config, &args.data_dir, concurrency).await;
    }
    if let Command::Init { config } = args.command {
        return zaun::init::init(zaun::init::Init {
            config,
            target: zaun::init::default_target(),
        })
        .await;
    }
    if let Command::Tools {
        command:
            Tools::Add {
                name,
                from,
                sha256,
                signer,
                config,
                store,
                yes,
                allow_env,
                allow_dir,
            },
    } = args.command
    {
        return zaun::install::add(zaun::install::Add {
            name,
            from,
            sha256,
            signer,
            config,
            store,
            data_dir: args.data_dir,
            allow: zaun::install::Allow {
                yes,
                env: allow_env,
                dir: allow_dir,
            },
        })
        .await;
    }
    if let Command::Tools {
        command:
            Tools::Update {
                names,
                check,
                yes,
                signer,
                unsigned,
                config,
                store,
            },
    } = args.command
    {
        return zaun::update::update(zaun::update::Update {
            names,
            check,
            yes,
            signer,
            unsigned,
            config,
            store,
            data_dir: args.data_dir,
        })
        .await;
    }
    if let Command::Tools {
        command:
            Tools::Pack {
                component,
                manifest,
                out,
            },
    } = &args.command
    {
        return zaun::install::pack(component, manifest, out);
    }
    if let Command::Tools {
        command:
            Tools::Search {
                query,
                config,
                catalog,
                json,
            },
    } = &args.command
    {
        return zaun::catalog::search(&query.join(" "), config, catalog.as_deref(), *json).await;
    }
    if let Command::Tools {
        command: Tools::Catalog {
            name,
            from,
            catalog,
        },
    } = &args.command
    {
        return zaun::catalog::update(name, from, catalog, &args.data_dir).await;
    }
    if let Command::Agents {
        command:
            Agents::AddBuilder {
                name,
                provider,
                model,
                config,
                store,
                yes,
            },
    } = args.command
    {
        return zaun::builder::add(zaun::builder::Add {
            name,
            provider,
            model,
            config,
            store,
            data_dir: args.data_dir,
            yes,
        })
        .await;
    }
    if let Command::Agents {
        command:
            Agents::Add {
                name,
                provider,
                model,
                tools,
                install,
                catalog,
                store,
                allow_env,
                allow_dir,
                system_prompt,
                system_prompt_file,
                include_date,
                max_tokens,
                max_model_calls,
                config,
                yes,
            },
    } = args.command
    {
        let system_prompt = match system_prompt_file {
            Some(path) => Some(
                std::fs::read_to_string(&path)
                    .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?,
            ),
            None => system_prompt,
        };
        return zaun::agents::add(zaun::agents::Add {
            name,
            provider,
            model,
            tools,
            install: install.into_iter().map(Into::into).collect(),
            catalog,
            store,
            data_dir: args.data_dir,
            allow: zaun::install::Allow {
                yes,
                env: allow_env,
                dir: allow_dir,
            },
            system_prompt,
            include_date,
            max_tokens,
            max_model_calls,
            config,
        })
        .await;
    }
    let client = Client::connect(&args.data_dir)?;
    // Register before printing headers. Retain this future so a signal arriving
    // during API requests or replay stays pending until the next exit point.
    let mut interrupt: Interrupt = Box::pin(tokio::signal::ctrl_c());
    tokio::select! {
        biased;
        result = &mut interrupt => { result?; return Ok(()); },
        _ = std::future::ready(()) => {},
    }
    match args.command {
        Command::Serve { .. }
        | Command::Tools {
            command:
                Tools::Add { .. }
                | Tools::Update { .. }
                | Tools::Search { .. }
                | Tools::Catalog { .. }
                | Tools::Pack { .. },
        }
        | Command::Agents {
            command: Agents::Add { .. } | Agents::AddBuilder { .. },
        }
        | Command::Init { .. } => unreachable!(),
        Command::Run {
            prompt,
            session,
            agent,
            detach,
            deadline_secs,
            notify,
        } => {
            let speaker = session_agent(&client, session.as_deref(), agent.clone()).await?;
            zaun::builder::refresh(&client, &speaker, false).await?;
            let run = client
                .submit_notifying(session, agent, prompt, deadline_secs, notify)
                .await?;
            header(&client, &run).await?;
            if detach {
                println!("{}", run.id);
            } else {
                let _ = attach(&client, &run.id, 0, false, &mut interrupt).await?;
            }
        }
        Command::Chat {
            session,
            agent,
            deadline_secs,
        } => {
            let agent = session_agent(&client, session.as_deref(), agent).await?;
            let agents = client.agents().await?;
            let details = known_agent(&agents, &agent)?;
            let (session, existing) = open_session(&client, session, &agent).await?;
            ui::banner(details, &session);
            let result = chat(
                &client,
                &session,
                agent,
                deadline_secs,
                existing,
                &mut interrupt,
            )
            .await;
            // However chat ends, even on an error, say how to come back to it.
            ui::goodbye(&session);
            result?;
        }
        Command::Tui {
            session,
            agent,
            deadline_secs,
        } => {
            let agent = session_agent(&client, session.as_deref(), agent).await?;
            let agents = client.agents().await?;
            known_agent(&agents, &agent)?;
            // Without --session it starts on a new session, which its first
            // prompt creates, so just looking leaves no empty sessions behind.
            let session = match session {
                Some(id) => Some(open_session(&client, Some(id), &agent).await?.0),
                None => None,
            };
            let session = zaun::tui::run(client, agents, agent, session, deadline_secs).await?;
            ui::goodbye_tui(session.as_deref());
        }
        Command::Runs { command } => match command {
            Runs::List => println!(
                "{}",
                serde_json::to_string_pretty(&client.runs(None).await?)?
            ),
            Runs::Inspect { id } => {
                println!("{}", serde_json::to_string_pretty(&client.run(&id).await?)?)
            }
            Runs::Cancel { id } => println!(
                "{}",
                serde_json::to_string_pretty(&client.cancel(&id).await?)?
            ),
            Runs::Audit { id, json } => print_audit(&client.audit(&id).await?, json)?,
            Runs::Summary { id, json } => {
                let summary = client.summary(&id).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&summary)?);
                } else {
                    print!("{}", zaun::summary::render(&summary));
                }
            }
            Runs::Watch { id, after, json } => {
                header(&client, &client.run(&id).await?).await?;
                let _ = attach(&client, &id, after, json, &mut interrupt).await?;
            }
        },
        Command::Agents { command } => match command {
            Agents::List => println!("{}", serde_json::to_string_pretty(&client.agents().await?)?),
            Agents::Version { id } => println!(
                "{}",
                serde_json::to_string_pretty(&client.agent_version(&id).await?)?
            ),
            Agents::Add { .. } | Agents::AddBuilder { .. } => unreachable!(),
        },
        Command::Config { command } => match command {
            ConfigCommand::Reload { json } => {
                let reload = client.reload_config().await?;
                if json {
                    print(&reload)?
                } else {
                    print!("{}", render_reload(&reload));
                    if !reload.changes.is_empty() {
                        println!(
                            "New runs use it; runs already going finish on the config they \
                             started with."
                        );
                    }
                }
            }
        },
        Command::Schedules { command } => schedules(&client, command).await?,
        Command::Notifications { command } => match command {
            Notifications::List { all, json } => {
                let notifications = client.notifications(!all).await?;
                if json {
                    print(&notifications)?
                } else if notifications.is_empty() {
                    eprintln!("no {}notifications", if all { "" } else { "unread " });
                } else {
                    print!("{}", zaun::notify::render(&notifications));
                }
            }
            Notifications::Read { id, .. } => {
                let marked = client.read_notifications(id).await?;
                eprintln!("marked {marked} read");
            }
        },
        Command::Tools {
            command: Tools::Components(command),
        } => components(&client, host::inspect::ComponentKind::Tool, command).await?,
        Command::Providers { command } => {
            components(&client, host::inspect::ComponentKind::Provider, command).await?
        }
        Command::Sessions { command } => match command {
            Sessions::List => println!(
                "{}",
                serde_json::to_string_pretty(&client.sessions().await?)?
            ),
            Sessions::Create { id, agent } => println!(
                "{}",
                serde_json::to_string_pretty(&client.create_session(id, agent).await?)?
            ),
            Sessions::Audit { id, json } => print_audit(&client.session_audit(&id).await?, json)?,
        },
    }
    Ok(())
}

async fn schedules(client: &Client, command: Schedules) -> Result<()> {
    match command {
        Schedules::Add {
            prompt,
            at,
            delay,
            cron,
            tz,
            agent,
            id,
            deadline_secs,
            notify,
        } => {
            let tz = match tz {
                Some(tz) => tz,
                None => iana_time_zone::get_timezone().map_err(|_| {
                    anyhow::anyhow!("can't tell this system's time zone; pass --tz")
                })?,
            };
            print(
                &client
                    .create_schedule(
                        id,
                        agent,
                        prompt,
                        at,
                        delay,
                        cron,
                        tz,
                        deadline_secs,
                        notify,
                    )
                    .await?,
            )?
        }
        Schedules::List => print(&client.schedules().await?)?,
        Schedules::Show { id } => print(&serde_json::json!({
            "schedule": client.schedule(&id).await?,
            "history": client.schedule_history(&id).await?,
        }))?,
        Schedules::Pause { id } => print(&client.schedule_action(&id, "pause").await?)?,
        Schedules::Resume { id } => print(&client.schedule_action(&id, "resume").await?)?,
        Schedules::Approve { id, yes } => {
            let review = client.schedule_changes(&id).await?;
            eprint!("{}", zaun::changes::render(&review.changes));
            if !review.changes.is_empty() && !yes {
                if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                    bail!("not a terminal, so nobody to ask; pass --yes to approve it anyway");
                }
                if !zaun::changes::ask("Approve?")? {
                    eprintln!("Not approved.");
                    return Ok(());
                }
            }
            print(&client.approve_schedule(&id, &review.versions).await?)?
        }
        Schedules::Changes { id } => {
            let review = client.schedule_changes(&id).await?;
            if review.changes.is_empty() {
                println!("Nothing has changed since it was approved.");
            }
            print!("{}", zaun::changes::render(&review.changes));
        }
        Schedules::Rm { id } => print(&client.delete_schedule(&id).await?)?,
        Schedules::Notify { id, level } => print(&client.set_schedule_notify(&id, &level).await?)?,
    }
    Ok(())
}

/// A reload and the agents it changed, a line each.
fn render_reload(reload: &zaun::service::ConfigReload) -> String {
    let at = chrono::DateTime::from_timestamp_millis(reload.at)
        .map(|at| {
            at.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default();
    let mut out = format!("Reloaded {} at {at}\n", reload.config);
    if reload.changes.is_empty() {
        out += "  no agent changed\n";
    }
    let short = |id: &str| {
        let hex = id.strip_prefix("sha256:").unwrap_or(id);
        hex[..hex.len().min(12)].to_string()
    };
    for change in &reload.changes {
        out += &match (&change.from, &change.to) {
            (None, Some(to)) => format!("  added    {} ({})\n", change.agent, short(to)),
            (Some(from), None) => format!("  removed  {} ({})\n", change.agent, short(from)),
            (Some(from), Some(to)) => format!(
                "  changed  {}: {} ({} -> {})\n",
                change.agent,
                change
                    .fields
                    .as_ref()
                    .map_or("definition".into(), |f| f.join(", ")),
                short(from),
                short(to),
            ),
            (None, None) => continue,
        };
    }
    if !reload.paused_schedules.is_empty() {
        out += &format!(
            "  paused   schedules {}, until `zaun schedules approve`\n",
            reload.paused_schedules.join(", ")
        );
    }
    for note in &reload.notes {
        out += &format!("  note: {note}\n");
    }
    out
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Resume with the session's owner, rejecting explicit changes before reading history.
async fn session_agent(
    client: &Client,
    session: Option<&str>,
    agent: Option<String>,
) -> Result<String> {
    let owner = client
        .sessions()
        .await?
        .into_iter()
        .find(|s| Some(s.id.as_str()) == session)
        .map(|s| s.agent);
    if let (Some(owner), Some(requested)) = (&owner, &agent)
        && owner != requested
    {
        anyhow::bail!(
            "session is locked to agent '{owner}'; create a new session to use agent '{requested}'"
        );
    }
    Ok(agent
        .or(owner)
        .unwrap_or_else(|| host::DEFAULT_AGENT.to_string()))
}

/// The daemon's definition of `agent`, checked up front so a typo doesn't
/// wait for the first prompt to fail.
/// Audit records as a table, or one JSON record per line, then a warning on
/// stderr for each sign the trail is incomplete.
fn print_audit(records: &[zaun::db::Event], json: bool) -> Result<()> {
    if json {
        for record in records {
            println!("{}", serde_json::to_string(&record.data)?);
        }
    } else {
        print!("{}", zaun::audit::render(records));
    }
    for problem in zaun::audit::check(records) {
        eprintln!("warning: {problem}");
    }
    Ok(())
}

fn known_agent<'a>(agents: &'a [host::AgentInfo], agent: &str) -> Result<&'a host::AgentInfo> {
    match agents.iter().find(|known| known.name == agent) {
        Some(details) => Ok(details),
        None => {
            let names: Vec<_> = agents.iter().map(|known| known.name.as_str()).collect();
            bail!(
                "unknown agent '{agent}'; the daemon has: {}",
                names.join(", ")
            )
        }
    }
}

/// `tools` and `providers`: lists the daemon's components of `kind`, or
/// describes one of them.
async fn components(
    client: &Client,
    kind: host::inspect::ComponentKind,
    command: Components,
) -> Result<()> {
    let mut components = client.components().await?;
    components.retain(|component| component.kind == kind);
    match command {
        Components::List => {
            let width = components.iter().map(|c| c.name.len()).max().unwrap_or(0);
            for component in &components {
                println!("{:<width$}  {}", component.name, component.summary());
            }
        }
        Components::Inspect { name, json } => {
            let Some(component) = components.iter().find(|c| c.name == name) else {
                let names: Vec<_> = components.iter().map(|c| c.name.as_str()).collect();
                bail!(
                    "unknown {kind} '{name}'; the daemon has: {}",
                    if names.is_empty() {
                        "none".to_string()
                    } else {
                        names.join(", ")
                    }
                );
            };
            if json {
                println!("{}", serde_json::to_string_pretty(component)?);
            } else {
                println!("{}", component.describe());
            }
        }
    }
    Ok(())
}

/// The named session, created if it isn't saved yet, or a new one; and
/// whether it already existed.
async fn open_session(
    client: &Client,
    session: Option<String>,
    agent: &str,
) -> Result<(String, bool)> {
    Ok(match session {
        Some(id) => {
            let existing = client
                .sessions()
                .await?
                .iter()
                .any(|session| session.id == id);
            if !existing {
                client
                    .create_session(Some(id.clone()), agent.to_string())
                    .await?;
            }
            (id, existing)
        }
        None => (
            client.create_session(None, agent.to_string()).await?.id,
            false,
        ),
    })
}

/// Prints a run's agent, with the provider, model and tools the daemon has
/// configured for it, and its session.
async fn header(client: &Client, run: &zaun::db::Run) -> Result<()> {
    let agents = client.agents().await?;
    let details = agents.iter().find(|known| known.name == run.agent);
    ui::run_header(&run.agent, details, &run.session_id);
    Ok(())
}

/// Takes prompts until the user leaves, running each as a turn in `session`.
async fn chat(
    client: &Client,
    session: &str,
    agent: String,
    deadline_secs: u64,
    existing: bool,
    interrupt: &mut Interrupt,
) -> Result<()> {
    let mut seen = HashSet::new();
    if existing {
        resumed(client, session, &mut seen).await?;
    }
    let mut lines = Lines::new();
    let can_review = can_review();
    // For the builder, about a proposal that couldn't be used.
    let mut correction: Option<String> = None;
    let mut corrections = 0;
    loop {
        if catch_up(client, session, &mut seen, interrupt, None).await? == Attachment::Detached {
            break;
        }
        let prompt = match correction.take() {
            Some(correction) => {
                ui::past_prompt(&correction);
                corrections += 1;
                correction
            }
            None => {
                corrections = 0;
                ui::prompt();
                let line = tokio::select! { biased; result = &mut *interrupt => { result?; break; }, line = lines.next() => line };
                ui::end_input();
                let Some(line) = line else {
                    break;
                };
                line?.trim().to_string()
            }
        };
        if matches!(prompt.as_str(), "exit" | "quit") {
            break;
        }
        if prompt.is_empty() {
            continue;
        }
        let proposes = match zaun::builder::refresh(client, &agent, can_review).await {
            Ok(proposes) => proposes,
            Err(error) => {
                ui::error(&format!("{error:#}"));
                continue;
            }
        };
        let run = client
            .submit(
                Some(session.to_string()),
                Some(agent.clone()),
                prompt,
                deadline_secs,
            )
            .await?;
        if catch_up(client, session, &mut seen, interrupt, Some(&run.id)).await?
            == Attachment::Detached
        {
            break;
        }
        // Only for the turn that was just asked for here, never a replayed one.
        if proposes && can_review {
            match review_proposals(client, &run.id, &mut lines, interrupt).await? {
                Reviewed::Done => {}
                Reviewed::Unusable(why) if corrections < MAX_CORRECTIONS => correction = Some(why),
                Reviewed::Unusable(why) => ui::error(&why),
                Reviewed::Interrupted => break,
            }
        }
    }
    Ok(())
}

/// How often in a row the builder is told what's wrong with a proposal before
/// it's left to the person.
const MAX_CORRECTIONS: usize = 2;

enum Reviewed {
    Done,
    /// What to tell the builder.
    Unusable(String),
    Interrupted,
}

/// Ctrl-C at a question.
#[derive(Debug)]
struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

/// Has the person review each agent proposed in a run that just ended, and
/// offers to load the ones they add.
async fn review_proposals(
    client: &Client,
    run: &str,
    lines: &mut Lines,
    interrupt: &mut Interrupt,
) -> Result<Reviewed> {
    if client.run(run).await?.status != "completed" {
        return Ok(Reviewed::Done);
    }
    let mut ask = |question: &str| ask_in_chat(question, lines, interrupt);
    let store = zaun::install::default_store();
    let mut unusable = Vec::new();
    let mut added = Vec::new();
    for proposal in zaun::builder::proposals(&client.events(run).await?) {
        let name = proposal.name.clone();
        println!("\nThe builder proposes an agent named {name:?}.\n");
        let review = zaun::builder::review(client, proposal, None, &store, &mut ask);
        // `ask` only notices Ctrl-C while it's asking, not during a download.
        let outcome = tokio::select! {
            outcome = review => outcome,
            result = tokio::signal::ctrl_c() => { result?; Err(Interrupted.into()) },
        };
        match outcome {
            Ok(zaun::builder::Outcome::Added) => added.push(name),
            Ok(zaun::builder::Outcome::TurnedDown) => {}
            Ok(zaun::builder::Outcome::Unusable(why)) => {
                unusable.push(format!("The proposal for {name:?} can't be used: {why}."));
            }
            Err(error) if error.is::<Interrupted>() => {
                println!("\nNot added.");
                return Ok(Reviewed::Interrupted);
            }
            Err(error) => ui::error(&format!("'{name}' wasn't added: {error:#}")),
        }
    }
    if !added.is_empty() {
        println!();
        match ask("Load it now? Any other edits to the config file load too.") {
            Ok(true) => match client.reload_config().await {
                Ok(reload) => {
                    print!("{}", render_reload(&reload));
                    for name in added {
                        println!("To talk to it: zaun chat --agent {name}");
                    }
                }
                Err(error) => ui::error(&format!(
                    "it's saved, but the daemon still uses the config it had: {error:#}"
                )),
            },
            Ok(false) => println!("Not loaded. `zaun config reload` loads it."),
            Err(error) if error.is::<Interrupted>() => return Ok(Reviewed::Interrupted),
            Err(error) => return Err(error),
        }
    }
    Ok(if unusable.is_empty() {
        Reviewed::Done
    } else {
        Reviewed::Unusable(unusable.join(" ") + " Propose it again with that fixed.")
    })
}

/// Whether someone here can review what the builder proposes: they'd see the
/// review, and what they typed before it can be told from their answer.
fn can_review() -> bool {
    use std::io::IsTerminal;
    cfg!(unix) && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Throws away what's been typed and not read yet, even part of a line.
fn discard_typed() -> Result<()> {
    #[cfg(unix)]
    rustix::termios::tcflush(std::io::stdin(), rustix::termios::QueueSelector::IFlush)?;
    Ok(())
}

/// Asks a yes or no question, no unless it's answered, between chat's prompts.
fn ask_in_chat(question: &str, lines: &mut Lines, interrupt: &mut Interrupt) -> Result<bool> {
    use std::io::Write;
    print!("{question}");
    std::io::stdout().flush()?;
    // `lines` has read nothing since chat's last prompt, so what was typed
    // before the question was there to answer is all still in the terminal.
    discard_typed()?;
    // Only now, so nothing typed once this shows is lost.
    print!(" [y/N] ");
    std::io::stdout().flush()?;
    let line = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            tokio::select! {
                biased;
                result = &mut *interrupt => { result?; Err(Interrupted.into()) },
                line = lines.next() => anyhow::Ok(line.transpose()?),
            }
        })
    })?;
    let answer = line.unwrap_or_default().trim().to_ascii_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes"))
}

/// Stdin's lines, read on a thread of their own. Tokio's stdin reads on its
/// blocking pool, which the runtime waits for on exit, so leaving with Ctrl-C
/// while a read was pending hung until the user pressed Enter. A plain thread
/// doesn't hold up the process's exit.
///
/// It reads only once a line is wanted. What's typed until then stays in the
/// terminal, where `discard_typed` can reach it.
struct Lines {
    want: std::sync::mpsc::Sender<()>,
    lines: mpsc::UnboundedReceiver<std::io::Result<String>>,
}

impl Lines {
    fn new() -> Self {
        let (want, wanted) = std::sync::mpsc::channel();
        let (send, lines) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lines();
            while wanted.recv().is_ok() {
                // Dropping `send` is the end of the input.
                let Some(line) = stdin.next() else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self { want, lines }
    }

    /// The next line, or none at the end. If this is dropped while it waits,
    /// the line it asked for goes to the next call, so chat only does that to
    /// leave.
    async fn next(&mut self) -> Option<std::io::Result<String>> {
        // Fails once the input has ended, which `recv` then says.
        let _ = self.want.send(());
        self.lines.recv().await
    }
}

/// Replays a picked-up session's conversation: each completed turn's prompt
/// and output. Other turns weren't saved, so the model doesn't remember them.
async fn resumed(client: &Client, session: &str, seen: &mut HashSet<String>) -> Result<()> {
    let runs = client.runs(Some(session)).await?;
    // Failed history was not saved. Mark all initial terminal turns as seen,
    // but leave pending turns to catch_up even if they finish before it lists.
    seen.extend(
        runs.iter()
            .filter(|run| run.terminal())
            .map(|run| run.id.clone()),
    );
    let turns: Vec<_> = runs
        .into_iter()
        .filter(|run| run.status == "completed")
        .collect();
    if turns.is_empty() {
        return Ok(());
    }
    ui::resumed(turns.len());
    for turn in turns {
        ui::past_prompt(&turn.prompt);
        let mut ui = Ui::replay();
        for event in client.events(&turn.id).await? {
            ui.event(&event.data);
        }
        ui.finish();
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Attachment {
    Finished,
    Detached,
}

/// Follow terminal failures visibly, while connection failures abort catch-up.
async fn follow(client: &Client, id: &str, interrupt: &mut Interrupt) -> Result<Attachment> {
    match attach(client, id, 0, false, interrupt).await {
        Err(error) if error.is::<RunFailed>() => {
            ui::error(&error.to_string());
            Ok(Attachment::Finished)
        }
        result => result,
    }
}

async fn catch_up(
    client: &Client,
    session: &str,
    seen: &mut HashSet<String>,
    interrupt: &mut Interrupt,
    submitted: Option<&str>,
) -> Result<Attachment> {
    loop {
        let pending: Vec<_> = client
            .runs(Some(session))
            .await?
            .into_iter()
            .filter(|run| !seen.contains(&run.id))
            .collect();
        if pending.is_empty() {
            return Ok(Attachment::Finished);
        }
        for run in pending {
            if submitted != Some(run.id.as_str()) {
                ui::past_prompt(&run.prompt);
                ui::pending(&run);
            }
            if follow(client, &run.id, interrupt).await? == Attachment::Detached {
                return Ok(Attachment::Detached);
            }
            seen.insert(run.id);
        }
    }
}

async fn attach(
    client: &Client,
    id: &str,
    after: i64,
    json: bool,
    interrupt: &mut Interrupt,
) -> Result<Attachment> {
    let run = client.run(id).await?;
    let outcome = tokio::select! {
        biased;
        result = &mut *interrupt => { result?; Attachment::Detached },
        result = client.watch(id, after, json) => { result?; Attachment::Finished },
    };
    if outcome == Attachment::Detached {
        ui::detached(&run);
    }
    Ok(outcome)
}
