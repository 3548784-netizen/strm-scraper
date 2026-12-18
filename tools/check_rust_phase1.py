#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段一（Rust 骨架）与 Python 版逐项兼容性验收。

不依赖 fastapi / uvicorn：以 Python 版纯模块（scraper.state / auth / config）
和老库夹具做「标准答案」，启动 Rust 可执行文件，通过真实 HTTP 请求核对：

  * 老 state.db（缺 added / next_retry 列）能被 Rust 读取并原地补齐；
  * /api/items 的字段、筛选、排序、分页、产物大小、文件夹封面/指定封面与
    Python StateStore + web.py 的拼装结果一致；
  * /api/status 字段集合与关键值一致；
  * 登录态可跨语言互认（Python 签发的 cookie 在 Rust 有效，Rust 改密后
    Python 读文件校验通过且旧 cookie 在两边都失效）；
  * 账号修改、错误提示、登录限流与页面/静态资源响应。

用法：
    python tools/check_rust_phase1.py
前置：已执行 cargo build（rust/target/debug/strm-scraper-rs[.exe]）。
"""
from __future__ import annotations

import json
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from scraper.auth import AuthStore  # noqa: E402
from scraper.config import Config  # noqa: E402
from scraper.state import StateStore, parent_dir  # noqa: E402

COOKIE = "ws_session"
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


def q(value) -> str:
    """YAML 双引号标量（JSON 字符串对路径足够安全）。"""
    return json.dumps(str(value), ensure_ascii=False)


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def cargo_version() -> str:
    text = (ROOT / "rust" / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.M)
    return m.group(1) if m else ""


def norm_path(target) -> str:
    return os.path.normcase(os.path.normpath(os.path.abspath(str(target))))


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: D401
        return None


OPENER = urllib.request.build_opener(NoRedirect)


class Response:
    def __init__(self, status: int, headers, body: bytes):
        self.status = status
        self.headers = headers
        self.body = body

    def json(self):
        try:
            return json.loads(self.body.decode("utf-8"))
        except Exception as exc:  # noqa: BLE001
            raise AssertionError(f"响应不是 JSON：{self.body[:200]!r} ({exc})")


def http(base: str, method: str, path: str, body=None, cookie: str | None = None,
         headers: dict | None = None) -> Response:
    hdrs = {"Accept": "*/*"}
    data = None
    if body is not None:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    if cookie:
        hdrs["Cookie"] = f"{COOKIE}={cookie}"
    if headers:
        hdrs.update(headers)
    req = urllib.request.Request(base + path, data=data, headers=hdrs, method=method)
    try:
        with OPENER.open(req, timeout=10) as resp:
            return Response(resp.status, resp.headers, resp.read())
    except urllib.error.HTTPError as exc:
        return Response(exc.code, exc.headers, exc.read())


def set_cookie_token(resp: Response) -> str:
    for header in resp.headers.get_all("set-cookie") or []:
        m = re.search(rf"{COOKIE}=([^;]+)", header)
        if m:
            return m.group(1)
    return ""


def approx_equal(a, b, tol: float = 1e-9) -> bool:
    if isinstance(a, bool) or isinstance(b, bool):
        return a == b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return abs(float(a) - float(b)) <= tol
    return a == b


def compare_value(path: str, got, want) -> list[str]:
    """递归比较 JSON 值，返回可读的差异列表。"""
    diffs: list[str] = []
    if isinstance(want, dict):
        if not isinstance(got, dict):
            return [f"{path}: 期望对象，实得 {type(got).__name__} ({got!r})"]
        for key in want:
            if key not in got:
                diffs.append(f"{path}.{key}: 缺少")
            else:
                diffs.extend(compare_value(f"{path}.{key}", got[key], want[key]))
        extra = set(got) - set(want)
        if extra:
            diffs.append(f"{path}: 多了键 {sorted(extra)}")
        return diffs
    if isinstance(want, list):
        if not isinstance(got, list):
            return [f"{path}: 期望数组，实得 {got!r}"]
        if len(got) != len(want):
            return [f"{path}: 长度 {len(got)} != {len(want)}"]
        for i, (g, w) in enumerate(zip(got, want)):
            diffs.extend(compare_value(f"{path}[{i}]", g, w))
        return diffs
    if isinstance(want, float) or isinstance(got, float):
        if not approx_equal(got, want):
            diffs.append(f"{path}: {got!r} != {want!r}")
        return diffs
    if got != want:
        diffs.append(f"{path}: {got!r} != {want!r}")
    return diffs


def has_folder_art(directory: Path) -> bool:
    try:
        with os.scandir(directory) as entries:
            return any(e.name.lower() in {"folder.jpg", "poster.jpg", "cover.jpg"}
                       for e in entries)
    except OSError:
        return False


def build_old_db(path: Path, root1: Path, root2: Path) -> None:
    """建一个老版本结构的 state.db：items 缺 added / next_retry。"""
    conn = sqlite3.connect(str(path))
    conn.executescript(
        """
        CREATE TABLE items (
            path TEXT PRIMARY KEY, size INTEGER NOT NULL DEFAULT 0,
            mtime REAL NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'pending',
            reason TEXT NOT NULL DEFAULT '', title TEXT NOT NULL DEFAULT '',
            duration REAL NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0,
            updated REAL NOT NULL DEFAULT 0, frame_at REAL NOT NULL DEFAULT 0
        );
        CREATE INDEX idx_items_status ON items(status);
        CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE strm_links (
            path TEXT PRIMARY KEY, url TEXT NOT NULL DEFAULT '',
            host TEXT NOT NULL DEFAULT '', signature TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL DEFAULT 'fresh', verified_at REAL NOT NULL DEFAULT 0,
            expires_at REAL NOT NULL DEFAULT 0, fail_count INTEGER NOT NULL DEFAULT 0,
            last_error TEXT NOT NULL DEFAULT '', updated REAL NOT NULL DEFAULT 0
        );
        CREATE INDEX idx_links_state ON strm_links(state);
        CREATE TABLE folder_art (
            folder TEXT PRIMARY KEY, source TEXT NOT NULL DEFAULT '',
            updated REAL NOT NULL DEFAULT 0
        );
        INSERT INTO meta(key, value) VALUES('first_run_done', '1');
        """
    )
    rows = [
        # path, size, mtime, status, reason, title, duration, attempts, updated, frame_at
        (str(root1 / "Show" / "a.strm"), 100, 111.0, "pending", "", "", 0.0, 0, 1700000100.0, 0.0),
        (str(root1 / "Show" / "b.strm"), 200, 222.0, "ok", "", "第1集", 84.46, 1, 1700000101.0, 0.0),
        (str(root1 / "Show" / "Season 1" / "c.strm"), 300, 333.0, "failed", "404 Not Found",
         "", 3.14159, 2, 1700000102.0, 12.346),
        (str(root1 / "Movie" / "d.strm"), 400, 444.0, "skipped", "产物已存在", "", 0.0, 1,
         1700000103.0, 0.0),
        (str(root1 / "Movie" / "e.strm"), 500, 555.0, "running", "", "", 0.0, 0, 1700000104.0, 0.0),
        (str(root2 / "F" / "f.strm"), 600, 666.0, "pending", "", "", 0.0, 0, 1700000105.0, 0.0),
        (str(root2 / "F" / "g.strm"), 700, 777.0, "failed", "timeout", "", 0.0, 1, 1700000106.0, 0.0),
        (str(root2 / "H" / "i.strm"), 800, 888.0, "ok", "", "Anime", 24.0, 1, 1700000107.0, 0.0),
    ]
    conn.executemany(
        "INSERT INTO items(path,size,mtime,status,reason,title,duration,attempts,updated,frame_at) "
        "VALUES(?,?,?,?,?,?,?,?,?,?)",
        rows,
    )
    conn.commit()
    conn.close()


def oracle_items(store: StateStore, cfg: Config, *, status="all", q="", dir="", root="",
                 page=1, size=30, sort="added", order="desc") -> dict:
    """按 web.py `/api/items` 的逻辑拼出标准答案。"""
    rows = store.items(
        status=status, keyword=q, dir_path=dir, root=root,
        limit=size, offset=(page - 1) * size, sort=sort, order=order,
    )
    roots = sorted((Path(r).resolve() for r in cfg.scan.roots if Path(r).is_dir()),
                   key=lambda p: len(str(p)), reverse=True)

    def depth_of(folder: Path) -> int:
        best = 0
        for r in roots:
            try:
                best = max(best, len(folder.relative_to(r).parts))
            except ValueError:
                continue
        return best

    pins = store.folder_art_map()
    art_cache: dict[Path, bool] = {}
    pin_cache: dict[Path, str] = {}

    def folder_art(folder: Path) -> bool:
        if folder not in art_cache:
            art_cache[folder] = has_folder_art(folder)
        return art_cache[folder]

    def folder_pin(folder: Path) -> str:
        if folder not in pin_cache:
            pin_cache[folder] = pins.get(norm_path(folder), "")
        return pin_cache[folder]

    out = []
    for row in rows:
        folder = Path(row.path).parent
        depth = depth_of(folder)
        pin = folder_pin(folder)
        stem = Path(row.path).stem
        art_files = {
            "nfo": folder / f"{stem}.nfo",
            "poster": folder / f"{stem}-poster.jpg",
            "fanart": folder / f"{stem}-fanart.jpg",
            "thumb": folder / f"{stem}-thumb.jpg",
        }
        arts = {k: (p.stat().st_size if p.is_file() else 0) for k, p in art_files.items()}
        out.append({
            "path": row.path,
            "name": row.name,
            "size": row.size,
            "status": row.status,
            "reason": row.reason,
            "title": row.title,
            "duration": round(row.duration, 1),
            "attempts": row.attempts,
            "updated": int(row.updated),
            "added": int(row.added),
            "frame_at": round(row.frame_at, 2),
            "dir_depth": depth,
            "folder_art": folder_art(folder) if depth >= 2 else True,
            "folder_pin": 1 if pin else 0,
            "pin_name": Path(pin).name if pin else "",
            "artifacts": arts,
        })
    return {
        "page": page,
        "size": size,
        "total": store.count(status, q, dir_path=dir, root=root),
        "dir": dir,
        "items": out,
    }


def wait_for_health(base: str, proc: subprocess.Popen, log_path: Path, timeout: float = 25.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc.poll() is not None:
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-3000:]
            raise RuntimeError(f"Rust 进程提前退出（code={proc.returncode}）：\n{tail}")
        try:
            r = http(base, "GET", "/api/health")
            if r.status == 200:
                return r
        except Exception:  # noqa: BLE001
            pass
        time.sleep(0.2)
    tail = log_path.read_text(encoding="utf-8", errors="replace")[-3000:]
    raise RuntimeError(f"等待 /api/health 超时：\n{tail}")


def main() -> int:
    binary = ROOT / "rust" / "target" / "debug" / (
        "strm-scraper-rs.exe" if os.name == "nt" else "strm-scraper-rs")
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}（先在 rust/ 下 cargo build）")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws_rust_phase1_"))
    proc: subprocess.Popen | None = None
    log_path = work / "rust.out"
    try:
        root1 = work / "media"
        root2 = work / "media2"
        for d in [
            root1 / "Show", root1 / "Show" / "Season 1", root1 / "Movie",
            root2 / "F", root2 / "H", work / "logs",
        ]:
            d.mkdir(parents=True, exist_ok=True)
        (root1 / "Show" / "b.nfo").write_bytes(b"N" * 120)
        (root1 / "Show" / "b-poster.jpg").write_bytes(b"P" * 456)
        (root1 / "Show" / "Season 1" / "c-fanart.jpg").write_bytes(b"F" * 300)
        (root1 / "Show" / "Season 1" / "folder.jpg").write_bytes(b"J" * 50)

        state_db = work / "state.db"
        state_py = work / "state_py.db"
        build_old_db(state_db, root1, root2)
        # 老库里本来就有一条「指定文件夹封面」，同时写入物理副本供标准答案使用
        pin_folder = norm_path(root1 / "Show" / "Season 1")
        pin_source = str(root1 / "Show" / "b-poster.jpg")
        conn = sqlite3.connect(str(state_db))
        conn.execute(
            "INSERT INTO folder_art(folder, source, updated) VALUES(?,?,?)",
            (pin_folder, pin_source, 1700000200.0),
        )
        conn.commit()
        conn.close()
        shutil.copyfile(state_db, state_py)

        # Python 版账号文件：自定义用户名和密码
        auth_file = work / "auth.json"
        py_auth = AuthStore(str(auth_file), 168)
        py_auth.update(username="pyuser", password="pysecret1")
        token_old = py_auth.issue(None)

        port = free_port()
        config_path = work / "config.yaml"
        config_path.write_text(
            "scan:\n"
            f"  roots:\n  - {q(root1)}\n  - {q(root2)}\n"
            "  mode: manual\n  autostart: false\n  timeout: 30\n"
            "storage:\n"
            f"  state_db: {q(state_db)}\n"
            "web:\n"
            "  enabled: true\n  host: 127.0.0.1\n"
            f"  port: {port}\n"
            "  auth:\n    enabled: true\n"
            f"    file: {q(auth_file)}\n    session_hours: 168\n    trust_proxy: false\n"
            "log:\n"
            f"  dir: {q(work / 'logs')}\n  level: WARNING\n  console: false\n"
            "links:\n  batch_size: 20\n",
            encoding="utf-8",
        )

        # 标准答案：Python 打开副本库（同样会补齐缺列），模拟启动时把 running 退回 pending
        py_store = StateStore(state_py)
        py_store.reset(("running",))
        # 本地未必装了 PyYAML：用 Python 数据类默认值 + 本夹具覆盖的项即可得到同样的配置
        py_cfg = Config()
        py_cfg.scan.roots = [str(root1), str(root2)]
        py_cfg.scan.mode = "manual"
        py_cfg.scan.autostart = False
        expected_version = cargo_version()

        log_fh = open(log_path, "wb")
        proc = subprocess.Popen(
            [str(binary), "-c", str(config_path), "--log-level", "WARNING"],
            cwd=str(ROOT), stdout=log_fh, stderr=subprocess.STDOUT,
        )
        base = f"http://127.0.0.1:{port}"

        # ---------- 健康检查与公开页面 ----------
        print("[1] 健康检查 / 页面 / 登录守卫")
        health = wait_for_health(base, proc, log_path)
        hj = health.json()
        check("health 字段", hj == {"ok": True, "version": expected_version, "servers": 0},
              f"{hj!r} 期望 version={expected_version}")

        r = http(base, "GET", "/api/status")
        check("未登录 /api/status = 401", r.status == 401, f"status={r.status}")
        check("未登录错误体", r.json() == {
            "ok": False, "message": "登录已过期，请重新登录", "need_login": True},
            f"{r.body!r}")

        r = http(base, "GET", "/")
        loc = r.headers.get("location", "")
        check("未登录 / = 303 到 /login?next=/", r.status == 303 and loc == "/login?next=/",
              f"status={r.status} location={loc!r}")

        r = http(base, "GET", "/login")
        login_html = (ROOT / "static" / "login.html").read_bytes()
        check("GET /login 返回登录页", r.status == 200 and r.body == login_html,
              f"status={r.status} len={len(r.body)}/{len(login_html)}")
        check("登录页 Cache-Control",
              r.headers.get("cache-control") == "no-cache, must-revalidate",
              f"{r.headers.get('cache-control')!r}")

        r = http(base, "GET", "/api/auth-info")
        check("auth-info 未登录", r.status == 200 and r.json() == {
            "enabled": True, "default_password": False, "logged_in": False, "username": ""},
            f"{r.body!r}")

        # 用 Python 签发的 cookie 访问
        r = http(base, "GET", "/api/auth-info", cookie=token_old)
        check("auth-info 认 Python 签发的 cookie", r.status == 200 and r.json() == {
            "enabled": True, "default_password": False, "logged_in": True, "username": "pyuser"},
            f"{r.body!r}")
        r = http(base, "GET", "/", cookie=token_old)
        index_html = (ROOT / "static" / "index.html").read_bytes()
        check("GET / 返回首页", r.status == 200 and r.body == index_html,
              f"status={r.status} len={len(r.body)}/{len(index_html)}")

        # ---------- 登录 ----------
        print("[2] 登录 / 会话")
        r = http(base, "POST", "/api/login", {"username": "pyuser", "password": "wrong"})
        check("错误密码 = 401 detail", r.status == 401 and r.json() == {
            "detail": "用户名或密码不正确"}, f"{r.status} {r.body!r}")

        r = http(base, "POST", "/api/login", {"username": "pyuser", "password": "pysecret1"})
        lj = r.json() if r.status == 200 else {}
        check("正确密码登录成功", r.status == 200 and lj == {
            "ok": True, "username": "pyuser", "default_password": False},
            f"{r.status} {r.body!r}")
        cookie_login = set_cookie_token(r)
        set_cookie = "; ".join(r.headers.get_all("set-cookie") or [])
        check("Set-Cookie 属性", bool(cookie_login) and "HttpOnly" in set_cookie
              and "Max-Age=604800" in set_cookie and "Path=/" in set_cookie
              and "SameSite=lax" in set_cookie, set_cookie)
        check("Python 可校验 Rust 签发的令牌", py_auth.read(cookie_login) == "pyuser",
              f"token={cookie_login!r}")

        r = http(base, "GET", "/api/status", cookie=cookie_login)
        check("登录后 /api/status = 200", r.status == 200, f"{r.status} {r.body[:200]!r}")

        # ---------- 账号 ----------
        print("[3] 账号信息与修改")
        r = http(base, "GET", "/api/account", cookie=cookie_login,
                 headers={"X-Forwarded-For": "9.9.9.9"})
        acc = r.json()
        expect_acc = {
            "username": "pyuser",
            "logged_in_as": "pyuser",
            "auth_enabled": True,
            "default_password": False,
            "session_hours": 168,
            "file": str(auth_file),
            "client_ip": "127.0.0.1",
        }
        check("account GET 字段（不信任伪造代理头）", r.status == 200 and acc == expect_acc,
              f"{acc!r} != {expect_acc!r}")

        r = http(base, "POST", "/api/account",
                 {"current_password": "bad", "username": "tester"}, cookie=cookie_login)
        check("改账号当前密码错 = 400", r.status == 400 and r.json() == {
            "detail": "当前密码不正确"}, f"{r.status} {r.body!r}")

        r = http(base, "POST", "/api/account", {"current_password": "pysecret1"},
                 cookie=cookie_login)
        check("改账号无内容 = 400", r.status == 400 and r.json() == {
            "detail": "没有需要修改的内容"}, f"{r.status} {r.body!r}")

        r = http(base, "POST", "/api/account",
                 {"current_password": "pysecret1", "new_password": "123"}, cookie=cookie_login)
        check("新密码太短 = 400", r.status == 400 and r.json() == {
            "detail": "密码至少 6 位"}, f"{r.status} {r.body!r}")

        r = http(base, "POST", "/api/account",
                 {"current_password": "pysecret1", "username": "a"}, cookie=cookie_login)
        check("新用户名太短 = 400", r.status == 400 and r.json() == {
            "detail": "用户名长度需在 2–32 之间"}, f"{r.status} {r.body!r}")

        r = http(base, "POST", "/api/account",
                 {"current_password": "pysecret1", "new_password": "pysecret1"},
                 cookie=cookie_login)
        check("新旧密码相同 = 400", r.status == 400 and r.json() == {
            "detail": "新密码不能和当前密码相同"}, f"{r.status} {r.body!r}")

        r = http(base, "POST", "/api/account",
                 {"current_password": "pysecret1", "username": "tester",
                  "new_password": "newpass123"}, cookie=cookie_login)
        uj = r.json() if r.status == 200 else {}
        check("改用户名+密码成功", r.status == 200 and uj == {
            "ok": True,
            "message": "用户名改为 tester，密码已更新。其他设备上的登录已失效",
            "username": "tester",
            "default_password": False,
        }, f"{r.status} {r.body!r}")
        cookie_new = set_cookie_token(r)
        check("改密后下发新 cookie", bool(cookie_new) and cookie_new != cookie_login, "")

        py_auth2 = AuthStore(str(auth_file), 168)
        check("Python 读文件：新账号密码有效",
              py_auth2.username == "tester" and py_auth2.verify("tester", "newpass123")
              and not py_auth2.default_password and not py_auth2.verify("pyuser", "pysecret1"),
              f"username={py_auth2.username} default={py_auth2.default_password}")
        check("Python 可校验新令牌", py_auth2.read(cookie_new) == "tester", "")
        check("旧令牌两边都失效", py_auth2.read(cookie_login) is None
              and py_auth2.read(token_old) is None, "")

        r = http(base, "GET", "/api/status", cookie=cookie_login)
        check("改密后旧 cookie 访问 = 401", r.status == 401 and r.json().get("need_login") is True,
              f"{r.status} {r.body!r}")
        r = http(base, "GET", "/api/status", cookie=cookie_new)
        check("改密后新 cookie 访问 = 200", r.status == 200, f"{r.status}")
        r = http(base, "GET", "/api/account", cookie=cookie_new)
        acc = r.json()
        check("account 反映新用户名", r.status == 200 and acc.get("username") == "tester"
              and acc.get("logged_in_as") == "tester", f"{acc!r}")

        r = http(base, "POST", "/api/logout", cookie=cookie_new)
        cleared = "; ".join(r.headers.get_all("set-cookie") or [])
        check("logout 返回 ok + 清 cookie", r.status == 200 and r.json() == {
            "ok": True, "message": "已退出登录"} and "Max-Age=0" in cleared and "Path=/" in cleared,
            f"{r.status} {r.body!r} cookie={cleared!r}")

        # ---------- 任务列表 ----------
        print("[4] /api/items 与 Python 标准答案逐字段对比")
        queries = [
            ("默认第一页", {}),
            ("只看失败", {"status": "failed"}),
            ("关键词 Season", {"q": "Season"}),
            ("库1", {"root": str(root1)}),
            ("库2", {"root": str(root2)}),
            ("按目录（只这一层）", {"dir": str(root1 / "Show" / "Season 1")}),
            ("名称升序", {"sort": "name", "order": "asc"}),
            ("状态排序", {"sort": "status", "order": "desc"}),
            ("added 分页第2页", {"page": 2, "size": 3, "sort": "added", "order": "desc"}),
            ("updated 升序", {"sort": "updated", "order": "asc"}),
            ("失败项名称升序", {"status": "failed", "sort": "name", "order": "asc"}),
            ("目录分页", {"dir": str(root1 / "Show"), "page": 2, "size": 1}),
        ]
        for label, params in queries:
            args = {
                "status": params.get("status", "all"),
                "q": params.get("q", ""),
                "dir": params.get("dir", ""),
                "root": params.get("root", ""),
                "page": params.get("page", 1),
                "size": params.get("size", 30),
                "sort": params.get("sort", "added"),
                "order": params.get("order", "desc"),
            }
            want = oracle_items(py_store, py_cfg, **args)
            qs = urllib.parse.urlencode(params)
            path = "/api/items" + (f"?{qs}" if qs else "")
            r = http(base, "GET", path, cookie=cookie_new)
            try:
                got = r.json()
            except AssertionError as exc:
                check(f"items {label}", False, f"{r.status} {exc}")
                continue
            diffs = compare_value("items", got, want)
            check(f"items {label}（{len(want['items'])} 条）", r.status == 200 and not diffs,
                  f"status={r.status} 差异：" + "; ".join(diffs[:6]))

        # ---------- 状态 ----------
        print("[5] /api/status 字段集合与关键值")
        r = http(base, "GET", "/api/status", cookie=cookie_new)
        st = r.json()
        want_keys = {
            "state", "mode", "paused", "processed", "succeeded", "failed", "scanned",
            "active", "concurrency", "effective_concurrency", "elapsed", "last_error",
            "last_message", "throttle", "links", "stats", "servers", "roots", "overwrite",
            "autostart", "mode_config", "interval", "timestamp", "images", "log_file",
            "refresh", "schedule", "single", "version",
        }
        check("status 顶层键集合", r.status == 200 and set(st.keys()) == want_keys,
              f"缺少 {sorted(want_keys - set(st.keys()))} 多出 {sorted(set(st.keys()) - want_keys)}")
        diffs: list[str] = []
        diffs += compare_value("stats", st.get("stats"), py_store.stats())
        diffs += compare_value("roots", st.get("roots"), list(py_cfg.scan.roots))
        diffs += compare_value("overwrite", st.get("overwrite"), py_cfg.scrape.overwrite)
        diffs += compare_value("autostart", st.get("autostart"), py_cfg.scan.autostart)
        diffs += compare_value("mode_config", st.get("mode_config"), py_cfg.scan.mode)
        diffs += compare_value("interval", st.get("interval"), py_cfg.scan.interval_minutes)
        diffs += compare_value("concurrency", st.get("concurrency"), py_cfg.scan.concurrency)
        diffs += compare_value("images", st.get("images"), {
            "poster": [py_cfg.scrape.poster.width, py_cfg.scrape.poster.height],
            "fanart": [py_cfg.scrape.fanart.width, py_cfg.scrape.fanart.height],
            "thumb": ([py_cfg.scrape.thumb.width, py_cfg.scrape.thumb.height]
                      if py_cfg.scrape.thumb.enabled else None),
        })
        diffs += compare_value("throttle", st.get("throttle"),
                               {"active": False, "remaining": 0.0, "streak": 0, "hits": 0})
        diffs += compare_value("servers", st.get("servers"), [])
        diffs += compare_value("single", st.get("single"), {"count": 0, "paths": []})
        diffs += compare_value("version", st.get("version"), expected_version)
        diffs += compare_value("log_file", st.get("log_file"),
                               str(work / "logs" / "strm-scraper.log"))
        check("status 关键值", not diffs, "; ".join(diffs[:8]))
        check("status state/refresh/schedule 形状",
              st.get("state") == "idle" and st.get("paused") is False
              and isinstance(st.get("timestamp"), int)
              and set((st.get("refresh") or {}).keys()) == {"running", "done", "total", "message"}
              and set((st.get("schedule") or {}).keys()) == {
                  "count", "enabled_count", "enabled", "autostart", "next_run", "running_task",
                  "watch_available", "watch_reason", "watch_count", "busy", "now"},
              f"state={st.get('state')} refresh={st.get('refresh')} schedule={st.get('schedule')}")

        # ---------- 登录限流（放最后，会锁本机 IP） ----------
        print("[6] 登录失败限流")
        blocked = None
        for i in range(6):
            r = http(base, "POST", "/api/login", {"username": "pyuser", "password": "nope"})
            if r.status == 429:
                blocked = (i + 1, r.json())
                break
        check("连续输错触发 429", blocked is not None and blocked[0] == 6
              and re.match(r"^尝试次数过多，请 \d+ 秒后再试$", blocked[1].get("detail", "")) is not None,
              f"{blocked!r}")

        # ---------- 老库原地迁移 ----------
        print("[7] 老 state.db 原地迁移")
        conn = sqlite3.connect(str(state_db))
        cols = {row[1] for row in conn.execute("PRAGMA table_info(items)")}
        check("items 补齐 frame_at/added/next_retry",
              {"frame_at", "added", "next_retry"} <= cols, f"{sorted(cols)}")
        indexes = {row[1] for row in conn.execute("PRAGMA index_list(items)")}
        check("索引 idx_items_added / idx_items_retry",
              {"idx_items_added", "idx_items_retry"} <= indexes, f"{sorted(indexes)}")
        row = conn.execute(
            "SELECT added, updated, next_retry FROM items WHERE path=?",
            (str(root1 / "Show" / "a.strm"),)).fetchone()
        check("老记录 added 用 updated 兜底", row is not None and row[0] == row[1] == 1700000100.0
              and row[2] == 0.0, f"{row!r}")
        row = conn.execute(
            "SELECT status FROM items WHERE path=?", (str(root1 / "Movie" / "e.strm"),)).fetchone()
        check("启动时把 running 退回 pending", row is not None and row[0] == "pending", f"{row!r}")
        meta = conn.execute("SELECT value FROM meta WHERE key='first_run_done'").fetchone()
        check("meta 表保留", meta is not None and meta[0] == "1", f"{meta!r}")
        conn.close()

        print()
        if FAILS:
            print(f"失败 {len(FAILS)} 项 / 通过 {PASSES} 项：")
            for f in FAILS:
                print(" -", f)
            return 1
        print(f"全部通过：{PASSES} 项检查")
        return 0
    except Exception:  # noqa: BLE001
        traceback.print_exc()
        if log_path.is_file():
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-2000:]
            print("---- Rust 日志尾部 ----")
            print(tail)
        return 2
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        try:
            shutil.rmtree(work, ignore_errors=True)
        except Exception:  # noqa: BLE001
            pass


if __name__ == "__main__":
    raise SystemExit(main())
