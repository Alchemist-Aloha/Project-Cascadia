//! Miniflux v1 API. Decode lists from the response stream, ignoring article HTML.
use serde::de::{DeserializeOwned, DeserializeSeed, IgnoredAny, SeqAccess, Visitor};
use serde::Deserialize;
use std::io::BufReader;
use std::time::Duration;

pub(crate) const PAGE_SIZE: usize = 20;
const LIST_BYTES: u64 = 8 * 1024 * 1024;
const ARTICLE_BYTES: u64 = 512 * 1024;
type Result<T, E = String> = std::result::Result<T, E>;

#[derive(Clone)]
pub(crate) struct Client {
    base: String,
    key: String,
    http: ureq::Agent,
}

#[derive(Deserialize)]
pub(crate) struct Feed {
    pub id: u64,
    pub title: String,
}

#[derive(Deserialize)]
pub(crate) struct Entry {
    pub id: u64,
    pub title: String,
    pub feed: Feed,
    pub status: String,
}

pub(crate) struct Page<T> {
    pub rows: Vec<T>,
    pub more: bool,
}

pub(crate) fn server_url(server: &str) -> Result<String> {
    let server = server.trim();
    let input = if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    };
    let url = url::Url::parse(&input).map_err(|_| "Enter a Miniflux server URL.")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Use an HTTP(S) server URL without credentials, query, or fragment.".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

impl Client {
    pub fn new(server: &str, key: String) -> Result<Self> {
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("Enter a valid Miniflux API key.".into());
        }
        let http = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            // X-Auth-Token is a custom header: never forward it to a redirect.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Self {
            base: server_url(server)?,
            key,
            http,
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    fn check(
        response: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<ureq::Body> {
        let response = response
            .map_err(|_| "Could not reach Miniflux. Check the server URL and connection.")?;
        match response.status().as_u16() {
            200..=299 => Ok(response.into_body()),
            301..=399 => Err("Server redirected the request. Use the final Miniflux URL.".into()),
            401 | 403 => Err("API key rejected. Check the key or disconnect to replace it.".into()),
            code => Err(format!("Miniflux returned HTTP {code}.")),
        }
    }

    fn get(&self, path: &str) -> Result<ureq::Body> {
        Self::check(
            self.http
                .get(format!("{}{path}", self.base))
                .header("X-Auth-Token", &self.key)
                .call(),
        )
    }

    fn decode<T: DeserializeOwned>(&self, path: &str, limit: u64) -> Result<T> {
        let reader = self.get(path)?.into_with_config().limit(limit).reader();
        serde_json::from_reader(BufReader::new(reader))
            .map_err(|_| "Invalid or oversized response from Miniflux.".into())
    }

    pub fn verify(&self) -> Result<()> {
        #[derive(Deserialize)]
        struct User {
            id: u64,
        }
        let user: User = self.decode("/v1/me", 64 * 1024)?;
        if user.id == 0 {
            return Err("Miniflux did not return an account.".into());
        }
        Ok(())
    }

    pub fn entries(&self, feed: Option<u64>, offset: usize) -> Result<Page<Entry>> {
        #[derive(Deserialize)]
        struct Entries {
            total: usize,
            entries: Vec<Entry>,
        }
        let prefix = feed.map_or_else(
            || "/v1/entries".into(),
            |id| format!("/v1/feeds/{id}/entries"),
        );
        let path = format!("{prefix}?status=unread&status=read&order=id&direction=desc&limit={PAGE_SIZE}&offset={offset}");
        let Entries { total, mut entries } = self.decode(&path, LIST_BYTES)?;
        entries.truncate(PAGE_SIZE);
        for entry in &mut entries {
            entry.title.retain(|c| !c.is_control());
            entry.feed.title.retain(|c| !c.is_control());
        }
        let more = !entries.is_empty() && offset.saturating_add(entries.len()) < total;
        Ok(Page {
            rows: entries,
            more,
        })
    }

    pub fn feeds(&self, offset: usize) -> Result<Page<Feed>> {
        // This endpoint has no server-side pagination. Stream the array and
        // only deserialize the displayed window, plus a look-ahead element.
        let reader = self
            .get("/v1/feeds")?
            .into_with_config()
            .limit(LIST_BYTES)
            .reader();
        let mut json = serde_json::Deserializer::from_reader(BufReader::new(reader));
        let page = FeedWindow(offset)
            .deserialize(&mut json)
            .and_then(|page| json.end().map(|()| page));
        page.map_err(|_| "Invalid or oversized feed list from Miniflux.".into())
    }

    pub fn article(&self, id: u64) -> Result<String> {
        #[derive(Deserialize)]
        struct Article {
            content: String,
        }
        let article: Article = self.decode(&format!("/v1/entries/{id}"), ARTICLE_BYTES)?;
        let mut text = html2text::config::plain_no_decorate()
            .raw_mode(true)
            .link_footnotes(false)
            .string_from_read(article.content.as_bytes(), 76)
            .map_err(|_| "Could not render this article as text.")?;
        text.retain(|c| !c.is_control() || c == '\n');
        Ok(text)
    }

    pub fn mark(&self, id: u64, read: bool) -> Result<()> {
        let status = if read { "read" } else { "unread" };
        Self::check(
            self.http
                .put(format!("{}/v1/entries", self.base))
                .header("X-Auth-Token", &self.key)
                .send_json(serde_json::json!({ "entry_ids": [id], "status": status })),
        )?;
        Ok(())
    }
}

struct FeedWindow(usize);

impl<'de> DeserializeSeed<'de> for FeedWindow {
    type Value = Page<Feed>;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        de: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        de.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for FeedWindow {
    type Value = Page<Feed>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a list of feeds")
    }
    fn visit_seq<S: SeqAccess<'de>>(
        self,
        mut seq: S,
    ) -> std::result::Result<Self::Value, S::Error> {
        let mut rows = Vec::new();
        for _ in 0..self.0 {
            if seq.next_element::<IgnoredAny>()?.is_none() {
                return Ok(Page { rows, more: false });
            }
        }
        while rows.len() < PAGE_SIZE {
            let Some(mut feed) = seq.next_element::<Feed>()? else {
                return Ok(Page { rows, more: false });
            };
            feed.title.retain(|c| !c.is_control());
            rows.push(feed);
        }
        let more = seq.next_element::<IgnoredAny>()?.is_some();
        if more {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
        }
        Ok(Page { rows, more })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_window_replaces_rows_and_detects_the_last_page() {
        let json = serde_json::to_vec(
            &(0..2 * PAGE_SIZE + 1)
                .map(|id| serde_json::json!({ "id": id, "title": format!("Feed {id}") }))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let load = |offset| {
            FeedWindow(offset)
                .deserialize(&mut serde_json::Deserializer::from_slice(&json))
                .unwrap()
        };
        let first = load(0);
        assert!(first.more);
        assert_eq!(
            first.rows.iter().map(|f| f.id as usize).collect::<Vec<_>>(),
            (0..PAGE_SIZE).collect::<Vec<_>>()
        );
        let second = load(PAGE_SIZE);
        assert!(second.more);
        assert_eq!(
            second
                .rows
                .iter()
                .map(|f| f.id as usize)
                .collect::<Vec<_>>(),
            (PAGE_SIZE..2 * PAGE_SIZE).collect::<Vec<_>>()
        );
        let last = load(2 * PAGE_SIZE);
        assert_eq!(last.rows[0].id as usize, 2 * PAGE_SIZE);
        assert!(!last.more && last.rows.len() == 1);
        let empty = load(3 * PAGE_SIZE);
        assert!(!empty.more && empty.rows.is_empty());
    }

    #[test]
    fn server_url_preserves_subpaths_and_rejects_unsafe_auth_urls() {
        assert_eq!(
            server_url("rss.example.org/news/").unwrap(),
            "https://rss.example.org/news"
        );
        for invalid in [
            "",
            "https://u:p@rss.example.org",
            "https://rss.example.org/?key=x",
            "https://rss.example.org/#x",
            "file:///etc/passwd",
        ] {
            assert!(server_url(invalid).is_err(), "{invalid}");
        }
    }
}
