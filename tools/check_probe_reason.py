# -*- coding: utf-8 -*-
"""检查探测失败的「原因文案」（scraper/probe.py::_classify_error）。

不需要网络也不需要真视频；拿 ffprobe 的真实 stderr 片段做纯逻辑断言：
    python tools/check_probe_reason.py

盯的是线上栽过的那个坑：转直链有一百多字符，兜底分支取 ``tail[:160]``
从**开头**截，正好把 ``I/O error`` / ``403`` 截掉，日志里只剩一串链接，
排查时等于没记。这里锁三件事：
1. 原因必须在文案里活下来（从结尾取，不从开头取）
2. 链接（带 token）不能整段泄进日志
3. 附加原始报错不能改变 links.classify 的退避分类
"""
from __future__ import annotations

import logging
import sys
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from scraper import links, probe, throttle, worker  # noqa: E402

# 线上真实形态：SakuraFrp 的访问认证页把视频顶替了，ffprobe 只好报 I/O error
URL = ("https://www-media.u4192267.nyat.app:41034/api/strm/play/1/"
       "MzQ4MDQxNjkwNjA4NTY2NDA1MA/t/lpk_strm_RVNeAemwSAaF3aNY7LOkahj2CkolARoGBPibg4MOMxk/"
       "n/1.%E3%80%90%E6%B7%AB%E5%A6%BB%E5%B0%8F%E9%91%AB%E3%80%91.mp4")
PAGE_ERR = (
    "[https @ 00000141151d8c00] Stream ends prematurely at 5890, "
    "should be 18446744073709551615\n"
    f"{URL}: I/O error\n"
)

checks = 0
failed = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global checks, failed
    checks += 1
    if not ok:
        failed += 1
    print(f"  {'OK  ' if ok else 'FAIL'} {name}" + (f"    {detail}" if detail else ""))


def page_replaced() -> None:
    print("---------- 1. 网关提示页顶替视频 ----------")
    msg = probe._classify_error(PAGE_ERR, URL)
    check("认出「收到的不是视频」而不是笼统的探测失败",
          "不是视频" in msg, msg[:70])
    check("不再把整条直链当成原因（旧版 tail[:160] 的病）",
          "/api/strm/play/1/MzQ4MDQx" not in msg, msg[:70])
    check("直链里的 token 不进日志", "lpk_strm_" not in msg)
    check("文案里有可操作的方向（中转 / 网关提示页）",
          "中转" in msg or "网关" in msg, msg[:70])


def truncation() -> None:
    print("---------- 2. 未知报错也要留下结尾 ----------")
    stderr = f"{URL}: Something unexpected at the very end: EOF\n"
    msg = probe._classify_error(stderr, URL)
    check("保底分支保留了结尾的原因", "EOF" in msg, msg[-40:])
    check("保底分支不会只剩链接", "play/1/MzQ4MDQx" not in msg, msg[:70])
    check("文案长度可控（≤ 260）", len(msg) <= 260, str(len(msg)))

    empty = probe._classify_error("", URL)
    check("stderr 为空时不崩、不乱加尾巴",
          "未知错误" in empty and "原始报错" not in empty, empty)


def status_codes() -> None:
    print("---------- 3. 状态码语义不变 ----------")
    msg = probe._classify_error(
        "http://h/movie.429.mp4: Server returned 404 Not Found", "http://h/movie.429.mp4")
    check("404 不说成 429", "404" in msg and "429" not in msg, msg)

    msg403 = probe._classify_error(
        f"[https @ 0x1] HTTP error 403 Forbidden\n{URL}: Server returned 403 Forbidden",
        URL)
    check("403 仍按「过期 / 鉴权」解释", "403" in msg403 and "过期" in msg403, msg403[:60])

    msg_dns = probe._classify_error(
        f"{URL}: Failed to resolve hostname www-media.u4192267.nyat.app: "
        "Temporary failure in name resolution", URL)
    check("glibc 的 Temporary failure 也认成解析失败",
          "域名解析失败" in msg_dns, msg_dns[:60])


def classify_stable() -> None:
    print("---------- 4. 附注不改变退避分类 ----------")
    cases = [
        (PAGE_ERR, "transient", "网关提示页只是暂时被顶替，值得重试"),
        ("Server returned 403 Forbidden", "throttle", "403 要退避，不能立刻再撞"),
        ("Server returned 404 Not Found", "permanent", "404 重试没意义"),
        ("Connection timed out", "transient", "超时按普通失败重试"),
    ]
    for stderr, want, why in cases:
        reason = probe._classify_error(stderr, URL)
        got = links.classify(reason)
        check(f"{want}：{why}", got == want, f"{got} <- {reason[:48]}")

    check("诊断用的附注不会被当成限流短语",
          throttle.detect(probe._classify_error(PAGE_ERR, URL)) == "")


def batch_summary() -> None:
    print("---------- 5. 整批同一原因时汇总一句 ----------")
    # 12 条一模一样的 WARNING 很难看出「地址层挂了」，所以要再多一句汇总。
    # Runner 构造要 cfg + store，这里只搭一个最小壳验证那段逻辑。
    runner = object.__new__(worker.Runner)
    runner._lock = threading.RLock()
    runner.processed = 12
    runner.failed = 12
    runner.succeeded = 0
    runner.fail_reasons = {worker._group_reason(probe._classify_error(PAGE_ERR, URL)): 12}

    seen: list[str] = []

    class Grab(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            seen.append(record.getMessage())

    grabbed = Grab()
    logging.getLogger().addHandler(grabbed)
    try:
        runner._log_common_failure()
    finally:
        logging.getLogger().removeHandler(grabbed)

    text = " ".join(seen)
    check("整批同一原因时额外汇总一条", len(seen) == 1 and "12" in text, text[:70])
    check("汇总里带上原因和排查方向",
          "不是视频" in text and "中转" in text, text[:70])

    # 有成功、或原因不只一种，就不要下这个结论
    for name, mutate in (
        ("有成功就不汇总", lambda r: setattr(r, "processed", 13)),
        ("原因不只一种就不汇总", lambda r: r.fail_reasons.update({"地址返回 404": 1})),
        ("失败太少不汇总", lambda r: setattr(r, "failed", 1)),
    ):
        fresh = object.__new__(worker.Runner)
        fresh._lock = threading.RLock()
        fresh.processed, fresh.failed = 12, 12
        fresh.fail_reasons = dict(runner.fail_reasons)
        mutate(fresh)
        seen.clear()
        logging.getLogger().addHandler(grabbed)
        try:
            fresh._log_common_failure()
        finally:
            logging.getLogger().removeHandler(grabbed)
        check(name, not seen, str(seen[:1]))


def grouping() -> None:
    print("---------- 6. 归并键忽略原始报错附注 ----------")
    a = probe._classify_error(PAGE_ERR, URL)
    b = probe._classify_error(
        PAGE_ERR.replace("5890", "6120"), URL)
    check("字节数不同也算同一类",
          worker._group_reason(a) == worker._group_reason(b),
          worker._group_reason(a)[:40])
    check("归并键不含原始报错", "原始报错" not in worker._group_reason(a))


def main() -> int:
    page_replaced()
    truncation()
    status_codes()
    classify_stable()
    batch_summary()
    grouping()
    print()
    print("=" * 62)
    print(f"结果：{checks} 项通过，{failed} 项失败")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
