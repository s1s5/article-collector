//! L1 正規化テーブルの行と `metric` の語彙。
//!
//! DDL は `data/02-investor-expectations/05-extraction-design.md` §2.3 / §4.1 / §4.2。
//! 語彙は設計書の表に従い、**勝手に増やさない**。

use serde::{Deserialize, Serialize};

/// `raw_snapshot`。取得したという事実を必ず 1 行残す。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawSnapshot {
    pub id: Option<i64>,
    /// 'zacks' | 'nasdaq_ef' | 'nasdaq_em' | 'stockanalysis' | 'wayback_qae'
    pub source: String,
    /// 正規化前の生シンボル。
    pub ticker: String,
    pub source_url: String,
    /// そのページが示す基準日（'YYYY-MM-DD'）。
    pub as_of: String,
    /// 取得時刻（'YYYY-MM-DD HH:MM:SS'）。
    pub retrieved_at: String,
    pub http_status: i64,
    /// sha256(body)。同一内容の再取得を弾く。
    pub content_hash: String,
    /// L2 のみ。CDX の digest。
    pub wayback_digest: Option<String>,
    /// L2 のみ。CDX のタイムスタンプ（再開時の照合に使う）。
    pub wayback_timestamp: Option<String>,
    /// 生 body の保存先（NULL 可）。
    pub body_path: Option<String>,
    pub parser_version: Option<String>,
    /// 'ok' | 'partial' | 'failed'
    pub parse_status: String,
}

/// `estimate_point`。1 行 = 1 つの数値。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EstimatePoint {
    pub id: Option<i64>,
    pub raw_id: i64,
    pub source: String,
    /// 正規化後のティッカー。
    pub ticker: String,
    /// この推定値が有効だった日付（'YYYY-MM-DD'）。
    pub as_of: String,
    /// 期末日（'YYYY-MM-DD'）。'FY2009' 形式は保存しない。
    pub fiscal_period: String,
    /// 'FY' | 'Q'
    pub period_type: String,
    /// 期末日をティッカーの年度末月から推定したか（2003-2004 のページ）。
    pub fiscal_period_estimated: bool,
    pub metric: Metric,
    /// 0/7/30/60/90。
    pub lag_days: i64,
    pub value: Option<f64>,
    /// 'per_share' | 'currency' | 'count'
    pub unit: String,
    /// 'USD' | 'JPY'
    pub currency: Option<String>,
    /// その行の N（分かる場合）。`eps_n` 行が正で、こちらは利便用のコピー。
    pub num_estimates: Option<i64>,
}

/// `revision_count`。改定件数（2-4 の入力）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevisionCount {
    pub id: Option<i64>,
    pub raw_id: i64,
    pub source: String,
    pub ticker: String,
    pub as_of: String,
    pub fiscal_period: String,
    /// 'FY' | 'Q'。`estimate_point` と同じ理由で一意制約に含める。
    pub period_type: String,
    /// 期末日を推定したか。`estimate_point` と同じ意味。
    pub fiscal_period_estimated: bool,
    /// 7/30/60/90。Nasdaq の「4 週間」は 28 で記録し、Zacks の 30 と混ぜない。
    pub window_days: i64,
    pub up_count: Option<i64>,
    pub down_count: Option<i64>,
}

/// `ticker_identity`。シンボル履歴。
///
/// P2 では書き込む経路がまだ無い（P6 の日本対応で使う）。
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickerIdentity {
    pub source: String,
    /// 'AAPL' / '7203.T'
    pub source_symbol: String,
    /// '7203'
    pub local_code: Option<String>,
    pub isin: Option<String>,
    pub cusip: Option<String>,
    /// 'NASDAQ' | 'NYSE' | 'TSE'
    pub exchange: Option<String>,
    pub company_name: Option<String>,
    pub valid_from: String,
    /// NULL = 現在も有効。
    pub valid_to: Option<String>,
}

/// `split_factor`。1 株 → N 株なら N。
///
/// P2 では書き込む経路がまだ無い（P5 の分割調整で使う）。
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitFactor {
    pub ticker: String,
    pub ex_date: String,
    pub factor: f64,
    pub source: String,
}

/// `estimate_point.metric` の語彙。設計書 §2.3 の表がすべて。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// コンセンサス平均 EPS（per_share）
    EpsMean,
    EpsHigh,
    EpsLow,
    /// Wayback のみ。無い場合は NULL。
    EpsMedian,
    /// 予想人数（count）
    EpsN,
    /// Zacks "Most Recent Consensus"（per_share）
    EpsMostRecent,
    /// 売上コンセンサス（currency）
    RevMean,
    RevHigh,
    RevLow,
    /// 売上の予想人数（count）
    RevN,
    /// 目標株価平均（currency）。stockanalysis のみ。
    TargetPriceMean,
}

impl Metric {
    /// DB に書く文字列。DDL の `metric` 列と 1:1。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EpsMean => "eps_mean",
            Self::EpsHigh => "eps_high",
            Self::EpsLow => "eps_low",
            Self::EpsMedian => "eps_median",
            Self::EpsN => "eps_n",
            Self::EpsMostRecent => "eps_most_recent",
            Self::RevMean => "rev_mean",
            Self::RevHigh => "rev_high",
            Self::RevLow => "rev_low",
            Self::RevN => "rev_n",
            Self::TargetPriceMean => "target_price_mean",
        }
    }
}

impl std::str::FromStr for Metric {
    type Err = String;

    /// DB から読んだ文字列を語彙へ戻す。未知の語彙はエラー（黙って捨てない）。
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "eps_mean" => Ok(Self::EpsMean),
            "eps_high" => Ok(Self::EpsHigh),
            "eps_low" => Ok(Self::EpsLow),
            "eps_median" => Ok(Self::EpsMedian),
            "eps_n" => Ok(Self::EpsN),
            "eps_most_recent" => Ok(Self::EpsMostRecent),
            "rev_mean" => Ok(Self::RevMean),
            "rev_high" => Ok(Self::RevHigh),
            "rev_low" => Ok(Self::RevLow),
            "rev_n" => Ok(Self::RevN),
            "target_price_mean" => Ok(Self::TargetPriceMean),
            other => Err(format!("unknown metric: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    /// 語彙は 11 個で固定。増やすときは設計書の表も更新する。
    const ALL: [Metric; 11] = [
        Metric::EpsMean,
        Metric::EpsHigh,
        Metric::EpsLow,
        Metric::EpsMedian,
        Metric::EpsN,
        Metric::EpsMostRecent,
        Metric::RevMean,
        Metric::RevHigh,
        Metric::RevLow,
        Metric::RevN,
        Metric::TargetPriceMean,
    ];

    #[test]
    fn metric_roundtrips() -> Result<(), String> {
        for metric in ALL {
            let parsed = Metric::from_str(metric.as_str())?;
            assert_eq!(parsed, metric, "{} did not round-trip", metric.as_str());
        }
        Ok(())
    }

    #[test]
    fn metric_serializes_as_snake_case() -> Result<(), String> {
        let text = serde_json::to_string(&Metric::EpsMostRecent).map_err(|e| e.to_string())?;
        assert_eq!(text, "\"eps_most_recent\"");
        assert_eq!(Metric::EpsN.as_str(), "eps_n");
        Ok(())
    }

    #[test]
    fn metric_rejects_unknown_vocabulary() {
        assert!(Metric::from_str("eps_stdev").is_err());
    }

    /// DDL の 1 行を JSON に往復させる。列名と `Option` の扱いを固定する。
    #[test]
    fn rows_roundtrip_through_json() -> Result<(), String> {
        let raw = RawSnapshot {
            id: Some(1),
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            source_url:
                "https://web.archive.org/web/20090103051234id_/finance.yahoo.com/q/ae?s=aapl"
                    .to_owned(),
            as_of: "2009-01-03".to_owned(),
            retrieved_at: "2026-11-09 06:30:00".to_owned(),
            http_status: 200,
            content_hash: "deadbeef".to_owned(),
            wayback_digest: Some("ABC123".to_owned()),
            wayback_timestamp: Some("20090103051234".to_owned()),
            body_path: None,
            parser_version: Some("qae-1".to_owned()),
            parse_status: "ok".to_owned(),
        };
        assert_eq!(roundtrip(&raw)?, raw);

        let point = EstimatePoint {
            id: Some(2),
            raw_id: 1,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            as_of: "2009-01-03".to_owned(),
            fiscal_period: "2009-09-30".to_owned(),
            period_type: "FY".to_owned(),
            fiscal_period_estimated: false,
            metric: Metric::EpsMean,
            lag_days: 90,
            value: Some(7.34),
            unit: "per_share".to_owned(),
            currency: Some("USD".to_owned()),
            num_estimates: Some(32),
        };
        assert_eq!(roundtrip(&point)?, point);

        let revision = RevisionCount {
            id: Some(3),
            raw_id: 1,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            as_of: "2009-01-03".to_owned(),
            fiscal_period: "2009-09-30".to_owned(),
            period_type: "FY".to_owned(),
            fiscal_period_estimated: true,
            window_days: 30,
            up_count: Some(5),
            down_count: None,
        };
        assert_eq!(roundtrip(&revision)?, revision);

        let identity = TickerIdentity {
            source: "wayback_qae".to_owned(),
            source_symbol: "7203.T".to_owned(),
            local_code: Some("7203".to_owned()),
            isin: None,
            cusip: None,
            exchange: Some("TSE".to_owned()),
            company_name: Some("Toyota".to_owned()),
            valid_from: "2003-10-01".to_owned(),
            valid_to: None,
        };
        assert_eq!(roundtrip(&identity)?, identity);

        let split = SplitFactor {
            ticker: "aapl".to_owned(),
            ex_date: "2014-06-09".to_owned(),
            factor: 7.0,
            source: "yahoo".to_owned(),
        };
        assert_eq!(roundtrip(&split)?, split);
        Ok(())
    }

    fn roundtrip<T>(value: &T) -> Result<T, String>
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq,
    {
        let text = serde_json::to_string(value).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }
}
