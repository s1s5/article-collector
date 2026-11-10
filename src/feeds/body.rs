//! 本文の取得と HTML → テキスト抽出。
//!
//! **Crawl4AI には依存しない。** duet3 に crawl4ai が無いため、
//! `reqwest` で直接 GET し `scraper` で本文を抜く。
//!
//! 文字コードは `Content-Type` の charset を見て `reqwest` にデコードさせる
//! （`text_with_charset` はヘッダの charset を優先する）。ヘッダに charset が
//! 無ければ UTF-8 とみなす。

use scraper::{ElementRef, Html, Node, Selector};

use crate::feeds::config::GlobalCfg;
use crate::feeds::rss::header_charset;

/// これ未満しか取れなければ「本文抽出に失敗した」とみなす。
pub const MIN_TEXT_CHARS: usize = 100;

/// 置換文字（U+FFFD）がこの割合を超えたら文字化けと判断して捨てる。
const MAX_REPLACEMENT_RATIO: f64 = 0.01;

#[derive(Debug)]
pub struct BodyDoc {
    pub text: String,
    pub charset: String,
}

#[derive(Debug)]
pub struct BodyError {
    /// `body_status` に載せる短いコード（`http404` / `not_html` など）。
    pub code: String,
    pub message: String,
}

impl BodyError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// 1 ページ取得して本文テキストを返す。
pub async fn fetch_text(
    client: &reqwest::Client,
    url: &str,
    cfg: &GlobalCfg,
) -> Result<BodyDoc, BodyError> {
    let resp = client
        .get(url)
        .header(
            reqwest::header::ACCEPT,
            "text/html, application/xhtml+xml;q=0.9, text/plain;q=0.8, */*;q=0.1",
        )
        .header(reqwest::header::ACCEPT_LANGUAGE, "ja, en;q=0.8")
        .send()
        .await
        .map_err(|e| BodyError::new("transport", e.to_string()))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(BodyError::new(
            format!("http{}", status.as_u16()),
            status.to_string(),
        ));
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !content_type.is_empty() && !is_html(&content_type) {
        return Err(BodyError::new("not_html", content_type));
    }

    let charset = header_charset(&resp).unwrap_or_else(|| "utf-8".to_owned());
    let html = resp
        .text_with_charset(&charset)
        .await
        .map_err(|e| BodyError::new("transport", e.to_string()))?;

    if html.is_empty() {
        return Err(BodyError::new("empty", "empty response body"));
    }
    let mojibake = replacement_ratio(&html);
    if mojibake > MAX_REPLACEMENT_RATIO {
        return Err(BodyError::new(
            "charset",
            format!("{:.1}% replacement chars with charset {charset}", mojibake * 100.0),
        ));
    }

    let html = truncate_at_boundary(&html, cfg.max_html_bytes);
    let text = extract(html, cfg.max_text_chars);
    let chars = text.chars().count();
    if chars < MIN_TEXT_CHARS {
        return Err(BodyError::new("empty", format!("only {chars} chars")));
    }

    Ok(BodyDoc { text, charset })
}

fn is_html(content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.starts_with("text/html") || ct.starts_with("application/xhtml") || ct.starts_with("text/plain")
}

fn replacement_ratio(text: &str) -> f64 {
    let total = text.chars().count();
    if total == 0 {
        return 0.0;
    }
    let bad = text.chars().filter(|c| *c == '\u{FFFD}').count();
    bad as f64 / total as f64
}

fn truncate_at_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// HTML から本文テキストを抜く。
///
/// 1. `<script>/<style>/<nav>/<header>/<footer>` の中身は読まない
/// 2. `<article>`（複数あれば最も長いもの）→ `<main>` → `<body>` の順に選ぶ
/// 3. ブロック要素の境目で改行し、空白を畳む
pub fn extract(html: &str, max_chars: usize) -> String {
    let document = Html::parse_document(html);
    let root = pick_container(&document);
    let mut raw = String::new();
    for node in root.descendants() {
        // 自身または祖先が script/style/nav/header/footer なら読まない。
        // `scraper` は要素の削除 API を公開していないので、木を書き換えずに
        // 祖先をたどって判定する（深さは高々数十なので十分速い）。
        let mut cursor = Some(node);
        let mut junk = false;
        while let Some(current) = cursor {
            if let Node::Element(element) = current.value()
                && is_junk_element(element.name())
            {
                junk = true;
                break;
            }
            cursor = current.parent();
        }
        if junk {
            continue;
        }
        match node.value() {
            Node::Text(text) => raw.push_str(text),
            Node::Element(element) if is_block(element.name()) => raw.push('\n'),
            _ => {}
        }
    }

    let text = normalize_text(&raw);
    text.chars().take(max_chars).collect()
}

fn is_junk_element(name: &str) -> bool {
    matches!(name, "script" | "style" | "nav" | "header" | "footer")
}

fn pick_container(document: &Html) -> ElementRef<'_> {
    for selector in ["article", "main", "[role=main]", "body"] {
        let selector = Selector::parse(selector).expect("static selector is valid");
        let best = document
            .select(&selector)
            .max_by_key(|element| element.text().map(|t| t.trim().len()).sum::<usize>());
        if let Some(element) = best {
            return element;
        }
    }
    document.root_element()
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "br"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "td"
            | "th"
            | "table"
            | "section"
            | "article"
            | "blockquote"
            | "pre"
            | "dd"
            | "dt"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    )
}

/// 行ごとに空白を畳み、空行を落とす。
fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&collapsed);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::config::GlobalCfg;

    fn page(article: &str) -> String {
        format!(
            r#"<html><head><title>T</title><style>.x{{}}</style></head>
<body>
<header><nav>ナビ</nav></header>
<main>
<article><h1>見出し</h1>{article}</article>
<aside>広告</aside>
</main>
<footer>フッタ</footer>
<script>var x = 1;</script>
</body></html>"#
        )
    }

    #[test]
    fn extracts_article_without_scripts_or_nav() {
        let html = page("<p>本文の一段落です。</p><p>二段落目です。</p>");
        let text = extract(&html, 20_000);
        assert!(text.contains("見出し"), "{text}");
        assert!(text.contains("本文の一段落です。"), "{text}");
        assert!(text.contains("二段落目です。"), "{text}");
        assert!(!text.contains("ナビ"), "nav must be removed: {text}");
        assert!(!text.contains("フッタ"), "footer must be removed: {text}");
        assert!(!text.contains("var x"), "script must be removed: {text}");
        // 段落は別の行になる
        assert!(text.lines().count() >= 3, "{text}");
    }

    #[test]
    fn falls_back_to_body_when_no_article() {
        let html = "<html><body><div>本文だけのページ</div></body></html>";
        let text = extract(html, 20_000);
        assert!(text.contains("本文だけのページ"), "{text}");
    }

    #[test]
    fn picks_longest_article() {
        let html = r#"<html><body>
<article><p>短い</p></article>
<article><p>長い記事の本文。長い記事の本文。長い記事の本文。長い記事の本文。</p></article>
</body></html>"#;
        let text = extract(html, 20_000);
        assert!(text.contains("長い記事の本文"), "{text}");
        assert!(!text.starts_with("短い"), "{text}");
    }

    #[test]
    fn respects_max_chars() {
        let html = page(&"<p>あ</p>".repeat(500));
        let text = extract(&html, 50);
        assert_eq!(text.chars().count(), 50);
    }

    #[test]
    fn truncates_on_char_boundary() {
        let text = "あいうえお";
        // 「あ」は 3 バイト。4 バイト目は境界ではないので 3 に丸める。
        assert_eq!(truncate_at_boundary(text, 4), "あ");
        assert_eq!(truncate_at_boundary(text, 3), "あ");
        assert_eq!(truncate_at_boundary(text, 100), text);
    }

    #[test]
    fn normalizes_whitespace_and_drops_blank_lines() {
        assert_eq!(normalize_text(" a  b \n\n\n c\u{3000}d \n"), "a b\nc d");
    }

    #[test]
    fn detects_mojibake() {
        assert!(replacement_ratio("正常な日本語") < 0.01);
        assert!(replacement_ratio("\u{FFFD}\u{FFFD}ab") > 0.01);
    }

    #[test]
    fn html_content_type_check() {
        assert!(is_html("text/html; charset=UTF-8"));
        assert!(is_html("application/xhtml+xml"));
        assert!(!is_html("application/pdf"));
    }

    #[test]
    fn default_limits_are_the_plan_values() {
        let cfg = GlobalCfg::default();
        assert_eq!(cfg.max_html_bytes, 512_000);
        assert_eq!(cfg.max_text_chars, 20_000);
    }

    /// `Content-Type` の charset に従ってデコードすることを実測で確かめる。
    /// ローカルに 1 回だけ応答するサーバを立てるのでネットワークは使わない。
    #[tokio::test]
    async fn decodes_shift_jis_by_content_type() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // "日本語の本文です。"（Shift_JIS）
        const SENTENCE: &[u8] = b"\x93\xfa\x96\x7b\x8c\xea\x82\xcc\x96\x7b\x95\xb6\x82\xc5\x82\xb7\x81\x42";
        let mut body = b"<html><body><article><p>".to_vec();
        for _ in 0..20 {
            body.extend_from_slice(SENTENCE);
        }
        body.extend_from_slice(b"</p></article></body></html>");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=Shift_JIS\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });

        let cfg = GlobalCfg::default();
        let client = reqwest::Client::new();
        let doc = fetch_text(&client, &format!("http://{addr}/"), &cfg)
            .await
            .expect("decodes");
        assert_eq!(doc.charset, "shift_jis");
        assert!(doc.text.contains("日本語の本文です。"), "{}", doc.text);
        assert!(!doc.text.contains('\u{FFFD}'), "mojibake: {}", doc.text);
    }
}
