use std::cell::RefCell;
use std::time::{Duration, Instant};

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};

const MAX_LINKS: usize = 100;
const MAX_PARSE_TIME: Duration = Duration::from_secs(2);

/// The part of a web page worth showing to a model.
#[derive(Debug, Default)]
pub struct ReadablePage {
    pub title: String,
    pub text: String,
    /// Link label and `href` as written in the page.
    pub links: Vec<(String, String)>,
}

/// Extract text and links from HTML, preferring the main content and leaving
/// out scripts, styles and navigation. It reads tags in order without building
/// a tree and stops at a deadline, because a hostile page can make a full HTML
/// parser run for minutes.
pub fn readable_page(html: &str) -> ReadablePage {
    let tokenizer = Tokenizer::new(Reader::default(), TokenizerOpts::default());
    let input = BufferQueue::default();
    let started = Instant::now();
    let mut rest = html;
    while !rest.is_empty() && started.elapsed() < MAX_PARSE_TIME {
        let mut end = rest.len().min(4096);
        while !rest.is_char_boundary(end) {
            end += 1;
        }
        input.push_back(StrTendril::from(&rest[..end]));
        let _ = tokenizer.feed(&input);
        rest = &rest[end..];
    }
    tokenizer.end();
    tokenizer.sink.state.into_inner().finish()
}

#[derive(Default)]
struct Reader {
    state: RefCell<ReaderState>,
}

#[derive(Default)]
struct ReaderState {
    title: String,
    raw: String,
    /// Label, `href` and the position in `raw` where the link starts.
    links: Vec<(String, String, usize)>,
    link: Option<(Option<String>, usize)>,
    title_start: Option<usize>,
    main_start: Option<usize>,
    main_end: Option<usize>,
    /// Element being left out and how many of that name are open.
    skipping: Option<(String, usize)>,
}

impl TokenSink for Reader {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        let mut state = self.state.borrow_mut();
        match token {
            Token::CharacterTokens(text) if state.skipping.is_none() => state.raw.push_str(&text),
            Token::TagToken(tag) => {
                state.tag(&tag);
                if tag.kind == TagKind::StartTag {
                    return match &*tag.name {
                        "script" => TokenSinkResult::RawData(RawKind::ScriptData),
                        "style" => TokenSinkResult::RawData(RawKind::Rawtext),
                        "title" | "textarea" => TokenSinkResult::RawData(RawKind::Rcdata),
                        _ => TokenSinkResult::Continue,
                    };
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

impl ReaderState {
    fn tag(&mut self, tag: &Tag) {
        let name = &*tag.name;
        let open = tag.kind == TagKind::StartTag;
        if let Some((skipped, depth)) = &mut self.skipping {
            if skipped == name && !tag.self_closing {
                *depth = if open { *depth + 1 } else { *depth - 1 };
                if *depth == 0 {
                    self.skipping = None;
                }
            }
            return;
        }
        match name {
            "script" | "style" | "noscript" | "template" | "svg" | "nav" => {
                if open && !tag.self_closing {
                    self.skipping = Some((name.to_string(), 1));
                }
            }
            "title" if open => self.title_start = Some(self.raw.len()),
            "title" => {
                if let Some(start) = self.title_start.take() {
                    if self.title.is_empty() {
                        self.title = tidy(&self.raw[start..]);
                    }
                    self.raw.truncate(start);
                }
            }
            "main" => {
                self.raw.push('\n');
                let edge = if open {
                    &mut self.main_start
                } else {
                    &mut self.main_end
                };
                edge.get_or_insert(self.raw.len());
            }
            "a" if open => {
                let attribute = |name: &str| {
                    tag.attrs
                        .iter()
                        .find(|attribute| &*attribute.name.local == name)
                        .map(|attribute| attribute.value.trim().to_string())
                };
                // hreflang marks links to the same page in other languages.
                let href = attribute("href").filter(|_| attribute("hreflang").is_none());
                self.link = Some((href, self.raw.len()));
            }
            "a" => {
                let Some((href, start)) = self.link.take() else {
                    return;
                };
                match href {
                    Some(href) if self.links.len() < MAX_LINKS => {
                        let label = tidy(&self.raw[start..]).replace('\n', " ");
                        if !label.is_empty() && !href.is_empty() {
                            self.links.push((label, href, start));
                        }
                    }
                    Some(_) => {}
                    None => self.raw.truncate(start),
                }
            }
            "abbr" | "b" | "bdi" | "code" | "em" | "font" | "i" | "mark" | "s" | "small"
            | "span" | "strong" | "sub" | "sup" | "time" | "u" | "wbr" => {}
            "td" | "th" => self.raw.push(' '),
            _ => self.raw.push('\n'),
        }
    }

    fn finish(self) -> ReadablePage {
        let mut range = 0..self.raw.len();
        let mut text = String::new();
        if let Some(start) = self.main_start {
            let end = self.main_end.filter(|end| *end >= start);
            let main = start..end.unwrap_or(self.raw.len());
            text = tidy(&self.raw[main.clone()]);
            range = main;
        }
        // A near-empty <main> is usually filled in by a script.
        if text.chars().count() < 200 {
            range = 0..self.raw.len();
            text = tidy(&self.raw);
        }
        let links = self
            .links
            .into_iter()
            .filter(|(_, _, position)| range.contains(position))
            .map(|(label, href, _)| (label, href))
            .collect();
        ReadablePage {
            title: self.title,
            text,
            links,
        }
    }
}

fn tidy(raw: &str) -> String {
    raw.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::readable_page;

    #[test]
    fn page_text_skips_scripts_and_navigation() {
        let page = readable_page(
            "<html><head><title>A &amp; B</title><style>p{}</style></head><body>\
             <nav><a href='/menu'>Menu</a></nav><script>var hidden = 1;</script>\
             <h1>Head</h1><p>One <b>bo</b>ld   word</p><table><tr><td>1</td><td>2</td></tr></table>\
             <a hreflang='fr' href='/fr'>Français</a>\
             <p><a href='/next'>Next page</a></p></body></html>",
        );
        assert_eq!(page.title, "A & B");
        assert_eq!(page.text, "Head\nOne bold word\n1 2\nNext page");
        assert!(page
            .links
            .contains(&("Next page".to_string(), "/next".to_string())));
        assert!(!page.links.iter().any(|(label, _)| label == "Menu"));
    }

    #[test]
    fn page_text_prefers_the_main_content() {
        let body = "word ".repeat(60);
        let page = readable_page(&format!("<body><p>Sidebar</p><main>{body}</main></body>"));
        assert!(page.text.starts_with("word"));
        assert!(!page.text.contains("Sidebar"));
        let page = readable_page("<body><p>Article</p><main></main></body>");
        assert_eq!(page.text, "Article");
    }

    #[test]
    fn hostile_pages_are_read_quickly() {
        for page in [
            format!("{}deep", "<div>".repeat(400_000)),
            format!("{}deep", "<b x=1><p>".repeat(200_000)),
            format!(
                "<a {}>deep</a>",
                (0..200_000).map(|n| format!("a{n} ")).collect::<String>()
            ),
        ] {
            let started = std::time::Instant::now();
            readable_page(&page);
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
        }
        let page = readable_page(&format!("{}deep", "<div>".repeat(1_000)));
        assert_eq!(page.text, "deep");
    }
}
