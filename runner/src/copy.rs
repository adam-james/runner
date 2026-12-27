//! Copying the code blocks in a reply, such as the commands the builder
//! suggests, exactly as shown. The model wrote them, so nothing here runs
//! them, and a block with characters that can't be seen isn't copied.

use std::io::{self, Write};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use host::install::printable;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use serde_json::Value;

/// The code blocks in `text`, which is Markdown, without the line break that
/// ends each: pasted into a shell, a command then waits for Enter.
pub fn blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<String> = None;
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => open = Some(String::new()),
            Event::Text(text) => {
                if let Some(block) = &mut open {
                    block.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                let block = open.take().unwrap_or_default().replace("\r\n", "\n");
                let block = block.trim_end_matches('\n');
                if !block.trim().is_empty() {
                    blocks.push(block.to_string());
                }
            }
            _ => {}
        }
    }
    blocks
}

/// The code blocks in a run's reply, from its events' data. Text either side
/// of a tool call or another model call is separate Markdown.
pub fn reply_blocks<'a>(events: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    let mut texts = vec![String::new()];
    for data in events {
        if data["kind"] != "text" {
            texts.push(String::new());
        } else if let Some(last) = texts.last_mut() {
            last.push_str(data["text"].as_str().unwrap_or_default());
        }
    }
    texts.iter().flat_map(|text| blocks(text)).collect()
}

/// A block's first line, to tell it from others in a list, with characters
/// that can't be seen escaped.
pub fn label(block: &str) -> String {
    let mut lines = block.lines().filter(|line| !line.trim().is_empty());
    let first = shown(lines.next().unwrap_or_default().trim());
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

/// `block` as it's displayed: characters that can't be seen are escaped.
pub fn shown(block: &str) -> String {
    printable(&block.replace('\t', "    "))
}

/// Copies `block` to the clipboard, and says how. Only macOS's own clipboard
/// can confirm it; a terminal doesn't say whether it took the text.
pub fn copy(block: &str) -> Result<&'static str> {
    check(block)?;
    // Over SSH, this machine's clipboard isn't the user's; the terminal's is.
    let remote = ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    if cfg!(target_os = "macos") && !remote {
        pbcopy(block)?;
        return Ok("copied");
    }
    let mut out = io::stdout();
    out.write_all(osc52(block).as_bytes())?;
    out.flush()?;
    Ok("sent to your terminal's clipboard; if it doesn't paste, select the text instead")
}

/// Refuses a block that wouldn't paste as it looks.
fn check(block: &str) -> Result<()> {
    if shown(block) != block.replace('\t', "    ") {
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
    use serde_json::json;

    use super::*;

    #[test]
    fn blocks_are_the_code_as_written_without_the_last_line_break() {
        let text = "Run `this`:\n\n1. Install it:\n   ```bash\n   runner tools add x \\\n     --sha256 1\n   ```\n2. Then:\n   ```\n   runner config reload\n   ```\n\n```\n\n```\n";
        assert_eq!(
            blocks(text),
            [
                "runner tools add x \\\n  --sha256 1",
                "runner config reload"
            ]
        );
        assert_eq!(blocks("```\r\na\r\nb\r\n```"), ["a\nb"]);
        // Still streaming in.
        assert_eq!(blocks("```\nrunner con"), ["runner con"]);
        assert!(blocks("just `inline` code").is_empty());
    }

    #[test]
    fn a_replys_blocks_join_its_deltas_but_not_across_tool_calls() {
        let events = [
            json!({"kind":"text", "text":"```\nrunner "}),
            json!({"kind":"text", "text":"config reload\n```"}),
            json!({"kind":"usage"}),
            json!({"kind":"tool_started", "name":"search_tools", "input":"```\nno\n```"}),
            json!({"kind":"text", "text":"```\nsecond\n```"}),
        ];
        assert_eq!(reply_blocks(&events), ["runner config reload", "second"]);
    }

    #[test]
    fn a_block_with_hidden_characters_is_shown_escaped_and_not_copied() {
        for hidden in ["\x1b[8m", "\r", "\u{200b}", "\u{202e}", "\u{e0041}"] {
            let block = format!("runner{hidden} config reload");
            assert!(check(&block).is_err(), "{hidden:?}");
            assert!(label(&block).contains("\\u{"), "{hidden:?}");
        }
        check("cat > a.txt <<'EOF'\n\tnaïve 日本 🦀\nEOF").unwrap();
        assert_eq!(label("one\ntwo"), "one …");
    }

    #[test]
    fn the_terminal_is_sent_the_text_encoded() {
        assert_eq!(osc52("a; b\n"), "\x1b]52;c;YTsgYgo=\x07");
    }
}
