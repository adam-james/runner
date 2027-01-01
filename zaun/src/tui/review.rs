//! Has what the builder proposes reviewed in the TUI, in the background.

use std::sync::{Arc, mpsc as blocking};

use anyhow::Result;
use futures_util::StreamExt;
use tokio::sync::mpsc;

use super::app::{Correction, Msg};
use crate::builder::{self, MAX_CORRECTIONS};
use crate::client::Client;
use crate::db::Run;
use crate::reviewer::{Interrupted, Reviewer};

/// A builder's turn that was submitted here.
pub struct Asked {
    pub run: Run,
    /// How many corrections in a row it is.
    pub corrections: usize,
}

pub struct Reviews {
    /// Runs that have ended, to review.
    pub runs: mpsc::UnboundedSender<Asked>,
    /// Answers to the questions in `Msg::Question`, in order.
    pub answers: blocking::Sender<bool>,
}

/// Reviews runs one at a time, on a thread of its own: it waits for answers,
/// and unlike one of the runtime's, it doesn't hold up quitting while it does.
pub fn start(client: Arc<Client>, send: mpsc::UnboundedSender<Msg>) -> Reviews {
    let (runs, mut asked) = mpsc::unbounded_channel::<Asked>();
    let (answers, answered) = blocking::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        runtime.block_on(async {
            let mut reviewer = Questions {
                session: String::new(),
                text: String::new(),
                send: send.clone(),
                answered,
            };
            while let Some(asked) = asked.recv().await {
                reviewer.session = asked.run.session_id.clone();
                let correction = match review(&client, asked, &mut reviewer).await {
                    Ok(correction) => correction,
                    Err(error) if error.is::<Interrupted>() => break,
                    Err(error) => {
                        reviewer.error(&format!("{error:#}"));
                        None
                    }
                };
                let text = std::mem::take(&mut reviewer.text);
                if send.send(Msg::Reviewed { text, correction }).is_err() {
                    break;
                }
            }
        })
    });
    Reviews { runs, answers }
}

async fn review(
    client: &Client,
    Asked { run, corrections }: Asked,
    reviewer: &mut Questions,
) -> Result<Option<Correction>> {
    let reviewed = builder::review_run(client, &run.id, reviewer).await?;
    for name in reviewed.loaded {
        reviewer.show(&format!("To talk to it: Ctrl-A, then pick {name}.\n"));
    }
    Ok(match reviewed.unusable {
        Some(prompt) if corrections < MAX_CORRECTIONS => Some(Correction {
            run,
            prompt,
            number: corrections + 1,
        }),
        Some(why) => {
            reviewer.error(&why);
            None
        }
        None => None,
    })
}

/// Passes `asked` on to be reviewed once its run has ended, whichever session
/// is shown by then.
pub async fn once_ended(
    client: Arc<Client>,
    asked: Asked,
    runs: mpsc::UnboundedSender<Asked>,
    send: mpsc::UnboundedSender<Msg>,
) {
    let events = client.stream(&asked.run.id, 0);
    futures_util::pin_mut!(events);
    while let Some(event) = events.next().await {
        if let Err(error) = event {
            send.send(Msg::Error(format!("{error:#}"))).ok();
            return;
        }
    }
    runs.send(asked).ok();
}

/// Collects what leads up to each question, and sends them together.
struct Questions {
    /// The session of the run being reviewed.
    session: String,
    text: String,
    send: mpsc::UnboundedSender<Msg>,
    answered: blocking::Receiver<bool>,
}

impl Reviewer for Questions {
    fn show(&mut self, text: &str) {
        self.text += text;
    }

    fn ask(&mut self, question: &str) -> Result<bool> {
        let msg = Msg::Question {
            session: self.session.clone(),
            text: std::mem::take(&mut self.text),
            question: question.to_string(),
        };
        self.send.send(msg).map_err(|_| Interrupted)?;
        // Ends with an error once the TUI has quit.
        Ok(self.answered.recv().map_err(|_| Interrupted)?)
    }
}
