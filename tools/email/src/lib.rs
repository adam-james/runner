wit_bindgen::generate!({
    world: "tool-guest",
    path: "../../wit",
});

use exports::local::agent::tool_api::{Guest, ToolDescription};
use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};
use sha2::{Digest, Sha256};
use wstd::http::{Body, Client, Request};

struct Email;

const MAX_SUBJECT_CHARS: usize = 200;
const MAX_BODY_BYTES: usize = 100_000;
/// On the HTML's outer element: mail apps' own default text is often small,
/// and many ignore style sheets.
const STYLE: &str = "font-family:-apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;\
                     font-size:16px;line-height:1.5";

impl Guest for Email {
    fn describe() -> ToolDescription {
        ToolDescription {
            name: "send_email".to_string(),
            description: "Send one email. It goes out immediately and can't be taken back. \
                          Sending exactly the same email again within a day does nothing."
                .to_string(),
            input_schema_json: serde_json::json!({
                "type": "object",
                "properties": {
                    "from": {
                        "type": "string",
                        "description": "The sender, e.g. 'Name <name@example.com>'",
                    },
                    "to": {
                        "type": "string",
                        "description": "The recipient's address; only one",
                    },
                    "subject": {
                        "type": "string",
                        "description": "The subject, on one line",
                    },
                    "body": {
                        "type": "string",
                        "description": "The message, in Markdown. HTML is shown as text, and \
                                        images as their descriptions.",
                    },
                },
                "required": ["from", "to", "subject", "body"],
            })
            .to_string(),
        }
    }

    fn call(input_json: String) -> Result<String, String> {
        wstd::runtime::block_on(run(input_json)).map_err(|e| e.to_string())
    }
}

async fn run(input_json: String) -> anyhow::Result<String> {
    let message = message(&serde_json::from_str(&input_json)?)?;
    // No credentials here -- the host adds `authorization` to this request on
    // its way out, per this tool's `headers` in the zaun config.
    let response = post_json("https://api.resend.com/emails", &message).await?;
    let id = response["id"].as_str().unwrap_or("unknown");
    Ok(format!("Email accepted for delivery (id {id})."))
}

/// The body of the Resend request for a call's input.
fn message(input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let field = |name: &str| {
        input[name]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing '{name}' field"))
    };
    let (from, to, subject, body) = (
        field("from")?,
        field("to")?,
        field("subject")?,
        field("body")?,
    );
    for (name, value) in [("from", from), ("to", to), ("subject", subject)] {
        if value.chars().any(char::is_control) {
            anyhow::bail!("'{name}' must be a single line of plain text");
        }
    }
    if to.contains([',', ';']) {
        anyhow::bail!("'to' must be a single address");
    }
    if subject.chars().count() > MAX_SUBJECT_CHARS {
        anyhow::bail!("'subject' is longer than {MAX_SUBJECT_CHARS} characters");
    }
    if body.len() > MAX_BODY_BYTES {
        anyhow::bail!("'body' is longer than {MAX_BODY_BYTES} bytes");
    }
    Ok(serde_json::json!({
        "from": from,
        "to": [to],
        "subject": subject,
        "text": body,
        "html": format!("<div style=\"{STYLE}\">\n{}</div>\n", html(body)),
    }))
}

/// `markdown` as HTML that loads nothing when it's opened. The text may come
/// from strangers by way of the model, and a remote image would tell its
/// server the email was read, along with anything put in its URL.
fn html(markdown: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    // Whether each link being rendered was kept, innermost last.
    let mut links = Vec::new();
    let events = Parser::new_ext(markdown, options).filter_map(|event| match event {
        // Shown as written: `push_html` escapes text.
        Event::Html(html) | Event::InlineHtml(html) => Some(Event::Text(html)),
        // What's inside, the image's description, stays.
        Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => None,
        Event::Start(Tag::Link {
            link_type,
            ref dest_url,
            ..
        }) => {
            let keep = link_type == LinkType::Email || is_safe(dest_url);
            links.push(keep);
            keep.then_some(event)
        }
        Event::End(TagEnd::Link) => links.pop().unwrap_or(false).then_some(event),
        event => Some(event),
    });
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

fn is_safe(url: &CowStr) -> bool {
    let url = url.to_ascii_lowercase();
    ["https://", "http://", "mailto:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

/// The same for the same message, so a retry doesn't send it twice.
fn idempotency_key(message: &str) -> String {
    format!("zaun-{:x}", Sha256::digest(message))
}

async fn post_json(url: &str, body: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let body = body.to_string();
    let request = Request::post(url)
        .header("content-type", "application/json")
        // Resend refuses requests without one.
        .header("user-agent", "zaun-email/0.1")
        .header("idempotency-key", idempotency_key(&body))
        .body(Body::from(body))?;
    let response = Client::new().send(request).await?;
    let status = response.status();
    let mut body = response.into_body();
    let bytes = body.contents().await?;
    if !status.is_success() {
        anyhow::bail!(
            "resend returned {}: {}",
            status.as_u16(),
            String::from_utf8_lossy(bytes)
        );
    }
    Ok(serde_json::from_slice(bytes)?)
}

export!(Email);

#[cfg(test)]
mod tests {
    use super::*;

    fn input(changes: serde_json::Value) -> serde_json::Value {
        let mut input = serde_json::json!({
            "from": "Zaun <zaun@example.com>",
            "to": "me@example.com",
            "subject": "News",
            "body": "# Hi\n\nA [link](https://example.com).",
        });
        for (name, value) in changes.as_object().unwrap() {
            input[name] = value.clone();
        }
        input
    }

    #[test]
    fn sends_markdown_as_text_and_html() {
        let html = "<h1>Hi</h1>\n<p>A <a href=\"https://example.com\">link</a>.</p>\n";
        assert_eq!(
            message(&input(serde_json::json!({"cc": "other@example.com"}))).unwrap(),
            serde_json::json!({
                "from": "Zaun <zaun@example.com>",
                "to": ["me@example.com"],
                "subject": "News",
                "text": "# Hi\n\nA [link](https://example.com).",
                "html": format!("<div style=\"{STYLE}\">\n{html}</div>\n"),
            })
        );
    }

    #[test]
    fn refuses_bad_fields() {
        for (changes, expected) in [
            (serde_json::json!({"to": null}), "missing 'to'"),
            (serde_json::json!({"to": ["a@example.com"]}), "missing 'to'"),
            (serde_json::json!({"body": "  "}), "missing 'body'"),
            (
                serde_json::json!({"to": "a@example.com, b@example.com"}),
                "single address",
            ),
            (
                serde_json::json!({"subject": "Hi\r\nBcc: b@example.com"}),
                "single line",
            ),
            (
                serde_json::json!({"subject": "x".repeat(MAX_SUBJECT_CHARS + 1)}),
                "longer than",
            ),
            (
                serde_json::json!({"body": "x".repeat(MAX_BODY_BYTES + 1)}),
                "longer than",
            ),
        ] {
            let error = message(&input(changes)).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[test]
    fn html_loads_nothing_and_runs_nothing() {
        for (markdown, expected) in [
            (
                "![a chart](https://evil.example/?q=secret)",
                "<p>a chart</p>\n",
            ),
            (
                "[![logo](https://evil.example/x.png)](https://example.com)",
                "<p><a href=\"https://example.com\">logo</a></p>\n",
            ),
            ("a <img src=x> b", "<p>a &lt;img src=x&gt; b</p>\n"),
            ("[x](javascript:alert(1)) y", "<p>x y</p>\n"),
            ("[x](//evil.example)", "<p>x</p>\n"),
            (
                "<me@example.com>",
                "<p><a href=\"mailto:me@example.com\">me@example.com</a></p>\n",
            ),
        ] {
            assert_eq!(html(markdown), expected, "{markdown}");
        }
        let block = html("<script>\nalert(1)\n</script>\n\n[r]\n\n[r]: https://example.com");
        assert!(!block.contains("<script"), "{block}");
        assert!(
            block.contains("<a href=\"https://example.com\">r</a>"),
            "{block}"
        );
    }

    #[test]
    fn only_the_same_message_has_the_same_key() {
        assert_eq!(idempotency_key("a"), idempotency_key("a"));
        assert_ne!(idempotency_key("a"), idempotency_key("b"));
        assert!(idempotency_key("a").len() <= 256);
    }
}
