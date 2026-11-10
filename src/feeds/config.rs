//! `feeds.toml` の型と読み込み。
//!
//! `config.toml`（`crate::config`）とは完全に独立している。
//! 既存の `Config` は `deny_unknown_fields` なので、`[feeds]` を
//! あちらへ足すと既存コマンドが起動時に落ちる。分けておく。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// 既定のフィード一覧ファイル。リポジトリ直下からの相対パス。
pub const DEFAULT_PATH: &str = "feeds.toml";

/// `feeds.toml` 全体。`[feeds]` が全体設定、`[[feed]]` が個別フィード。
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedsCfg {
    pub feeds: GlobalCfg,
    #[serde(rename = "feed")]
    pub feed: Vec<FeedEntry>,
}

/// `[feeds]` テーブル。待機時間・上限・出力先。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GlobalCfg {
    pub data_dir: String,
    pub user_agent: String,
    pub timeout_sec: u64,
    pub max_html_bytes: usize,
    pub max_text_chars: usize,
    pub feed_interval_ms: u64,
    pub body_interval_ms: u64,
    pub jitter_percent: u32,
    pub body_limit: usize,
    pub state_retention_days: u32,
}

/// `[[feed]]` 1 本。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedEntry {
    pub name: String,
    pub url: String,
    pub lang: String,
    pub tags: Vec<String>,
    pub enabled: bool,
    pub body: bool,
    /// 1 回の取得で採用する先頭からの件数。0 で無制限。
    /// 300 件返すフィード（The Economist など）で初回の backlog を抑える。
    pub max_items: usize,
}

impl Default for GlobalCfg {
    fn default() -> Self {
        Self {
            data_dir: "data/feeds".to_owned(),
            user_agent: "article-collector/0.1 (+https://github.com/s1s5/article-collector)"
                .to_owned(),
            timeout_sec: 20,
            max_html_bytes: 512_000,
            max_text_chars: 20_000,
            feed_interval_ms: 5_000,
            body_interval_ms: 4_000,
            jitter_percent: 30,
            body_limit: 40,
            state_retention_days: 90,
        }
    }
}

impl Default for FeedEntry {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            lang: "ja".to_owned(),
            tags: Vec::new(),
            enabled: true,
            body: true,
            max_items: 50,
        }
    }
}

impl FeedsCfg {
    /// `enabled = true` のフィードだけを宣言順に返す。
    pub fn enabled(&self) -> impl Iterator<Item = &FeedEntry> {
        self.feed.iter().filter(|f| f.enabled)
    }

    /// 出力ルート。
    pub fn data_dir(&self) -> PathBuf {
        PathBuf::from(&self.feeds.data_dir)
    }

    /// 名前の重複・URL の形・空名を弾く。**設定ミスを起動時に落とす**ため。
    pub fn validate(&self) -> Result<(), String> {
        if self.feeds.jitter_percent > 100 {
            return Err(format!(
                "feeds.jitter_percent must be <= 100: {}",
                self.feeds.jitter_percent
            ));
        }
        if self.feeds.data_dir.trim().is_empty() {
            return Err("feeds.data_dir is empty".to_owned());
        }

        let mut names = BTreeSet::new();
        for (i, feed) in self.feed.iter().enumerate() {
            let label = if feed.name.is_empty() {
                format!("feed #{}", i + 1)
            } else {
                format!("feed `{}`", feed.name)
            };
            if feed.name.trim().is_empty() {
                return Err(format!("{label}: name is empty"));
            }
            if !names.insert(feed.name.as_str()) {
                return Err(format!("{label}: duplicate name"));
            }
            if !(feed.url.starts_with("http://") || feed.url.starts_with("https://")) {
                return Err(format!("{label}: url must start with http:// or https://"));
            }
            if feed.lang.trim().is_empty() {
                return Err(format!("{label}: lang is empty"));
            }
        }
        Ok(())
    }
}

/// `feeds.toml` を読む。存在しなければエラー（既定のフィード一覧は持たない）。
pub fn load(path: &Path) -> Result<FeedsCfg, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let cfg: FeedsCfg =
        toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    cfg.validate()?;
    Ok(cfg)
}

/// リポジトリ直下の `feeds.toml` を読む。
pub fn load_default() -> Result<FeedsCfg, String> {
    load(Path::new(DEFAULT_PATH))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[feeds]
data_dir = "tmp/feeds"
body_limit = 7
jitter_percent = 10

[[feed]]
name = "A"
url = "https://example.com/a.xml"
tags = ["jp"]

[[feed]]
name = "B"
url = "https://example.com/b.xml"
enabled = false
body = false
"#;

    #[test]
    fn parses_sample() -> Result<(), String> {
        let cfg: FeedsCfg = toml::from_str(SAMPLE).map_err(|e| e.to_string())?;
        cfg.validate()?;
        assert_eq!(cfg.feeds.data_dir, "tmp/feeds");
        assert_eq!(cfg.feeds.body_limit, 7);
        assert_eq!(cfg.feeds.jitter_percent, 10);
        // 指定の無いキーは既定で埋まる
        assert_eq!(cfg.feeds.body_interval_ms, 4_000);
        assert_eq!(cfg.feed.len(), 2);
        assert_eq!(cfg.feed[0].lang, "ja");
        assert!(cfg.feed[0].enabled);
        assert!(!cfg.feed[1].enabled);
        assert!(!cfg.feed[1].body);
        assert_eq!(cfg.enabled().count(), 1);
        Ok(())
    }

    #[test]
    fn rejects_unknown_key() {
        let text = "[feeds]\nnope = 1\n";
        assert!(toml::from_str::<FeedsCfg>(text).is_err());
    }

    #[test]
    fn rejects_duplicate_names() {
        let text = r#"
[[feed]]
name = "A"
url = "https://example.com/a.xml"

[[feed]]
name = "A"
url = "https://example.com/b.xml"
"#;
        let cfg: FeedsCfg = toml::from_str(text).expect("parses");
        let err = cfg.validate().expect_err("duplicate must fail");
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn rejects_bad_url_and_empty_name() {
        let mut cfg = FeedsCfg::default();
        cfg.feed.push(FeedEntry {
            name: "A".to_owned(),
            url: "ftp://example.com/a".to_owned(),
            ..FeedEntry::default()
        });
        assert!(cfg.validate().is_err());

        cfg.feed[0].url = "https://example.com/a".to_owned();
        cfg.feed[0].name.clear();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn empty_feed_list_is_valid() {
        assert!(FeedsCfg::default().validate().is_ok());
    }
}
