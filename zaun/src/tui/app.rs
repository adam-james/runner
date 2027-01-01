//! The TUI's state, and how keys and daemon messages change it. Nothing here
//! talks to the daemon: whatever needs it comes back from `update` as an
//! `Action` for the event loop to carry out.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::Value;

use crate::db::{Event, Notification, Run, Session};
use crate::notify;
use crate::ui::{ARGS_LIMIT, denials_line, name, token_usage_line, tool_call, truncate};

/// How far PgUp/PgDn scroll the conversation.
const PAGE: u16 = 10;
/// How long a review's question has to be on screen, with nothing typed, for
/// a key to answer it. Longer than a held key takes to repeat.
const SETTLE: Duration = Duration::from_millis(600);

pub enum Msg {
    Key(KeyEvent),
    Paste(String),
    /// Redraws the elapsed-time indicators.
    Tick,
    Sessions(Vec<Session>),
    /// A session's runs, in submission order.
    Runs(String, Vec<Run>),
    /// Every event of a run that had already finished when it was listed.
    History {
        generation: u64,
        run_id: String,
        events: Vec<Event>,
    },
    /// One event of a run being followed live.
    RunEvent {
        generation: u64,
        run_id: String,
        data: Value,
    },
    /// A followed run's final state, once its events are all in.
    RunEnded {
        generation: u64,
        run: Run,
    },
    /// The session a prompt typed into a new session was submitted to.
    Created {
        generation: u64,
        session: Session,
    },
    Submitted(Run),
    /// Submitting failed; the prompt is handed back to the input.
    SubmitFailed {
        prompt: String,
        error: String,
        /// The session, if it was a correction and not something typed.
        correcting: Option<String>,
    },
    /// The newest notifications, read or not.
    Notifications(Vec<Notification>),
    /// The agent definitions the daemon has now, which a config reload
    /// changes.
    Agents(Vec<host::AgentInfo>),
    /// The run an opened notification is about.
    Opened(Run),
    /// Something the builder proposed in `session` is ready to review: what led
    /// up to the question, and the question.
    Question {
        session: String,
        text: String,
        question: String,
    },
    /// The review of a run's proposals is over, with anything left to show.
    Reviewed {
        text: String,
        /// Tells the builder about the proposals that couldn't be used.
        correction: Option<Correction>,
    },
    Notice(String),
    Error(String),
}

pub struct Correction {
    pub run: Run,
    pub prompt: String,
    /// How many in a row this is.
    pub number: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Submit a turn, to a new session if `session` is `None`.
    Submit {
        session: Option<String>,
        agent: String,
        prompt: String,
        generation: u64,
        /// How many corrections in a row it is, if it's one.
        corrections: usize,
    },
    /// Answer the review's question.
    Answer(bool),
    Cancel(String),
    /// Mark the notification read if it isn't, and look up its run.
    OpenNotification {
        id: i64,
        run_id: String,
        unread: bool,
    },
    /// Mark notification `id`, or every unread one, read.
    ReadNotifications(Option<i64>),
    /// Post these (title, body) pairs through the terminal.
    Post(Vec<(String, String)>),
    /// Stop following the old session's runs and poll this one's, if any.
    SelectSession {
        session: Option<String>,
        generation: u64,
    },
    /// Follow a run's events as they happen.
    Watch {
        run_id: String,
        generation: u64,
    },
    /// Read a finished run's events.
    LoadHistory {
        run_id: String,
        generation: u64,
    },
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Input,
    Sessions,
    Runs,
    Conversation,
}

const FOCUS_ORDER: [Focus; 4] = [
    Focus::Input,
    Focus::Sessions,
    Focus::Runs,
    Focus::Conversation,
];

#[derive(Debug, PartialEq, Eq)]
pub enum Popup {
    Help,
    /// The agent picker, with the highlighted agent's index.
    Agents(usize),
    ConfirmCancel(String),
    /// The notifications, with the highlighted one's index.
    Notifications(usize),
    /// `App::review`.
    Review,
}

/// What the builder proposed, as far as it's been reviewed.
#[derive(Default)]
pub struct Review {
    /// The session the question came from.
    session: String,
    pub text: String,
    /// `None` while there's something to wait for, or once it's `over`.
    pub question: Option<String>,
    pub over: bool,
    /// Lines scrolled down from the top.
    pub scroll: u16,
    /// The end of `text` has been on screen.
    pub read: bool,
    /// Since when the question has been on screen with nothing typed.
    pub quiet_since: Option<Instant>,
}

impl Review {
    /// Whether `y` would say yes now.
    pub fn can_approve(&self) -> bool {
        self.question.is_some() && self.read
    }

    fn settled(&self) -> bool {
        self.quiet_since.is_some_and(|at| at.elapsed() >= SETTLE)
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Running,
    Ok { secs: f32, bytes: usize },
    Failed(String),
}

#[derive(Debug, PartialEq)]
pub enum Block {
    /// The model's reply text.
    Text(String),
    Tool {
        call: String,
        outcome: Outcome,
    },
    /// What the host denied the tool call above it.
    Warning(String),
    /// Usage notes.
    Dim(String),
}

/// One run of the session, with its events folded into what's shown. A run
/// followed live and one read back after it finished look the same.
pub struct Turn {
    pub run: Run,
    pub blocks: Vec<Block>,
}

impl Turn {
    fn new(run: Run) -> Self {
        Self {
            run,
            blocks: Vec::new(),
        }
    }

    fn apply(&mut self, data: &Value) {
        match data["kind"].as_str() {
            Some("status") => {
                // Events arrive in order, so the latest says where the run is,
                // ahead of the next listing.
                if let Some(status) = data["status"].as_str() {
                    self.run.status = status.to_string();
                }
            }
            Some("text") => {
                let text = data["text"].as_str().unwrap_or_default();
                match self.blocks.last_mut() {
                    Some(Block::Text(reply)) => reply.push_str(text),
                    _ => self.blocks.push(Block::Text(text.to_string())),
                }
            }
            Some("usage") => {
                if let Some(line) = token_usage_line(data) {
                    self.blocks.push(Block::Dim(line));
                }
            }
            Some("tool_started") => self.blocks.push(Block::Tool {
                call: tool_call(name(data), data["input"].as_str().unwrap_or_default()),
                outcome: Outcome::Running,
            }),
            Some("tool_finished") => {
                let finished = if data["ok"] == true {
                    Outcome::Ok {
                        secs: data["elapsed_ms"].as_u64().unwrap_or(0) as f32 / 1000.0,
                        bytes: data["bytes"].as_u64().unwrap_or(0) as usize,
                    }
                } else {
                    Outcome::Failed(truncate(
                        data["error"].as_str().unwrap_or("failed"),
                        ARGS_LIMIT,
                    ))
                };
                match self.blocks.last_mut() {
                    Some(Block::Tool { outcome, .. }) if *outcome == Outcome::Running => {
                        *outcome = finished
                    }
                    // A replay that starts mid-call never saw tool_started.
                    _ => self.blocks.push(Block::Tool {
                        call: tool_call(name(data), ""),
                        outcome: finished,
                    }),
                }
                if let Some(line) = denials_line(data) {
                    self.blocks.push(Block::Warning(line));
                }
            }
            _ => {}
        }
    }
}

pub struct App {
    pub agents: Vec<host::AgentInfo>,
    /// The agent the next submitted turn runs.
    pub agent: String,
    /// The session shown and submitted to; `None` for a new one, created by
    /// its first prompt.
    pub session: Option<String>,
    /// Sessions clients created, most recently active first.
    pub sessions: Vec<Session>,
    /// The highlighted session in the Sessions pane.
    pub session_cursor: Option<String>,
    /// The shown session's runs, in submission order.
    pub turns: Vec<Turn>,
    pub run_cursor: usize,
    pub focus: Focus,
    /// Sessions and Runs are shown; while hidden, they still show when focused.
    pub sidebar: bool,
    pub input: String,
    /// The input cursor, in chars.
    pub cursor: usize,
    /// Conversation lines scrolled up from the bottom; 0 follows new output.
    pub scroll: u16,
    /// The conversation pane's width, height and furthest scroll when last
    /// drawn, so lines that arrive while scrolled up don't move the view.
    pub layout: (u16, u16, u16),
    pub popup: Option<Popup>,
    /// Opened with Ctrl-R, or by itself in the session it came from, unless it
    /// would take keys meant for something else.
    pub review: Option<Review>,
    /// A notice, or an error if `true`, shown in the status bar until the next key.
    pub status: Option<(bool, String)>,
    /// The newest notifications, newest first, as last listed.
    pub notifications: Vec<Notification>,
    /// A run to scroll the conversation to, from an opened notification,
    /// until the user scrolls. It stays set so the view holds it in place
    /// while earlier runs' events load.
    pub reveal: Option<String>,
    /// The newest notification seen, to say when another arrives; `None`
    /// until the first listing, so those already there don't.
    newest_notification: Option<i64>,
    /// A new session's first prompt is being submitted.
    creating: bool,
    /// Bumped on every session switch, so messages for the old session's
    /// runs that are still in flight get dropped.
    generation: u64,
}

impl App {
    pub fn new(agents: Vec<host::AgentInfo>, agent: String, session: Option<String>) -> Self {
        Self {
            agents,
            agent,
            session_cursor: session.clone(),
            session,
            sessions: Vec::new(),
            turns: Vec::new(),
            run_cursor: 0,
            focus: Focus::Input,
            sidebar: true,
            input: String::new(),
            cursor: 0,
            scroll: 0,
            layout: (0, 0, 0),
            popup: None,
            review: None,
            status: None,
            notifications: Vec::new(),
            reveal: None,
            newest_notification: None,
            creating: false,
            generation: 0,
        }
    }

    pub fn update(&mut self, msg: Msg) -> Vec<Action> {
        match msg {
            Msg::Key(key) => return self.key(key),
            Msg::Paste(text) => {
                if self.popup.is_none() {
                    self.focus = Focus::Input;
                    self.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
                }
            }
            Msg::Tick => {}
            Msg::Sessions(sessions) => self.sessions(sessions),
            Msg::Runs(session, runs) => return self.runs(session, runs),
            Msg::History {
                generation,
                run_id,
                events,
            } => {
                if let Some(turn) = self.turn(generation, &run_id) {
                    for event in events {
                        turn.apply(&event.data);
                    }
                }
            }
            Msg::RunEvent {
                generation,
                run_id,
                data,
            } => {
                if let Some(turn) = self.turn(generation, &run_id) {
                    turn.apply(&data);
                }
            }
            Msg::RunEnded { generation, run } => {
                if let Some(turn) = self.turn(generation, &run.id.clone()) {
                    turn.run = run;
                }
            }
            Msg::Created {
                generation,
                session,
            } => {
                self.creating = false;
                let id = session.id.clone();
                if !self.sessions.iter().any(|known| known.id == id) {
                    self.sessions.insert(0, session);
                }
                // Unless the user has moved on, the new session is the one shown.
                if generation == self.generation && self.session.is_none() {
                    self.session = Some(id.clone());
                    self.session_cursor = Some(id.clone());
                    return vec![Action::SelectSession {
                        session: Some(id),
                        generation,
                    }];
                }
            }
            Msg::Submitted(run) => {
                if self.session.as_deref() == Some(run.session_id.as_str())
                    && !self.turns.iter().any(|t| t.run.id == run.id)
                {
                    let action = Action::Watch {
                        run_id: run.id.clone(),
                        generation: self.generation,
                    };
                    self.turns.push(Turn::new(run));
                    return vec![action];
                }
            }
            // Nobody typed it, and another session may be open by now.
            Msg::SubmitFailed {
                error,
                correcting: Some(session),
                ..
            } => {
                let error = format!("couldn't correct the builder in session {session}: {error}");
                self.status = Some((true, error));
            }
            Msg::SubmitFailed { prompt, error, .. } => {
                self.creating = false;
                if self.input.is_empty() {
                    self.input = prompt;
                    self.cursor = self.input.chars().count();
                }
                self.status = Some((true, error));
            }
            Msg::Notifications(notifications) => return self.notifications(notifications),
            Msg::Agents(agents) => self.agents_listed(agents),
            Msg::Opened(run) => return self.open_run(run),
            Msg::Question {
                session,
                text,
                question,
            } => {
                self.question(text, question);
                if let Some(review) = &mut self.review {
                    review.session = session;
                }
                self.offer_review();
            }
            Msg::Reviewed { text, correction } => return self.reviewed(text, correction),
            Msg::Notice(text) => self.status = Some((false, text)),
            Msg::Error(text) => self.status = Some((true, text)),
        }
        Vec::new()
    }

    fn question(&mut self, text: String, question: String) {
        // What an earlier review ended with may not have been seen yet.
        let before = match self.review.take() {
            Some(review) if review.over => review.text,
            _ => String::new(),
        };
        self.review = Some(Review {
            text: before + &text,
            question: Some(question),
            ..Review::default()
        });
    }

    /// Opens a review that's waiting for an answer if its session is the one
    /// shown, and no prompt is being typed or other popup open.
    fn offer_review(&mut self) {
        let here = self.review.as_ref().is_some_and(|review| {
            review.question.is_some() && self.session.as_ref() == Some(&review.session)
        });
        if here && self.popup.is_none() && self.input.is_empty() {
            self.open_review();
        }
    }

    fn reviewed(&mut self, text: String, correction: Option<Correction>) -> Vec<Action> {
        if text.is_empty() {
            // Most of a builder's turns propose nothing.
            if self.review.as_ref().is_some_and(|review| !review.over) {
                self.review = None;
                self.popup.take_if(|popup| *popup == Popup::Review);
            }
        } else {
            self.question(text, String::new());
            if let Some(review) = &mut self.review {
                review.question = None;
                review.over = true;
            }
        }
        let submit = correction.map(|correction| Action::Submit {
            session: Some(correction.run.session_id),
            agent: correction.run.agent,
            prompt: correction.prompt,
            generation: self.generation,
            corrections: correction.number,
        });
        submit.into_iter().collect()
    }

    fn review_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let Some(review) = &mut self.review else {
            return Vec::new();
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Up => review.scroll = review.scroll.saturating_sub(1),
            KeyCode::Down => review.scroll = review.scroll.saturating_add(1),
            KeyCode::PageUp => review.scroll = review.scroll.saturating_sub(PAGE),
            KeyCode::PageDown => review.scroll = review.scroll.saturating_add(PAGE),
            KeyCode::Home => review.scroll = 0,
            KeyCode::End => review.scroll = u16::MAX,
            // Ctrl-R opens it again, unless there's nothing left to answer.
            KeyCode::Esc => {
                if review.over {
                    self.review = None;
                }
                return Vec::new();
            }
            KeyCode::Char(c) if review.question.is_some() => {
                // A key still held from before, where the terminal says so.
                let settled = review.settled() && key.kind == KeyEventKind::Press;
                // Whoever is typing something else didn't mean to answer.
                review.quiet_since = Some(Instant::now());
                let answer = match c {
                    'y' | 'Y' if plain && settled && review.can_approve() => Some(true),
                    'n' | 'N' if plain && settled => Some(false),
                    _ => None,
                };
                if let Some(answer) = answer {
                    *review = Review::default();
                    self.popup = Some(Popup::Review);
                    return vec![Action::Answer(answer)];
                }
            }
            _ => {}
        }
        self.popup = Some(Popup::Review);
        Vec::new()
    }

    /// Unread notifications among those listed.
    pub fn unread(&self) -> usize {
        self.notifications
            .iter()
            .filter(|n| n.read_at.is_none())
            .count()
    }

    /// Takes in a fresh notification listing, saying in the status bar when
    /// one has arrived since the last, and posting it.
    fn notifications(&mut self, notifications: Vec<Notification>) -> Vec<Action> {
        let newest = notifications.iter().map(|n| n.id).max();
        let mut actions = Vec::new();
        if let Some(seen) = self.newest_notification {
            let arrived: Vec<_> = notifications
                .iter()
                .filter(|n| n.id > seen && n.read_at.is_none())
                .collect();
            if !arrived.is_empty() {
                let notes: Vec<_> = arrived.iter().map(|n| &n.note).collect();
                actions.push(Action::Post(notify::posts(&notes)));
            }
            if self.status.is_none() {
                self.status = match arrived.as_slice() {
                    [] => None,
                    [one] => Some((
                        false,
                        format!("notification: {} · ^G to see", notify::title(&one.note)),
                    )),
                    many => Some((
                        false,
                        format!("{} new notifications · ^G to see", many.len()),
                    )),
                };
            }
        }
        self.newest_notification = newest.max(self.newest_notification).or(Some(0));
        self.notifications = notifications;
        if let Some(Popup::Notifications(index)) = &mut self.popup {
            *index = (*index).min(self.notifications.len().saturating_sub(1));
        }
        actions
    }

    /// Shows the session of an opened notification's run, scrolled to it.
    fn open_run(&mut self, run: Run) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.session.as_ref() != Some(&run.session_id) {
            actions.push(self.select(Some(run.session_id.clone())));
        }
        self.focus = Focus::Runs;
        self.scroll = 0;
        if let Some(index) = self.turns.iter().position(|t| t.run.id == run.id) {
            self.run_cursor = index;
        }
        self.reveal = Some(run.id);
        actions
    }

    fn turn(&mut self, generation: u64, run_id: &str) -> Option<&mut Turn> {
        if generation != self.generation {
            return None;
        }
        self.turns.iter_mut().find(|turn| turn.run.id == run_id)
    }

    /// Takes in a fresh session listing, the most recently active first.
    fn sessions(&mut self, mut sessions: Vec<Session>) {
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        if let Some(owner) = sessions
            .iter()
            .find(|s| Some(&s.id) == self.session.as_ref())
            .map(|s| &s.agent)
        {
            self.agent = owner.clone();
        }
        self.sessions = sessions;
        if self.focus != Focus::Sessions {
            self.session_cursor = self.session.clone();
        }
    }

    /// Takes in a fresh listing of the session's runs, starting to follow or
    /// read any it hasn't seen.
    fn runs(&mut self, session: String, runs: Vec<Run>) -> Vec<Action> {
        if self.session.as_ref() != Some(&session) {
            return Vec::new();
        }
        let mut actions = Vec::new();
        for run in &runs {
            match self.turns.iter_mut().find(|turn| turn.run.id == run.id) {
                Some(turn) => turn.run = run.clone(),
                None => {
                    let run_id = run.id.clone();
                    let generation = self.generation;
                    actions.push(if run.terminal() {
                        Action::LoadHistory { run_id, generation }
                    } else {
                        Action::Watch { run_id, generation }
                    });
                    self.turns.push(Turn::new(run.clone()));
                }
            }
        }
        self.turns.sort_by_key(|turn| {
            runs.iter()
                .position(|run| run.id == turn.run.id)
                .unwrap_or(usize::MAX)
        });
        if let Some(index) = self
            .reveal
            .as_ref()
            .and_then(|id| self.turns.iter().position(|turn| &turn.run.id == id))
            && self.focus == Focus::Runs
        {
            self.run_cursor = index;
        }
        self.run_cursor = self.run_cursor.min(self.turns.len().saturating_sub(1));
        actions
    }

    /// Shows `session` instead of the current one: a new session if `None`.
    fn select(&mut self, session: Option<String>) -> Action {
        if let Some(owner) = self
            .sessions
            .iter()
            .find(|s| Some(&s.id) == session.as_ref())
            .map(|s| &s.agent)
        {
            self.agent = owner.clone();
        }
        self.session_cursor = session.clone();
        self.session = session.clone();
        self.turns.clear();
        self.run_cursor = 0;
        self.scroll = 0;
        self.reveal = None;
        self.focus = Focus::Input;
        self.creating = false;
        self.generation += 1;
        self.offer_review();
        Action::SelectSession {
            session,
            generation: self.generation,
        }
    }

    fn key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return vec![Action::Quit];
        }
        self.status = None;
        if let Some(popup) = self.popup.take() {
            return self.popup_key(popup, key);
        }
        let scrolls = match key.code {
            KeyCode::PageUp | KeyCode::PageDown => true,
            KeyCode::Home | KeyCode::End => self.focus != Focus::Input,
            KeyCode::Up | KeyCode::Down => matches!(self.focus, Focus::Input | Focus::Conversation),
            _ => false,
        };
        if scrolls {
            // Scrolling takes the conversation back from a revealed run.
            self.reveal = None;
        }
        match key.code {
            KeyCode::Char('n') if ctrl => return vec![self.select(None)],
            KeyCode::Char('g') if ctrl => self.popup = Some(Popup::Notifications(0)),
            KeyCode::Char('a') if ctrl => self.open_agents(),
            KeyCode::Char('o') if ctrl => self.focus_sessions(),
            KeyCode::Char('b') if ctrl => self.toggle_sidebar(),
            KeyCode::Char('r') if ctrl => self.open_review(),
            KeyCode::Tab => self.cycle_focus(1),
            KeyCode::BackTab => self.cycle_focus(FOCUS_ORDER.len() - 1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(PAGE),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(PAGE),
            _ if self.focus == Focus::Input => return self.input_key(key),
            _ => return self.nav_key(key),
        }
        Vec::new()
    }

    fn cycle_focus(&mut self, step: usize) {
        let mut index = FOCUS_ORDER
            .iter()
            .position(|f| *f == self.focus)
            .unwrap_or(0);
        loop {
            index = (index + step) % FOCUS_ORDER.len();
            match FOCUS_ORDER[index] {
                // A hidden sidebar's panes are skipped.
                Focus::Sessions | Focus::Runs if !self.sidebar => {}
                Focus::Sessions => return self.focus_sessions(),
                focus => return self.focus = focus,
            }
        }
    }

    /// Hiding the sidebar moves focus out of it, to the prompt.
    fn toggle_sidebar(&mut self) {
        self.sidebar = !self.sidebar;
        if !self.sidebar && self.sidebar_focused() {
            self.focus = Focus::Input;
        }
    }

    /// Sessions and Runs are drawn: shown, or hidden but focused.
    pub fn sidebar_shown(&self) -> bool {
        self.sidebar || self.sidebar_focused()
    }

    fn sidebar_focused(&self) -> bool {
        matches!(self.focus, Focus::Sessions | Focus::Runs)
    }

    fn focus_sessions(&mut self) {
        self.focus = Focus::Sessions;
        let highlighted = self
            .session_cursor
            .as_ref()
            .is_some_and(|id| self.sessions.iter().any(|s| &s.id == id));
        if !highlighted {
            self.session_cursor = self.sessions.first().map(|s| s.id.clone());
        }
    }

    /// Takes the daemon's agents as they are now, keeping the picker on the
    /// agent it highlighted, if that's still there.
    fn agents_listed(&mut self, agents: Vec<host::AgentInfo>) {
        if let Some(Popup::Agents(index)) = &mut self.popup {
            let highlighted = self.agents.get(*index).map(|agent| &agent.name);
            *index = agents
                .iter()
                .position(|agent| Some(&agent.name) == highlighted)
                .unwrap_or_else(|| (*index).min(agents.len().saturating_sub(1)));
        }
        self.agents = agents;
    }

    fn open_review(&mut self) {
        match &mut self.review {
            Some(review) => {
                // It hasn't been on screen since it was closed.
                review.quiet_since = None;
                self.popup = Some(Popup::Review);
            }
            None => self.status = Some((false, "nothing to review".into())),
        }
    }

    fn open_agents(&mut self) {
        let index = self
            .agents
            .iter()
            .position(|a| a.name == self.agent)
            .unwrap_or(0);
        self.popup = Some(Popup::Agents(index));
    }

    /// Moves the Sessions highlight by `step` rows.
    fn move_session_cursor(&mut self, step: isize) {
        let current = self
            .session_cursor
            .as_ref()
            .and_then(|id| self.sessions.iter().position(|s| &s.id == id));
        let index = match current {
            Some(index) => index
                .saturating_add_signed(step)
                .min(self.sessions.len().saturating_sub(1)),
            None => 0,
        };
        self.session_cursor = self.sessions.get(index).map(|s| s.id.clone());
    }

    fn input_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Enter => {
                let prompt = self.input.trim().to_string();
                if prompt.is_empty() {
                    return Vec::new();
                }
                if self.creating {
                    self.status = Some((false, "creating the session…".into()));
                    return Vec::new();
                }
                self.creating = self.session.is_none();
                self.input.clear();
                self.cursor = 0;
                self.scroll = 0;
                return vec![Action::Submit {
                    session: self.session.clone(),
                    agent: self.agent.clone(),
                    prompt,
                    generation: self.generation,
                    corrections: 0,
                }];
            }
            KeyCode::Esc => self.focus = Focus::Conversation,
            KeyCode::Up => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.insert(&c.to_string())
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.input.remove(self.byte_index());
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                self.input.remove(self.byte_index());
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            _ => {}
        }
        Vec::new()
    }

    fn insert(&mut self, text: &str) {
        let at = self.byte_index();
        self.input.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    fn byte_index(&self) -> usize {
        self.input
            .char_indices()
            .nth(self.cursor)
            .map_or(self.input.len(), |(i, _)| i)
    }

    fn nav_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Char('q') => return vec![Action::Quit],
            KeyCode::Char('?') => self.popup = Some(Popup::Help),
            KeyCode::Char('n') => return vec![self.select(None)],
            KeyCode::Char('a') => self.open_agents(),
            KeyCode::Char('b') => self.toggle_sidebar(),
            KeyCode::Char('i') | KeyCode::Esc => self.focus = Focus::Input,
            KeyCode::End => self.scroll = 0,
            KeyCode::Home => self.scroll = u16::MAX,
            KeyCode::Up => match self.focus {
                Focus::Sessions => self.move_session_cursor(-1),
                Focus::Runs => self.run_cursor = self.run_cursor.saturating_sub(1),
                _ => self.scroll = self.scroll.saturating_add(1),
            },
            KeyCode::Down => match self.focus {
                Focus::Sessions => self.move_session_cursor(1),
                Focus::Runs => {
                    self.run_cursor = (self.run_cursor + 1).min(self.turns.len().saturating_sub(1))
                }
                _ => self.scroll = self.scroll.saturating_sub(1),
            },
            KeyCode::Enter => match (self.focus, self.session_cursor.clone()) {
                (Focus::Sessions, Some(id)) if self.session.as_ref() != Some(&id) => {
                    return vec![self.select(Some(id))];
                }
                _ => self.focus = Focus::Input,
            },
            KeyCode::Char('c') if self.focus == Focus::Runs => {
                match self.turns.get(self.run_cursor) {
                    Some(turn) if !turn.run.terminal() => {
                        self.popup = Some(Popup::ConfirmCancel(turn.run.id.clone()))
                    }
                    Some(turn) => {
                        self.status = Some((false, format!("run already {}", turn.run.status)))
                    }
                    None => {}
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn popup_key(&mut self, popup: Popup, key: KeyEvent) -> Vec<Action> {
        match popup {
            Popup::Help => {}
            Popup::Agents(index) => match key.code {
                KeyCode::Up => self.popup = Some(Popup::Agents(index.saturating_sub(1))),
                KeyCode::Down => {
                    let last = self.agents.len().saturating_sub(1);
                    self.popup = Some(Popup::Agents((index + 1).min(last)));
                }
                KeyCode::Enter => {
                    if let Some(agent) = self.agents.get(index) {
                        self.agent = agent.name.clone();
                        let action = self.select(None);
                        self.status =
                            Some((false, format!("new session with agent {}", self.agent)));
                        return vec![action];
                    }
                }
                KeyCode::Esc => {}
                _ => self.popup = Some(Popup::Agents(index)),
            },
            Popup::ConfirmCancel(run_id) => {
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    return vec![Action::Cancel(run_id)];
                }
            }
            Popup::Notifications(index) => return self.notifications_key(index, key),
            Popup::Review => return self.review_key(key),
        }
        Vec::new()
    }

    fn notifications_key(&mut self, index: usize, key: KeyEvent) -> Vec<Action> {
        let keep = |app: &mut Self, index| app.popup = Some(Popup::Notifications(index));
        match key.code {
            KeyCode::Up => keep(self, index.saturating_sub(1)),
            KeyCode::Down => keep(
                self,
                (index + 1).min(self.notifications.len().saturating_sub(1)),
            ),
            KeyCode::Enter => {
                if let Some(n) = self.notifications.get_mut(index) {
                    let unread = n.read_at.is_none();
                    // Shown read straight away; the next listing confirms it.
                    n.read_at.get_or_insert(crate::db::now());
                    return vec![Action::OpenNotification {
                        id: n.id,
                        run_id: n.run_id.clone(),
                        unread,
                    }];
                }
            }
            KeyCode::Char('r') => {
                keep(self, index);
                if let Some(n) = self.notifications.get_mut(index)
                    && n.read_at.is_none()
                {
                    n.read_at = Some(crate::db::now());
                    return vec![Action::ReadNotifications(Some(n.id))];
                }
            }
            KeyCode::Char('R') => {
                keep(self, index);
                if self.unread() > 0 {
                    let now = crate::db::now();
                    for n in &mut self.notifications {
                        n.read_at.get_or_insert(now);
                    }
                    return vec![Action::ReadNotifications(None)];
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {}
            _ => keep(self, index),
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn run(id: &str, status: &str) -> Run {
        Run {
            id: id.into(),
            session_id: "s".into(),
            agent: "default".into(),
            prompt: format!("prompt {id}"),
            status: status.into(),
            created_at: 0,
            deadline_secs: 30,
            cancel_requested: false,
            error: None,
            deadline_at: None,
            schedule_id: None,
            pinned_versions: None,
        }
    }

    fn session(id: &str, updated_at: i64) -> Session {
        Session {
            id: id.into(),
            agent: "default".into(),
            updated_at,
            ..Session::default()
        }
    }

    fn agent(name: &str) -> host::AgentInfo {
        host::AgentInfo {
            name: name.into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            tools: vec![],
            max_tokens: host::DEFAULT_MAX_TOKENS,
            max_model_calls: None,
            version: String::new(),
            tool_access: Default::default(),
        }
    }

    fn app(session: Option<&str>) -> App {
        App::new(
            vec![agent("default"), agent("reader")],
            "default".into(),
            session.map(String::from),
        )
    }

    fn press(code: KeyCode) -> Msg {
        Msg::Key(KeyEvent::from(code))
    }

    fn ctrl(c: char) -> Msg {
        Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.update(press(KeyCode::Char(c)));
        }
    }

    fn notification(id: i64, run_id: &str, read: bool) -> Notification {
        Notification {
            id,
            run_id: run_id.into(),
            created_at: 0,
            read_at: read.then_some(1),
            note: notify::Note {
                schedule_id: None,
                agent: "default".into(),
                status: "completed".into(),
                duration_ms: Some(1200),
                alerts: vec![],
                schedule_status: None,
            },
        }
    }

    #[test]
    fn notifications_count_unread_and_say_when_one_arrives() {
        let mut app = app(Some("s"));
        app.update(Msg::Notifications(vec![
            notification(2, "b", false),
            notification(1, "a", true),
        ]));
        assert_eq!(app.unread(), 1);
        assert_eq!(app.status, None, "those already there aren't news");
        assert_eq!(
            app.update(Msg::Notifications(vec![
                notification(3, "c", false),
                notification(2, "b", false),
                notification(1, "a", true),
            ])),
            vec![Action::Post(vec![(
                "zaun: run (agent default): completed".into(),
                "took 1.200s, no alerts".into()
            )])]
        );
        assert_eq!(app.unread(), 2);
        assert_eq!(
            app.status,
            Some((
                false,
                "notification: run (agent default): completed · ^G to see".into()
            ))
        );
        // Unchanged, it isn't announced again.
        app.status = None;
        assert!(
            app.update(Msg::Notifications(app.notifications.clone()))
                .is_empty()
        );
        assert_eq!(app.status, None);
    }

    #[test]
    fn opening_a_notification_marks_it_read_and_shows_its_run() {
        let mut app = app(Some("s"));
        app.update(Msg::Notifications(vec![
            notification(2, "b", false),
            notification(1, "a", true),
        ]));
        app.update(ctrl('g'));
        assert_eq!(app.popup, Some(Popup::Notifications(0)));
        app.update(press(KeyCode::Down));
        app.update(press(KeyCode::Up));
        assert_eq!(
            app.update(press(KeyCode::Enter)),
            vec![Action::OpenNotification {
                id: 2,
                run_id: "b".into(),
                unread: true
            }]
        );
        assert!(app.popup.is_none());
        assert_eq!(app.unread(), 0, "shown read before the daemon confirms it");

        let mut opened = run("b", "completed");
        opened.session_id = "t".into();
        assert_eq!(
            app.update(Msg::Opened(opened)),
            vec![Action::SelectSession {
                session: Some("t".into()),
                generation: 1
            }]
        );
        assert_eq!(app.focus, Focus::Runs);
        assert_eq!(app.reveal.as_deref(), Some("b"));
        let mut later = run("c", "completed");
        later.session_id = "t".into();
        app.update(Msg::Runs(
            "t".into(),
            vec![run("a", "completed"), run("b", "completed"), later],
        ));
        assert_eq!(app.run_cursor, 1);
        // Moving through the runs keeps it; scrolling the conversation doesn't.
        app.update(press(KeyCode::Down));
        assert_eq!(app.reveal.as_deref(), Some("b"));
        app.update(press(KeyCode::PageUp));
        assert_eq!(app.reveal, None);

        // An already-read one opens without marking it again.
        app.update(ctrl('g'));
        app.update(press(KeyCode::Down));
        assert_eq!(
            app.update(press(KeyCode::Enter)),
            vec![Action::OpenNotification {
                id: 1,
                run_id: "a".into(),
                unread: false
            }]
        );
    }

    #[test]
    fn notifications_mark_read_one_at_a_time_or_all() {
        let mut app = app(Some("s"));
        app.update(Msg::Notifications(vec![
            notification(3, "c", false),
            notification(2, "b", false),
            notification(1, "a", false),
        ]));
        app.update(ctrl('g'));
        app.update(press(KeyCode::Down));
        assert_eq!(
            app.update(press(KeyCode::Char('r'))),
            vec![Action::ReadNotifications(Some(2))]
        );
        assert_eq!(app.popup, Some(Popup::Notifications(1)));
        assert!(app.update(press(KeyCode::Char('r'))).is_empty());
        assert_eq!(
            app.update(press(KeyCode::Char('R'))),
            vec![Action::ReadNotifications(None)]
        );
        assert_eq!(app.unread(), 0);
        assert!(app.update(press(KeyCode::Char('R'))).is_empty());
        app.update(press(KeyCode::Esc));
        assert!(app.popup.is_none());
        // Ctrl-G works from the prompt box, without typing a g.
        assert_eq!(app.focus, Focus::Input);
        app.update(ctrl('g'));
        assert!(app.input.is_empty());
        assert!(app.popup.is_some());
    }

    #[test]
    fn events_fold_into_tool_calls_text_and_status() {
        let mut turn = Turn::new(run("r", "queued"));
        for data in [
            json!({"kind":"status","status":"running"}),
            json!({"kind":"tool_started","name":"get_weather","input":r#"{"city":"Oslo"}"#}),
            json!({"kind":"tool_finished","name":"get_weather","ok":true,"elapsed_ms":400,"bytes":2048}),
            json!({"kind":"text","text":"Sunny"}),
            json!({"kind":"text","text":" today"}),
            json!({"kind":"status","status":"completed"}),
        ] {
            turn.apply(&data);
        }
        assert_eq!(turn.run.status, "completed");
        assert_eq!(
            turn.blocks,
            vec![
                Block::Tool {
                    call: r#"⚙ get_weather(city: "Oslo")"#.into(),
                    outcome: Outcome::Ok {
                        secs: 0.4,
                        bytes: 2048
                    },
                },
                Block::Text("Sunny today".into()),
            ]
        );
    }

    #[test]
    fn a_replay_tolerates_a_missing_tool_start() {
        let mut turn = Turn::new(run("r", "completed"));
        for data in [
            json!({"kind":"tool_finished","name":"search","ok":false,"error":"boom",
                "denied":2,"denials":[r#"request to "evil.example""#]}),
            // From when agents could start runs of others.
            json!({"kind":"delegated","agent":"helper","run_id":"c1"}),
            json!({"kind":"text","text":"done"}),
        ] {
            turn.apply(&data);
        }
        assert_eq!(
            turn.blocks,
            vec![
                Block::Tool {
                    call: "⚙ search()".into(),
                    outcome: Outcome::Failed("boom".into()),
                },
                Block::Warning(r#"  ⚠ zaun blocked 2 actions: request to "evil.example""#.into()),
                Block::Text("done".into()),
            ]
        );
    }

    #[test]
    fn listing_follows_new_runs_and_reads_finished_ones_once() {
        let mut app = app(Some("s"));
        let actions = app.update(Msg::Runs(
            "s".into(),
            vec![run("a", "completed"), run("b", "running")],
        ));
        assert_eq!(
            actions,
            vec![
                Action::LoadHistory {
                    run_id: "a".into(),
                    generation: 0
                },
                Action::Watch {
                    run_id: "b".into(),
                    generation: 0
                },
            ]
        );
        let again = app.update(Msg::Runs(
            "s".into(),
            vec![run("a", "completed"), run("b", "completed")],
        ));
        assert!(again.is_empty());
        assert_eq!(app.turns[1].run.status, "completed");
        // Another session's listing is stale.
        assert!(
            app.update(Msg::Runs("t".into(), vec![run("c", "queued")]))
                .is_empty()
        );
    }

    #[test]
    fn sessions_list_most_recent_first() {
        let mut app = app(Some("old"));
        app.update(Msg::Sessions(vec![session("old", 1), session("new", 3)]));
        let ids: Vec<_> = app.sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["new", "old"]);
        // The highlight stays on the open session, wherever it sorts.
        assert_eq!(app.session_cursor.as_deref(), Some("old"));
    }

    #[test]
    fn opening_a_past_session_drops_the_old_sessions_messages() {
        let mut app = app(Some("s"));
        app.update(Msg::Runs("s".into(), vec![run("a", "running")]));
        app.update(Msg::Sessions(vec![session("s", 2), session("t", 1)]));
        app.update(ctrl('o'));
        assert_eq!(app.focus, Focus::Sessions);
        app.update(press(KeyCode::Down));
        let actions = app.update(press(KeyCode::Enter));
        assert_eq!(
            actions,
            vec![Action::SelectSession {
                session: Some("t".into()),
                generation: 1
            }]
        );
        assert_eq!(app.focus, Focus::Input);
        assert!(app.turns.is_empty());
        app.update(Msg::RunEvent {
            generation: 0,
            run_id: "a".into(),
            data: json!({"kind":"text","text":"x"}),
        });
        assert!(app.turns.is_empty());
    }

    #[test]
    fn a_new_sessions_first_prompt_creates_it() {
        let mut app = app(Some("busy"));
        assert_eq!(
            app.update(ctrl('n')),
            vec![Action::SelectSession {
                session: None,
                generation: 1
            }]
        );
        type_text(&mut app, "second task");
        let actions = app.update(press(KeyCode::Enter));
        assert_eq!(
            actions,
            vec![Action::Submit {
                session: None,
                agent: "default".into(),
                prompt: "second task".into(),
                generation: 1,
                corrections: 0,
            }]
        );
        // A second Enter can't create another session meanwhile.
        type_text(&mut app, "more");
        assert!(app.update(press(KeyCode::Enter)).is_empty());
        assert_eq!(app.input, "more");
        let actions = app.update(Msg::Created {
            generation: 1,
            session: session("fresh", 9),
        });
        assert_eq!(
            actions,
            vec![Action::SelectSession {
                session: Some("fresh".into()),
                generation: 1
            }]
        );
        let mut submitted = run("r", "queued");
        submitted.session_id = "fresh".into();
        assert_eq!(
            app.update(Msg::Submitted(submitted)),
            vec![Action::Watch {
                run_id: "r".into(),
                generation: 1
            }]
        );
        assert_eq!(app.sessions[0].id, "fresh");
    }

    #[test]
    fn a_new_session_created_after_moving_on_stays_in_the_background() {
        let mut app = app(None);
        type_text(&mut app, "task");
        app.update(press(KeyCode::Enter));
        app.update(Msg::Sessions(vec![session("other", 1)]));
        app.update(ctrl('o'));
        app.update(press(KeyCode::Enter));
        assert_eq!(app.session.as_deref(), Some("other"));
        assert!(
            app.update(Msg::Created {
                generation: 0,
                session: session("fresh", 2)
            })
            .is_empty()
        );
        assert_eq!(app.session.as_deref(), Some("other"));
        assert!(app.sessions.iter().any(|s| s.id == "fresh"));
    }

    #[test]
    fn enter_submits_trimmed_input_and_a_failure_restores_it() {
        let mut app = app(Some("s"));
        assert!(app.update(press(KeyCode::Enter)).is_empty());
        type_text(&mut app, " hi ");
        app.update(press(KeyCode::Left));
        app.update(press(KeyCode::Backspace));
        assert_eq!(app.input, " h ");
        let actions = app.update(press(KeyCode::Enter));
        assert_eq!(
            actions,
            vec![Action::Submit {
                session: Some("s".into()),
                agent: "default".into(),
                prompt: "h".into(),
                generation: 0,
                corrections: 0,
            }]
        );
        assert!(app.input.is_empty());
        app.update(Msg::SubmitFailed {
            prompt: "h".into(),
            error: "daemon down".into(),
            correcting: None,
        });
        assert_eq!(app.input, "h");
        assert_eq!(app.status, Some((true, "daemon down".into())));
    }

    #[test]
    fn multiline_paste_focuses_the_prompt_without_submitting() {
        let mut app = app(Some("s"));
        app.focus = Focus::Conversation;
        let actions = app.update(Msg::Paste("first\r\nsecond\rthird\n".into()));
        assert!(actions.is_empty());
        assert_eq!(app.focus, Focus::Input);
        assert_eq!(app.input, "first\nsecond\nthird\n");
        assert_eq!(app.cursor, app.input.len());
    }

    #[test]
    fn the_prompt_box_scrolls_the_conversation() {
        let mut app = app(Some("s"));
        app.update(press(KeyCode::Up));
        app.update(press(KeyCode::PageUp));
        assert_eq!(app.scroll, 1 + PAGE);
        app.update(press(KeyCode::PageDown));
        assert_eq!(app.scroll, 1);
        app.update(press(KeyCode::Down));
        app.update(press(KeyCode::Down));
        assert_eq!(app.scroll, 0);
        assert!(app.input.is_empty());
    }

    #[test]
    fn cancelling_a_run_needs_confirmation() {
        let mut app = app(Some("s"));
        app.update(Msg::Runs(
            "s".into(),
            vec![run("a", "completed"), run("b", "running")],
        ));
        app.focus = Focus::Runs;
        app.update(press(KeyCode::Char('c')));
        assert!(app.popup.is_none(), "a finished run can't be cancelled");
        app.update(press(KeyCode::Down));
        app.update(press(KeyCode::Char('c')));
        assert_eq!(app.popup, Some(Popup::ConfirmCancel("b".into())));
        assert!(app.update(press(KeyCode::Char('n'))).is_empty());
        assert!(app.popup.is_none());
        app.update(press(KeyCode::Char('c')));
        assert_eq!(
            app.update(press(KeyCode::Char('y'))),
            vec![Action::Cancel("b".into())]
        );
    }

    #[test]
    fn selecting_a_session_restores_its_locked_agent() {
        let mut app = app(None);
        let mut saved = session("saved", 1);
        saved.agent = "reader".into();
        app.update(Msg::Sessions(vec![saved]));
        app.select(Some("saved".into()));
        assert_eq!(app.agent, "reader");
    }

    #[test]
    fn the_agent_can_be_changed_from_the_prompt_box() {
        let mut app = app(Some("s"));
        app.update(press(KeyCode::Char('a')));
        assert_eq!(app.input, "a", "plain letters type into the prompt");
        app.update(ctrl('a'));
        app.update(press(KeyCode::Down));
        app.update(press(KeyCode::Enter));
        assert_eq!(app.agent, "reader");
        assert!(app.session.is_none());
        assert!(app.turns.is_empty());
        assert_eq!(app.input, "a");
        assert_eq!(app.update(ctrl('c')), vec![Action::Quit]);
        app.update(press(KeyCode::Tab));
        assert_eq!(app.update(press(KeyCode::Char('q'))), vec![Action::Quit]);
    }

    #[test]
    fn a_hidden_sidebar_is_skipped_but_shows_while_focused() {
        let mut app = app(Some("s"));
        app.update(press(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Sessions);
        app.update(ctrl('b'));
        assert!(!app.sidebar && !app.sidebar_shown());
        assert_eq!(app.focus, Focus::Input, "hiding moves focus out of it");
        app.update(press(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Conversation);
        app.update(press(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Input);
        app.update(press(KeyCode::BackTab));
        assert_eq!(app.focus, Focus::Conversation);
        app.update(ctrl('o'));
        assert!(app.sidebar_shown(), "picking a session shows it");
        app.update(press(KeyCode::Enter));
        assert!(!app.sidebar_shown());
        app.update(press(KeyCode::Esc));
        assert_eq!(app.focus, Focus::Conversation);
        app.update(press(KeyCode::Char('b')));
        assert!(app.sidebar);
    }

    #[test]
    fn a_reload_updates_the_agent_picker_and_keeps_its_highlight() {
        let mut app = App::new(
            vec![agent("default"), agent("b"), agent("c")],
            "default".into(),
            None,
        );
        assert!(!app.agents.iter().any(|a| a.name == "added"));
        app.update(Msg::Agents(vec![
            agent("added"),
            agent("b"),
            agent("c"),
            agent("default"),
        ]));
        assert_eq!(app.agents.len(), 4);
        app.popup = Some(Popup::Agents(3));
        app.update(Msg::Agents(vec![agent("default"), agent("b"), agent("c")]));
        assert_eq!(app.popup, Some(Popup::Agents(0)), "still on default");
        app.popup = Some(Popup::Agents(2));
        app.update(Msg::Agents(vec![agent("added"), agent("default")]));
        assert_eq!(app.popup, Some(Popup::Agents(1)), "c is gone");
    }

    fn question() -> Msg {
        Msg::Question {
            session: "s".into(),
            text: "Tool 'weather'\n".into(),
            question: "Add it?".into(),
        }
    }

    /// As if it had been on screen, to the end, for a while.
    fn read(app: &mut App) {
        let review = app.review.as_mut().unwrap();
        review.read = true;
        review.quiet_since = Instant::now().checked_sub(SETTLE);
    }

    #[test]
    fn a_review_opens_by_itself_only_in_its_session() {
        let mut app = app(Some("s"));
        app.update(question());
        assert_eq!(app.popup, Some(Popup::Review));
        // Put off, it stays closed until the next question or visit.
        app.update(press(KeyCode::Esc));
        app.update(Msg::Tick);
        assert_eq!(app.popup, None);
        app.select(Some("other".into()));
        assert_eq!(app.popup, None);
        app.update(question());
        assert_eq!(app.popup, None);
        app.select(Some("s".into()));
        assert_eq!(app.popup, Some(Popup::Review));

        // Not over another popup.
        app.popup = Some(Popup::Help);
        app.update(question());
        assert_eq!(app.popup, Some(Popup::Help));
    }

    #[test]
    fn a_review_opened_by_returning_has_to_settle_again() {
        let mut app = app(Some("s"));
        app.update(question());
        read(&mut app);
        app.update(press(KeyCode::Esc));
        app.select(None);
        app.select(Some("s".into()));
        assert_eq!(app.popup, Some(Popup::Review));
        assert!(app.update(press(KeyCode::Char('y'))).is_empty());
        read(&mut app);
        let answer = app.update(press(KeyCode::Char('y')));
        assert_eq!(answer, vec![Action::Answer(true)]);
    }

    #[test]
    fn a_review_does_not_interrupt_typing() {
        let mut app = app(Some("s"));
        app.update(ctrl('r'));
        assert_eq!(app.popup, None);
        type_text(&mut app, "ma");
        app.update(question());
        // What's being typed goes where it was going.
        type_text(&mut app, "y");
        assert_eq!((app.popup.as_ref(), app.input.as_str()), (None, "may"));
        assert!(app.review.is_some());

        app.update(ctrl('r'));
        assert_eq!(app.popup, Some(Popup::Review));
        // Closing it doesn't answer, and it can be opened again.
        assert!(app.update(press(KeyCode::Esc)).is_empty());
        assert_eq!(app.popup, None);
        app.update(ctrl('r'));
        read(&mut app);
        let answer = app.update(press(KeyCode::Char('y')));
        assert_eq!(answer, vec![Action::Answer(true)]);
        // The same key again isn't for the next question.
        assert!(app.update(press(KeyCode::Char('y'))).is_empty());
        app.update(question());
        assert!(app.update(press(KeyCode::Char('y'))).is_empty());
        assert_eq!(app.popup, Some(Popup::Review));
    }

    #[test]
    fn only_a_key_pressed_after_reading_it_all_approves() {
        let mut app = app(Some("s"));
        app.update(question());
        app.update(ctrl('r'));
        // Not drawn yet.
        assert!(app.update(press(KeyCode::Char('y'))).is_empty());
        // Drawn, but not to the end: no is fine, yes isn't.
        read(&mut app);
        app.review.as_mut().unwrap().read = false;
        assert!(app.update(press(KeyCode::Char('y'))).is_empty());
        read(&mut app);
        // In the middle of a word, or held down.
        for c in ['m', 'y', 'y'] {
            assert!(app.update(press(KeyCode::Char(c))).is_empty(), "{c}");
        }
        read(&mut app);
        for key in [ctrl('y'), press(KeyCode::Enter), press(KeyCode::Down)] {
            assert!(app.update(key).is_empty());
            read(&mut app);
        }
        for c in ['y', 'n'] {
            let held =
                KeyEvent::new_with_kind(KeyCode::Char(c), KeyModifiers::NONE, KeyEventKind::Repeat);
            assert!(app.update(Msg::Key(held)).is_empty(), "{c}");
            read(&mut app);
        }
        app.review.as_mut().unwrap().read = false;
        let answer = app.update(press(KeyCode::Char('n')));
        assert_eq!(answer, vec![Action::Answer(false)]);
    }

    #[test]
    fn a_correction_that_fails_leaves_the_open_session_alone() {
        let mut app = app(None);
        type_text(&mut app, "hi");
        app.update(press(KeyCode::Enter));
        assert!(app.creating && app.input.is_empty());
        app.update(Msg::SubmitFailed {
            prompt: "no such tool".into(),
            error: "daemon down".into(),
            correcting: Some("builder-session".into()),
        });
        assert!(app.creating && app.input.is_empty());
        let (error, text) = app.status.unwrap();
        assert!(error && text.contains("builder-session"), "{text}");
    }

    #[test]
    fn a_review_ends_with_what_happened_and_corrects_the_builder() {
        let mut app = app(Some("s"));
        // A turn that proposed nothing.
        let nothing = || Msg::Reviewed {
            text: String::new(),
            correction: None,
        };
        app.update(nothing());
        assert!(app.review.is_none());
        let actions = app.update(Msg::Reviewed {
            text: "Added.\n".into(),
            correction: Some(Correction {
                run: run("a", "completed"),
                prompt: "no such tool".into(),
                number: 1,
            }),
        });
        assert_eq!(
            actions,
            vec![Action::Submit {
                session: Some("s".into()),
                agent: "default".into(),
                prompt: "no such tool".into(),
                generation: 0,
                corrections: 1,
            }]
        );
        // It stays until it's been seen, with whatever comes next.
        app.update(nothing());
        app.update(question());
        let text = &app.review.as_ref().unwrap().text;
        assert_eq!(text, "Added.\nTool 'weather'\n");
        app.update(Msg::Reviewed {
            text: "Not added.\n".into(),
            correction: None,
        });
        app.update(ctrl('r'));
        app.update(press(KeyCode::Char('y')));
        assert_eq!(app.popup, Some(Popup::Review));
        app.update(press(KeyCode::Esc));
        assert!(app.popup.is_none() && app.review.is_none());
    }
}
