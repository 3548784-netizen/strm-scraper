#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段二（媒体服务器联动 mediaserver）端到端验收。

起一个假的 Emby（记录收到的每个请求与请求体），让真实 Rust 进程带着
三台媒体服务器配置跑起来：fake-emby（正常）、wrong-key（密钥错误）、
bad-jf（连不上），核对：

- 鉴权：未登录 401；启动即探活；/api/status 与 /api/servers 的 servers 字段、
  60 秒连接状态缓存；/api/servers/test 强制复测（含鉴权失败 / 连不上的文案）；
- /api/servers/scan 触发 /Library/Refresh 并清掉索引缓存；
- /api/servers/refresh 手动补图：无记录 / 限流参数 422 / 后台进度
  （running、total、message）/ 重复点击 409 / 同一条目多路径只刷一次 /
  缺失与失败统计 / 刷新参数不含 ReplaceAllImages / 完成后顺带通知目录；
- 选帧 /api/frames/apply：默认后台刷新并在文案里提示，refresh=false 不刷新；
- 扫描刮削结束后自动刷新本轮刮到的文件（worker 刷新钩子）；
- 补文件夹封面 / 指定封面 / 恢复自动后的目录变更通知（/Library/Media/Updated）：
  写了新的、删了旧副本的层都通知；已就绪跳过的层不通知；指定封面同步通知；
- 未配置媒体服务器的进程：空 servers、各类「没有启用中的媒体服务器」文案、
  folder-poster / art-pin / frames apply 的「未配服务器」提示。

用法：
    python tools/check_rust_phase2_mediaserver.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow 与 gcc（默认找 PATH 或 ~/.workbuddy/toolchains/mingw64）。
"""
from __future__ import annotations

import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools"))

try:
    from PIL import Image
except Exception as exc:  # noqa: BLE001
    raise SystemExit(f"缺少 Pillow，请先 pip install pillow：{exc}")

from check_rust_phase2 import binary_path, free_port  # noqa: E402
from check_rust_phase2_picker import build_logging_fakes, make_jpeg  # noqa: E402

FAKE_KEY = "fake-key"
FAILS: list[str] = []
PASSES = 0


def check(name: str, cond: bool, detail: str = "") -> None:
    global PASSES
    if cond:
        PASSES += 1
        print(f"  ok   {name}")
    else:
        FAILS.append(f"{name}: {detail}")
        print(f"  FAIL {name}: {detail}")


# ---------------------------------------------------------------- 假 Emby


class _Server(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address) -> None:  # noqa: D401
        # 客户端（reqwest）在进程退出时会直接掐断 keep-alive 连接，不用刷屏
        return


class FakeEmby:
    """假的 Emby / Jellyfin：按配置的条目表回应 /Items，记录所有请求。"""

    def __init__(self) -> None:
        outer = self
        self.lock = threading.Lock()
        self.seen: list[dict] = []
        self.items: dict[str, dict] = {}
        self.broken_ids: set[str] = set()
        self.hold_refresh: threading.Event | None = None
        self.last_items_at: float = 0.0

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):  # noqa: D401
                return

            def _send(self, status: int, payload: dict | None = None) -> None:
                raw = b"" if payload is None else json.dumps(payload).encode("utf-8")
                self.send_response(status)
                if payload is not None:
                    self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                if raw:
                    self.wfile.write(raw)

            def _read_body(self) -> str:
                length = int(self.headers.get("Content-Length") or 0)
                return self.rfile.read(length).decode("utf-8") if length else ""

            def _auth_ok(self, parsed: urllib.parse.ParseResult) -> bool:
                if self.headers.get("Authorization") == f'MediaBrowser Token="{FAKE_KEY}"':
                    return True
                if self.headers.get("X-Emby-Token") == FAKE_KEY:
                    return True
                q = urllib.parse.parse_qs(parsed.query)
                return (q.get("api_key") or [""])[0] == FAKE_KEY

            def do_GET(self):  # noqa: N802
                parsed = urllib.parse.urlparse(self.path)
                if parsed.path == "/System/Info/Public":
                    outer.record("GET", parsed, self.headers, "")
                    self._send(200, {"ProductName": "Emby Server", "Version": "4.8.0"})
                    return
                auth_ok = self._auth_ok(parsed)
                outer.record("GET", parsed, self.headers, "", auth_ok)
                if not auth_ok:
                    self._send(401, {"error": "unauthorized"})
                    return
                if parsed.path == "/System/Info":
                    self._send(200, {"ServerName": "假Emby", "Version": "4.8.0"})
                    return
                if parsed.path == "/Items":
                    q = urllib.parse.parse_qs(parsed.query)
                    want_images = "ImageTags" in (q.get("Fields") or [""])[0]
                    start = int((q.get("StartIndex") or ["0"])[0])
                    limit = int((q.get("Limit") or ["500"])[0])
                    with outer.lock:
                        entries = list(outer.items.items())
                    rows = []
                    for path, info in entries:
                        row = {"Id": info["id"], "Path": path}
                        if want_images:
                            row["ImageTags"] = (
                                {"Primary": "tag"} if info.get("has_image") else {}
                            )
                        rows.append(row)
                    page = rows[start : start + limit]
                    self._send(
                        200, {"Items": page, "TotalRecordCount": len(rows)}
                    )
                    return
                self._send(404, {})

            def do_POST(self):  # noqa: N802
                parsed = urllib.parse.urlparse(self.path)
                body = self._read_body()
                auth_ok = self._auth_ok(parsed)
                outer.record("POST", parsed, self.headers, body, auth_ok)
                if not auth_ok:
                    self._send(401, {"error": "unauthorized"})
                    return
                if parsed.path.startswith("/Items/") and parsed.path.endswith("/Refresh"):
                    item_id = parsed.path.split("/")[2]
                    if outer.hold_refresh is not None:
                        outer.hold_refresh.wait(10)
                    if item_id in outer.broken_ids:
                        self._send(500, {"error": "boom"})
                        return
                    self._send(204, None)
                    return
                if parsed.path in ("/Library/Refresh", "/Library/Media/Updated"):
                    self._send(204, None)
                    return
                self._send(404, {})

        self.httpd = _Server(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def record(self, method: str, parsed, headers, body: str, auth_ok: bool = True) -> None:
        try:
            payload = json.loads(body) if body else None
        except json.JSONDecodeError:
            payload = {"__raw": body}
        with self.lock:
            if method == "GET" and parsed.path == "/Items" and auth_ok:
                self.last_items_at = time.monotonic()
            self.seen.append(
                {
                    "method": method,
                    "path": parsed.path,
                    "query": dict(urllib.parse.parse_qsl(parsed.query)),
                    "raw_query": parsed.query,
                    "headers": {k.lower(): v for k, v in headers.items()},
                    "body": payload,
                    "auth_ok": auth_ok,
                }
            )

    def clear(self) -> None:
        with self.lock:
            self.seen.clear()

    def rows(self) -> list[dict]:
        with self.lock:
            return list(self.seen)

    def refresh_posts(self, item_id: str | None = None) -> list[dict]:
        out = []
        for row in self.rows():
            path = row["path"]
            if (
                row["method"] == "POST"
                and row["auth_ok"]
                and path.startswith("/Items/")
                and path.endswith("/Refresh")
            ):
                if item_id is None or path.split("/")[2] == item_id:
                    out.append(row)
        return out

    def index_gets(self) -> list[dict]:
        """鉴权通过的全库索引请求。"""
        return [
            row
            for row in self.rows()
            if row["method"] == "GET" and row["path"] == "/Items" and row["auth_ok"]
        ]

    def updates(self) -> list[dict]:
        out: list[dict] = []
        for row in self.rows():
            if (
                row["method"] == "POST"
                and row["auth_ok"]
                and row["path"] == "/Library/Media/Updated"
            ):
                body = row["body"] or {}
                out.extend(body.get("Updates") or [])
        return out

    def stop(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


def wait_for(pred, timeout: float = 8.0, step: float = 0.1) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if pred():
            return True
        time.sleep(step)
    return bool(pred())


# ---------------------------------------------------------------- HTTP 客户端


class Response:
    def __init__(self, status: int, body: bytes, headers: dict | None = None):
        self.status = status
        self.body = body
        self.headers = headers or {}

    def json(self):
        return json.loads(self.body.decode("utf-8"))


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


# ---------------------------------------------------------------- 夹具


def make_image(path: Path, w: int, h: int, seed: int = 0) -> bytes:
    img = Image.new("RGB", (w, h))
    px = img.load()
    for y in range(h):
        for x in range(w):
            if (x // 30 + y // 30 + seed) % 2 == 0:
                px[x, y] = (30 + (x * 180 // max(w, 1)), 60 + (y * 150 // max(h, 1)), 110)
            else:
                px[x, y] = (200 - (x * 100 // max(w, 1)), 170, 60 + (y * 120 // max(h, 1)))
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.suffix.lower() == ".png":
        img.save(path, "PNG")
    else:
        img.save(path, "JPEG", quality=90)
    return path.read_bytes()


def seed_tree(root: Path) -> dict[str, Path]:
    """三层封面夹具 + 供扫描/选帧用的 strm。"""
    movie = root / "Movie.strm"
    movie.write_text("http://127.0.0.1:9/video.mp4\n", encoding="utf-8")
    coll = root / "合集"
    ep1 = coll / "第 1 部"
    ep2 = coll / "第 2 部"
    ep1.mkdir(parents=True)
    ep2.mkdir(parents=True)
    (ep1 / "A.strm").write_text("http://127.0.0.1:9/a.mp4\n", encoding="utf-8")
    (ep2 / "B.strm").write_text("http://127.0.0.1:9/b.mp4\n", encoding="utf-8")
    make_image(ep1 / "A-poster.jpg", 800, 1200, seed=1)
    make_image(ep2 / "B-poster.jpg", 600, 900, seed=2)
    return {"movie": movie, "coll": coll, "ep1": ep1, "ep2": ep2}


def insert_records(db_path: Path, rows: list[tuple[str, str]]) -> None:
    conn = sqlite3.connect(str(db_path))
    now = time.time()
    try:
        for idx, (path, status) in enumerate(rows):
            conn.execute(
                "INSERT OR REPLACE INTO items(path, size, mtime, status, updated, added) "
                "VALUES (?, 0, 0, ?, ?, ?)",
                (path, status, now - idx, now - idx),
            )
        conn.commit()
    finally:
        conn.close()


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
                return proc, base, anon, log_handle, r.json()
        except Exception:
            time.sleep(0.1)
    log_handle.flush()
    text = log_path.read_text(encoding="utf-8", errors="replace")[-3000:]
    raise RuntimeError(f"Rust 服务未启动：\n{text}")


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-mediaserver-"))
    fake = FakeEmby()
    procs: list[subprocess.Popen] = []
    handles: list = []
    try:
        root = work / "media"
        root.mkdir()
        paths = seed_tree(root)
        movie = paths["movie"]
        coll = paths["coll"]
        ep1 = paths["ep1"]

        fake.items = {
            "/mnt/media/Movie.strm": {"id": "movie", "has_image": True},
            "/mnt/media/b.mkv": {"id": "b", "has_image": True},
            "/mnt/media/fail.mkv": {"id": "broken", "has_image": False},
            "/mnt/media/合集/第 1 部/A.strm": {"id": "a", "has_image": True},
            "/mnt/media/合集/第 2 部/B.strm": {"id": "b-ep", "has_image": True},
        }
        fake.broken_ids = {"broken"}

        cache_bin = work / "bin"
        jpeg_bytes = make_jpeg(work / "sample.jpg")
        probe_exe, ffmpeg_exe = build_logging_fakes(cache_bin, jpeg_bytes, work / "calls.log")
        env = dict(os.environ)
        env["WS_FFPROBE_PATH"] = str(probe_exe)
        env["WS_FFMPEG_PATH"] = str(ffmpeg_exe)

        db_path = work / "state.db"
        port = free_port()
        dead_port = free_port()
        cfg_path = work / "config.yaml"
        cfg_path.write_text(
            f"""scan:
  roots: [{json.dumps(str(root))}]
  extensions: [".strm"]
  recursive: true
  concurrency: 2
  timeout: 10
  probe_timeout: 5
scrape:
  frames: 2
  frame_positions: [0.15, 0.75]
  write_nfo: true
  write_poster: true
  write_fanart: true
  overwrite: missing
  jpeg_quality: 90
  poster: {{width: 1000, height: 1500, mode: "crop"}}
  fanart: {{width: 1920, height: 1080}}
  thumb: {{enabled: true, width: 1000, height: 562}}
storage:
  state_db: {json.dumps(str(db_path))}
web:
  host: "127.0.0.1"
  port: {port}
  auth:
    enabled: true
    file: {json.dumps(str(work / "auth.json"))}
    session_hours: 12
log:
  dir: {json.dumps(str(work / "logs"))}
  level: "DEBUG"
  console: false
servers:
  - name: fake-emby
    type: emby
    enabled: true
    url: {json.dumps(fake.url)}
    api_key: {json.dumps(FAKE_KEY)}
    timeout: 5
    path_map:
      {json.dumps(root.as_posix())}: "/mnt/media"
    refresh_after: true
    verify_after: false
    scan_after: false
  - name: wrong-key
    type: emby
    enabled: true
    url: {json.dumps(fake.url)}
    api_key: "wrong-key"
    timeout: 5
    refresh_after: true
    verify_after: false
    scan_after: false
  - name: bad-jf
    type: auto
    enabled: true
    url: "http://127.0.0.1:{dead_port}"
    api_key: "k"
    timeout: 2
    refresh_after: true
    verify_after: false
    scan_after: false
""",
            encoding="utf-8",
        )

        log_path = work / "server.out"
        server, base, anon, log_handle, health = start_rust(
            binary, cfg_path, log_path, env, port, ROOT
        )
        procs.append(server)
        handles.append(log_handle)
        print(f"Rust 进程已启动：{base}")

        print("\n[1] 鉴权")
        check("health 报告 3 台服务器", health.get("servers") == 3, str(health))
        for method, path in (
            ("GET", "/api/servers"),
            ("POST", "/api/servers/test"),
            ("POST", "/api/servers/scan"),
            ("POST", "/api/servers/refresh"),
        ):
            r = anon.request(method, path)
            j = r.json() if r.body else {}
            check(
                f"未登录 {method} {path} → 401 + need_login",
                r.status == 401 and j.get("need_login") is True,
                f"{r.status} {j}",
            )

        client = Client(base)
        r = client.request("POST", "/api/login", {"username": "admin", "password": "admin"})
        check("登录成功", r.status == 200 and r.json().get("ok") is True, f"{r.status}")

        print("\n[2] 状态与连接测试（含缓存）")
        r = client.request("GET", "/api/status")
        st = r.json()
        servers = st.get("servers") or []
        check("status 含 3 台服务器", r.status == 200 and len(servers) == 3, str(len(servers)))
        good = next((s for s in servers if s.get("name") == "fake-emby"), {})
        check(
            "正常服务器：字段齐全且在线",
            good.get("ok") is True
            and good.get("type") == "emby"
            and good.get("url") == fake.url
            and good.get("version") == "4.8.0"
            and good.get("detail") == "假Emby / 4.8.0"
            and good.get("refresh_after") is True
            and good.get("path_map") == {root.as_posix(): "/mnt/media"},
            str(good),
        )
        wrong = next((s for s in servers if s.get("name") == "wrong-key"), {})
        check(
            "密钥错误的服务器：离线且说明鉴权失败",
            wrong.get("ok") is False
            and str(wrong.get("detail", "")).startswith("鉴权失败：")
            and "三种认证头都试过" in str(wrong.get("detail", "")),
            str(wrong),
        )
        bad = next((s for s in servers if s.get("name") == "bad-jf"), {})
        bad_detail = str(bad.get("detail", ""))
        check(
            "连不上的服务器：离线、自动识别退 jellyfin、说明连不上或超时",
            bad.get("ok") is False
            and bad.get("type") == "jellyfin"
            and (
                (bad_detail.startswith("连不上 ") and f"127.0.0.1:{dead_port}" in bad_detail)
                or bad_detail.startswith("请求 /System/Info 超时")
            ),
            str(bad),
        )
        refresh_state = st.get("refresh") or {}
        check(
            "status.refresh 初始为空闲",
            refresh_state
            == {"running": False, "done": 0, "total": 0, "message": ""},
            str(refresh_state),
        )

        # 启动探活已把状态缓存住：再读 status / servers 不应再打接口
        fake.clear()
        r2 = client.request("GET", "/api/status")
        r3 = client.request("GET", "/api/servers")
        rows = fake.rows()
        check(
            "60 秒内 status / servers 复用缓存，不再请求假服务器",
            r2.status == 200
            and r3.status == 200
            and len(r3.json().get("servers") or []) == 3
            and not any(row["path"] == "/System/Info" for row in rows),
            f"请求了 {[row['path'] for row in rows]}",
        )
        check(
            "GET /api/servers 返回同样结构",
            r3.json()["servers"][0].get("detail") == "假Emby / 4.8.0"
            and "path_map" in r3.json()["servers"][0],
            str(r3.json())[:200],
        )

        fake.clear()
        r = client.request("POST", "/api/servers/test")
        j = r.json()
        check(
            "POST /api/servers/test → 1/3 台连接正常，ok=false",
            r.status == 200
            and j.get("ok") is False
            and j.get("message") == "1/3 台连接正常"
            and len(j.get("servers") or []) == 3,
            str(j)[:300],
        )
        rows = fake.rows()
        check(
            "强制复测真的重新请求 /System/Info（并触发鉴权重试）",
            len([row for row in rows if row["path"] == "/System/Info"]) >= 2,
            str([(row["path"], row["headers"].get("authorization")) for row in rows]),
        )
        t_good = next(s for s in j["servers"] if s["name"] == "fake-emby")
        check(
            "test 结果字段：server_name / kind / url / version / detail",
            t_good.get("ok") is True
            and t_good.get("server_name") == "假Emby"
            and t_good.get("kind") == "emby"
            and t_good.get("type") == "emby"
            and t_good.get("url") == fake.url
            and t_good.get("version") == "4.8.0"
            and t_good.get("detail") == "假Emby / 4.8.0",
            str(t_good),
        )

        print("\n[3] 触发媒体库扫描")
        fake.clear()
        r = client.request("POST", "/api/servers/scan")
        j = r.json()
        check(
            "POST /api/servers/scan → ok=true 已触发媒体库扫描",
            r.status == 200
            and j.get("ok") is True
            and j.get("message") == "已触发媒体库扫描"
            and len(j.get("servers") or []) == 3,
            str(j)[:300],
        )
        scan_rows = {s["name"]: s for s in j["servers"]}
        check(
            "正常服务器扫描成功，失败的两台带原因",
            scan_rows["fake-emby"].get("ok") is True
            and scan_rows["fake-emby"].get("message") == "已触发媒体库扫描"
            and scan_rows["wrong-key"].get("ok") is False
            and scan_rows["bad-jf"].get("ok") is False
            and bool(scan_rows["wrong-key"].get("message"))
            and bool(scan_rows["bad-jf"].get("message")),
            str(scan_rows),
        )
        fake_rows = fake.rows()
        check(
            "假服务器收到 POST /Library/Refresh",
            any(
                row["method"] == "POST"
                and row["auth_ok"]
                and row["path"] == "/Library/Refresh"
                for row in fake_rows
            ),
            str([(row["path"], row["auth_ok"]) for row in fake_rows]),
        )

        print("\n[4] 手动补图 /api/servers/refresh")
        r = client.request("POST", "/api/servers/refresh")
        j = r.json()
        check(
            "没有刮削记录 → ok=false 先跑一轮刮削",
            r.status == 200
            and j.get("ok") is False
            and j.get("message") == "还没有刮削记录，先跑一轮刮削",
            str(j),
        )
        for bad_limit in ("0", "abc", "5001"):
            r = client.request("POST", f"/api/servers/refresh?limit={bad_limit}")
            check(
                f"limit={bad_limit} → 422",
                r.status == 422,
                f"{r.status} {r.body[:80]!r}",
            )

        insert_records(
            db_path,
            [
                (str(movie), "ok"),                # → id movie
                (str(root / "Movie"), "skipped"),  # 去掉 .strm 仍命中 movie → 去重
                (str(root / "b.mkv"), "ok"),       # → id b
                (str(root / "fail.mkv"), "ok"),    # → id broken（服务端 500）
                (str(root / "missing.strm"), "ok"),  # 索引里没有
            ],
        )
        fake.clear()
        hold = threading.Event()
        fake.hold_refresh = hold
        r = client.request("POST", "/api/servers/refresh?limit=100")
        j = r.json()
        check(
            "开始补图 → ok=true 共 5 个文件",
            r.status == 200
            and j.get("ok") is True
            and j.get("message") == "已开始补图，共 5 个文件，进度看日志",
            str(j),
        )
        r = client.request("POST", "/api/servers/refresh?limit=100")
        j = r.json()
        check(
            "上一轮还在跑 → 409 上一轮补图还在进行",
            r.status == 409
            and j.get("ok") is False
            and j.get("message") == "上一轮补图还在进行",
            f"{r.status} {j}",
        )
        st = client.request("GET", "/api/status").json().get("refresh") or {}
        check(
            "后台进度：运行中、total=5、提示正在提交刷新请求",
            st.get("running") is True
            and st.get("total") == 5
            and st.get("done") == 0
            and st.get("message") == "正在提交刷新请求",
            str(st),
        )
        hold.set()
        fake.hold_refresh = None
        ok = wait_for(
            lambda: not (client.request("GET", "/api/status").json().get("refresh") or {}).get("running"),
            timeout=20,
        )
        st = client.request("GET", "/api/status").json().get("refresh") or {}
        check(
            "补图结束：running=false、done=5、已提交 3 条刷新请求",
            ok
            and st.get("running") is False
            and st.get("done") == 5
            and st.get("total") == 5
            and st.get("message") == "已提交 3 条刷新请求",
            str(st),
        )

        posts = fake.refresh_posts()
        by_item: dict[str, list[dict]] = {}
        for row in posts:
            by_item.setdefault(row["path"].split("/")[2], []).append(row)
        check(
            "同一媒体条目被两条路径命中只刷一次（movie 1 次、b 1 次、broken 1 次）",
            len(by_item.get("movie", [])) == 1
            and len(by_item.get("b", [])) == 1
            and len(by_item.get("broken", [])) == 1,
            str({k: len(v) for k, v in by_item.items()}),
        )
        check(
            "缺失条目没有发刷新请求",
            not any("missing" in row["path"] for row in posts),
            str([row["path"] for row in posts]),
        )
        movie_req = by_item["movie"][0]
        q = movie_req["query"]
        body = movie_req["body"] or {}
        check(
            "刷新参数 body/query 都不含「替换所有图像」",
            str(q.get("ReplaceAllImages")).lower() == "false"
            and str(q.get("ImageRefreshMode")).lower() == "default"
            and str(q.get("ReplaceAllMetadata")).lower() == "false"
            and body.get("ReplaceAllImages") is False
            and body.get("ImageRefreshMode") == "Default"
            and body.get("ReplaceAllMetadata") is False
            and bool(body.get("MetadataRefreshMode")),
            f"query={q} body={body}",
        )
        check(
            "路径索引请求带分页与字段参数",
            any(
                row["query"].get("Recursive") == "true"
                and row["query"].get("IncludeItemTypes") == "Movie,Episode,Video,MusicVideo"
                and row["query"].get("Fields") == "Path"
                and row["query"].get("Limit") == "500"
                and row["query"].get("EnableImages") == "false"
                for row in fake.index_gets()
            ),
            str([(row["path"], row["query"]) for row in fake.index_gets()[:2]]),
        )
        check(
            "补图完成后把文件所在目录标脏（/Library/Media/Updated）",
            any(
                str(u.get("Path", "")).rstrip("/") == "/mnt/media"
                and u.get("UpdateType") == "Created"
                for u in fake.updates()
            ),
            str(fake.updates()),
        )
        log_text = (work / "logs" / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        check(
            "日志记录手动补图、批量刷新与失败原因",
            "手动补图：共 5 个文件，开始提交刷新" in log_text
            and "媒体服务器 fake-emby：匹配 4 条，已刷新 3 条（提交 5 条）" in log_text
            and "刷新失败：POST /Items/broken/Refresh?" in log_text
            and "返回 500" in log_text
            and "找不到对应条目" in log_text,
            "日志缺少预期内容",
        )

        # 索引缓存：首轮拉一次；30 秒内零散补图复用；扫描后作废重拉
        check(
            "首次补图只拉了一次全库索引",
            len(fake.index_gets()) == 1,
            str(len(fake.index_gets())),
        )
        fake.clear()
        r = client.request("POST", "/api/servers/refresh?limit=10")
        check("再次补图 → ok=true", r.status == 200 and r.json().get("ok") is True, str(r.json()))
        wait_for(
            lambda: not (client.request("GET", "/api/status").json().get("refresh") or {}).get("running"),
            timeout=20,
        )
        check(
            "30 秒内零散补图复用索引缓存（0 次 /Items）",
            len(fake.index_gets()) == 0,
            str(len(fake.index_gets())),
        )
        client.request("POST", "/api/servers/scan")
        fake.clear()
        r = client.request("POST", "/api/servers/refresh?limit=10")
        wait_for(
            lambda: not (client.request("GET", "/api/status").json().get("refresh") or {}).get("running"),
            timeout=20,
        )
        check(
            "触发媒体库扫描后缓存作废，补图重新拉索引",
            len(fake.index_gets()) == 1,
            str(len(fake.index_gets())),
        )

        print("\n[5] 文件夹封面通知（folder-poster / art-pin）")
        fake.clear()
        r = client.request("POST", "/api/files/folder-poster", {"dirs": [str(coll)]})
        j = r.json()
        check(
            "首次补封面 → notified=1，文案写明已通知",
            r.status == 200
            and j.get("ok") is True
            and len(j.get("created") or []) == 1
            and j.get("notified") == 1
            and str(j.get("message", "")).endswith("；已通知媒体服务器重扫这些目录"),
            str(j)[:300],
        )
        ok = wait_for(
            lambda: any(
                str(u.get("Path", "")).replace("\\", "/") == "/mnt/media/合集"
                for u in fake.updates()
            ),
            timeout=8,
        )
        check(
            "后台把该目录提交给 /Library/Media/Updated（按 path_map 映射成服务端路径）",
            ok
            and all(u.get("UpdateType") == "Created" for u in fake.updates()),
            str(fake.updates()),
        )

        # 已就绪跳过且没有清理：不通知
        fake.clear()
        r = client.request("POST", "/api/files/folder-poster", {"dirs": [str(coll)]})
        j = r.json()
        check(
            "已就绪跳过且没删旧副本 → notified=0，文案退回刷新元数据后生效",
            r.status == 200
            and j.get("created") == []
            and len(j.get("kept") or []) == 1
            and j.get("notified") == 0
            and str(j.get("message", "")).endswith("；Emby / Jellyfin 里刷新元数据后生效"),
            str(j),
        )
        time.sleep(0.5)
        check("跳过的层不发目录变更请求", fake.updates() == [], str(fake.updates()))

        # 只清理旧副本、没重画的层也要通知
        folder_jpg = coll / "folder.jpg"
        fanart_jpg = coll / "fanart.jpg"
        (coll / "合集.nfo").write_text(
            '<?xml version="1.0" encoding="utf-8"?>\n<movie><title>合集</title>'
            "<sorttitle>合集</sorttitle></movie>\n",
            encoding="utf-8",
        )
        (coll / "backdrop.jpg").write_bytes(fanart_jpg.read_bytes())
        (coll / "合集-poster.jpg").write_bytes(folder_jpg.read_bytes())
        fake.clear()
        r = client.request("POST", "/api/files/folder-poster", {"dirs": [str(coll)]})
        j = r.json()
        check(
            "只清理旧版 NFO / 多余副本的层 → kept 且 notified=1",
            r.status == 200
            and j.get("created") == []
            and len(j.get("kept") or []) == 1
            and j.get("notified") == 1
            and str(j.get("message", "")).endswith("；已通知媒体服务器重扫这些目录")
            and "清掉 1 个旧版 NFO" in str(j.get("message", ""))
            and "清掉 2 个多余的图片副本" in str(j.get("message", "")),
            str(j),
        )
        ok = wait_for(
            lambda: any(
                str(u.get("Path", "")).replace("\\", "/") == "/mnt/media/合集"
                for u in fake.updates()
            ),
            timeout=8,
        )
        check("只清理的层也提交了目录变更请求", ok, str(fake.updates()))

        # 指定封面：同步通知（response 返回时服务器已收到）
        fake.clear()
        source = ep1 / "A-poster.jpg"
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(coll), "source": str(source)}
        )
        j = r.json()
        check(
            "指定封面 → notified=1、文案含「并已通知媒体服务器重扫这一层」",
            r.status == 200
            and j.get("ok") is True
            and j.get("notified") == 1
            and "并已通知媒体服务器重扫这一层" in str(j.get("message", "")),
            str(j)[:300],
        )
        updates = fake.updates()
        check(
            "指定封面返回前服务器已收到这一层的目录变更（同步通知、成功 1 台）",
            len(updates) == 1
            and str(updates[0].get("Path", "")).replace("\\", "/") == "/mnt/media/合集",
            str(updates),
        )
        fake.clear()
        r = client.request("POST", "/api/files/art-pin", {"dir": str(coll), "source": ""})
        j = r.json()
        check(
            "恢复自动 → 重画并同步通知（notified=1）",
            r.status == 200
            and j.get("cleared") is True
            and int(j.get("files") or 0) > 0
            and j.get("notified") == 1
            and "并已通知媒体服务器重扫这一层" in str(j.get("message", "")),
            str(j)[:300],
        )
        check(
            "恢复自动也提交了这一层目录变更",
            len(fake.updates()) == 1
            and str(fake.updates()[0].get("Path", "")).replace("\\", "/") == "/mnt/media/合集",
            str(fake.updates()),
        )

        print("\n[6] 选帧后刷新（/api/frames/apply）")
        fake.clear()
        r = client.request(
            "POST", "/api/frames/apply", {"path": str(movie), "seconds": 3.5}
        )
        j = r.json()
        check(
            "选帧默认后台刷新，文案提示正在通知",
            r.status == 200
            and j.get("ok") is True
            and str(j.get("message", "")).endswith("，正在通知媒体服务器刷新"),
            f"{r.status} {str(j)[:200]}",
        )
        ok = wait_for(lambda: len(fake.refresh_posts("movie")) >= 1, timeout=8)
        check("假服务器收到选帧后的条目刷新", ok, str([row["path"] for row in fake.rows()]))

        fake.clear()
        r = client.request(
            "POST",
            "/api/frames/apply",
            {"path": str(movie), "seconds": 4.0, "refresh": False},
        )
        j = r.json()
        check(
            "refresh=false → 文案不提通知、也不发刷新请求",
            r.status == 200
            and j.get("ok") is True
            and "正在通知媒体服务器刷新" not in str(j.get("message", "")),
            str(j)[:200],
        )
        time.sleep(0.8)
        check("refresh=false 没有刷新请求", fake.refresh_posts() == [], str(fake.refresh_posts()))

        print("\n[7] 刮削完成后自动刷新（worker 刷新钩子）")
        # 全库索引有 30 秒复用窗口（INDEX_REUSE_TTL）：等它过期再扫，
        # 否则新加的 New.strm 会被旧索引挡住，断言成败取决于测试跑多快。
        age = time.monotonic() - fake.last_items_at
        if age < 30.5:
            time.sleep(30.5 - age)
        new_file = root / "New.strm"
        new_file.write_text("http://127.0.0.1:9/new.mp4\n", encoding="utf-8")
        fake.items["/mnt/media/New.strm"] = {"id": "new", "has_image": True}
        fake.clear()
        r = client.request("POST", "/api/scan")
        check(
            "POST /api/scan → 已开始刮削",
            r.status == 200 and r.json().get("ok") is True,
            f"{r.status} {r.json()}",
        )
        done = False
        for _ in range(300):
            st = client.request("GET", "/api/status").json()
            if st.get("state") == "idle" and int(st.get("processed") or 0) > 0:
                done = True
                break
            if st.get("state") == "idle" and st.get("last_error"):
                break
            time.sleep(0.2)
        st = client.request("GET", "/api/status").json()
        check(
            "刮削任务跑完",
            done and st.get("state") == "idle" and int(st.get("succeeded") or 0) >= 1,
            f"state={st.get('state')} processed={st.get('processed')} failed={st.get('failed')} last_error={st.get('last_error')}",
        )
        check(
            "新刮到的文件触发了媒体服务器刷新",
            len(fake.refresh_posts("new")) == 1,
            str([row["path"] for row in fake.refresh_posts()]),
        )
        check(
            "本轮其它刮到的文件也刷新了（A.strm / B.strm）",
            len(fake.refresh_posts("a")) == 1 and len(fake.refresh_posts("b-ep")) == 1,
            str([row["path"] for row in fake.refresh_posts()]),
        )
        st_refresh = st.get("refresh") or {}
        check(
            "自动刷新不影响手动补图进度字段",
            st_refresh.get("running") is False,
            str(st_refresh),
        )
        log_text = (work / "logs" / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        check(
            "日志里有「媒体服务器 fake-emby：匹配 … 条，已刷新 … 条」",
            "媒体服务器 fake-emby：匹配 " in log_text
            and "已刷新 " in log_text,
            "日志缺少刷新汇总",
        )

        print("\n[8] 未配置媒体服务器的进程")
        work2 = work / "noserver"
        root2 = work2 / "media"
        root2.mkdir(parents=True)
        paths2 = seed_tree(root2)
        port2 = free_port()
        cfg2 = work2 / "config.yaml"
        cfg2.write_text(
            f"""scan:
  roots: [{json.dumps(str(root2))}]
  extensions: [".strm"]
  recursive: true
  concurrency: 2
  timeout: 10
  probe_timeout: 5
scrape:
  frames: 2
  frame_positions: [0.15, 0.75]
  write_nfo: true
  write_poster: true
  write_fanart: true
  overwrite: missing
  jpeg_quality: 90
  poster: {{width: 1000, height: 1500, mode: "crop"}}
  fanart: {{width: 1920, height: 1080}}
  thumb: {{enabled: true, width: 1000, height: 562}}
storage:
  state_db: {json.dumps(str(work2 / "state.db"))}
web:
  host: "127.0.0.1"
  port: {port2}
  auth: {{enabled: false}}
log:
  dir: {json.dumps(str(work2 / "logs"))}
  level: "INFO"
  console: false
servers: []
""",
            encoding="utf-8",
        )
        log2 = work2 / "server.out"
        server2, base2, client2, handle2, health2 = start_rust(
            binary, cfg2, log2, env, port2, ROOT
        )
        procs.append(server2)
        handles.append(handle2)
        check("无服务器进程启动：health.servers=0", health2.get("servers") == 0, str(health2))
        r = client2.request("GET", "/api/servers")
        check("GET /api/servers → 空列表", r.status == 200 and r.json() == {"servers": []}, str(r.json()))
        st = client2.request("GET", "/api/status").json()
        check(
            "status.servers 为空、refresh 为空闲",
            st.get("servers") == []
            and st.get("refresh")
            == {"running": False, "done": 0, "total": 0, "message": ""},
            f"{st.get('servers')} {st.get('refresh')}",
        )
        r = client2.request("POST", "/api/servers/test")
        j = r.json()
        check(
            "test → 没有启用中的媒体服务器，检查配置 servers 段",
            r.status == 200
            and j.get("ok") is False
            and j.get("message") == "没有启用中的媒体服务器，检查配置 servers 段",
            str(j),
        )
        for path in ("/api/servers/scan", "/api/servers/refresh"):
            r = client2.request("POST", path)
            j = r.json()
            check(
                f"{path} → 没有启用中的媒体服务器",
                r.status == 200
                and j.get("ok") is False
                and j.get("message") == "没有启用中的媒体服务器",
                str(j),
            )
        r = client2.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(paths2["coll"])]}
        )
        j = r.json()
        check(
            "无服务器补封面 → notified=0，文案为刷新元数据后生效",
            r.status == 200
            and len(j.get("created") or []) == 1
            and j.get("notified") == 0
            and str(j.get("message", "")).endswith("；Emby / Jellyfin 里刷新元数据后生效"),
            str(j)[:300],
        )
        r = client2.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(paths2["coll"]), "source": str(paths2["ep1"] / "A-poster.jpg")},
        )
        j = r.json()
        check(
            "无服务器指定封面 → notified=0，文案为配了服务器的话刷新后生效",
            r.status == 200
            and j.get("notified") == 0
            and "配了 Emby / Jellyfin 的话，那边刷新元数据后生效" in str(j.get("message", "")),
            str(j)[:300],
        )
        r = client2.request(
            "POST", "/api/frames/apply", {"path": str(paths2["movie"]), "seconds": 2.0}
        )
        j = r.json()
        check(
            "无服务器选帧 → 正常出图且文案不提通知",
            r.status == 200
            and j.get("ok") is True
            and "正在通知媒体服务器刷新" not in str(j.get("message", "")),
            f"{r.status} {str(j)[:200]}",
        )
        log2_text = (work2 / "logs" / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        check(
            "无服务器启动日志写明只生成文件",
            "未配置媒体服务器，只生成文件" in log2_text,
            "日志缺少未配置提示",
        )

    except Exception as exc:  # noqa: BLE001
        FAILS.append(f"异常：{exc}")
        import traceback

        traceback.print_exc()
    finally:
        for proc in procs:
            try:
                proc.terminate()
                proc.wait(timeout=5)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass
        for handle in handles:
            try:
                handle.close()
            except Exception:
                pass
        try:
            fake.stop()
        except Exception:
            pass
        if not FAILS:
            import shutil

            shutil.rmtree(work, ignore_errors=True)

    print(f"\n通过 {PASSES} 项，失败 {len(FAILS)} 项")
    if FAILS:
        for item in FAILS:
            print(f"  - {item}")
        print(f"夹具目录（便于排查）：{work}")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
