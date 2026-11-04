#!/usr/bin/env python3
"""2005年4月（平穏な月）の再検証 — URL 判定バグを修正した版。

前回の誤り:
  正規表現 `2005[-_/]?0?4|200504` が以下の形式を取りこぼしていた
    /news/article/0504/27/1050427105/   ← itmedia（年の下2桁）
    /dm/article/NEWS/20050427/104318/  ← 日経テック
    /docs/20050427/sony.htm            ← watch.impress

修正: 年月日の複合パターンに対応し、本文の「2005年4月」も併用。

2種類のクエリを比較する:
  fixed  : 現行パイプライン相当の固定語（「半導体 需要 市場 2005年4月」）
  llm    : LLM が生成した具体的な語（企業名・製品名・統計名）
"""
import json
import re
import subprocess
import time
import urllib.parse
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "thoughts" / "verify-retrievability"
SEARX = "http://searxng.localhost/search"
CRAWL = "http://crawl4ai.localhost/md"
YEAR, MONTH = 2005, 4

FIXED = [
    ("半導体需要", "半導体 需要 市場 2005年4月"),
    ("自動車販売", "自動車 販売台数 2005年4月"),
    ("鉄鋼価格", "鉄鋼 価格 値上げ 2005年4月"),
    ("原油価格", "原油 価格 2005年4月"),
    ("金融政策", "日銀 金融政策 決定 2005年4月"),
    ("株式市場", "日経平均 株価 2005年4月"),
    ("企業決算", "決算 2005年3月期 発表 2005年4月"),
    ("小売売上", "小売 売上 2005年4月"),
    ("雇用統計", "雇用 失業率 2005年4月"),
    ("消費者物価", "消費者物価 指数 2005年4月"),
    ("工作機械受注", "工作機械 受注 2005年4月"),
    ("電子部品出荷", "電子部品 出荷 2005年4月"),
    ("為替相場", "円相場 ドル円 2005年4月"),
    ("銀行不良債権", "銀行 不良債権 2005年4月"),
    ("電力", "電力 業界 2005年4月"),
]

LLM = [
    ("トヨタ決算", "トヨタ自動車 2005年4月 決算発表"),
    ("日銀会合", "日本銀行 2005年4月 金融政策決定会合"),
    ("ソニーPS3", "ソニー 2005年4月 プレイステーション3"),
    ("パナ業績", "パナソニック 2005年4月 業績予想"),
    ("郵政民営化", "日本郵政公社 2005年4月 民営化"),
    ("三菱UFJ", "三菱UFJフィナンシャル・グループ 2005年4月"),
    ("キヤノン", "キヤノン 2005年4月 デジタルカメラ"),
    ("トヨタリコール", "トヨタ自動車 2005年4月 リコール"),
    ("景気判断", "日本経済 2005年4月 景気判断"),
    ("円相場", "円高 2005年4月 為替"),
    ("日経平均", "日経平均 2005年4月 株価"),
    ("ソフトバンク", "ソフトバンク 2005年4月 携帯"),
    ("短期金融", "日本銀行 2005年4月 短期金融市場"),
    ("ソニー決算", "ソニー 2005年4月 決算発表"),
    ("トヨタ新車", "トヨタ自動車 2005年4月 新車発表"),
]

# --- 修正版の日付判定 ---
URL_PATTERNS = [
    re.compile(r"2005[-_/]?0?4"),          # 2005-04 / 2005/4 / 200504
    re.compile(r"/0504/"),                  # itmedia: /article/0504/27/
    re.compile(r"/200504\d{2}/"),           # 日経テック: /NEWS/20050427/
    re.compile(r"/200504\d{2}\."),          # watch: /docs/20050427/sony.htm
    re.compile(r"/(20)?0504\d{2}"),         # 汎用
]
TEXT_DATE = re.compile(r"2005年\s*4月")


def run(cmd, timeout=60):
    try:
        return subprocess.run(cmd, shell=True, capture_output=True, text=True, timeout=timeout).stdout
    except subprocess.TimeoutExpired:
        return ""


def searxng(q):
    url = f"{SEARX}?q={urllib.parse.quote(q)}&format=json&language=ja"
    try:
        return json.loads(run(f'curl -s -m 25 "{url}"', 35)).get("results", [])
    except Exception:
        return []


def is_contemporary(url, content, title):
    for p in URL_PATTERNS:
        if p.search(url):
            return True, "url"
    blob = f"{title} {content}"
    if TEXT_DATE.search(blob):
        return True, "text"
    return False, ""


def fetch_body(url):
    payload = json.dumps({"url": url, "f": "fit"})
    out = run(f"curl -s -m 45 -X POST {CRAWL} -H 'Content-Type: application/json' -d '{payload}'", 55)
    try:
        return json.loads(out).get("markdown") or ""
    except Exception:
        return ""


def measure(name, queries):
    rows = []
    for label, q in queries:
        hits = searxng(q)
        time.sleep(1.2)
        cont = []
        for h in hits[:10]:
            ok, how = is_contemporary(h.get("url", ""), h.get("content", ""), h.get("title", ""))
            if ok:
                cont.append({"url": h["url"], "how": how})
        # 上位2件の本文取得
        bodies = []
        for c in cont[:2]:
            b = fetch_body(c["url"])
            time.sleep(1.2)
            bodies.append({"url": c["url"], "chars": len(b or ""), "ok": len(b or "") >= 500})
        rows.append({
            "label": label, "query": q,
            "total": len(hits), "contemporary": len(cont),
            "urls": [c["url"] for c in cont[:3]],
            "bodies": bodies,
            "hit": len(cont) > 0,
            "usable": any(b["ok"] for b in bodies),
        })
        print(f"  {label:16s} hits={len(hits):2d} 当時={len(cont):2d} 本文={sum(1 for b in bodies if b['ok'])}", flush=True)

    n = len(rows)
    summary = {
        "name": name,
        "m1": {"hit": sum(1 for r in rows if r["hit"]), "total": n},
        "m2": {"ok": sum(1 for r in rows if r["usable"]), "total": n},
    }
    summary["m1"]["rate"] = round(summary["m1"]["hit"] / n, 3)
    summary["m2"]["rate"] = round(summary["m2"]["ok"] / n, 3)
    return summary, rows


def main():
    print("=== fixed（現行相当の固定クエリ）===")
    s_fixed, r_fixed = measure("fixed", FIXED)
    print("\n=== llm（LLM 生成クエリ）===")
    s_llm, r_llm = measure("llm", LLM)

    out = {"month": f"{YEAR}-{MONTH:02d}", "fixed": s_fixed, "llm": s_llm}
    (OUT / "rerun-2005-04.json").write_text(
        json.dumps({"summary": out, "fixed": r_fixed, "llm": r_llm}, ensure_ascii=False, indent=2))

    print("\n=== 比較 ===")
    print(f"{'':22} {'fixed':>10} {'llm':>10}")
    print(f"{'M1 ヒット率':<20} {s_fixed['m1']['rate']*100:>9.0f}% {s_llm['m1']['rate']*100:>9.0f}%")
    print(f"{'M2 実用（本文取得）':<17} {s_fixed['m2']['rate']*100:>9.0f}% {s_llm['m2']['rate']*100:>9.0f}%")


if __name__ == "__main__":
    main()
