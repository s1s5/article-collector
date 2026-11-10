//! `data/feeds/state.json` の読み書きと剪定。
//!
//! - `seen`: 取得済みキー（二重追記を防ぐ）。`body` は本文取得済みか。
//! - `pending`: 本文待ちキュー。`fetch` が積み、`body` が先頭から消化する。
//! - `last_run`: 直近の実行結果（監視用）。
//!
//! 書き込みは `store::write_atomic` 経由（部分書き込みを残さない）。

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::store;

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    #[serde(default)]
    pub seen: BTreeMap<String, Seen>,
    #[serde(default)]
    pub pending: Vec<Pending>,
    #[serde(default)]
    pub last_run: BTreeMap<String, RunInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Seen {
    pub first_seen: String,
    /// 本文を取得済み（または本文不要のフィード）なら true。
    pub body: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub key: String,
    pub feed: String,
    pub lang: String,
    pub tags: Vec<String>,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub published: Option<String>,
    pub summary: String,
    /// 追記先の日次ディレクトリ（`YYYY-MM-DD`）。
    pub day: String,
    pub added_at: String,
    #[serde(default)]
    pub attempts: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunInfo {
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub feeds: usize,
    #[serde(default)]
    pub new_items: usize,
    #[serde(default)]
    pub bodies: usize,
    #[serde(default)]
    pub failed: usize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: VERSION,
            seen: BTreeMap::new(),
            pending: Vec::new(),
            last_run: BTreeMap::new(),
        }
    }
}

impl State {
    /// 読む。無ければ空の状態。**壊れていたらエラー**（黙って作り直すと
    /// 全記事を新規扱いして items.jsonl が重複する）。
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("parse {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        text.push('\n');
        store::write_atomic(path, text.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// `retention_days` より古い既読キーと本文待ちを落とす。
    ///
    /// 時刻が読めない項目も落とす（保持期間を判定できないため）。
    pub fn prune(&mut self, retention_days: u32, now: DateTime<Utc>) {
        let cutoff = now - Duration::days(i64::from(retention_days));
        self.seen
            .retain(|_, seen| parse_ts(&seen.first_seen).is_some_and(|t| t >= cutoff));
        self.pending
            .retain(|p| parse_ts(&p.added_at).is_some_and(|t| t >= cutoff));
    }
}

fn parse_ts(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with(seen_at: &str, pending_at: &str) -> State {
        let mut state = State::default();
        state.seen.insert(
            "sha256:a".to_owned(),
            Seen {
                first_seen: seen_at.to_owned(),
                body: true,
            },
        );
        state.pending.push(Pending {
            key: "sha256:b".to_owned(),
            feed: "f".to_owned(),
            lang: "ja".to_owned(),
            tags: vec![],
            title: "t".to_owned(),
            url: "https://example.com/".to_owned(),
            published: None,
            summary: String::new(),
            day: "2026-11-10".to_owned(),
            added_at: pending_at.to_owned(),
            attempts: 0,
        });
        state
    }

    #[test]
    fn missing_file_is_empty_state() {
        let path = std::env::temp_dir().join("ac-feeds-state-missing.json");
        let _ = std::fs::remove_file(&path);
        let state = State::load(&path).expect("load");
        assert!(state.seen.is_empty());
        assert!(state.pending.is_empty());
        assert_eq!(state.version, VERSION);
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("ac-feeds-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        let mut state = State::default();
        state.seen.insert(
            "sha256:x".to_owned(),
            Seen {
                first_seen: "2026-11-10T00:00:00+09:00".to_owned(),
                body: false,
            },
        );
        state.save(&path).expect("save");

        let loaded = State::load(&path).expect("load");
        assert_eq!(loaded.seen.len(), 1);
        assert!(!loaded.seen["sha256:x"].body);

        // tmp を残さない
        let leftovers = std::fs::read_dir(&dir)
            .expect("dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_file_is_an_error() {
        let path = std::env::temp_dir().join(format!("ac-feeds-broken-{}", std::process::id()));
        std::fs::write(&path, "{not json").expect("write");
        assert!(State::load(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn prune_drops_only_expired_entries() {
        let now = DateTime::parse_from_rfc3339("2026-11-10T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut state = state_with("2026-11-09T00:00:00Z", "2026-06-01T00:00:00Z");
        state.prune(90, now);
        assert_eq!(state.seen.len(), 1, "recent seen must stay");
        assert!(state.pending.is_empty(), "old pending must go");

        let mut state = state_with("2026-01-01T00:00:00Z", "2026-11-09T00:00:00Z");
        state.prune(90, now);
        assert!(state.seen.is_empty(), "old seen must go");
        assert_eq!(state.pending.len(), 1, "recent pending must stay");
    }

    #[test]
    fn prune_drops_unparsable_timestamps() {
        let now = Utc::now();
        let mut state = state_with("nonsense", "nonsense");
        state.prune(90, now);
        assert!(state.seen.is_empty());
        assert!(state.pending.is_empty());
    }
}
