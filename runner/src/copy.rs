//! Copying a reply's code blocks, such as the commands the builder suggests,
//! to the clipboard. The model wrote them, so nothing here runs them, and a
//! block with characters that can't be seen isn't copied.

use std::io::{self, Write};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use host::install::printable;

/// Copies `block` to the clipboard, and returns whether it's known to be
/// there: a terminal doesn't say if it took the text.
pub fn copy(block: &str) -> Result<bool> {
    check(block)?;
    // Over SSH, this machine's clipboard isn't the user's; the terminal's is.
    let remote = ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    if cfg!(target_os = "macos") && !remote {
        pbcopy(block)?;
        return Ok(true);
    }
    let mut out = io::stdout();
    out.write_all(osc52(block).as_bytes())?;
    out.flush()?;
    Ok(false)
}

/// Refuses a block that wouldn't paste as it looks.
fn check(block: &str) -> Result<()> {
    let block = block.replace('\t', " ");
    if printable(&block) != block {
        bail!("not copied: it has control or invisible characters, so it isn't what it looks like");
    }
    Ok(())
}

/// Sets the clipboard through the terminal (`ESC ] 52 ; c ; base64 BEL`),
/// which works over SSH too.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", BASE64_STANDARD.encode(text))
}

/// macOS's Terminal ignores OSC 52, so use the system's own tool, by its full
/// path. It takes the text on stdin and no arguments.
fn pbcopy(text: &str) -> Result<()> {
    let mut child = Command::new("/usr/bin/pbcopy")
        // Without a UTF-8 locale it garbles anything but ASCII.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run pbcopy")?;
    // Dropped once written, which ends its input.
    let written = child
        .stdin
        .take()
        .context("pbcopy has no stdin")?
        .write_all(text.as_bytes());
    let status = child.wait().context("could not wait for pbcopy")?;
    written.context("could not write to pbcopy")?;
    if !status.success() {
        bail!("pbcopy failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_with_hidden_characters_is_not_copied() {
        for hidden in ["\x1b[8m", "\r", "\u{200b}", "\u{202e}", "\u{e0041}"] {
            let block = format!("runner{hidden} config reload");
            assert!(check(&block).is_err(), "{hidden:?}");
        }
        check("cat > a.txt <<'EOF'\n\tnaïve 日本 🦀\nEOF").unwrap();
    }

    #[test]
    fn the_terminal_is_sent_the_text_encoded() {
        assert_eq!(osc52("a; b\n"), "\x1b]52;c;YTsgYgo=\x07");
    }
}
