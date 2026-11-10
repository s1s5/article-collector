//! RSS/Atom の取得と `FeedItem` への写像。
//!
//! パースは `feed-rs`（純 Rust）。C 依存を持たないので duet3 の
//! zigbuild 構成を変えない。

use chrono::{DateTime, Local, Utc};
use scraper::{Html, Node};
use sha2::{Digest, Sha256};

use crate::feeds::config::FeedEntry;

/// 1 フィードの生サイズ上限。壊れた・巨大な応答でメモリを食わないため。
const MAX_FEED_BYTES: usize = 8 * 1024 * 1024;
/// `summary` に残す文字数。items.jsonl を膨らませない。
const MAX_SUMMARY_CHARS: usize = 400;

#[derive(Debug, Clone)]
pub struct FeedItem {
    pub key: String,
    pub title: String,
    pub url: String,
    pub published: Option<DateTime<Utc>>,
    pub summary: String,
}

#[derive(Debug)]
pub struct ParsedFeed {
    pub items: Vec<FeedItem>,
    pub bytes: usize,
    /// `Content-Type` の charset（無ければ `-`）。表示用。
    pub charset: String,
}

/// フィードを 1 回 GET してパースする。
pub async fn fetch(client: &reqwest::Client, feed: &FeedEntry) -> Result<ParsedFeed, String> {
    let resp = client
        .get(&feed.url)
        .header(
            reqwest::header::ACCEPT,
            "application/rss+xml, application/atom+xml, application/xml;q=0.9, */*;q=0.5",
        )
        .send()
        .await
        .map_err(|e| format!("transport: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!("http {}", status.as_u16()));
    }
    let charset = header_charset(&resp).unwrap_or_else(|| "-".to_owned());
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("read body: {e}"))?;
    if bytes.len() > MAX_FEED_BYTES {
        return Err(format!("feed too large: {} bytes", bytes.len()));
    }

    let mut items = parse_bytes(&bytes)?;
    // 先頭（新しい順）から `max_items` 件だけ扱う。巨大フィードの backlog を防ぐ。
    if feed.max_items > 0 {
        items.truncate(feed.max_items);
    }
    Ok(ParsedFeed {
        items,
        bytes: bytes.len(),
        charset,
    })
}

/// バイト列をパースする。ネットワーク無しでテストできるよう分離してある。
pub fn parse_bytes(bytes: &[u8]) -> Result<Vec<FeedItem>, String> {
    let feed = feed_rs::parser::parse(bytes).map_err(|e| format!("parse: {e}"))?;
    let mut items = Vec::with_capacity(feed.entries.len());

    for entry in feed.entries {
        let Some(url) = entry_url(&entry) else {
            // URL の無い項目は本文も開けないので捨てる。
            continue;
        };
        let title = entry
            .title
            .as_ref()
            .map(|t| collapse_ws(&t.content))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let summary = entry
            .summary
            .as_ref()
            .map(|t| plain_text(&t.content))
            .or_else(|| entry.content.as_ref().and_then(|c| c.body.as_deref()).map(plain_text))
            .unwrap_or_default();

        items.push(FeedItem {
            key: item_key(&normalize_url(&url)),
            title,
            url,
            published: entry.published.or(entry.updated),
            summary: truncate_chars(&summary, MAX_SUMMARY_CHARS),
        });
    }
    Ok(items)
}

/// 項目の URL。`rel="self"`（フィード自身）を避け、alternate か先頭を使う。
fn entry_url(entry: &feed_rs::model::Entry) -> Option<String> {
    entry
        .links
        .iter()
        .find(|l| matches!(l.rel.as_deref(), None | Some("alternate")))
        .or_else(|| entry.links.first())
        .map(|l| l.href.trim().to_owned())
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
}

/// 重複判定キー。正規化した URL の SHA-256。
pub fn item_key(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    format!("sha256:{hex}")
}

/// `sha256:<64 hex>` からファイル名用の先頭 16 文字を取り出す。
pub fn short_key(key: &str) -> &str {
    let hex = key.strip_prefix("sha256:").unwrap_or(key);
    &hex[..hex.len().min(16)]
}

/// 取得時刻をローカル時刻の RFC3339 にする（例 `2026-11-10T08:40:12+09:00`）。
pub fn format_local(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Local).to_rfc3339()
}

/// 現在時刻（ローカル）の RFC3339。
pub fn now_local() -> String {
    Local::now().to_rfc3339()
}

/// 今日の日付（ローカル、`YYYY-MM-DD`）。
pub fn today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// 重複判定用に URL を正規化する。
///
/// - `#fragment` を落とす
/// - `utm_*` クエリを落とす
/// - 末尾の `/` を落とす
/// - scheme と host を小文字化する（path は大文字小文字を区別するため触らない）
pub fn normalize_url(raw: &str) -> String {
    let without_fragment = raw.trim().split('#').next().unwrap_or_default();
    let (base, query) = match without_fragment.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (without_fragment, None),
    };

    let mut url = base.to_owned();
    if let Some(query) = query {
        let kept: Vec<&str> = query
            .split('&')
            .filter(|p| !p.is_empty() && !is_tracking_param(p))
            .collect();
        if !kept.is_empty() {
            url.push('?');
            url.push_str(&kept.join("&"));
        }
    }

    while url.ends_with('/') {
        url.pop();
    }
    lower_origin(&url)
}

fn is_tracking_param(param: &str) -> bool {
    let key = param.split('=').next().unwrap_or_default();
    key.to_ascii_lowercase().starts_with("utm_")
}

fn lower_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        rest[..end].to_ascii_lowercase(),
        &rest[end..]
    )
}

/// HTML 断片からタグを落として 1 行のテキストにする。
fn plain_text(html: &str) -> String {
    let fragment = Html::parse_fragment(html);
    let mut out = String::new();
    for node in fragment.tree.nodes() {
        if let Node::Text(text) = node.value() {
            out.push_str(text);
            out.push(' ');
        }
    }
    collapse_ws(&out)
}

/// 空白（全角空白を含む）を 1 つに畳み、前後を落とす。
pub fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars().take(max).collect()
}

/// `Content-Type` ヘッダの charset を小文字で返す。
pub fn header_charset(resp: &reqwest::Response) -> Option<String> {
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)?
        .to_str()
        .ok()?;
    charset_of(ct)
}

/// `text/html; charset=UTF-8` から `utf-8` を取り出す。
pub fn charset_of(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("charset") {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_ascii_lowercase());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS2: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
<title>Example</title>
<link>https://example.com/</link>
<item>
  <title>一つ目</title>
  <link>https://example.com/a/?utm_source=rss#top</link>
  <guid isPermaLink="false">guid-1</guid>
  <pubDate>Mon, 10 Nov 2026 00:00:00 +0900</pubDate>
  <description>&lt;p&gt;要約&lt;b&gt;です&lt;/b&gt;&lt;/p&gt;</description>
</item>
<item>
  <title>URL なし</title>
  <guid isPermaLink="false">guid-2</guid>
</item>
</channel></rss>"#;

    #[test]
    fn parses_rss2_and_skips_items_without_url() {
        let items = parse_bytes(RSS2.as_bytes()).expect("parses");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "一つ目");
        assert_eq!(items[0].url, "https://example.com/a/?utm_source=rss#top");
        assert_eq!(items[0].key, item_key("https://example.com/a"));
        assert_eq!(items[0].summary, "要約 です");
        assert!(items[0].published.is_some());
    }

    #[test]
    fn parses_atom() {
        let atom = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Atom</title>
  <id>urn:example</id>
  <entry>
    <title>記事</title>
    <id>urn:entry:1</id>
    <link rel="alternate" href="https://example.com/entry/1"/>
    <updated>2026-11-10T01:02:03Z</updated>
    <summary type="html">&lt;p&gt;本文&lt;/p&gt;</summary>
  </entry>
</feed>"#;
        let items = parse_bytes(atom.as_bytes()).expect("parses");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://example.com/entry/1");
        assert_eq!(items[0].summary, "本文");
    }

    #[test]
    fn normalizes_tracking_fragment_and_trailing_slash() {
        assert_eq!(
            normalize_url("https://Example.COM/a/b/?utm_source=x&utm_medium=y#frag"),
            "https://example.com/a/b"
        );
        assert_eq!(
            normalize_url("https://example.com/a/?id=3&utm_campaign=z"),
            "https://example.com/a/?id=3"
        );
        // path の大文字小文字は保つ
        assert_eq!(
            normalize_url("https://example.com/A/B"),
            "https://example.com/A/B"
        );
    }

    #[test]
    fn short_key_is_16_hex() {
        let key = item_key("https://example.com/");
        assert_eq!(key.len(), "sha256:".len() + 64);
        assert_eq!(short_key(&key).len(), 16);
    }

    #[test]
    fn charset_is_extracted() {
        assert_eq!(
            charset_of("text/html; charset=UTF-8").as_deref(),
            Some("utf-8")
        );
        assert_eq!(
            charset_of("text/html; charset=\"Shift_JIS\"").as_deref(),
            Some("shift_jis")
        );
        assert_eq!(charset_of("text/html"), None);
    }

    #[test]
    fn collapse_ws_handles_full_width_space() {
        assert_eq!(collapse_ws("  a\u{3000}b \n c "), "a b c");
    }
}
