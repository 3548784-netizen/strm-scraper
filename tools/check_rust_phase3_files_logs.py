#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段三续（日志页、文件管理、任务树、单条刮削、直链台账）端到端验收。

起真实 Rust 进程（带伪 ffprobe/ffmpeg），核对：

- 日志：GET /api/logs 级别 / 关键字 / since / limit 过滤与参数校验；
  /api/logs/file 读末尾；/api/logs/download 附件下载头、errors 分支与 404；
- 文件管理：GET /api/files 目录列表（面包屑、父目录、排序、截断、目录汇总、
  产物与任务状态、文件夹封面与指定封面）；POST /api/files/expand 递归 / 非
  递归 / 限额截断 / 错误汇总；POST /api/files/delete 删指定产物并重置记录；
- 任务列表：GET /api/items/groups 与 /api/items/tree 的装饰字段、目录树
  补齐中间层、子树汇总、排序与 parent；POST /api/items/delete 普通删除、
  purge 删产物、跳过 running、目录展开删除与错误文案；
- 单条刮削：POST /api/files/scrape 产物齐全跳过、单条立即执行、重复触发
  拒绝、force 重刮、多条立即、多条入队、批量在跑时并入范围 / 暂停提示；
  /api/status 的 single；/api/task/pause 联动中断单条任务；
- 直链台账：/api/links 的 ok 与 queue；/api/links/list 打码；/api/links/retry；
  /api/links/refresh 的 changed / 一致 / 缺失 / 参数错误。

用法：
    python tools/check_rust_phase3_files_logs.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow、PyYAML 与 gcc。
"""
from __future__ import annotations

import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools"))

try:
    import yaml
    from PIL import Image  # noqa: F401
except Exception as exc:  # noqa: BLE001
    raise SystemExit(f"缺少依赖（Pillow / PyYAML）：{exc}")

from check_rust_phase2 import (  # noqa: E402
    binary_path,
    build_fakes,
    free_port,
    make_jpeg,
)
from scraper.state import StateStore as PyStateStore  # noqa: E402

PASSES = 0
FAILS: list[str] = []


def check(name: str, cond: bool, detail: str = "") -> None:
    global PASSES
    if cond:
        PASSES += 1
        print(f"  ok   {name}")
    else:
        FAILS.append(f"{name}: {detail}")
        print(f"  FAIL {name}: {detail}")


def wait_for(pred, timeout: float = 15.0, step: float = 0.1) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            if pred():
                return True
        except Exception:  # noqa: BLE001
            pass
        time.sleep(step)
    try:
        return bool(pred())
    except Exception:  # noqa: BLE001
        return False


class Response:
    def __init__(self, status: int, body: bytes, headers: dict | None = None):
        self.status = status
        self.body = body
        self.headers = headers or {}

    def json(self):
        return json.loads(self.body.decode("utf-8"))

    @property
    def text(self) -> str:
        return self.body.decode("utf-8", errors="replace")

    def header(self, name: str) -> str:
        low = name.lower()
        for k, v in self.headers.items():
            if k.lower() == low:
                return v
        return ""


class Client:
    def __init__(self, base: str):
        self.base = base
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor())

    def request(self, method: str, path: str, body=None, timeout: float = 60) -> Response:
        data = None
        headers = {"Accept": "*/*"}
        if body is not None:
            data = json.dumps(body, ensure_ascii=False).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(
            self.base + path, data=data, headers=headers, method=method
        )
        try:
            with self.opener.open(req, timeout=timeout) as resp:
                return Response(resp.status, resp.read(), dict(resp.headers))
        except urllib.error.HTTPError as exc:
            return Response(exc.code, exc.read(), dict(exc.headers))

    def get(self, path: str, **kw) -> Response:
        return self.request("GET", path, **kw)

    def post(self, path: str, body=None, **kw) -> Response:
        return self.request("POST", path, {} if body is None else body, **kw)


def start_rust(binary: Path, cfg_path: Path, log_path: Path, env: dict, port: int, cwd: Path):
    log_handle = log_path.open("wb")
    proc = subprocess.Popen(
        [str(binary), "-c", str(cfg_path)],
        cwd=str(cwd),
        stdout=log_handle,
        stderr=subprocess.STDOUT,
        env=env,
    )
    base = f"http://127.0.0.1:{port}"
    anon = Client(base)
    for _ in range(200):
        if proc.poll() is not None:
            break
        try:
            r = anon.request("GET", "/api/health", timeout=2)
            if r.status == 200:
                return proc, base, anon, log_handle
        except Exception:  # noqa: BLE001
            pass
        time.sleep(0.1)
    log_handle.flush()
    text = log_path.read_text(encoding="utf-8", errors="replace")[-3000:]
    raise RuntimeError(f"Rust 服务未启动：\n{text}")


def stop_rust(proc: subprocess.Popen, handle) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    try:
        handle.close()
    except Exception:  # noqa: BLE001
        pass


def login(client: Client) -> None:
    r = client.post("/api/login", {"username": "admin", "password": "admin"})
    if r.status != 200:
        raise RuntimeError(f"登录失败：{r.status} {r.text[:200]}")


def same_path(a, b) -> bool:
    if not isinstance(a, str):
        return False
    return Path(a) == Path(b)


def item_of(client: Client, needle: str) -> dict | None:
    r = client.get(f"/api/items?status=all&page=1&size=200&q={urllib.parse.quote(needle)}")
    if r.status != 200:
        return None
    items = r.json().get("items") or []
    for it in items:
        if it.get("path") == needle or it.get("name") == needle:
            return it
    return None


def db_exec(db_path: Path, sql: str, params=()) -> None:
    conn = sqlite3.connect(str(db_path), timeout=10)
    try:
        conn.execute(sql, params)
        conn.commit()
    finally:
        conn.close()


def db_one(db_path: Path, sql: str, params=()):
    conn = sqlite3.connect(str(db_path), timeout=10)
    try:
        return conn.execute(sql, params).fetchone()
    finally:
        conn.close()


def write_products(source: Path, jpeg_bytes: bytes) -> None:
    stem = source.with_suffix("")
    Path(str(stem) + "-poster.jpg").write_bytes(jpeg_bytes)
    Path(str(stem) + "-fanart.jpg").write_bytes(jpeg_bytes)
    Path(str(stem) + "-thumb.jpg").write_bytes(jpeg_bytes)
    Path(str(stem) + ".nfo").write_text(
        "<movie><title>pre</title></movie>\n", encoding="utf-8"
    )


def product_paths(source: Path) -> list[Path]:
    stem = source.with_suffix("")
    return [
        Path(str(stem) + "-poster.jpg"),
        Path(str(stem) + "-fanart.jpg"),
        Path(str(stem) + "-thumb.jpg"),
        Path(str(stem) + ".nfo"),
    ]


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-files-")).resolve()
    procs: list[subprocess.Popen] = []
    handles: list = []
    try:
        root1 = work / "media-one"
        root2 = work / "media-two"
        outside = work / "outside"
        sub1 = root1 / "电影A"
        sub1_sub = sub1 / "子目录"
        empty_dir = root1 / "空目录"
        run_dir = root1 / "运行中目录"
        hidden = root1 / ".hidden"
        ea_dir = root1 / "@eaDir"
        root2_sub = root2 / "动画"
        for d in (sub1_sub, empty_dir, run_dir, hidden, ea_dir, root2_sub, outside):
            d.mkdir(parents=True, exist_ok=True)

        A = sub1 / "A.strm"
        B = sub1 / "B.strm"
        C = sub1_sub / "C.strm"
        top = root1 / "top.strm"
        D = root2_sub / "D.strm"
        E = run_dir / "运行中E.strm"
        for f in (A, B, C, top, D, E):
            f.write_text("http://127.0.0.1:9/v.mp4\n", encoding="utf-8")
        top.write_text("http://127.0.0.1:9/top.mp4\n", encoding="utf-8")
        (hidden / "h.strm").write_text("http://127.0.0.1:9/h.mp4\n", encoding="utf-8")
        (ea_dir / "e.strm").write_text("http://127.0.0.1:9/e.mp4\n", encoding="utf-8")
        (root1 / "ignore.txt").write_text("not media\n", encoding="utf-8")

        bin_dir = work / "bin"
        jpeg_bytes = make_jpeg(work / "sample.jpg")
        probe_exe, ffmpeg_exe = build_fakes(bin_dir, jpeg_bytes)
        # 电影A：A 刮好（海报 + NFO），B 没刮
        Path(str(A.with_suffix("")) + "-poster.jpg").write_bytes(jpeg_bytes)
        Path(str(A.with_suffix("")) + ".nfo").write_text(
            "<movie><title>A</title></movie>\n", encoding="utf-8"
        )
        (root1 / "folder.jpg").write_bytes(jpeg_bytes)

        # 预置任务记录：不同状态各一条
        db_path = work / "state.db"
        store = PyStateStore(db_path)
        sig = lambda p: (str(p), p.stat().st_size, round(p.stat().st_mtime, 3))  # noqa: E731
        store.ensure([sig(A), sig(B), sig(C), sig(top), sig(D), sig(E)])
        sA, mA = A.stat().st_size, round(A.stat().st_mtime, 3)
        store.mark_ok(str(A), "电影A", 120.0, sA, mA)
        sD, mD = D.stat().st_size, round(D.stat().st_mtime, 3)
        store.mark_ok(str(D), "动画D", 60.0, sD, mD)
        store.mark_skipped(str(top), "产物齐全，跳过")
        store.mark_failed(str(B), "地址返回 404 文件可能已被删除", 0.0)
        store.mark_running(str(E))
        store.close()

        port = free_port()
        cfg_path = work / "config.yaml"
        log_dir = work / "logs"
        auth_file = work / "auth.json"
        initial = {
            "scan": {
                "roots": [str(root1), str(root2)],
                "extensions": [".strm"],
                "recursive": True,
                "mode": "manual",
                "autostart": False,
                "interval_minutes": 0,
                "schedule_mode": "incremental",
                "concurrency": 2,
                "timeout": 10,
                "probe_timeout": 5,
            },
            "scrape": {
                "frames": 2,
                "frame_positions": [0.15, 0.75],
                "poster": {
                    "width": 1000, "height": 1500, "mode": "crop", "mode_explicit": True
                },
                "fanart": {"width": 1920, "height": 1080},
                "thumb": {
                    "enabled": True, "width": 1000, "height": 562, "enabled_explicit": True
                },
                "write_nfo": True,
                "write_poster": True,
                "write_fanart": True,
                "overwrite": "missing",
                "jpeg_quality": 90,
            },
            "links": {
                "enabled": True,
                "max_inflight": 2,
                "per_host_inflight": 2,
                "rate_per_minute": 60,
                "min_gap_ms": 0,
                "batch_size": 20,
                "retry_base_seconds": 30,
                "retry_max_attempts": 5,
                "link_ttl_minutes": 360,
                "host_map": {},
            },
            "servers": [],
            "web": {
                "enabled": True,
                "host": "127.0.0.1",
                "port": port,
                "auth": {
                    "enabled": True,
                    "session_hours": 12,
                    "file": str(auth_file),
                    "trust_proxy": False,
                },
            },
            "storage": {"state_db": str(db_path)},
            "log": {
                "level": "DEBUG",
                "dir": str(log_dir),
                "file": "strm-scraper.log",
                "max_mb": 5,
                "backups": 5,
                "console": False,
            },
        }
        cfg_path.write_text(
            yaml.safe_dump(initial, allow_unicode=True, sort_keys=False),
            encoding="utf-8",
        )
        env = dict(os.environ)
        env["WS_FFPROBE_PATH"] = str(probe_exe)
        env["WS_FFMPEG_PATH"] = str(ffmpeg_exe)

        print("[1] 启动与登录、新路由需要鉴权")
        proc, base, anon, log_handle = start_rust(
            binary, cfg_path, work / "server.out", env, port, work
        )
        procs.append(proc)
        handles.append(log_handle)
        for path in (
            "/api/logs",
            "/api/logs/file",
            "/api/logs/download",
            "/api/files",
            "/api/items/tree",
            "/api/items/groups",
            "/api/links/list",
        ):
            r = anon.get(path)
            body = r.json() if r.status == 401 else {}
            check(f"未登录 {path} 返回 401", r.status == 401 and body.get("need_login") is True, f"{r.status}")
        client = Client(base)
        login(client)

        # ---------- [2] 日志接口 ----------
        print("\n[2] 日志接口")
        r = client.get("/api/logs")
        data = r.json() if r.status == 200 else {}
        logs = data.get("logs") or []
        check("GET /api/logs 200 且字段齐全", r.status == 200 and isinstance(logs, list) and isinstance(data.get("last_id"), int), r.text[:200])
        check("日志条目字段与级别样式", bool(logs) and all(
            set(e) >= {"id", "time", "level", "level_style", "name", "item", "message"} for e in logs
        ) and all(e["level_style"] in ("dim", "info", "warn", "err") for e in logs), str(logs[:1]))
        last_id = data.get("last_id", 0)
        check("last_id 大于 0", last_id > 0, str(last_id))
        r = client.get("/api/logs?level=WARNING")
        warns = r.json().get("logs") or []
        check("level=WARNING 只留 WARNING 及以上", r.status == 200 and all(e["level"] in ("WARNING", "ERROR", "CRITICAL") for e in warns), str(warns[:2]))
        r = client.get("/api/logs?q=" + urllib.parse.quote("登录成功"))
        hits = r.json().get("logs") or []
        check("q 关键字过滤命中登录日志", r.status == 200 and bool(hits) and all("登录成功" in e["message"] for e in hits), str(hits[:1]))
        r = client.get(f"/api/logs?since={last_id}")
        check("since=last_id 只返回新日志（此刻应为空）", r.status == 200 and (r.json().get("logs") or []) == [], r.text[:200])
        r = client.get("/api/logs?limit=1")
        got = r.json().get("logs") or []
        check("limit=1 只返回最后一条且 id == last_id", r.status == 200 and len(got) == 1 and got[0]["id"] == last_id, str(got))
        for bad in ("limit=0", "limit=1001", "limit=abc", "since=-1", "since=x"):
            r = client.get(f"/api/logs?{bad}")
            check(f"/api/logs?{bad} → 422", r.status == 422, f"{r.status} {r.text[:80]}")

        r = client.get("/api/logs/file")
        data = r.json() if r.status == 200 else {}
        lines = data.get("lines") or []
        log_file = log_dir / "strm-scraper.log"
        check("GET /api/logs/file 返回 path 与 lines", r.status == 200 and same_path(data.get("path"), str(log_file)) and bool(lines), f"{data.get('path')} {len(lines)}")
        check("日志文件内容含启动日志行", any("strm-scraper" in ln or "监听" in ln or "启动" in ln or "已就绪" in ln or "scraper" in ln for ln in lines), str(lines[:3]))
        r = client.get("/api/logs/file?limit=1")
        check("logs/file limit=1 只留一行", r.status == 200 and len(r.json().get("lines") or []) == 1, r.text[:100])
        for bad in ("limit=0", "limit=2001", "limit=zz"):
            r = client.get(f"/api/logs/file?{bad}")
            check(f"logs/file?{bad} → 422", r.status == 422, str(r.status))

        r = client.get("/api/logs/download")
        check("GET /api/logs/download 返回日志文件正文", r.status == 200 and "登录成功" in r.text and r.header("Content-Type").startswith("text/plain"), f"{r.status} {r.header('Content-Type')} {r.text[:80]}")
        check("download 带附件头", "attachment" in r.header("Content-Disposition") and "strm-scraper.log" in r.header("Content-Disposition"), r.header("Content-Disposition"))
        err_file = log_dir / "errors-strm-scraper.log"
        # 启动时可能已写入过警告（例如上次退出有卡在处理中的记录），先清掉再测「不存在 → 404」
        if err_file.exists():
            err_file.unlink()
        r = client.get("/api/logs/download?which=errors")
        check("errors 日志不存在时 404 且文案对齐", r.status == 404 and r.json().get("detail") == "日志文件不存在（可能 log.dir 未配置或还没写）", f"{r.status} {r.text[:120]}")
        err_file.write_text("2026-01-01 00:00:00 ERROR [web] boom\n", encoding="utf-8")
        r = client.get("/api/logs/download?which=errors")
        check("which=errors 下载错误日志", r.status == 200 and "boom" in r.text and err_file.name in r.header("Content-Disposition"), f"{r.status} {r.header('Content-Disposition')}")
        r = client.get("/api/logs/download?which=other")
        check("which 非 errors 走主日志", r.status == 200 and "登录成功" in r.text, str(r.status))

        # ---------- [3] /api/files 目录列表 ----------
        print("\n[3] GET /api/files 目录浏览")
        r = client.get("/api/files")
        data = r.json() if r.status == 200 else {}
        dirs = data.get("dirs") or []
        files = data.get("files") or []
        by_name = {d["name"]: d for d in dirs}
        check("根目录：ok/path/parent/roots/breadcrumb", r.status == 200 and data.get("ok") is True and same_path(data.get("path"), str(root1)) and data.get("parent") is None
              and len(data.get("roots") or []) == 2 and same_path(data["roots"][0], str(root1)) and same_path(data["roots"][1], str(root2))
              and len(data.get("breadcrumb") or []) == 1 and data["breadcrumb"][0]["name"] == root1.name and same_path(data["breadcrumb"][0]["path"], str(root1)), r.text[:400])
        check("跳过隐藏目录与 @eaDir，普通文件不进列表", set(by_name) == {"电影A", "空目录", "运行中目录"} and [f["name"] for f in files] == ["top.strm"], f"dirs={list(by_name)} files={[f['name'] for f in files]}")
        ma = by_name.get("电影A", {})
        check("目录汇总：电影A（own/count/scraped/poster/art/subs/depth）", ma.get("own") == 2 and ma.get("count") == 3 and ma.get("scraped") == 1
              and ma.get("poster") == 1 and ma.get("art") == 0 and ma.get("subs") == 1 and ma.get("depth") == 1
              and ma.get("pinned") == 0 and ma.get("pin_name") == "" and same_path(ma.get("path"), str(sub1)) and isinstance(ma.get("mtime"), (int, float)), str(ma))
        me = by_name.get("空目录", {})
        check("目录汇总：空目录全 0", me.get("count") == 0 and me.get("own") == 0 and me.get("scraped") == 0 and me.get("poster") == 0 and me.get("subs") == 0 and me.get("depth") == 1, str(me))
        mr = by_name.get("运行中目录", {})
        check("目录汇总：运行中目录", mr.get("own") == 1 and mr.get("count") == 1 and mr.get("scraped") == 0 and mr.get("depth") == 1, str(mr))
        top_row = files[0] if files else {}
        check("文件行字段：top.strm（跳过状态 + 目录封面 + 深度 0）", top_row.get("status") == "skipped" and top_row.get("reason") == "产物齐全，跳过"
              and top_row.get("title") == "" and top_row.get("duration") == 0.0 and top_row.get("frame_at") == 0.0
              and top_row.get("dir_depth") == 0 and top_row.get("folder_art") is True and top_row.get("folder_pin") == 0 and top_row.get("pin_name") == ""
              and top_row.get("artifacts") == {"nfo": 0, "poster": 0, "fanart": 0, "thumb": 0}
              and top_row.get("size") == top.stat().st_size and isinstance(top_row.get("mtime"), float) and same_path(top_row.get("path"), str(top)), str(top_row))

        r = client.get("/api/files?path=" + urllib.parse.quote(str(sub1)))
        data = r.json() if r.status == 200 else {}
        check("子目录：parent 指向媒体库根", r.status == 200 and same_path(data.get("parent"), str(root1)), str(data.get("parent")))
        check("子目录：面包屑两段", len(data.get("breadcrumb") or []) == 2 and data["breadcrumb"][1]["name"] == "电影A" and same_path(data["breadcrumb"][1]["path"], str(sub1)), str(data.get("breadcrumb")))
        dmap = {d["name"]: d for d in (data.get("dirs") or [])}
        fmap = {f["name"]: f for f in (data.get("files") or [])}
        check("子目录列表：只含子目录 子目录", set(dmap) == {"子目录"} and set(fmap) == {"A.strm", "B.strm"}, f"{list(dmap)} {list(fmap)}")
        ms = dmap.get("子目录", {})
        check("深层目录汇总（depth=2，子目录 C.strm）", ms.get("own") == 1 and ms.get("count") == 1 and ms.get("scraped") == 0 and ms.get("poster") == 0 and ms.get("art") == 0 and ms.get("subs") == 0 and ms.get("depth") == 2, str(ms))
        fa = fmap.get("A.strm", {})
        check("文件行 A.strm：ok 状态与标题 / 产物计数", fa.get("status") == "ok" and fa.get("title") == "电影A" and fa.get("duration") == 120.0
              and fa.get("dir_depth") == 1 and fa.get("folder_art") is False and fa.get("folder_pin") == 0
              and fa.get("artifacts", {}).get("poster") == len(jpeg_bytes) and fa.get("artifacts", {}).get("nfo", 0) > 0, str(fa))
        fb = fmap.get("B.strm", {})
        check("文件行 B.strm：failed 状态与原因", fb.get("status") == "failed" and fb.get("reason") == "地址返回 404 文件可能已被删除" and fb.get("title") == "" and fb.get("folder_art") is False, str(fb))

        r = client.get("/api/files?path=" + urllib.parse.quote(str(empty_dir)))
        data = r.json() if r.status == 200 else {}
        check("空目录：dirs/files 为空、parent 为媒体库根", r.status == 200 and data.get("dirs") == [] and data.get("files") == [] and same_path(data.get("parent"), str(root1)), r.text[:200])

        r = client.get("/api/files?q=top")
        data = r.json() if r.status == 200 else {}
        check("q=top 只留 top.strm", [f["name"] for f in data.get("files") or []] == ["top.strm"] and (data.get("dirs") or []) == [], r.text[:200])
        r = client.get("/api/files?q=" + urllib.parse.quote("电影"))
        data = r.json() if r.status == 200 else {}
        check("q=电影 只留目录 电影A", [d["name"] for d in data.get("dirs") or []] == ["电影A"] and (data.get("files") or []) == [], r.text[:200])

        r = client.get("/api/files?sort=name&order=asc")
        names_asc = [d["name"] for d in (r.json().get("dirs") or [])]
        r = client.get("/api/files?sort=name&order=desc")
        names_desc = [d["name"] for d in (r.json().get("dirs") or [])]
        check("目录按名称升降序（文件夹始终在文件前）", names_asc == sorted(names_asc, key=str.lower) and names_desc == list(reversed(names_asc)) and len(names_asc) == 3, f"{names_asc} / {names_desc}")
        r = client.get("/api/files?path=" + urllib.parse.quote(str(sub1)) + "&sort=size&order=asc")
        sizes = [f["size"] for f in (r.json().get("files") or [])]
        check("文件按大小升序", sizes == sorted(sizes) and len(sizes) == 2, str(sizes))

        r = client.get("/api/files?path=" + urllib.parse.quote(str(sub1)) + "&limit=1")
        data = r.json() if r.status == 200 else {}
        check("limit 限制文件条数并标记 truncated", r.status == 200 and len(data.get("files") or []) == 1 and data.get("truncated") is True, f"{len(data.get('files') or [])} {data.get('truncated')}")
        r = client.get("/api/files?path=" + urllib.parse.quote(str(sub1)) + "&limit=10")
        check("文件未超限时 truncated 为 False", r.status == 200 and r.json().get("truncated") is False, str(r.status))
        r = client.get("/api/files?path=" + urllib.parse.quote(str(root1 / "no-such-dir")))
        check("不存在的目录 → 404 目录不存在", r.status == 404 and r.json().get("detail") == "目录不存在", f"{r.status} {r.text[:100]}")
        r = client.get("/api/files?path=relative/dir")
        check("相对路径 → 400", r.status == 400 and r.json().get("detail") == "路径必须是绝对路径", f"{r.status} {r.text[:100]}")
        r = client.get("/api/files?path=" + urllib.parse.quote(str(outside)))
        check("库外路径 → 403", r.status == 403 and r.json().get("detail") == "该路径不在扫描目录内，已拒绝", f"{r.status} {r.text[:100]}")
        for bad in ("limit=0", "limit=2001", "limit=x"):
            r = client.get(f"/api/files?{bad}")
            check(f"/api/files?{bad} → 422", r.status == 422, str(r.status))

        # ---------- [4] /api/files/expand ----------
        print("\n[4] POST /api/files/expand")
        r = client.post("/api/files/expand", {"dirs": [str(sub1)]})
        data = r.json() if r.status == 200 else {}
        exp = sorted([str(A), str(B), str(C)])
        check("递归展开（默认）含子目录且排序", r.status == 200 and data.get("ok") is True and data.get("paths") == exp and data.get("count") == 3
              and data.get("per", {}).get(str(sub1)) == exp and data.get("truncated") is False
              and data.get("message") == "展开 1 个目录，共 3 个 strm", str(data))
        r = client.post("/api/files/expand", {"dirs": [str(sub1)], "recursive": False})
        exp2 = sorted([str(A), str(B)])
        check("非递归只展开当前层", r.status == 200 and r.json().get("paths") == exp2 and r.json().get("count") == 2 and r.json().get("message") == "展开 1 个目录，共 2 个 strm", r.text[:200])
        r = client.post("/api/files/expand", {"dirs": [str(root1), str(root2)]})
        data = r.json() if r.status == 200 else {}
        all_expected = sorted(str(p) for p in (A, B, C, top, E, D))
        check("多目录展开、跳过隐藏与 @eaDir / 非媒体", r.status == 200 and sorted(data.get("paths") or []) == all_expected and data.get("count") == 6
              and data.get("message") == "展开 2 个目录，共 6 个 strm", str(data))
        r = client.post("/api/files/expand", {"dirs": [str(root1)], "limit": 1})
        data = r.json() if r.status == 200 else {}
        check("limit=1 截断（当前目录扫完才判超限）", r.status == 200 and data.get("truncated") is True and data.get("count") == 1
              and data.get("paths") == [str(top)], str(data))
        missing = str(root1 / "no-such-dir")
        r = client.post("/api/files/expand", {"dirs": [str(root2_sub), missing], "recursive": False})
        data = r.json() if r.status == 200 else {}
        check("部分失败：ok=True、per 只留成功目录、message 为错误拼接", r.status == 200 and data.get("ok") is True and set(data.get("per", {})) == {str(root2_sub)}
              and data.get("per", {}).get(str(root2_sub)) == [str(D)] and data.get("count") == 1 and data.get("message") == f"{missing}：不是目录", str(data))
        r = client.post("/api/files/expand", {"dirs": [str(outside), "relative/x"]})
        data = r.json() if r.status == 200 else {}
        msg = f"{outside}：该路径不在扫描目录内，已拒绝；relative/x：路径必须是绝对路径"
        check("全部失败：ok=False、错误逐条拼接", r.status == 200 and data.get("ok") is False and data.get("per") == {} and data.get("paths") == []
              and data.get("count") == 0 and data.get("message") == msg, str(data))
        r = client.post("/api/files/expand", {"dirs": []})
        check("没有选中目录 → 400", r.status == 400 and r.json().get("detail") == "没有选中目录", f"{r.status} {r.text[:100]}")

        # ---------- [5] /api/files/delete ----------
        print("\n[5] POST /api/files/delete")
        X = sub1 / "X.strm"
        X.write_text("http://127.0.0.1:9/x.mp4\n", encoding="utf-8")
        write_products(X, jpeg_bytes)
        db_exec(
            str(db_path),
            "INSERT OR REPLACE INTO items(path,size,mtime,status,reason,title,duration,attempts,updated,added) VALUES(?,?,?,?,?,?,?,?,?,?)",
            (str(X), X.stat().st_size, round(X.stat().st_mtime, 3), "ok", "", "X", 10.0, 1, time.time(), time.time()),
        )
        r = client.post("/api/files/delete", {"paths": [str(X)], "what": ["poster", "nfo"]})
        data = r.json() if r.status == 200 else {}
        check("删指定产物并重置记录", r.status == 200 and data.get("ok") is True and data.get("removed") == 2 and data.get("reset") == 1
              and data.get("errors") == [] and data.get("message") == "已删除 2 个产物文件，1 条记录已重置，下次开始任务会重新生成", str(data))
        check("只删了 poster 与 nfo，fanart/thumb 保留", not product_paths(X)[0].exists() and not product_paths(X)[3].exists() and product_paths(X)[1].exists() and product_paths(X)[2].exists()
              and X.exists(), "")
        row = db_one(str(db_path), "SELECT status, reason FROM items WHERE path=?", (str(X),))
        check("记录状态回到 pending", bool(row) and row[0] == "pending" and row[1] == "", str(row))

        r = client.post("/api/files/delete", {"paths": [str(X)], "what": ["fanart"], "reset": False})
        data = r.json() if r.status == 200 else {}
        check("reset=False 只删产物不重置", r.status == 200 and data.get("removed") == 1 and data.get("reset") == 0 and data.get("message") == "已删除 1 个产物文件", str(data))
        row = db_one(str(db_path), "SELECT status FROM items WHERE path=?", (str(X),))
        check("reset=False 记录保持 pending 不变", bool(row) and row[0] == "pending", str(row))

        r = client.post("/api/files/delete", {"paths": [str(X)]})
        data = r.json() if r.status == 200 else {}
        check("默认 what 删剩下全部产物", r.status == 200 and data.get("removed") == 1 and data.get("reset") == 1, str(data))
        r = client.post("/api/files/delete", {"paths": [str(X)]})
        data = r.json() if r.status == 200 else {}
        check("已经没有产物时的文案", r.status == 200 and data.get("removed") == 0 and data.get("errors") == [] and data.get("reset") == 1
              and data.get("message") == "选中的文件本来就没有这些产物", str(data))
        r = client.post("/api/files/delete", {"paths": [str(X)], "what": ["bogus"]})
        check("what 全是无效类型 → 400", r.status == 400 and r.json().get("detail") == "没有选中要删除的产物类型", f"{r.status} {r.text[:100]}")
        r = client.post("/api/files/delete", {"paths": []})
        check("paths 为空 → 400", r.status == 400 and r.json().get("detail") == "没有选中文件", f"{r.status} {r.text[:100]}")
        r = client.post("/api/files/delete", {"paths": [str(outside / "x.strm")]})
        data = r.json() if r.status == 200 else {}
        check("库外路径只记错误不中断", r.status == 200 and data.get("ok") is False and data.get("removed") == 0 and data.get("reset") == 0
              and data.get("message") == "已删除 0 个产物文件" and data.get("errors") == [f"{outside / 'x.strm'}：该路径不在扫描目录内，已拒绝"], str(data))
        r = client.post("/api/files/delete", {"paths": ["relative/x.strm"]})
        data = r.json() if r.status == 200 else {}
        check("相对路径进入错误列表", r.status == 200 and data.get("errors") == ["relative/x.strm：路径必须是绝对路径"], str(data))
        db_exec(str(db_path), "DELETE FROM items WHERE path=?", (str(X),))

        # ---------- [6] 任务分组 / 目录树 ----------
        print("\n[6] GET /api/items/groups 与 /api/items/tree")
        # 服务启动时会把上次遗留的 running 记录恢复成 pending；这里重新置一条 running 来测「处理中」统计与删除保护
        db_exec(str(db_path), "UPDATE items SET status='running' WHERE path=?", (str(E),))
        r = client.get("/api/items/groups")
        data = r.json() if r.status == 200 else {}
        gmap = {g["name"]: g for g in (data.get("groups") or [])}
        check("groups 基本结构", r.status == 200 and data.get("total") == len(data.get("groups") or []) and isinstance(data.get("truncated"), bool)
              and isinstance((data.get("counts") or {}).get("total"), int), r.text[:200])
        ga = gmap.get("电影A", {})
        check("分组 电影A：统计与装饰字段", ga.get("total") == 2 and ga.get("ok") == 1 and ga.get("failed") == 1 and ga.get("done") == 1 and ga.get("pct") == 50
              and ga.get("rel") == "电影A" and ga.get("depth") == 1 and ga.get("folder_art") is True and ga.get("pinned") == 0 and ga.get("pin_name") == ""
              and same_path(ga.get("path"), str(sub1)), str(ga))
        gs = gmap.get("子目录", {})
        check("分组 子目录：pending 与 depth=2 无封面", gs.get("total") == 1 and gs.get("pending") == 1 and gs.get("done") == 0 and gs.get("pct") == 0
              and gs.get("rel") == str(Path("电影A") / "子目录") and gs.get("depth") == 2 and gs.get("folder_art") is False, str(gs))
        gt = gmap.get(root1.name, {})
        check("分组 根（top.strm）：rel 为空、depth=0", gt.get("total") == 1 and gt.get("skipped") == 1 and gt.get("rel") == "" and gt.get("depth") == 0 and gt.get("folder_art") is True, str(gt))
        gr = gmap.get("运行中目录", {})
        check("分组 运行中目录：running 计数", gr.get("total") == 1 and gr.get("running") == 1, str(gr))
        r = client.get("/api/items/groups?limit=1")
        data = r.json() if r.status == 200 else {}
        check("groups limit=1 截断", r.status == 200 and len(data.get("groups") or []) == 1 and data.get("total") == 1 and data.get("truncated") is True, str(data.get("total")))

        r = client.get("/api/items/tree")
        data = r.json() if r.status == 200 else {}
        check("tree 顶层字段", r.status == 200 and same_path(data.get("root"), str(root1)) and len(data.get("libs") or []) == 2
              and isinstance(data.get("counts"), dict) and isinstance(data.get("truncated"), bool), r.text[:300])
        libs = data.get("libs") or []
        lib1 = libs[0] if libs else {}
        lib2 = libs[1] if len(libs) > 1 else {}
        check("libs[0]（媒体库一）聚合统计", same_path(lib1.get("path"), str(root1)) and lib1.get("name") == root1.name and lib1.get("dirs") == 4
              and lib1.get("total") == 5 and lib1.get("ok") == 1 and lib1.get("skipped") == 1 and lib1.get("failed") == 1
              and lib1.get("pending") == 1 and lib1.get("running") == 1 and lib1.get("done") == 2 and lib1.get("pct") == 40, str(lib1))
        check("libs[1]（媒体库二）聚合统计", same_path(lib2.get("path"), str(root2)) and lib2.get("dirs") == 1 and lib2.get("total") == 1
              and lib2.get("ok") == 1 and lib2.get("done") == 1 and lib2.get("pct") == 100, str(lib2))
        nodes = data.get("nodes") or []
        check("tree 根节点为媒体库根", len(nodes) == 1 and same_path(nodes[0]["path"], str(root1)) and nodes[0]["kind"] == "root"
              and nodes[0]["hasItems"] is True and nodes[0]["parent"] == "" and nodes[0]["depth"] == 0, str(nodes[:1])[:300])
        root_node = nodes[0] if nodes else {}
        check("根节点子树汇总", root_node.get("total") == 5 and root_node.get("ok") == 1 and root_node.get("skipped") == 1 and root_node.get("failed") == 1
              and root_node.get("pending") == 1 and root_node.get("running") == 1 and root_node.get("done") == 2 and root_node.get("pct") == 40
              and root_node.get("dirs") == 4 and root_node.get("folder_art") is True, str({k: root_node.get(k) for k in ("total", "ok", "dirs", "pct")}))
        kids = {c["name"]: c for c in (root_node.get("children") or [])}
        check("根节点子节点：电影A 与 运行中目录", set(kids) == {"电影A", "运行中目录"}, str(list(kids)))
        ka = kids.get("电影A", {})
        check("电影A 节点：leaf、hasItems、parent 与统计（含子目录汇总）", ka.get("kind") == "leaf" and ka.get("hasItems") is True and same_path(ka.get("parent"), str(root1))
              and ka.get("total") == 3 and ka.get("ok") == 1 and ka.get("failed") == 1 and ka.get("pending") == 1
              and ka.get("done") == 1 and ka.get("pct") == 33
              and ka.get("depth") == 1 and ka.get("dirs") == 2 and ka.get("folder_art") is True,
              str({k: ka.get(k) for k in ("kind", "hasItems", "parent", "total", "ok", "failed", "done", "pct", "depth", "dirs", "folder_art")}))
        ka_kids = {c["name"]: c for c in (ka.get("children") or [])}
        check("电影A 下补出中间层节点 子目录", set(ka_kids) == {"子目录"}, str(list(ka_kids)))
        ksub = ka_kids.get("子目录", {})
        check("子目录节点：leaf、无封面、depth=2", ksub.get("kind") == "leaf" and ksub.get("hasItems") is True and same_path(ksub.get("parent"), str(sub1))
              and ksub.get("total") == 1 and ksub.get("pending") == 1 and ksub.get("depth") == 2 and ksub.get("folder_art") is False, str(ksub)[:400])
        check("根节点 updated/added 为数值", isinstance(root_node.get("added"), (int, float)) and isinstance(root_node.get("updated"), (int, float)), str(root_node.get("added")))

        r = client.get("/api/items/tree?sort=name&order=asc")
        data = r.json() if r.status == 200 else {}
        asc = [c["name"] for c in (data["nodes"][0]["children"] if data.get("nodes") else [])]
        r = client.get("/api/items/tree?sort=name&order=desc")
        data = r.json() if r.status == 200 else {}
        desc = [c["name"] for c in (data["nodes"][0]["children"] if data.get("nodes") else [])]
        check("tree 按名称升降序", asc == sorted(asc, key=str.lower) and desc == list(reversed(asc)) and len(asc) == 2, f"{asc} / {desc}")

        r = client.get("/api/items/tree?root=" + urllib.parse.quote(str(root2)))
        data = r.json() if r.status == 200 else {}
        check("tree root=媒体库二：仅该库、中间层节点 kind=dir", r.status == 200 and same_path(data.get("root"), str(root2)) and len(data.get("libs") or []) == 2
              and len(data.get("nodes") or []) == 1 and same_path(data["nodes"][0]["path"], str(root2)) and data["nodes"][0]["kind"] == "dir"
              and data["nodes"][0]["hasItems"] is False and data.get("total") == 1, r.text[:400])
        r = client.get("/api/items/tree?root=" + urllib.parse.quote(str(root2)))
        d2 = (r.json().get("nodes") or [{}])[0]
        d2kids = d2.get("children") or []
        check("媒体库二树：子节点 动画 leaf", len(d2kids) == 1 and same_path(d2kids[0]["path"], str(root2_sub)) and d2kids[0]["kind"] == "leaf"
              and d2kids[0]["total"] == 1 and same_path(d2kids[0]["parent"], str(root2)) and d2.get("total") == 1, str(d2kids)[:300])
        r = client.get("/api/items/tree?root=" + urllib.parse.quote(str(work / "no-lib")))
        data = r.json() if r.status == 200 else {}
        check("tree 未知 root：保留原值、nodes 为空", r.status == 200 and data.get("root") == str(work / "no-lib") and data.get("nodes") == [] and data.get("total") == 0 and data.get("truncated") is False, str(data.get("root")))
        r = client.get("/api/items/tree?limit=1")
        data = r.json() if r.status == 200 else {}
        check("tree limit=1 截断", r.status == 200 and data.get("total") == 1 and data.get("truncated") is True, f"{data.get('total')} {data.get('truncated')}")
        r = client.get("/api/items/tree?limit=0")
        check("tree limit=0 → 422", r.status == 422, str(r.status))

        # ---------- [7] /api/items/delete ----------
        print("\n[7] POST /api/items/delete")
        r = client.post("/api/items/delete", {})
        check("没有选中任务 → 400", r.status == 400 and r.json().get("detail") == "没有选中任务", f"{r.status} {r.text[:100]}")
        r = client.post("/api/items/delete", {"paths": [str(work / "ghost.strm")]})
        data = r.json() if r.status == 200 else {}
        check("记录已不在列表：ok=False 与文案", r.status == 200 and data.get("ok") is False and data.get("removed") == 0 and data.get("purged") == 0
              and data.get("skipped") == 0 and data.get("message") == "这些任务已经不在列表里了，刷新看看" and "errors" not in data, str(data))
        r = client.post("/api/items/delete", {"paths": [str(E)]})
        data = r.json() if r.status == 200 else {}
        check("运行中的记录跳过并提示", r.status == 200 and data.get("ok") is True and data.get("removed") == 0 and data.get("skipped") == 1
              and data.get("message") == "已从任务列表移除 0 条，1 条正在处理已跳过", str(data))
        check("运行中的记录仍在库里", db_one(str(db_path), "SELECT status FROM items WHERE path=?", (str(E),)) == ("running",))

        P = sub1 / "P.strm"
        P.write_text("http://127.0.0.1:9/p.mp4\n", encoding="utf-8")
        write_products(P, jpeg_bytes)
        db_exec(
            str(db_path),
            "INSERT OR REPLACE INTO items(path,size,mtime,status,reason,title,duration,attempts,updated,added) VALUES(?,?,?,?,?,?,?,?,?,?)",
            (str(P), P.stat().st_size, round(P.stat().st_mtime, 3), "ok", "", "P", 10.0, 1, time.time(), time.time()),
        )
        r = client.post("/api/items/delete", {"paths": [str(P)], "purge": True})
        data = r.json() if r.status == 200 else {}
        check("purge=True 删记录并删 4 个产物", r.status == 200 and data.get("ok") is True and data.get("removed") == 1 and data.get("purged") == 4
              and data.get("skipped") == 0 and data.get("message") == "已从任务列表移除 1 条，删除 4 个产物文件"
              and data.get("errors") == [], str(data))
        check("产物已删、strm 本体保留、记录已删", all(not p.exists() for p in product_paths(P)) and P.exists()
              and db_one(str(db_path), "SELECT COUNT(*) FROM items WHERE path=?", (str(P),)) == (0,))

        Q = sub1 / "Q.strm"
        Q.write_text("http://127.0.0.1:9/q.mp4\n", encoding="utf-8")
        Qp = Q.with_suffix("")
        Path(str(Qp) + "-poster.jpg").write_bytes(jpeg_bytes)
        r = client.post("/api/items/delete", {"paths": [str(Q)], "purge": True})
        data = r.json() if r.status == 200 else {}
        check("记录不在但产物在：只删产物", r.status == 200 and data.get("ok") is True and data.get("removed") == 0 and data.get("purged") == 1
              and data.get("message") == "这些任务不在列表里了，已删掉 1 个产物文件" and data.get("errors") == [], str(data))
        check("Q 的 poster 已删", not Path(str(Qp) + "-poster.jpg").exists())

        Dp = D.with_suffix("")
        Path(str(Dp) + "-poster.jpg").write_bytes(jpeg_bytes)
        r = client.post("/api/items/delete", {"dirs": [str(root2_sub)], "recursive": True, "purge": True})
        data = r.json() if r.status == 200 else {}
        check("按目录删除（递归 + purge）", r.status == 200 and data.get("ok") is True and data.get("removed") == 1 and data.get("purged") == 1
              and data.get("message") == "已从任务列表移除 1 条，删除 1 个产物文件" and D.exists() and not Path(str(Dp) + "-poster.jpg").exists(), str(data))

        r = client.post("/api/items/delete", {"paths": [str(C), str(C)]})
        data = r.json() if r.status == 200 else {}
        check("重复路径去重后删除", r.status == 200 and data.get("ok") is True and data.get("removed") == 1 and data.get("purged") == 0
              and data.get("message") == "已从任务列表移除 1 条", str(data))
        check("C 记录已删除", db_one(str(db_path), "SELECT COUNT(*) FROM items WHERE path=?", (str(C),)) == (0,))

        # ---------- [8] 单条刮削与 /api/files/scrape ----------
        print("\n[8] POST /api/files/scrape 与单条立即刮削")
        scrap_dir = root1 / "刮削测试"
        scrap_dir.mkdir(exist_ok=True)

        def sfile(name: str) -> Path:
            p = scrap_dir / name
            p.write_text(f"http://127.0.0.1:9/{name}.mp4\n", encoding="utf-8")
            return p

        r = client.post("/api/files/scrape", {"paths": []})
        check("没有选中文件 → 400", r.status == 400 and r.json().get("detail") == "没有选中文件", f"{r.status} {r.text[:100]}")

        ghost = str(scrap_dir / "没有这个.strm")
        r = client.post("/api/files/scrape", {"paths": [ghost]})
        data = r.json() if r.status == 200 else {}
        check("全部被拒：ok=False 与文案", r.status == 200 and data.get("ok") is False and data.get("started") is False and data.get("skipped") == 0
              and data.get("message") == "选中的 1 个文件不在媒体库目录里（或已经被移动/删除），刷新列表再看", str(data))

        Sready = sfile("Sready.strm")
        write_products(Sready, jpeg_bytes)
        r = client.post("/api/files/scrape", {"paths": [str(Sready)]})
        data = r.json() if r.status == 200 else {}
        check("产物齐全：不启动并提示", r.status == 200 and data.get("ok") is True and data.get("started") is False and data.get("skipped") == 1
              and data.get("message") == "选中的 1 个文件产物都齐了，不用重刮（要覆盖旧图就点「开始重刮」）", str(data))
        row = db_one(str(db_path), "SELECT status, reason FROM items WHERE path=?", (str(Sready),))
        check("产物齐全的新文件登记为 skipped", row is not None and row[0] == "skipped" and row[1] == "产物齐全，跳过", str(row))

        S1 = sfile("S1.strm")
        r = client.post("/api/files/scrape", {"paths": [str(S1)]})
        data = r.json() if r.status == 200 else {}
        check("单个文件立即单独刮削", r.status == 200 and data.get("ok") is True and data.get("started") is True and data.get("single") is True
              and data.get("skipped") == 0 and data.get("message") == "已开始单独刮削 1 个文件", str(data))
        ok = wait_for(lambda: (client.get("/api/status").json().get("single", {}).get("count") == 0
                               and (item_of(client, str(S1)) or {}).get("status") == "ok"), timeout=20)
        it = item_of(client, str(S1)) or {}
        check("单独刮削完成后状态 ok、标题与时长正确", ok and it.get("title") == "S1" and it.get("duration") == 120.5, str(it)[:300])
        check("单独刮削产物落盘", all(p.is_file() and p.stat().st_size > 0 for p in product_paths(S1)), str([p.name for p in product_paths(S1) if not p.exists()]))

        slow = sfile("slow.strm")
        r = client.post("/api/files/scrape", {"paths": [str(slow)]})
        data = r.json() if r.status == 200 else {}
        check("慢文件开始单独刮削", r.status == 200 and data.get("started") is True and data.get("single") is True and data.get("message") == "已开始单独刮削 1 个文件", str(data))
        st = client.get("/api/status").json()
        single = st.get("single") or {}
        check("/api/status 的 single 反映在跑单条任务", single.get("count") == 1 and len(single.get("paths") or []) == 1 and same_path(single["paths"][0], str(slow)), str(single))
        r = client.post("/api/files/scrape", {"paths": [str(slow)]})
        data = r.json() if r.status == 200 else {}
        check("同一文件在跑时再次触发被拒", r.status == 200 and data.get("ok") is False and data.get("started") is False
              and data.get("message") == "这个文件正在执行中，等它跑完", str(data))
        r = client.post("/api/task/pause")
        data = r.json() if r.status == 200 else {}
        check("暂停接口中断单条任务并给出专用文案", r.status == 200 and data.get("ok") is True and data.get("message") == "已中断 1 个单条任务，已退回待处理", f"{r.status} {r.text[:200]}")
        ok = wait_for(lambda: (client.get("/api/status").json().get("single", {}).get("count") == 0
                               and (item_of(client, str(slow)) or {}).get("status") == "pending"), timeout=15)
        check("被中断的单条任务退回 pending", ok and (item_of(client, str(slow)) or {}).get("status") == "pending", str(item_of(client, str(slow)))[:200])

        S2 = sfile("S2.strm")
        write_products(S2, jpeg_bytes)
        db_exec(
            str(db_path),
            "INSERT OR REPLACE INTO items(path,size,mtime,status,reason,title,duration,attempts,updated,added) VALUES(?,?,?,?,?,?,?,?,?,?)",
            (str(S2), S2.stat().st_size, round(S2.stat().st_mtime, 3), "ok", "", "旧标题", 10.0, 1, time.time(), time.time()),
        )
        r = client.post("/api/files/scrape", {"paths": [str(S2)]})
        data = r.json() if r.status == 200 else {}
        check("已刮好且状态 ok 的文件：跳过且不改原记录", r.status == 200 and data.get("started") is False and data.get("skipped") == 1
              and (item_of(client, str(S2)) or {}).get("title") == "旧标题", str(data))
        r = client.post("/api/files/scrape", {"paths": [str(S2)], "force": True})
        data = r.json() if r.status == 200 else {}
        check("force=True 开始重刮", r.status == 200 and data.get("started") is True and data.get("single") is True
              and data.get("message") == "已开始重刮 1 个文件", str(data))
        ok = wait_for(lambda: (client.get("/api/status").json().get("single", {}).get("count") == 0
                               and (item_of(client, str(S2)) or {}).get("title") == "S2"), timeout=20)
        check("重刮完成后标题刷新", ok, str(item_of(client, str(S2)))[:200])

        S3 = sfile("S3.strm")
        S4 = sfile("S4.strm")
        r = client.post("/api/files/scrape", {"paths": [str(S3), str(S4)], "now": True})
        data = r.json() if r.status == 200 else {}
        check("now=True 多个文件逐个立即执行", r.status == 200 and data.get("ok") is True and data.get("started") is True
              and data.get("single") is True and data.get("message") == "已开始单独刮削 2 个文件", str(data))
        ok = wait_for(lambda: (client.get("/api/status").json().get("single", {}).get("count") == 0
                               and (item_of(client, str(S3)) or {}).get("status") == "ok"
                               and (item_of(client, str(S4)) or {}).get("status") == "ok"), timeout=25)
        check("now=True 的两个文件都完成", ok, f"{item_of(client, str(S3))} {item_of(client, str(S4))}")

        S5 = sfile("S5.strm")
        S6 = sfile("S6.strm")
        r = client.post("/api/files/scrape", {"paths": [str(S5), str(S6)]})
        data = r.json() if r.status == 200 else {}
        check("多个文件且未指定 now：交给批量队列", r.status == 200 and data.get("ok") is True and data.get("started") is True
              and "single" not in data and data.get("message") == "已开始刮削选中的 2 个文件", str(data))
        ok = wait_for(lambda: (client.get("/api/status").json().get("state") == "idle"
                               and (item_of(client, str(S5)) or {}).get("status") == "ok"
                               and (item_of(client, str(S6)) or {}).get("status") == "ok"), timeout=25)
        check("批量队列完成两个勾选文件", ok, f"{item_of(client, str(S5))} {item_of(client, str(S6))}")

        # 已有产物 + 缺产物混合：skipped 计入尾部文案
        Sready2 = sfile("Sready2.strm")
        write_products(Sready2, jpeg_bytes)
        S7 = sfile("S7.strm")
        r = client.post("/api/files/scrape", {"paths": [str(Sready2), str(S7)]})
        data = r.json() if r.status == 200 else {}
        check("混合：单独刮削带「产物已齐全跳过」尾注", r.status == 200 and data.get("started") is True and data.get("single") is True
              and data.get("skipped") == 1 and data.get("message") == "已开始单独刮削 1 个文件，1 个产物已齐全跳过", str(data))
        wait_for(lambda: (client.get("/api/status").json().get("single", {}).get("count") == 0
                          and (item_of(client, str(S7)) or {}).get("status") == "ok"), timeout=20)

        # 批量在跑时把新勾选的并入范围；暂停时给暂停提示
        Kslow1 = sfile("Kslow1.strm")
        Kslow2 = sfile("Kslow2.strm")
        r = client.post("/api/files/scrape", {"paths": [str(Kslow1), str(Kslow2)]})
        data = r.json() if r.status == 200 else {}
        check("慢文件批量任务启动", r.status == 200 and data.get("started") is True and data.get("message") == "已开始刮削选中的 2 个文件", str(data))
        started_running = wait_for(lambda: client.get("/api/status").json().get("state") in ("running", "scanning", "paused"), timeout=10)
        J1 = sfile("J1.strm")
        J2 = sfile("J2.strm")
        r = client.post("/api/files/scrape", {"paths": [str(J1), str(J2)]})
        data = r.json() if r.status == 200 else {}
        check("批量任务在跑：新勾选并入当前范围", started_running and r.status == 200 and data.get("ok") is True and data.get("started") is False
              and data.get("message") == "已加入队列 2 个，当前任务会顺带处理", str(data))
        r = client.post("/api/task/pause")
        data = r.json() if r.status == 200 else {}
        check("暂停批量任务", r.status == 200 and data.get("ok") is True and data.get("message") == "已暂停，进行中的任务已中断并退回待处理", str(data))
        J3 = sfile("J3.strm")
        J4 = sfile("J4.strm")
        r = client.post("/api/files/scrape", {"paths": [str(J3), str(J4)]})
        data = r.json() if r.status == 200 else {}
        check("批量任务已暂停：加入队列并提示稍后处理", r.status == 200 and data.get("ok") is True and data.get("started") is False
              and data.get("message") == "已加入队列 2 个，任务已暂停，点「继续任务」后处理", str(data))
        r = client.post("/api/task/cancel")
        data = r.json() if r.status == 200 else {}
        check("取消批量任务", r.status == 200 and data.get("ok") is True and data.get("message") == "已取消，进行中的结果作废并退回待处理", str(data))
        wait_for(lambda: client.get("/api/status").json().get("state") == "idle", timeout=15)
        # 清掉测试里残留的 pending（避免后面链接重试统计干扰）
        for p in (Kslow1, Kslow2, J1, J2, J3, J4, slow):
            db_exec(str(db_path), "DELETE FROM items WHERE path=?", (str(p),))

        # ---------- [9] 直链台账 ----------
        print("\n[9] /api/links 与台账明细 / 重试 / 刷新")
        # 前面第 [8] 节的单条/批量刮削会写直链台账，先清空再种两条测试记录
        db_exec(str(db_path), "DELETE FROM strm_links")
        r = client.get("/api/links")
        data = r.json() if r.status == 200 else {}
        check("/api/links 补齐 ok 与 queue", r.status == 200 and data.get("ok") is True and isinstance(data.get("queue"), dict)
              and set(data["queue"]) == {"pending", "retry_waiting", "retry_due"} and isinstance(data["queue"]["pending"], int)
              and "gate" in data and "registry" in data and "config" in data, str(list(data))[:200])
        r = client.get("/api/links/list")
        data = r.json() if r.status == 200 else {}
        check("links/list 初始为空", r.status == 200 and data.get("ok") is True and data.get("items") == [] and data.get("total") == 0, str(data))

        secret_url = "https://user:pass@example.com:8443/path/top.mp4?sign=abcdef123456"
        second_url = "http://127.0.0.1:9/s1.mp4?k=zzzzzz999999"
        now = time.time()
        db_exec(
            str(db_path),
            "INSERT OR REPLACE INTO strm_links(path,url,host,signature,state,verified_at,expires_at,fail_count,last_error,updated) VALUES(?,?,?,?,?,?,?,?,?,?)",
            (str(top), secret_url, "example.com:8443", "sig1", "stale", now - 100, now, 1, "old", now - 1),
        )
        db_exec(
            str(db_path),
            "INSERT OR REPLACE INTO strm_links(path,url,host,signature,state,verified_at,expires_at,fail_count,last_error,updated) VALUES(?,?,?,?,?,?,?,?,?,?)",
            (str(S1), second_url, "127.0.0.1:9", "sig2", "invalid", now - 100, now, 2, "bad", now),
        )
        r = client.get("/api/links/list")
        data = r.json() if r.status == 200 else {}
        rows = data.get("items") or []
        check("links/list 返回两条且按 updated 倒序", r.status == 200 and data.get("total") == 2 and len(rows) == 2 and same_path(rows[0].get("path"), str(S1)), str(data)[:300])
        row_top = next((x for x in rows if same_path(x.get("path"), str(top))), {})
        check("links/list 直链打码（去凭据、留 host 与尾 6 位）", row_top.get("url") == "https://example.com:8443/…123456"
              and row_top.get("host") == "example.com:8443" and row_top.get("state") == "stale" and row_top.get("fail_count") == 1
              and "pass" not in r.text and "sign=" not in r.text, str(row_top))
        row_s1 = next((x for x in rows if same_path(x.get("path"), str(S1))), {})
        check("links/list 另一条打码结果", row_s1.get("url") == "http://127.0.0.1:9/…999999", str(row_s1.get("url")))
        r = client.get("/api/links/list?state=stale")
        data = r.json() if r.status == 200 else {}
        check("links/list 按 state 过滤", r.status == 200 and data.get("total") == 1 and same_path(data["items"][0]["path"], str(top)), str(data)[:200])
        r = client.get("/api/links/list?limit=1")
        check("links/list limit=1", r.status == 200 and r.json().get("total") == 1, str(r.json().get("total")))
        for bad in ("limit=0", "limit=501", "limit=x"):
            r = client.get(f"/api/links/list?{bad}")
            check(f"links/list?{bad} → 422", r.status == 422, str(r.status))

        r = client.post("/api/links/refresh", {})
        check("links/refresh 缺 path → 400", r.status == 400 and r.json().get("detail") == "缺少 path", f"{r.status} {r.text[:100]}")
        ghost = str(scrap_dir / "ghost-link.strm")
        r = client.post("/api/links/refresh", {"path": ghost})
        check("links/refresh 台账无记录 → 404", r.status == 404 and r.json().get("detail") == "台账里没有这条 strm", f"{r.status} {r.text[:120]}")
        r = client.post("/api/links/refresh", {"path": str(top)})
        data = r.json() if r.status == 200 else {}
        check("links/refresh 无钩子时按 strm 内容更新台账", r.status == 200 and data.get("ok") is True and same_path(data.get("path"), str(top))
              and data.get("changed") is True and data.get("url") == "http://127.0.0.1:9/…op.mp4" and data.get("state") is None
              and data.get("message") == "strm 内容已变化，台账已按文件更新", str(data))
        r = client.post("/api/links/refresh", {"path": str(top)})
        data = r.json() if r.status == 200 else {}
        check("links/refresh 内容一致时不改动", r.status == 200 and data.get("ok") is True and data.get("changed") is False
              and data.get("state") == "fresh" and data.get("url") == "http://127.0.0.1:9/…op.mp4"
              and data.get("message") == "strm 内容与台账一致，未改动（没有刷新钩子，无法验证链接是否仍然可用）", str(data))

        r = client.post("/api/links/retry", {})
        check("links/retry 缺参数 → 400", r.status == 400 and r.json().get("detail") == "要给 paths 或 all=true", f"{r.status} {r.text[:100]}")
        # 重新种一条 failed 记录用于按路径重试
        db_exec(str(db_path), "UPDATE items SET status='failed', reason='x' WHERE path=?", (str(B),))
        r = client.post("/api/links/retry", {"paths": [str(B)]})
        data = r.json() if r.status == 200 else {}
        check("links/retry 按路径放回任务", r.status == 200 and data.get("ok") is True and data.get("requeued") == 1
              and data.get("message") == "已放回 1 个任务，仍按网盘节奏排队执行", str(data))
        check("B 已回到 pending", db_one(str(db_path), "SELECT status FROM items WHERE path=?", (str(B),)) == ("pending",))
        for idx, p in enumerate((B, S1, S7)):
            db_exec(str(db_path), "UPDATE items SET status='failed', reason=? WHERE path=?", (f"manual-{idx}", str(p)))
        failed_before = db_one(str(db_path), "SELECT COUNT(*) FROM items WHERE status='failed'")[0]
        r = client.post("/api/links/retry", {"all": True})
        data = r.json() if r.status == 200 else {}
        check("links/retry all=true 放回全部失败任务", r.status == 200 and data.get("ok") is True and data.get("requeued") == failed_before
              and data.get("message") == f"已放回 {failed_before} 个失败任务，仍按网盘节奏排队执行", f"{data} before={failed_before}")
        check("全部失败任务已回到 pending", db_one(str(db_path), "SELECT COUNT(*) FROM items WHERE status='failed'")[0] == 0)

        # ---------- [10] 指定封面在列表 / 分组里的显示 ----------
        print("\n[10] 指定文件夹封面后的列表与分组字段")
        r = client.post("/api/files/art-pin", {"dir": str(sub1), "source": str(Path(str(A.with_suffix("")) + "-poster.jpg"))})
        check("art-pin 指定封面成功", r.status == 200 and r.json().get("ok") is True, f"{r.status} {r.text[:160]}")
        r = client.get("/api/files")
        dirs = {d["name"]: d for d in (r.json().get("dirs") or [])}
        ma = dirs.get("电影A", {})
        check("列表目录行显示 pinned 与 pin_name", ma.get("pinned") == 1 and ma.get("pin_name") == "A-poster.jpg", str(ma)[:200])
        r = client.get("/api/files?path=" + urllib.parse.quote(str(sub1)))
        files = {f["name"]: f for f in (r.json().get("files") or [])}
        fa = files.get("A.strm", {})
        check("当前目录文件行显示 folder_pin 与 pin_name", fa.get("folder_pin") == 1 and fa.get("pin_name") == "A-poster.jpg" and fa.get("folder_art") is True, str(fa)[:300])
        r = client.get("/api/items/groups")
        groups = {g["name"]: g for g in (r.json().get("groups") or [])}
        ga = groups.get("电影A", {})
        check("items/groups 显示 pinned 与 pin_name", ga.get("pinned") == 1 and ga.get("pin_name") == "A-poster.jpg" and ga.get("folder_art") is True, str(ga)[:300])

        # ---------- [11] 日志断言 ----------
        print("\n[11] 日志文本断言")
        r = client.get("/api/logs/file?limit=2000")
        raw = "\n".join(r.json().get("lines") or [])
        for needle in (
            "登录成功：admin",
            "文件管理：删除 2 个产物，重置 1 条记录",
            "任务列表：移除 1 条记录，删除 4 个产物，跳过 0 条处理中",
            "[单独完成] S1",
            "任务开始（只处理勾选的 2 个文件）",
        ):
            check(f"日志含「{needle}」", needle in raw, raw[-500:])
        r = client.get("/api/logs?q=" + urllib.parse.quote("单独完成"))
        hits = r.json().get("logs") or []
        check("环形缓冲 q=单独完成 能查到", r.status == 200 and bool(hits) and all("单独完成" in e["message"] for e in hits), str(hits[:1])[:200])

        print(f"\n===== 阶段三文件/日志/台账验收：{PASSES} 项通过，{len(FAILS)} 项失败 =====")
        if FAILS:
            for f in FAILS:
                print("  -", f)
            return 1
        return 0
    finally:
        for proc, handle in zip(procs, handles):
            stop_rust(proc, handle)
        for proc in procs:
            if proc.poll() is None:
                proc.kill()
        try:
            import shutil
            shutil.rmtree(work, ignore_errors=True)
        except Exception:  # noqa: BLE001
            pass


if __name__ == "__main__":
    raise SystemExit(main())
