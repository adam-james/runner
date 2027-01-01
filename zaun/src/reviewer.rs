//! Whoever is asked before something is saved, and how they're shown what
//! they're agreeing to: on the terminal, or in the TUI.

use anyhow::Result;

use crate::install::{color, highlight};

pub trait Reviewer {
    /// Shows text that leads up to a question or follows its answer. It's
    /// safe to print: nothing in it can pass for a control sequence.
    fn show(&mut self, text: &str);
    /// Asks a yes or no question about what was shown.
    fn ask(&mut self, question: &str) -> Result<bool>;
    /// Shows what went wrong.
    fn error(&mut self, text: &str) {
        self.show(&format!("{text}\n"));
    }
}

impl<R: Reviewer> Reviewer for &mut R {
    fn show(&mut self, text: &str) {
        (**self).show(text);
    }
    fn ask(&mut self, question: &str) -> Result<bool> {
        (**self).ask(question)
    }
    fn error(&mut self, text: &str) {
        (**self).error(text);
    }
}

/// On the terminal, asking with a function.
pub struct Terminal<F>(pub F);

impl<F: FnMut(&str) -> Result<bool>> Reviewer for Terminal<F> {
    fn show(&mut self, text: &str) {
        print(text);
    }
    fn ask(&mut self, question: &str) -> Result<bool> {
        (self.0)(question)
    }
}

/// Prints `text`, with its warnings standing out.
pub fn print(text: &str) {
    print!("{}", highlight(text, color()));
}

/// The person left instead of answering.
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}
