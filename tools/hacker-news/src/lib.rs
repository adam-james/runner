wit_bindgen::generate!({
    world: "tool-guest",
    path: "../../wit",
});

use exports::local::agent::tool_api::{Guest, ToolDescription};
use serde_json::Value;
use wstd::http::{Body, Client, Request};

struct HackerNews;

const DEFAULT_WITHIN_DAYS: u64 = 1;
const MAX_WITHIN_DAYS: u64 = 30;
const DEFAULT_MIN_POINTS: u64 = 20;
const DEFAULT_MAX_RESULTS: u64 = 20;
const MAX_MAX_RESULTS: u64 = 50;
/// Stories fetched to rank, the most the API returns at once.
const FETCHED: usize = 1000;

impl Guest for HackerNews {
    fn describe() -> ToolDescription {
        ToolDescription {
            name: "hacker_news".to_string(),
            description: "Find recent Hacker News stories, most points first. Each has a title, \
                          points, comment count, date, article link and discussion link. Titles \
                          only: it doesn't read the articles or comments."
                .to_string(),
            input_schema_json: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Words to search for, e.g. 'coding agent'. Every word \
                                        must match, so keep it short. Leave it out for the top \
                                        stories on any subject.",
                    },
                    "within_days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_WITHIN_DAYS,
                        "description": "Only stories posted in the last this many days. \
                                        Defaults to 1.",
                    },
                    "min_points": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Only stories with at least this many points. \
                                        Defaults to 20.",
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_MAX_RESULTS,
                        "description": "How many stories to return. Defaults to 20.",
                    },
                },
            })
            .to_string(),
        }
    }

    fn call(input_json: String) -> Result<String, String> {
        wstd::runtime::block_on(run(input_json)).map_err(|e| e.to_string())
    }
}

#[derive(Debug, PartialEq)]
struct Search {
    query: String,
    within_days: u64,
    min_points: u64,
    max_results: usize,
}

impl Search {
    fn parse(input: &Value) -> anyhow::Result<Self> {
        let query = match &input["query"] {
            Value::Null => String::new(),
            value => value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("'query' must be a string"))?
                .trim()
                .to_string(),
        };
        Ok(Search {
            query,
            within_days: whole(
                input,
                "within_days",
                DEFAULT_WITHIN_DAYS,
                1,
                MAX_WITHIN_DAYS,
            )?,
            min_points: whole(input, "min_points", DEFAULT_MIN_POINTS, 0, 100_000)?,
            max_results: whole(
                input,
                "max_results",
                DEFAULT_MAX_RESULTS,
                1,
                MAX_MAX_RESULTS,
            )? as usize,
        })
    }

    /// The newest matching stories as of `now`, in unix seconds. The API
    /// can't sort by points within a time range, so `rank` does.
    fn url(&self, now: i64) -> String {
        let since = now - self.within_days as i64 * 86_400;
        let filters = format!("created_at_i>{since},points>={}", self.min_points);
        format!(
            "https://hn.algolia.com/api/v1/search_by_date?tags=story&hitsPerPage={FETCHED}\
             &query={}&numericFilters={}",
            urlencoding::encode(&self.query),
            urlencoding::encode(&filters)
        )
    }
}

fn whole(input: &Value, name: &str, default: u64, min: u64, max: u64) -> anyhow::Result<u64> {
    match &input[name] {
        Value::Null => Ok(default),
        value => value
            .as_u64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| anyhow::anyhow!("'{name}' must be a whole number from {min} to {max}")),
    }
}

#[derive(Debug, PartialEq)]
struct Story {
    title: String,
    points: u64,
    comments: u64,
    /// Unix seconds.
    posted: i64,
    /// None for a text post, such as an Ask HN.
    article: Option<String>,
    discussion: String,
}

async fn run(input_json: String) -> anyhow::Result<String> {
    let search = Search::parse(&serde_json::from_str(&input_json)?)?;
    let data = get_json(&search.url(now())).await?;
    Ok(render(&rank(stories(&data)?), search.max_results))
}

fn stories(data: &Value) -> anyhow::Result<Vec<Story>> {
    let hits = data["hits"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Hacker News search sent no list of stories"))?;
    Ok(hits
        .iter()
        .filter_map(|hit| {
            Some(Story {
                title: text(&hit["title"])?,
                points: hit["points"].as_u64().unwrap_or(0),
                comments: hit["num_comments"].as_u64().unwrap_or(0),
                posted: hit["created_at_i"].as_i64()?,
                article: text(&hit["url"]),
                discussion: format!(
                    "https://news.ycombinator.com/item?id={}",
                    text(&hit["objectID"])?
                ),
            })
        })
        .collect())
}

/// Most points first; the newer of two with the same points first.
fn rank(mut stories: Vec<Story>) -> Vec<Story> {
    stories.sort_by_key(|s| std::cmp::Reverse((s.points, s.posted)));
    stories
}

fn render(stories: &[Story], max: usize) -> String {
    if stories.is_empty() {
        return "No stories found. Try fewer words, more days or fewer points.".to_string();
    }
    let shown = stories.len().min(max);
    let mut out = format!(
        "{shown} of {} matching stories, most points first:\n",
        stories.len()
    );
    for story in &stories[..shown] {
        out.push_str(&format!(
            "\n- {}\n  {} points · {} comments · posted {}\n",
            story.title,
            story.points,
            story.comments,
            date(story.posted)
        ));
        if let Some(article) = &story.article {
            out.push_str(&format!("  article: {article}\n"));
        }
        out.push_str(&format!("  discussion: {}\n", story.discussion));
    }
    out
}

/// A string field with control characters dropped and whitespace collapsed,
/// or `None` if it's missing or blank.
fn text(value: &Value) -> Option<String> {
    let text = value
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    (!text.is_empty()).then_some(text)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// `YYYY-MM-DD` of unix seconds, in UTC (Howard Hinnant's
/// `civil_from_days`).
fn date(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// GETs `url` as JSON, trying once more after a 502, 503 or 504.
async fn get_json(url: &str) -> anyhow::Result<Value> {
    let mut retried = false;
    loop {
        let request = Request::get(url).body(Body::empty())?;
        let response = Client::new().send(request).await?;
        let status = response.status();
        let mut body = response.into_body();
        let bytes = body.contents().await?;
        match status.as_u16() {
            200..=299 => return Ok(serde_json::from_slice(bytes)?),
            502..=504 if !retried => retried = true,
            code => anyhow::bail!("Hacker News search returned {code}"),
        }
    }
}

export!(HackerNews);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inputs_have_defaults_and_limits() {
        assert_eq!(
            Search::parse(&json!({})).unwrap(),
            Search {
                query: String::new(),
                within_days: 1,
                min_points: 20,
                max_results: 20,
            }
        );
        for bad in [
            json!({"query": 1}),
            json!({"within_days": 0}),
            json!({"within_days": 31}),
            json!({"min_points": -1}),
            json!({"max_results": 51}),
            json!({"max_results": "ten"}),
        ] {
            assert!(Search::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_url_filters_by_time_and_points() {
        let search =
            Search::parse(&json!({"query": "AI & agents", "within_days": 2, "min_points": 50}))
                .unwrap();
        assert_eq!(
            search.url(1_000_000),
            "https://hn.algolia.com/api/v1/search_by_date?tags=story&hitsPerPage=1000\
             &query=AI%20%26%20agents\
             &numericFilters=created_at_i%3E827200%2Cpoints%3E%3D50"
        );
    }

    #[test]
    fn stories_are_ranked_and_keep_both_links() {
        let data = json!({"hits": [
            {"objectID": "1", "title": "Ask HN: Which\n agent?\u{7}", "points": 40,
             "num_comments": 90, "created_at_i": 1_792_497_600},
            {"objectID": "2", "title": "A new agent", "url": "https://example.com/agent",
             "points": 300, "num_comments": 12, "created_at_i": 1_792_497_600},
            {"objectID": "3", "title": null, "points": 500, "created_at_i": 1_792_497_600},
        ]});
        let ranked = rank(stories(&data).unwrap());
        assert_eq!(
            render(&ranked, 20),
            "2 of 2 matching stories, most points first:\n\
             \n- A new agent\n  300 points · 12 comments · posted 2026-10-20\n  \
             article: https://example.com/agent\n  \
             discussion: https://news.ycombinator.com/item?id=2\n\
             \n- Ask HN: Which agent?\n  40 points · 90 comments · posted 2026-10-20\n  \
             discussion: https://news.ycombinator.com/item?id=1\n"
        );
        let one = render(&ranked, 1);
        assert!(one.starts_with("1 of 2 matching"), "{one}");
        assert!(!one.contains("Ask HN"), "{one}");
    }

    #[test]
    fn no_stories_and_a_bad_reply_are_told_apart() {
        assert!(render(&stories(&json!({"hits": []})).unwrap(), 20).starts_with("No stories"));
        assert!(stories(&json!({"message": "oops"})).is_err());
    }
}
