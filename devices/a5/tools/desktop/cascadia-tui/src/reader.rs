//! The Miniflux page: one list window and, when open, one article.
use super::*;
use crate::miniflux::{self, Client, Entry, Feed, Page, PAGE_SIZE};

#[derive(Clone, Copy)]
pub(super) enum ReaderAction {
    Connect,
    Disconnect,
    Feeds,
    All,
    Open(usize),
    Back,
    Page(bool),
    Reload,
    Mark,
}

struct Window<T> {
    offset: usize,
    rows: Vec<T>,
    more: bool,
    selected: usize,
}

impl<T> Default for Window<T> {
    fn default() -> Self {
        Self {
            offset: 0,
            rows: Vec::new(),
            more: false,
            selected: 0,
        }
    }
}

impl<T> Window<T> {
    fn replace(&mut self, offset: usize, page: Page<T>) {
        self.selected = if offset == self.offset {
            self.selected.min(page.rows.len().saturating_sub(1))
        } else {
            0
        };
        self.offset = offset;
        self.rows = page.rows;
        self.more = page.more;
    }

    fn scroll(&mut self, delta: i32) {
        self.selected = self
            .selected
            .saturating_add_signed(delta as isize)
            .min(self.rows.len().saturating_sub(1));
    }
}

#[derive(Default, PartialEq, Eq)]
enum View {
    #[default]
    Entries,
    Feeds,
    Article,
}

struct Article {
    text: String,
    lines: Vec<String>,
    width: usize,
    scroll: usize,
    bottom: usize,
}

enum Reply {
    Connected(Client),
    Feeds(usize, Page<Feed>),
    Entries(usize, Page<Entry>),
    Article(String),
    Marked(bool),
}

#[derive(Default)]
pub(super) struct Reader {
    pub server: String,
    client: Option<Client>,
    pending: Option<Receiver<Result<Reply, String>>>,
    status: String,
    view: View,
    scope: Option<Feed>,
    feeds: Window<Feed>,
    entries: Window<Entry>,
    article: Option<Article>,
    started: bool,
}

impl Reader {
    pub fn new(config: &str) -> Self {
        let get = |key| {
            config
                .lines()
                .filter_map(|line| line.split_once('='))
                .find(|&(k, _)| k == key)
                .map_or("", |(_, value)| value)
        };
        let server = miniflux::server_url(get("rss_server")).unwrap_or_default();
        let client = Client::new(&server, get("rss_key").to_owned()).ok();
        Self {
            server,
            client,
            ..Self::default()
        }
    }

    pub fn text(&self) -> String {
        let key = self.client.as_ref().map_or("", Client::key);
        format!("rss_server={}\nrss_key={key}\n", self.server)
    }

    pub fn connected(&self) -> bool {
        self.client.is_some()
    }

    pub fn can_setup(&self) -> bool {
        !self.connected() && self.pending.is_none()
    }

    pub fn enter(&mut self) {
        if self.connected() && !self.started && self.pending.is_none() {
            self.load(0);
        }
    }

    pub fn set_server(&mut self, server: &str) -> bool {
        match miniflux::server_url(server) {
            Ok(server) => {
                self.server = server;
                self.status.clear();
                true
            }
            Err(error) => {
                self.status = error;
                false
            }
        }
    }

    pub fn connect(&mut self, key: &str) {
        if self.pending.is_some() || self.connected() {
            return;
        }
        match Client::new(&self.server, key.trim().to_owned()) {
            Ok(client) => self.request("Checking API key…", move || {
                client.verify()?;
                Ok(Reply::Connected(client))
            }),
            Err(error) => self.status = error,
        }
    }

    fn request(
        &mut self,
        status: &str,
        job: impl FnOnce() -> Result<Reply, String> + Send + 'static,
    ) {
        let (tx, rx) = channel();
        self.pending = Some(rx);
        self.status = status.to_owned();
        std::thread::spawn(move || {
            let _ = tx.send(job());
        });
    }

    fn load(&mut self, offset: usize) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if self.view == View::Feeds {
            self.request("Loading feeds…", move || {
                Ok(Reply::Feeds(offset, client.feeds(offset)?))
            });
        } else {
            let feed = self.scope.as_ref().map(|feed| feed.id);
            self.request("Loading articles…", move || {
                Ok(Reply::Entries(offset, client.entries(feed, offset)?))
            });
        }
    }

    fn offset(&self) -> (usize, bool) {
        if self.view == View::Feeds {
            (self.feeds.offset, self.feeds.more)
        } else {
            (self.entries.offset, self.entries.more)
        }
    }

    // The first flag requests a repaint; the second persists a verified key.
    pub fn poll(&mut self) -> (bool, bool) {
        let Some(rx) = &self.pending else {
            return (false, false);
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return (false, false),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Miniflux request stopped. Try again.".into())
            }
        };
        self.pending = None;
        self.status.clear();
        match result {
            Ok(Reply::Connected(client)) => {
                self.client = Some(client);
                return (true, true);
            }
            Ok(Reply::Feeds(offset, page)) => self.feeds.replace(offset, page),
            Ok(Reply::Entries(offset, page)) => {
                self.started = true;
                self.entries.replace(offset, page);
            }
            Ok(Reply::Article(text)) => {
                self.article = Some(Article {
                    text,
                    lines: Vec::new(),
                    width: 0,
                    scroll: 0,
                    bottom: 0,
                });
                self.view = View::Article;
            }
            Ok(Reply::Marked(read)) => {
                if let Some(entry) = self.entries.rows.get_mut(self.entries.selected) {
                    entry.status = if read { "read" } else { "unread" }.into();
                }
            }
            Err(error) => self.status = error,
        }
        (true, false)
    }

    // Returns true if the saved key must be removed.
    pub fn act(&mut self, action: ReaderAction) -> bool {
        use ReaderAction::*;
        if self.pending.is_some() {
            return false;
        }
        match action {
            Connect => {}
            Disconnect => {
                *self = Self {
                    server: std::mem::take(&mut self.server),
                    ..Self::default()
                };
                self.status = "Disconnected. The API key was removed from this iPad.".into();
                return true;
            }
            Feeds if self.view != View::Feeds => {
                self.article = None;
                self.view = View::Feeds;
                self.load(self.feeds.offset);
            }
            All => {
                self.view = View::Entries;
                self.scope = None;
                self.entries = Window::default();
                self.load(0);
            }
            Open(i) if self.view == View::Feeds => {
                if let Some(feed) = self.feeds.rows.get(i) {
                    self.scope = Some(Feed {
                        id: feed.id,
                        title: feed.title.clone(),
                    });
                    self.feeds.selected = i;
                    self.entries = Window::default();
                    self.view = View::Entries;
                    self.load(0);
                }
            }
            Open(i) if self.view == View::Entries => {
                if let (Some(client), Some(entry)) = (self.client.clone(), self.entries.rows.get(i))
                {
                    self.entries.selected = i;
                    let id = entry.id;
                    self.request("Loading article…", move || {
                        Ok(Reply::Article(client.article(id)?))
                    });
                }
            }
            Back if self.view == View::Article => {
                self.article = None;
                self.status.clear();
                self.view = View::Entries;
            }
            Page(next) if self.view != View::Article => {
                let (offset, more) = self.offset();
                if next && more {
                    self.load(offset + PAGE_SIZE);
                }
                if !next && offset > 0 {
                    self.load(offset - PAGE_SIZE);
                }
            }
            Reload if self.view != View::Article => self.load(self.offset().0),
            Mark if self.view == View::Article => {
                if let (Some(client), Some(entry)) = (
                    self.client.clone(),
                    self.entries.rows.get(self.entries.selected),
                ) {
                    let (id, read) = (entry.id, entry.status == "unread");
                    self.request("Updating read status…", move || {
                        client.mark(id, read)?;
                        Ok(Reply::Marked(read))
                    });
                }
            }
            _ => {}
        }
        false
    }

    pub fn scroll(&mut self, delta: i32) {
        if let Some(article) = &mut self.article {
            article.scroll = article
                .scroll
                .saturating_add_signed(delta as isize)
                .min(article.bottom);
        } else if self.pending.is_none() {
            match self.view {
                View::Feeds => self.feeds.scroll(delta),
                _ => self.entries.scroll(delta),
            }
        }
    }

    pub fn buttons(&self) -> Vec<(char, &'static str, Act)> {
        use ReaderAction::*;
        let button = |key, label, action| (key, label, Act::Reader(action));
        if self.pending.is_some() {
            return Vec::new();
        }
        if !self.connected() {
            return vec![
                button('\n', "Connect", Connect),
                ('s', "Server", Act::Input(Input::RssServer)),
                ('k', "API key", Act::Input(Input::RssKey)),
            ];
        }
        if self.view == View::Article {
            let unread = self
                .entries
                .rows
                .get(self.entries.selected)
                .is_some_and(|e| e.status == "unread");
            return vec![
                button('\n', "Back to articles", Back),
                button('m', if unread { "Mark read" } else { "Mark unread" }, Mark),
            ];
        }
        let mut buttons = Vec::new();
        let (offset, more) = self.offset();
        if self.view == View::Feeds {
            if !self.feeds.rows.is_empty() {
                buttons.push(button('\n', "Open feed", Open(self.feeds.selected)));
            }
            buttons.push(button('a', "All articles", All));
        } else {
            if !self.entries.rows.is_empty() {
                buttons.push(button('\n', "Read", Open(self.entries.selected)));
            }
            buttons.push(button('f', "Feeds", Feeds));
            if self.scope.is_some() {
                buttons.push(button('a', "All articles", All));
            }
        }
        if offset > 0 {
            buttons.push(button('p', "Previous", Page(false)));
        }
        if more {
            buttons.push(button('n', "Next", Page(true)));
        }
        buttons.push(button('r', "Reload", Reload));
        buttons.push(button('L', "Disconnect", Disconnect));
        buttons
    }

    pub fn draw(&mut self, f: &mut Frame, r: Rect, hits: &mut Vec<(Rect, Act)>) {
        let muted = Style::new().fg(th().muted);
        let status_style = if self.pending.is_some() {
            muted
        } else {
            Style::new().fg(th().warn)
        };
        if !self.connected() {
            let card = App::card("Miniflux account");
            let inner = card.inner(r);
            f.render_widget(card, r);
            let fields = [
                (
                    "Server",
                    if self.server.is_empty() {
                        "(tap to type)"
                    } else {
                        &self.server
                    },
                    Input::RssServer,
                ),
                ("API key", "(tap to type)", Input::RssKey),
            ];
            let mut lines = Vec::new();
            for (i, (label, value, input)) in fields.into_iter().enumerate() {
                lines.push(Line::from(vec![
                    Span::styled(format!("{label:<9}"), muted),
                    Span::raw(value),
                ]));
                if self.pending.is_none() {
                    hits.push((
                        Rect::new(inner.x, inner.y + i as u16, inner.width, 1).intersection(inner),
                        Act::Input(input),
                    ));
                }
            }
            if !self.status.is_empty() {
                lines.push(Line::from(Span::styled(self.status.as_str(), status_style)));
            }
            let [form, help] = Layout::vertical([
                Constraint::Length(lines.len() as u16 + 1),
                Constraint::Min(0),
            ])
            .areas(inner);
            f.render_widget(Paragraph::new(lines), form);
            f.render_widget(Paragraph::new(Span::styled(
                "Create a key in Miniflux under Settings > API Keys. Use HTTPS when available; HTTP sends the key unencrypted.",
                muted,
            )).wrap(ratatui::widgets::Wrap { trim: true }), help);
            return;
        }
        let [status, body] = Layout::vertical([
            Constraint::Length(u16::from(!self.status.is_empty())),
            Constraint::Min(1),
        ])
        .areas(r);
        if !self.status.is_empty() {
            f.render_widget(
                Paragraph::new(Span::styled(&self.status, status_style)),
                status,
            );
        }
        let (offset, _) = self.offset();
        let page = offset / PAGE_SIZE + 1;
        match self.view {
            View::Feeds => draw_rows(
                f,
                body,
                hits,
                &format!("Feeds · page {page}"),
                &self.feeds,
                if self.status.is_empty() {
                    "No feeds on this page."
                } else {
                    ""
                },
                |feed| Line::from(feed.title.as_str()),
            ),
            View::Entries => {
                let title = self
                    .scope
                    .as_ref()
                    .map_or("All articles", |feed| feed.title.as_str());
                draw_rows(
                    f,
                    body,
                    hits,
                    &format!("{title} · page {page}"),
                    &self.entries,
                    if self.status.is_empty() {
                        "No articles on this page."
                    } else {
                        ""
                    },
                    |entry| {
                        let unread = entry.status == "unread";
                        Line::from(vec![
                            Span::styled(
                                if unread { "• " } else { "  " },
                                Style::new().fg(th().primary),
                            ),
                            Span::raw(entry.title.as_str()),
                            Span::styled(format!("  · {}", entry.feed.title), muted),
                        ])
                    },
                );
            }
            View::Article => {
                let (Some(article), Some(entry)) = (
                    &mut self.article,
                    self.entries.rows.get(self.entries.selected),
                ) else {
                    return;
                };
                let card = App::card(&entry.title);
                let inner = card.inner(body);
                f.render_widget(card, body);
                let [byline, text] =
                    Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(inner);
                let read = if entry.status == "unread" {
                    "Unread"
                } else {
                    "Read"
                };
                f.render_widget(
                    Paragraph::new(Span::styled(
                        format!("{} · {read}", entry.feed.title),
                        muted,
                    )),
                    byline,
                );
                let width = usize::from(text.width).clamp(1, 76);
                if width != article.width {
                    article.lines = article
                        .text
                        .lines()
                        .flat_map(|line| {
                            textwrap::wrap(line, width)
                                .into_iter()
                                .map(|line| line.into_owned())
                        })
                        .collect();
                    article.width = width;
                }
                let height = usize::from(text.height);
                article.bottom = article.lines.len().saturating_sub(height);
                article.scroll = article.scroll.min(article.bottom);
                let lines = article
                    .lines
                    .iter()
                    .skip(article.scroll)
                    .take(height)
                    .map(|line| Line::from(line.as_str()))
                    .collect::<Vec<_>>();
                if article.lines.is_empty() {
                    f.render_widget(Paragraph::new("No text in this article."), text);
                } else {
                    f.render_widget(Paragraph::new(lines), text);
                }
            }
        }
    }
}

fn draw_rows<'a, T>(
    f: &mut Frame,
    area: Rect,
    hits: &mut Vec<(Rect, Act)>,
    title: &str,
    list: &'a Window<T>,
    empty: &str,
    row: impl Fn(&'a T) -> Line<'a>,
) {
    let card = App::card(title);
    let inner = card.inner(area);
    f.render_widget(card, area);
    if list.rows.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(empty, Style::new().fg(th().muted))),
            inner,
        );
        return;
    }
    let height = usize::from(inner.height);
    let top = list.selected.saturating_sub(height.saturating_sub(1));
    for (i, value) in list.rows.iter().enumerate().skip(top).take(height) {
        let rect = Rect::new(inner.x, inner.y + (i - top) as u16, inner.width, 1);
        let mut line = row(value);
        if i == list.selected {
            let style = Style::new().fg(th().on_primary).bg(th().primary);
            for span in &mut line.spans {
                span.style = style;
            }
            f.render_widget(Paragraph::new(line).style(style), rect);
        } else {
            f.render_widget(Paragraph::new(line), rect);
        }
        hits.push((rect, Act::Reader(ReaderAction::Open(i))));
    }
}
