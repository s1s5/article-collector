#!/usr/bin/env python3
"""Measure whether the collected corpus contains market-psychology-moving information.

Read-only over data/. Writes JSON to stdout (and optional --out path).
"""
import argparse
import glob
import json
import os
import re
import statistics
import urllib.parse
from collections import Counter, defaultdict

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, "data")

# ---------------------------------------------------------------- loading
def units():
    out = []
    for p in sorted(glob.glob(os.path.join(DATA, "*", "*", "*", "news.json"))):
        parts = p.split(os.sep)
        year, month, lang = parts[-4], parts[-3], parts[-2]
        with open(p, encoding="utf-8") as f:
            j = json.load(f)
        items = j.get("items", [])
        out.append({"unit": f"{year}-{month}/{lang}", "year": year, "month": month,
                    "lang": lang, "path": p, "items": items})
    return out

def is_placeholder(it):
    t = (it.get("title") or "").strip()
    s = (it.get("summary") or "").strip()
    if re.fullmatch(r"\d{4}-\d{2}-\d{2}", t):
        return True
    if re.fullmatch(r"\d{4}年\d{1,2}月\d{1,2}日のニュース項目。?", s):
        return True
    if s in ("この日の投稿はありませんでした。", "この日の投稿はありませんでした", "この日のニュース記事は記録されていない。"):
        return True
    if re.fullmatch(r"\w+ \d{1,2}, \d{4} date listed in the news archive index\.?", s):
        return True
    if re.fullmatch(r"\d{4}年\d{1,2}月\d{1,2}日のニュース", t):
        return True
    if not t and not s:
        return True
    return False

# ---------------------------------------------------------------- keyword sets
CAUSAL = {
    "ja": ["ため", "により", "を受けて", "を背景", "懸念", "影響", "理由", "原因", "伴い", "ことから", "関連で", "あおり"],
    "en": ["because", "due to", "as a result", "following", "amid", "after", "blamed", "sparked", "prompted", "in response", "cause", "reason", "concern", "impact", "affected"],
}
OUTLOOK = {
    "ja": ["見通し", "予想", "予測", "下方修正", "上方修正", "見込み", "計画", "目標", "来期", "通期", "達成へ"],
    "en": ["forecast", "outlook", "expect", "guidance", "projection", "plan", "target", "estimate", "upgrade", "downgrade", "predict", "will rise", "will fall", "anticipat"],
}
SUPPLY = {
    "ja": ["減産", "増産", "在庫", "受注", "稼働", "値上げ", "値下げ", "不足", "過剰", "供給", "需要"],
    "en": ["production cut", "output cut", "increase production", "inventory", "inventories", "orders", "order", "utilization", "price hike", "price cut", "shortage", "surplus", "supply", "demand"],
}

# Classification: ordered rules, first match wins. Documented priority:
# F policy > E statistics > D outlook > C causal > G analysis > A announcement > B incident > H other
CLASS_RULES = [
    ("F", "政策・規制", {
        "ja": ["金利", "利上げ", "利下げ", "法案", "規制", "救済", "予算", "財務省", "日銀", "FRB", "中央銀行", "国有化", "禁止", "義務化", "可決", "承認", "制裁", "政策", "補助金", "税制", "関税", "処分"],
        "en": ["interest rate", "rate cut", "rate hike", "vetoes a bill", "referendum bill", "signs a bill", "regulation", "regulatory", "bailout", "budget", "treasury", "federal reserve", "central bank", "nationaliz", "ban", "banned", "mandatory", "approve", "approved", "sanction", "policy", "subsid", "tariff"],
    }),
    ("E", "統計・指標", {
        "ja": ["統計", "失業率", "消費者物価", "物価", "GDP", "販売台数", "生産高", "出荷", "景気指数", "貿易収支", "雇用", "非農業", "調査結果", "ベンチマーク", "決算", "売上高", "利益", "減益", "増益", "黒字", "赤字"],
        "en": ["statistics", "unemployment", "consumer price", "inflation", "gdp", "retail sales", "industrial production", "output", "inventor", "index", "trade balance", "payroll", "survey", "benchmark", "earnings", "revenue", "profit", "net loss", "percent"],
    }),
    ("D", "見通し・ガイダンス", {
        "ja": ["見通し", "予想", "予測", "下方修正", "上方修正", "見込み", "計画", "目標", "来期", "通期", "達成へ", "を目指"],
        "en": ["forecast", "outlook", "expect", "guidance", "projection", "plan", "target", "estimate", "upgrade", "downgrade", "predict", "anticipat", "will rise", "will fall"],
    }),
    ("C", "原因・背景の説明", {
        "ja": ["ため", "により", "を受けて", "を背景", "理由", "原因", "影響", "伴い", "ことから", "関連で", "あおり"],
        "en": ["because", "due to", "as a result", "following", "amid", "blamed", "sparked", "prompted", "in response", "cause", "reason", "impact", "affected"],
    }),
    ("G", "分析・評論", {
        "ja": ["考察", "分析", "警鐘", "見解", "指摘", "懸念", "展望", "コラム", "論評", "提言", "を考える", "とみる", "と見る"],
        "en": ["analysis", "analyst", "opinion", "concern", "warns", "criticiz", "commentary", "why", "expert", "perspective"],
    }),
    ("A", "製品・イベント告知", {
        "ja": ["発売", "発表", "リリース", "提供開始", "開催", "受賞", "デビュー", "新製品", "公開", "オープン", "セール", "キャンペーン", "投入", "開始へ", "発売へ", "提供へ"],
        "en": ["launch", "release", "unveil", "announce", "introduc", "wins", "won", "opens", "premiere", "available", "debut", "award", "sale", "event"],
    }),
    ("B", "事実報道", {
        "ja": ["事故", "事件", "死亡", "負傷", "逮捕", "災害", "地震", "台風", "火災", "墜落", "破綻", "倒産", "自殺", "殺人", "容疑", "死去", "遺体", "不明"],
        "en": ["dies", "died", "dead", "killed", "crash", "accident", "arrest", "earthquake", "fire", "storm", "bombing", "shooting", "attack", "death", "missing", "collapse", "bankrupt"],
    }),
]

FIELD_RULES = [
    ("半導体", ["半導体", "semiconductor", "chip", "wafer", "intel corp", "intel's", "amd", "micron", "tsmc", "nand", "dram", "インテル", "マイクロン", "エルピーダ", "ウェハー"]),
    ("製造業・自動車", ["トヨタ", "ホンダ", "日産", "automaker", "toyota", "honda", "nissan", "自動車メーカー", "自動車大手", "自動車販売", "製造業", "工場", "生産ライン", "manufacturing", "factory"]),
    ("金融", ["銀行", "金融", "株価", "証券", "保険", "投資", "ファンド", "リーマン", "銀行", "bank", "financial", "stock", "securities", "insurance", "invest", "fund", "lehman", "subprime", "credit", "loan", "mortgage"]),
    ("エネルギー", ["原油", "石油", "ガス", "エネルギー", "electric", "power", "oil", "gas", "energy", "opec", "原子力", "発電"]),
    ("小売", ["小売", "販売", "店舗", "スーパー", "コンビニ", "retail", "store", "sales", "shopper", "consumer", "消費"]),
    ("マクロ統計", ["失業率", "GDP", "物価", "インフレ", "統計", "景気", "貿易", "unemployment", "inflation", "gdp", "economy", "economic", "statistics", "trade", "payroll"]),
    ("政策", ["政策", "法案", "規制", "予算", "金利", "日銀", "FRB", "政府", "policy", "regulation", "budget", "interest rate", "fed", "treasury", "government", "parliament", "congress"]),
    ("IT・ハイテク", ["ソフト", "システム", "サーバ", "クラウド", "アプリ", "セキュリティ", "インターネット", "ウェブ", "データベース", "OS", "Linux", "Windows", "携帯", "端末", "software", "server", "cloud", "app", "security", "internet", "web", "database", "mobile", "device", "computer", "IT"]),
]

COMPANIES = [
    ("トヨタ", ["トヨタ", "toyota"]), ("ホンダ", ["ホンダ", "honda"]), ("日産", ["日産", "nissan"]),
    ("ソニー", ["ソニー", "sony"]), ("パナソニック", ["パナソニック", "panasonic", "松下"]),
    ("シャープ", ["シャープ", "sharp"]), ("東芝", ["東芝", "toshiba"]), ("富士通", ["富士通", "fujitsu"]),
    ("NEC", ["nec", "日本電気"]), ("日立", ["日立", "hitachi"]), ("キヤノン", ["キヤノン", "canon"]),
    ("任天堂", ["任天堂", "nintendo"]), ("サムスン", ["サムスン", "samsung"]), ("インテル", ["インテル", "intel"]),
    ("AMD", ["amd"]), ("マイクロソフト", ["マイクロソフト", "microsoft"]), ("アップル", ["アップル", "apple"]),
    ("グーグル", ["グーグル", "google"]), ("IBM", ["ibm"]), ("オラクル", ["オラクル", "oracle"]),
    ("シスコ", ["シスコ", "cisco"]), ("デル", ["デル", "dell"]), ("ヒューレット・パッカード", ["ヒューレット", "hewlett", "hp"]),
    ("モトローラ", ["モトローラ", "motorola"]), ("ノキア", ["ノキア", "nokia"]), ("エリクソン", ["エリクソン", "ericsson"]),
    ("テキサス・インスツルメンツ", ["テキサス・インスツルメンツ", "texas instruments"]),
    ("三菱", ["三菱", "mitsubishi"]), ("三井", ["三井", "mitsui"]), ("住友", ["住友", "sumitomo"]),
    ("みずほ", ["みずほ", "mizuho"]), ("三菱UFJ", ["三菱ufj", "ufj"]), ("野村", ["野村", "nomura"]),
    ("ゴールドマン・サックス", ["ゴールドマン", "goldman"]), ("モルガン・スタンレー", ["モルガン・スタンレー", "morgan stanley"]),
    ("リーマン・ブラザーズ", ["リーマン", "lehman"]), ("シティグループ", ["シティグループ", "シティバンク", "citigroup", "citibank"]),
    ("JPモルガン", ["jpモルガン", "jpmorgan", "j.p. morgan"]), ("バークシャー", ["バークシャー", "berkshire"]),
    ("エクソン", ["エクソン", "exxon"]), ("シェル", ["シェル", "shell"]), ("BP", ["bp"]),
    ("ドイツ銀行", ["ドイツ銀行", "deutsche bank"]), ("UBS", ["ubs"]), ("HSBC", ["hsbc"]),
]

THEMES = [
    ("サブプライム", ["サブプライム", "subprime"]),
    ("原油(語)", ["原油", "石油", "oil", "crude"]),
    ("原油価格", ["原油価格", "oil price", "oil prices", "crude price", "barrel", "OPEC", "原油高", "原油安"]),
    ("金融危機", ["金融危機", "credit crisis", "financial crisis", "信用収縮", "credit crunch", "subprime", "サブプライム"]),
    ("半導体", ["半導体", "semiconductor", "chip", "dram", "nand"]),
    ("円高", ["円高", "yen"]),
    ("リーマン", ["リーマン", "lehman"]),
    ("iPhone", ["iphone"]),
    ("北朝鮮", ["北朝鮮", "north korea"]),
    ("イラク", ["イラク", "iraq"]),
    ("温暖化", ["温暖化", "warming", "climate"]),
    ("北京五輪", ["北京五輪", "beijing olympic", "olympic"]),
    ("参院選", ["参院選", "参議院選", "upper house election"]),
    ("年金", ["年金", "pension"]),
    ("食品偽装", ["食品偽装", "偽装", "mislabel"]),
    ("株価", ["株価", "stock market", "dow ", "nikkei"]),
    ("金利", ["金利", "interest rate"]),
]

_ASCII = re.compile(r"^[\x00-\x7f]+$")
_cache = {}

def _pat(w):
    if w in _cache:
        return _cache[w]
    if _ASCII.match(w):
        # word-boundary match so "plan" does not match "plane", "ban" not "urban"
        parts = [re.escape(x) for x in w.strip().split()]
        pat = re.compile(r"(?<![a-z0-9])" + r"\s+".join(parts) + r"(?:s|es)?(?![a-z0-9])", re.I)
    else:
        pat = re.compile(re.escape(w), re.I)
    _cache[w] = pat
    return pat

def hits(text, words):
    return [w for w in words if _pat(w).search(text)]

# Market-relevance gate: an article must mention at least one market actor/variable.
# Bare political words (bill/warns/plan) do NOT qualify on their own.
MARKET_TERMS = [
    # Japanese
    "株価", "株価指数", "日経平均", "相場", "市場", "決算", "業績", "売上", "利益", "赤字", "黒字",
    "金利", "利上げ", "利下げ", "為替", "円高", "円安", "ドル", "原油", "石油", "ガソリン", "gas",
    "半導体", "メモリ", "DRAM", "NAND", "液晶", "パネル", "自動車", "販売台数", "生産", "減産", "増産",
    "在庫", "受注", "設備投資", "雇用", "失業率", "物価", "消費者物価", "GDP", "景気", "倒産", "破綻",
    "買収", "合併", "提携", "株主", "投資", "銀行", "証券", "保険", "ファンド", "融資", "住宅",
    "値上げ", "値下げ", "価格", "需要", "供給", "輸出", "輸入", "貿易", "関税", "補助金", "予算",
    "日銀", "FRB", "財務省", "経済", "企業", "工場", "社長", "会長", "CEO",
    # English
    "stock", "shares", "share price", "market", "earnings", "revenue", "profit", "loss", "sales",
    "interest rate", "rate cut", "rate hike", "currency", "dollar", "yen", "euro", "oil", "crude",
    "gasoline", "semiconductor", "chip", "dram", "nand", "lcd", "automaker", "vehicle sales",
    "production", "output", "inventory", "orders", "capital spending", "jobs", "unemployment",
    "inflation", "consumer price", "gdp", "economy", "economic", "recession", "bankrupt",
    "acquisition", "merger", "stake", "investor", "investment", "bank", "securities", "insurer",
    "fund", "loan", "mortgage", "housing", "price", "prices", "demand", "supply", "export",
    "import", "trade", "tariff", "subsid", "budget", "central bank", "federal reserve", "treasury",
    "company", "companies", "corp", "factory", "ceo", "opec",
]
COMPANY_ALIASES = [al for _, als in COMPANIES for al in als]

def is_market_relevant(text):
    return bool(hits(text, MARKET_TERMS) or hits(text, COMPANY_ALIASES))

def classify(text):
    for code, label, kw in CLASS_RULES:
        h = hits(text, kw["ja"]) + hits(text, kw["en"])
        if h:
            return code, label, h
    return "H", "その他", []

def field_of(text):
    for name, kws in FIELD_RULES:
        if hits(text, kws):
            return name
    return "その他"

def longest_run(months_present):
    best = cur = 0
    for m in range(1, 13):
        if m in months_present:
            cur += 1
            best = max(best, cur)
        else:
            cur = 0
    return best

def pct(n, d):
    return round(100.0 * n / d, 1) if d else 0.0

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--json-out")
    args = ap.parse_args()

    us = units()
    # flatten non-placeholder articles
    arts = []
    for u in us:
        for it in u["items"]:
            arts.append({**it, "unit": u["unit"], "year": u["year"], "month": u["month"],
                         "lang": u["lang"], "placeholder": is_placeholder(it)})
    real = [a for a in arts if not a["placeholder"]]

    report = {"generated_from": DATA, "units": len(us), "articles": len(arts), "real": len(real)}

    # ---------------- 0. volume
    def summarize_vol(sel):
        return {"n": len(sel), "placeholders": sum(1 for a in sel if a["placeholder"])}
    vol = defaultdict(dict)
    for u in us:
        vol[u["unit"]] = summarize_vol([a for a in arts if a["unit"] == u["unit"]])
    report["volume"] = vol
    report["volume_by_group"] = {
        "2008-09/ja": summarize_vol([a for a in arts if a["unit"] == "2008-09/ja"]),
        "2008-09/en": summarize_vol([a for a in arts if a["unit"] == "2008-09/en"]),
        "2007/ja": summarize_vol([a for a in arts if a["year"] == "2007" and a["lang"] == "ja"]),
        "2007/en": summarize_vol([a for a in arts if a["year"] == "2007" and a["lang"] == "en"]),
    }

    # ---------------- 1. classification
    for a in real:
        code, label, h = classify((a.get("title") or "") + " " + (a.get("summary") or ""))
        a["cls"], a["cls_label"], a["cls_hits"] = code, label, h
        a["market"] = is_market_relevant((a.get("title") or "") + " " + (a.get("summary") or ""))

    def cls_table(sel):
        c = Counter(a["cls"] for a in sel)
        return {code: {"n": c.get(code, 0), "pct": pct(c.get(code, 0), len(sel))}
                for code, label, _ in CLASS_RULES + [("H", "その他", {})]}

    groups = {
        "all": real,
        "2007_all": [a for a in real if a["year"] == "2007"],
        "2008-09_all": [a for a in real if a["year"] == "2008"],
        "2007/ja": [a for a in real if a["year"] == "2007" and a["lang"] == "ja"],
        "2007/en": [a for a in real if a["year"] == "2007" and a["lang"] == "en"],
        "2008-09/ja": [a for a in real if a["year"] == "2008" and a["lang"] == "ja"],
        "2008-09/en": [a for a in real if a["year"] == "2008" and a["lang"] == "en"],
    }
    report["classification"] = {g: {"n": len(s), "counts": cls_table(s)} for g, s in groups.items()}

    # market-relevant subset: population that could plausibly move market psychology
    mk = {g: [a for a in s if a["market"]] for g, s in groups.items()}
    report["market_relevant"] = {}
    for g, s in groups.items():
        sub = mk[g]
        n = len(sub)
        report["market_relevant"][g] = {
            "n": len(s), "market": n, "pct": pct(n, len(s)),
            "classes": {k: {"n": sum(1 for a in sub if a["cls"] == k),
                            "pct": pct(sum(1 for a in sub if a["cls"] == k), n)}
                        for k in "ABCDEFGH"},
            "informational_CDEF": sum(1 for a in sub if a["cls"] in "CDEF"),
            "informational_CDEF_pct": pct(sum(1 for a in sub if a["cls"] in "CDEF"), n),
        }

    # keyword evidence: how often each rule keyword fired across all real articles
    kw_evidence = defaultdict(Counter)
    for a in real:
        text = (a.get("title") or "") + " " + (a.get("summary") or "")
        for code, label, kw in CLASS_RULES:
            for w in sorted(set(hits(text, kw["ja"]) + hits(text, kw["en"]))):
                kw_evidence[code][w] += 1
    report["classification_keyword_hits"] = {
        k: dict(sorted(v.items(), key=lambda kv: (-kv[1], kv[0]))) for k, v in kw_evidence.items()}

    # per-unit class counts (monthly progression)
    per_unit_cls = {}
    for u in us:
        sel = [a for a in real if a["unit"] == u["unit"]]
        c = Counter(a["cls"] for a in sel)
        per_unit_cls[u["unit"]] = {"n": len(sel), **{k: c.get(k, 0) for k in "ABCDEFGH"}}
    report["classification_by_unit"] = per_unit_cls

    # ---------------- 2. word rates
    def rate(sel, table):
        n = len(sel)
        if not n:
            return {"n": 0}
        any_, tit, summ = 0, 0, 0
        per_word = Counter()
        for a in sel:
            t = (a.get("title") or "").lower()
            s = (a.get("summary") or "").lower()
            ht = hits(t, table["ja"]) + hits(t, table["en"])
            hs = hits(s, table["ja"]) + hits(s, table["en"])
            if ht or hs:
                any_ += 1
            if ht:
                tit += 1
            if hs:
                summ += 1
            for w in sorted(set(ht + hs)):
                per_word[w] += 1
        ordered = sorted(per_word.items(), key=lambda kv: (-kv[1], kv[0]))[:15]
        return {"n": n, "any": any_, "pct": pct(any_, n), "title": tit, "summary": summ,
                "top_words": dict(ordered)}

    report["word_rates"] = {}
    for gname, sel in groups.items():
        report["word_rates"][gname] = {
            "causal": rate(sel, CAUSAL),
            "outlook": rate(sel, OUTLOOK),
            "supply_demand": rate(sel, SUPPLY),
        }
    report["market_word_rates"] = {}
    for gname, sel in mk.items():
        report["market_word_rates"][gname] = {
            "causal": rate(sel, CAUSAL),
            "outlook": rate(sel, OUTLOOK),
            "supply_demand": rate(sel, SUPPLY),
        }


    # per-unit (for 2007 monthly progression)
    per_unit_rates = {}
    for u in us:
        sel = [a for a in real if a["unit"] == u["unit"]]
        per_unit_rates[u["unit"]] = {
            "n": len(sel),
            "causal": rate(sel, CAUSAL)["pct"],
            "outlook": rate(sel, OUTLOOK)["pct"],
            "supply_demand": rate(sel, SUPPLY)["pct"],
        }
    report["word_rates_by_unit"] = per_unit_rates

    per_unit_market = {}
    for u in us:
        sel = [a for a in real if a["unit"] == u["unit"] and a["market"]]
        per_unit_market[u["unit"]] = {
            "n": len(sel), "market": len([a for a in real if a["unit"] == u["unit"] and a["market"]]),
            "causal": rate(sel, CAUSAL)["pct"] if sel else 0.0,
            "outlook": rate(sel, OUTLOOK)["pct"] if sel else 0.0,
            "supply_demand": rate(sel, SUPPLY)["pct"] if sel else 0.0,
            "CDEF": sum(1 for a in sel if a["cls"] in "CDEF"),
        }
    report["market_by_unit"] = per_unit_market

    # ---------------- 2b. pipeline integrity: docs volume, dedup application, source concentration
    integrity = {"units": {}, "source_items_2007": {}, "primary_source_share": {}}
    src_items = Counter()
    for p in sorted(glob.glob(os.path.join(DATA, "2007", "*", "*", "docs", "*.json"))):
        with open(p, encoding="utf-8") as f:
            j = json.load(f)
        dom = urllib.parse.urlparse(j.get("url") or "").netloc
        src_items[dom] += len(j.get("items", []))
    integrity["source_items_2007"] = dict(sorted(src_items.items(), key=lambda kv: (-kv[1], kv[0])))
    prim = Counter()
    total_clusters = 0
    for p in sorted(glob.glob(os.path.join(DATA, "*", "*", "*", "dedup.json"))):
        with open(p, encoding="utf-8") as f:
            j = json.load(f)
        for cl in j.get("clusters", []):
            total_clusters += 1
            srcs = cl.get("sources") or []
            prim[urllib.parse.urlparse(srcs[0]).netloc if srcs else "(none)"] += 1
    integrity["primary_source_share"] = {
        d: {"n": n, "pct": pct(n, total_clusters)}
        for d, n in sorted(prim.items(), key=lambda kv: (-kv[1], kv[0]))
    }
    integrity["total_clusters"] = total_clusters
    for p in sorted(glob.glob(os.path.join(DATA, "*", "*", "*", "news.json"))):
        parts = p.split(os.sep)
        unit = f"{parts[-4]}-{parts[-3]}/{parts[-2]}"
        with open(p, encoding="utf-8") as f:
            items = json.load(f).get("items", [])
        docs = []
        for q in glob.glob(p.replace("news.json", os.path.join("docs", "*.json"))):
            with open(q, encoding="utf-8") as f:
                docs += json.load(f).get("items", [])
        with open(p.replace("news.json", "dedup.json"), encoding="utf-8") as f:
            st = json.load(f).get("stats", {})
        same = Counter((x.get("date"), x.get("title"), x.get("summary")) for x in items) == \
               Counter((x.get("date"), x.get("title"), x.get("summary")) for x in docs)
        integrity["units"][unit] = {"news": len(items), "docs": len(docs),
                                    "dedup_input": st.get("input"), "dedup_output": st.get("output"),
                                    "news_equals_raw_docs": same}
    report["integrity"] = integrity

    # ---------------- 3. continuity
    # (a) domains from docs, monthly
    month_domains = defaultdict(set)
    month_domains_lang = defaultdict(lambda: defaultdict(set))
    unit_domains = {}
    for p in sorted(glob.glob(os.path.join(DATA, "2007", "*", "*", "docs", "*.json"))):
        parts = p.split(os.sep)
        month, lang = parts[-4], parts[-3]
        with open(p, encoding="utf-8") as f:
            j = json.load(f)
        url = j.get("url") or ""
        dom = urllib.parse.urlparse(url).netloc.lower()
        if not dom:
            continue
        base = ".".join(dom.split(".")[-2:]) if not dom.endswith(".jp") else ".".join(dom.split(".")[-3:]) if dom.endswith(".co.jp") or dom.endswith(".or.jp") else dom
        # keep full host, but collapse www.
        host = dom[4:] if dom.startswith("www.") else dom
        month_domains[int(month)].add(host)
        month_domains_lang[int(month)][lang].add(host)
        unit_domains.setdefault(f"2007-{month}/{lang}", set()).add(host)

    all_months = set(month_domains)
    domain_month_count = Counter()
    for m, ds in month_domains.items():
        for d in ds:
            domain_month_count[d] += 1
    every_month = sorted(d for d, c in domain_month_count.items() if c == 12)
    report["continuity_domains"] = {
        "months_covered": sorted(all_months),
        "monthly_union": {m: sorted(month_domains[m]) for m in sorted(month_domains)},
        "monthly_union_count": {m: len(month_domains[m]) for m in sorted(month_domains)},
        "domain_months": dict(sorted(domain_month_count.items(), key=lambda kv: (-kv[1], kv[0]))),
        "present_all_12": every_month,
        "n_all_12": len(every_month),
        "n_union": len(domain_month_count),
        "ja_present_all_12": sorted(d for d in set().union(*(month_domains_lang[m]["ja"] for m in all_months))
                                     if all(d in month_domains_lang[m]["ja"] for m in all_months)),
        "en_present_all_12": sorted(d for d in set().union(*(month_domains_lang[m]["en"] for m in all_months))
                                     if all(d in month_domains_lang[m]["en"] for m in all_months)),
    }

    # (a2) month-to-month churn: Jaccard on source domains
    jac = {}
    for m in range(1, 12):
        a, b = month_domains.get(m, set()), month_domains.get(m + 1, set())
        inter, uni = len(a & b), len(a | b)
        jac[f"{m}->{m+1}"] = {"jaccard": round(inter / uni, 3) if uni else 0.0,
                              "intersection": sorted(a & b), "count": inter, "union": uni}
    report["continuity_domains"]["consecutive_jaccard"] = jac
    nonwiki = {}
    vals = []
    for m in range(1, 12):
        a = {d for d in month_domains.get(m, set()) if "wikipedia" not in d}
        b = {d for d in month_domains.get(m + 1, set()) if "wikipedia" not in d}
        inter, uni = len(a & b), len(a | b)
        v = round(inter / uni, 3) if uni else 0.0
        vals.append(v)
        nonwiki[f"{m}->{m+1}"] = {"jaccard": v, "intersection": sorted(a & b), "union": uni}
    report["continuity_domains"]["nonwiki_jaccard"] = nonwiki
    report["continuity_domains"]["nonwiki_mean_jaccard"] = round(sum(vals) / len(vals), 3)
    report["continuity_domains"]["mean_jaccard"] = round(sum(v["jaccard"] for v in jac.values()) / len(jac), 3)

    # (b) companies consecutive months
    comp = []
    for name, aliases in COMPANIES:
        months, mentions = set(), 0
        for a in real:
            if a["year"] != "2007":
                continue
            text = (a.get("title") or "") + " " + (a.get("summary") or "")
            if hits(text, aliases):
                months.add(int(a["month"]))
                mentions += 1
        info_months = set()
        for a in real:
            if a["year"] != "2007" or a["cls"] not in "CDEF":
                continue
            if hits((a.get("title") or "") + " " + (a.get("summary") or ""), aliases):
                info_months.add(int(a["month"]))
        comp.append({"name": name, "months": sorted(months), "n_months": len(months),
                     "longest_run": longest_run(months), "mentions": mentions,
                     "info_months": sorted(info_months), "info_n_months": len(info_months),
                     "info_longest_run": longest_run(info_months)})
    comp.sort(key=lambda x: (-x["longest_run"], -x["n_months"], -x["mentions"], x["name"]))
    report["continuity_companies"] = comp[:20]
    report["continuity_companies_all"] = comp

    # (c) themes consecutive months
    th = []
    for name, aliases in THEMES:
        months, mentions = set(), 0
        for a in real:
            if a["year"] != "2007":
                continue
            text = (a.get("title") or "") + " " + (a.get("summary") or "")
            if hits(text, aliases):
                months.add(int(a["month"]))
                mentions += 1
        info_months = set()
        for a in real:
            if a["year"] != "2007" or a["cls"] not in "CDEF":
                continue
            if hits((a.get("title") or "") + " " + (a.get("summary") or ""), aliases):
                info_months.add(int(a["month"]))
        th.append({"name": name, "months": sorted(months), "n_months": len(months),
                   "longest_run": longest_run(months), "mentions": mentions,
                   "info_months": sorted(info_months), "info_n_months": len(info_months),
                   "info_longest_run": longest_run(info_months)})
    th.sort(key=lambda x: (-x["info_longest_run"], -x["longest_run"], -x["n_months"], -x["mentions"], x["name"]))
    report["continuity_themes"] = th

    # ---------------- 3b. market vocabulary census (with FP caveats)
    MARKET_VOCAB = [
        ("株価", ["株価", "stocks fall", "stocks rise", "shares fall", "shares rise", "stock index"]),
        ("日経平均", ["日経平均", "nikkei"]),
        ("市場(語)", ["市場", "market"]),
        ("株式市場・金融市場", ["株式市場", "金融市場", "資本市場", "stock market", "stock exchange", "stock index", "wall street", "dow jones", "金融市場"]),
        ("決算・業績", ["決算", "業績", "earnings", "quarterly results"]),
        ("金利", ["金利", "interest rate"]),
        ("為替", ["為替", "currency", "exchange rate"]),
        ("円", ["円高", "円安", "yen"]),
        ("半導体", ["半導体", "semiconductor", "dram", "nand", "wafer"]),
        ("原油", ["原油", "crude oil", "oil price"]),
        ("失業", ["失業", "unemployment"]),
        ("物価", ["物価", "inflation", "consumer price"]),
        ("小売", ["小売", "retail sales"]),
        ("住宅", ["住宅", "housing"]),
        ("サブプライム", ["サブプライム", "subprime"]),
        ("リーマン", ["リーマン", "lehman"]),
        ("FRB", ["frb", "federal reserve", "the fed"]),
        ("日銀", ["日銀", "bank of japan"]),
        ("GDP", ["gdp"]),
        ("雇用統計", ["雇用統計", "payroll", "jobs report"]),
    ]
    vocab_report = {}
    for gname, sel in groups.items():
        vocab_report[gname] = {}
        for name, kws in MARKET_VOCAB:
            c = sum(1 for a in sel if hits((a.get("title") or "") + " " + (a.get("summary") or ""), kws))
            vocab_report[gname][name] = {"n": c, "pct": pct(c, len(sel))}
    report["market_vocab"] = vocab_report

    # ---------------- 3c. quantified statements (number + causal/outlook/supply)
    NUM_RE = re.compile(r"\d+(?:[.,]\d+)?\s*(?:%|％|円|ドル|人|件|台|億|兆|万|billion|million|percent|points?)", re.I)
    XWORDS = CAUSAL["ja"] + CAUSAL["en"] + OUTLOOK["ja"] + OUTLOOK["en"] + SUPPLY["ja"] + SUPPLY["en"]
    quantified = {}
    for gname, sel in groups.items():
        if not sel:
            continue
        num = sum(1 for a in sel if NUM_RE.search((a.get("title") or "") + " " + (a.get("summary") or "")))
        both = sum(1 for a in sel
                   if NUM_RE.search((a.get("title") or "") + " " + (a.get("summary") or ""))
                   and hits((a.get("title") or "") + " " + (a.get("summary") or ""), XWORDS))
        quantified[gname] = {"n": len(sel), "has_number": num, "has_number_pct": pct(num, len(sel)),
                             "number_plus_causal": both, "number_plus_causal_pct": pct(both, len(sel))}
    report["quantified"] = quantified

    # date coverage per unit (is the month actually covered?)
    cov = {}
    for u in us:
        sel = [a for a in real if a["unit"] == u["unit"]]
        days = Counter(a.get("date") for a in sel if a.get("date"))
        cov[u["unit"]] = {"n": len(sel), "distinct_days": len(days),
                          "max_per_day": max(days.values()) if days else 0,
                          "median_per_day": statistics.median(days.values()) if days else 0,
                          "days_ge5": sum(1 for v in days.values() if v >= 5)}
    report["date_coverage"] = cov

    # ---------------- 4. summary information density
    def density(sel):
        if not sel:
            return {"n": 0}
        lens = [len((a.get("summary") or "").strip()) for a in sel]
        short = sum(1 for x in lens if x < 20)
        ends = sum(1 for a in sel if (a.get("summary") or "").strip().endswith("した。"))
        paraphrase = sum(1 for a in sel
                         if (a.get("summary") or "").strip().endswith("した。")
                         and len((a.get("summary") or "").strip()) <= len((a.get("title") or "").strip()) + 12)
        # title appears verbatim in summary (simple paraphrase family)
        contain = 0
        near = 0
        for a in sel:
            t = (a.get("title") or "").strip()
            s = (a.get("summary") or "").strip()
            if t and t in s:
                contain += 1
                extra = len(s) - len(t)
                if extra <= 12:
                    near += 1
        return {"n": len(sel), "mean": round(statistics.mean(lens), 1),
                "median": statistics.median(lens), "min": min(lens), "max": max(lens),
                "under20": short, "under20_pct": pct(short, len(sel)),
                "ends_shita": ends, "ends_shita_pct": pct(ends, len(sel)),
                "paraphrase": paraphrase, "paraphrase_pct": pct(paraphrase, len(sel)),
                "title_in_summary": contain, "title_in_summary_pct": pct(contain, len(sel)),
                "near_verbatim": near, "near_verbatim_pct": pct(near, len(sel))}
    report["summary_density"] = {g: density(s) for g, s in groups.items()}

    # per-unit density (2007 monthly trend)
    report["summary_density_by_unit"] = {
        u["unit"]: density([a for a in real if a["unit"] == u["unit"]]) for u in us
    }

    # ---------------- 5. fields and cross-tab
    for a in real:
        a["field"] = field_of((a.get("title") or "") + " " + (a.get("summary") or ""))
    FIELD_ORDER = ["半導体", "製造業・自動車", "金融", "エネルギー", "小売", "マクロ統計", "政策", "IT・ハイテク", "その他"]
    def field_table(sel):
        c = Counter(a["field"] for a in sel)
        return {f: {"n": c.get(f, 0), "pct": pct(c.get(f, 0), len(sel))} for f in FIELD_ORDER}
    report["fields"] = {g: {"n": len(s), "counts": field_table(s)} for g, s in groups.items()}

    cross = {}
    for gname in ("all", "2007_all", "2008-09_all"):
        sel = groups[gname]
        cross[gname] = {}
        for code in ("D", "E"):
            sub = [a for a in sel if a["cls"] == code]
            c = Counter(a["field"] for a in sub)
            cross[gname][code] = {"n": len(sub), "fields": {f: c.get(f, 0) for f in FIELD_ORDER}}
    report["field_x_class"] = cross

    # ---------------- 6. sample audits for false positives
    report["samples"] = {}
    for gname in ("2008-09/ja", "2008-09/en"):
        sel = groups[gname]
        report["samples"][gname] = {
            code: [{"title": a.get("title"), "summary": a.get("summary"), "hits": a["cls_hits"][:3]}
                   for a in sel if a["cls"] == code][:4]
            for code, _, _ in CLASS_RULES + [("H", "", {})]
        }

    out = json.dumps(report, ensure_ascii=False, indent=2)
    if args.json_out:
        with open(args.json_out, "w", encoding="utf-8") as f:
            f.write(out + "\n")
    else:
        print(out)

if __name__ == "__main__":
    main()
