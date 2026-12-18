#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段三（设置页保存与 /api/config 脱敏）端到端验收。

起真实 Rust 进程（带假 Emby），核对：

- GET /api/settings：配置路径 / 是否存在、扫描 / 刮削 / 115 节奏 / 服务器 /
  账号字段结构，服务器只回 has_key 不回明文密钥；
- GET /api/config：api_key 长密钥留前 6 后 4、短密钥显示「已配置」、空密钥
  原样为空，links.refresh_token 显示「已配置」，响应里不出现任何密钥明文；
- POST /api/settings 校验：目录必须绝对路径且至少留一个、数字字段要整数且
  在范围内、模式 / 海报 / 覆盖策略枚举、255 节奏字段、服务器列表形状、启用
  必须填地址与密钥、地址协议、路径映射格式、服务器超时；任一校验失败整单
  拒绝且不改内存配置、不改配置文件；
- 保存成功：部分更新、目录去重与规范化、服务器留空密钥沿用旧值、新服务器
  默认布尔值、115 host_map 清洗、海报模式变化提示、配置写回 yaml（注释头）、
  返回值含 schedule / message / notes / config_file；
- 立即生效：/api/status 的并发 / 模式 / 间隔 / images 随之变化；/api/links
  的闸门参数立即更新；/api/automation 的监控范围按新目录重排（范围不在库里
  的任务标提示 + 日志）；ServerPool 清缓存后 /api/status 与 /api/servers
  反映新服务器列表；
- 重启后配置、设置页与自动化任务保留。

用法：
    python tools/check_rust_phase3_settings.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow、PyYAML 与 gcc。
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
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

from check_rust_phase2 import binary_path, free_port  # noqa: E402
from check_rust_phase2_mediaserver import FakeEmby  # noqa: E402
import check_rust_phase2_mediaserver as _ms  # noqa: E402

PASSES = 0
FAILS: list[str] = []
LONG_KEY = "abcdef1234567890secret"
NEW_KEY = "newsupersecretkey12345"
REFRESH_TOKEN = "tok-secret-123456"
# 假 Emby 认的密钥设成长密钥，既能连通又能验证长密钥打码
_ms.FAKE_KEY = LONG_KEY


def check(name: str, cond: bool, detail: str = "") -> None:
    global PASSES
    if cond:
        PASSES += 1
        print(f"  ok   {name}")
    else:
        FAILS.append(f"{name}: {detail}")
        print(f"  FAIL {name}: {detail}")


def wait_for(pred, timeout: float = 8.0, step: float = 0.1) -> bool:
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
    r = client.request("POST", "/api/login", {"username": "admin", "password": "admin"})
    if r.status != 200:
        raise RuntimeError(f"登录失败：{r.status} {r.text[:200]}")


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-settings-"))
    fake = FakeEmby()
    procs: list[subprocess.Popen] = []
    handles: list = []
    try:
        root1 = work / "media-one"
        root2 = work / "media-two"
        sub1 = root1 / "电影"
        sub2 = root2 / "子目录"
        for d in (sub1, sub2):
            d.mkdir(parents=True)
        (sub1 / "A.strm").write_text("http://127.0.0.1:9/a.mp4\n", encoding="utf-8")
        (sub2 / "B.strm").write_text("http://127.0.0.1:9/b.mp4\n", encoding="utf-8")

        env = dict(os.environ)

        db_path = work / "state.db"
        port = free_port()
        cfg_path = work / "config.yaml"
        log_dir = work / "logs"
        auth_file = work / "auth.json"
        r1 = str(root1)
        r2 = str(root2)
        initial = {
            "scan": {
                "roots": [r1, r2],
                "extensions": [".strm", ".mp4"],
                "recursive": True,
                "mode": "manual",
                "autostart": False,
                "interval_minutes": 0,
                "schedule_mode": "incremental",
                "concurrency": 3,
                "timeout": 30,
                "probe_timeout": 8,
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
                "jpeg_quality": 92,
            },
            "links": {
                "enabled": True,
                "max_inflight": 2,
                "per_host_inflight": 2,
                "rate_per_minute": 60,
                "min_gap_ms": 300,
                "batch_size": 20,
                "retry_base_seconds": 30,
                "retry_max_attempts": 5,
                "link_ttl_minutes": 360,
                "host_map": {},
                "refresh_token": REFRESH_TOKEN,
                "refresh_url": "",
            },
            "servers": [
                {
                    "name": "emby-main",
                    "type": "emby",
                    "enabled": True,
                    "url": fake.url,
                    "api_key": LONG_KEY,
                    "timeout": 30,
                    "path_map": {r1: "/mnt/media"},
                    "refresh_after": True,
                    "verify_after": False,
                    "scan_after": False,
                    "insecure": False,
                },
                {
                    "name": "off-one",
                    "type": "auto",
                    "enabled": False,
                    "url": "http://127.0.0.1:9",
                    "api_key": "shortkey",
                    "timeout": 30,
                    "path_map": {},
                    "refresh_after": True,
                    "verify_after": True,
                    "scan_after": False,
                    "insecure": False,
                },
                {
                    "name": "no-key",
                    "type": "jellyfin",
                    "enabled": False,
                    "url": "",
                    "api_key": "",
                    "timeout": 30,
                    "path_map": {},
                    "refresh_after": True,
                    "verify_after": True,
                    "scan_after": False,
                    "insecure": False,
                },
            ],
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
        initial_bytes = cfg_path.read_bytes()

        print("[1] 启动、登录与初始 /api/settings")
        proc, base, anon, log_handle = start_rust(
            binary, cfg_path, work / "server.out", env, port, work
        )
        procs.append(proc)
        handles.append(log_handle)

        r = anon.request("GET", "/api/settings")
        check(
            "未登录访问 /api/settings → 401",
            r.status == 401 and r.json().get("need_login") is True,
            f"{r.status} {r.text[:120]}",
        )
        r = anon.request("GET", "/api/config")
        check(
            "未登录访问 /api/config → 401",
            r.status == 401 and r.json().get("need_login") is True,
            f"{r.status} {r.text[:120]}",
        )

        client = Client(base)
        login(client)

        r = client.request("GET", "/api/settings")
        st = r.json()
        scan = st.get("scan") or {}
        scrape = st.get("scrape") or {}
        links_s = st.get("links") or {}
        servers_s = st.get("servers") or []
        account = st.get("account") or {}
        check("GET /api/settings → 200 ok", r.status == 200 and st.get("ok") is True, r.text[:200])
        check(
            "config_file / config_exists 正确",
            st.get("config_file") == str(cfg_path)
            and st.get("config_exists") is True,
            f"{st.get('config_file')} {st.get('config_exists')}",
        )
        check(
            "scan 字段完整",
            scan.get("roots") == [r1, r2]
            and scan.get("recursive") is True
            and scan.get("concurrency") == 3
            and scan.get("timeout") == 30
            and scan.get("probe_timeout") == 8
            and scan.get("mode") == "manual"
            and scan.get("autostart") is False
            and scan.get("interval_minutes") == 0
            and scan.get("schedule_mode") == "incremental",
            str(scan),
        )
        check(
            "scrape 字段完整（含 images 摘要）",
            scrape.get("frames") == 2
            and scrape.get("poster_mode") == "crop"
            and scrape.get("overwrite") == "missing"
            and scrape.get("jpeg_quality") == 92
            and scrape.get("write_nfo") is True
            and scrape.get("write_poster") is True
            and scrape.get("write_fanart") is True
            and scrape.get("thumb") is True
            and scrape.get("images")
            == "poster 1000×1500（2:3），fanart 1920×1080（16:9），thumb 1000×562（16:9）",
            str(scrape),
        )
        check(
            "links 字段完整且不含 refresh_token",
            links_s.get("enabled") is True
            and links_s.get("max_inflight") == 2
            and links_s.get("per_host_inflight") == 2
            and links_s.get("rate_per_minute") == 60
            and links_s.get("min_gap_ms") == 300
            and links_s.get("batch_size") == 20
            and links_s.get("retry_base_seconds") == 30
            and links_s.get("retry_max_attempts") == 5
            and links_s.get("link_ttl_minutes") == 360
            and links_s.get("host_map") == {}
            and "refresh_token" not in links_s,
            str(links_s),
        )
        check(
            "服务器列表：密钥只回空串 + has_key",
            len(servers_s) == 3
            and servers_s[0].get("api_key") == ""
            and servers_s[0].get("has_key") is True
            and servers_s[1].get("has_key") is True
            and servers_s[2].get("has_key") is False
            and servers_s[0].get("path_map") == {r1: "/mnt/media"}
            and servers_s[0].get("verify_after") is False,
            str(servers_s)[:300],
        )
        check(
            "account 字段",
            account.get("username") == "admin"
            and account.get("auth_enabled") is True
            and account.get("session_hours") == 12
            and account.get("default_password") is True,
            str(account),
        )

        print("\n[2] GET /api/config 脱敏")
        r = client.request("GET", "/api/config")
        raw = r.text
        cfg_json = r.json()
        srv_cfg = cfg_json.get("servers") or []
        check("GET /api/config → 200", r.status == 200, r.text[:200])
        check(
            "长密钥留前 6 后 4",
            srv_cfg and srv_cfg[0].get("api_key") == "abcdef…cret",
            str(srv_cfg[:1])[:200],
        )
        check(
            "短密钥显示已配置、空密钥保持为空",
            srv_cfg[1].get("api_key") == "已配置" and srv_cfg[2].get("api_key") == "",
            str([s.get("api_key") for s in srv_cfg]),
        )
        check(
            "refresh_token 显示已配置",
            (cfg_json.get("links") or {}).get("refresh_token") == "已配置",
            str((cfg_json.get("links") or {}).get("refresh_token")),
        )
        check(
            "响应里不出现任何密钥明文",
            LONG_KEY not in raw and "shortkey" not in raw and REFRESH_TOKEN not in raw,
            "发现明文密钥",
        )
        check(
            "其余配置原样返回（scan / scrape / source）",
            (cfg_json.get("scan") or {}).get("roots") == [r1, r2]
            and (cfg_json.get("scrape") or {}).get("jpeg_quality") == 92
            and cfg_json.get("source") == str(cfg_path),
            str(cfg_json.get("scan"))[:200],
        )

        print("\n[3] POST /api/settings 参数校验")
        before_st = client.request("GET", "/api/settings").json()

        def bad(payload, expected: str, label: str) -> None:
            r = client.request("POST", "/api/settings", payload)
            body = {}
            try:
                body = r.json()
            except Exception:  # noqa: BLE001
                pass
            check(
                label,
                r.status == 400 and body.get("detail") == expected,
                f"{r.status} {body.get('detail')!r}",
            )

        bad({"scan": {"roots": ["relative/dir"]}}, "媒体库目录要写容器内的绝对路径：relative/dir", "相对目录被拒绝")
        bad({"scan": {"roots": []}}, "至少要保留一个媒体库目录", "空目录列表被拒绝")
        bad({"scan": {"roots": ["", "  "]}}, "至少要保留一个媒体库目录", "全空白目录被拒绝")
        bad({"scan": {"concurrency": "abc"}}, "并发数要填整数", "并发数非整数")
        bad({"scan": {"concurrency": 0}}, "并发数需在 1–16 之间", "并发数下界")
        bad({"scan": {"concurrency": 17}}, "并发数需在 1–16 之间", "并发数上界")
        bad({"scan": {"timeout": 29}}, "单个任务超时需在 30–3600 之间", "超时下界")
        bad({"scan": {"timeout": 3601}}, "单个任务超时需在 30–3600 之间", "超时上界")
        bad({"scan": {"probe_timeout": 4}}, "探测超时需在 5–600 之间", "探测超时下界")
        bad({"scan": {"probe_timeout": 601}}, "探测超时需在 5–600 之间", "探测超时上界")
        bad({"scan": {"interval_minutes": -1}}, "定时间隔需在 0–10080 之间", "定时间隔下界")
        bad({"scan": {"interval_minutes": 10081}}, "定时间隔需在 0–10080 之间", "定时间隔上界")
        bad({"scan": {"mode": "weird"}}, "扫描模式只能是 auto / full / incremental / manual", "扫描模式枚举")
        bad({"scan": {"schedule_mode": "weird"}}, "定时执行方式只能是 incremental / full", "定时执行方式枚举")
        bad({"scrape": {"frames": 0}}, "采样帧数需在 1–10 之间", "采样帧数下界")
        bad({"scrape": {"frames": 11}}, "采样帧数需在 1–10 之间", "采样帧数上界")
        bad({"scrape": {"poster_mode": "weird"}}, "海报模式只能是 crop / blur / gradient", "海报模式枚举")
        bad({"scrape": {"overwrite": "weird"}}, "覆盖策略只能是 missing / always", "覆盖策略枚举")
        bad({"scrape": {"jpeg_quality": 59}}, "JPEG 质量需在 60–100 之间", "JPEG 质量下界")
        bad({"scrape": {"jpeg_quality": 101}}, "JPEG 质量需在 60–100 之间", "JPEG 质量上界")
        bad({"links": {"max_inflight": 0}}, "网盘全局并发需在 1–64 之间", "网盘全局并发下界")
        bad({"links": {"per_host_inflight": 65}}, "单域名并发需在 1–64 之间", "单域名并发上界")
        bad({"links": {"rate_per_minute": 0}}, "每分钟请求数需在 1–100000 之间", "每分钟请求数下界")
        bad({"links": {"min_gap_ms": -1}}, "请求最小间隔需在 0–60000 之间", "请求最小间隔下界")
        bad({"links": {"batch_size": 0}}, "单轮在途任务数需在 1–10000 之间", "单轮在途任务数下界")
        bad({"links": {"retry_base_seconds": 0}}, "重试基准间隔需在 1–86400 之间", "重试基准间隔下界")
        bad({"links": {"retry_max_attempts": 101}}, "最大重试次数需在 0–100 之间", "最大重试次数上界")
        bad({"links": {"link_ttl_minutes": 0}}, "直链有效期需在 1–100000 之间", "直链有效期下界")
        bad({"servers": "not-a-list"}, "servers 应该是列表", "servers 非列表")
        bad(
            {"servers": [{"name": "bad", "enabled": True, "url": "", "api_key": ""}]},
            "「bad」已启用，地址和 API 密钥都要填",
            "启用服务器缺地址或密钥",
        )
        bad(
            {"servers": [{"name": "bad", "enabled": True, "url": "ftp://x", "api_key": "k"}]},
            "「bad」的地址要以 http:// 或 https:// 开头",
            "服务器地址协议",
        )
        bad(
            {"servers": [{"name": "bad", "path_map": ["x"]}]},
            "「bad」的路径映射格式不对",
            "路径映射格式",
        )
        bad(
            {"servers": [{"name": "bad", "timeout": 4}]},
            "「bad」的超时需在 5–300 之间",
            "服务器超时下界",
        )
        bad(
            {"servers": [{"name": "bad", "timeout": "x"}]},
            "「bad」的超时要填整数",
            "服务器超时非整数",
        )

        after_st = client.request("GET", "/api/settings").json()
        check(
            "校验失败后内存配置未改",
            after_st == before_st,
            f"roots={after_st.get('scan', {}).get('roots')}",
        )
        check(
            "校验失败后配置文件未改",
            cfg_path.read_bytes() == initial_bytes,
            "config.yaml 被改动",
        )

        print("\n[4] 保存成功（落盘 + 脱敏 + 立即生效）")
        # 先建一条停在 root2 子目录的停用任务，用来验证目录变更后自动重排
        r = client.request(
            "POST",
            "/api/automation/save",
            {
                "name": "范围二",
                "scope": str(sub2),
                "mode": "incremental",
                "interval_minutes": 60,
                "enabled": False,
                "watch": False,
            },
        )
        check("建立自动化任务", r.status == 200 and r.json().get("ok") is True, r.text[:200])

        # 保存前先看一次状态，让 ServerPool 把 emby-main 的连接状态写进缓存
        r = client.request("GET", "/api/status")
        st_before = r.json()
        srv_before = st_before.get("servers") or []
        check(
            "保存前状态含 emby-main（连通）",
            len(srv_before) == 1
            and srv_before[0].get("name") == "emby-main"
            and srv_before[0].get("ok") is True,
            str(srv_before)[:300],
        )

        payload = {
            "scan": {
                "roots": [str(root1) + os.sep, r1, r2],
                "recursive": False,
                "concurrency": 5,
                "timeout": "45",
                "probe_timeout": 10,
                "mode": "auto",
                "autostart": False,
                "schedule_mode": "full",
                "interval_minutes": 120,
            },
            "scrape": {
                "poster_mode": "blur",
                "overwrite": "always",
                "jpeg_quality": 85,
                "frames": 3,
                "write_nfo": False,
                "write_poster": True,
                "write_fanart": False,
                "thumb": False,
            },
            "links": {
                "enabled": True,
                "max_inflight": 4,
                "per_host_inflight": 3,
                "rate_per_minute": "120",
                "min_gap_ms": 500,
                "batch_size": 15,
                "retry_base_seconds": "45",
                "retry_max_attempts": 7,
                "link_ttl_minutes": 240,
                "host_map": {
                    "Example.COM": "http://127.0.0.1:1",
                    " bad ": "",
                    "a://b": "http://127.0.0.1:2",
                    "LocalHost:8080": "http://127.0.0.1:8080",
                },
            },
            "servers": [
                {
                    "name": "emby-main",
                    "type": "emby",
                    "enabled": True,
                    "url": fake.url,
                    "api_key": "",
                    "timeout": 30,
                    "path_map": {r1: "/mnt/media", " ": "/ignored"},
                    "refresh_after": True,
                    "verify_after": False,
                    "scan_after": True,
                    "insecure": True,
                },
                {
                    "name": "new-one",
                    "type": "jellyfin",
                    "enabled": False,
                    "url": "http://127.0.0.1:1/",
                    "api_key": NEW_KEY,
                    "timeout": 20,
                },
            ],
        }
        r = client.request("POST", "/api/settings", payload)
        saved = r.json()
        expected_msg = (
            "设置已保存并立即生效；海报模式已改成 blur，已生成的海报不会自动重画"
            "——到「文件管理」勾上要换的目录点「开始重刮」"
        )
        check("保存设置 → 200 ok", r.status == 200 and saved.get("ok") is True, r.text[:300])
        check("保存文案含海报模式变化提示", saved.get("message") == expected_msg, str(saved.get("message")))
        check(
            "返回含 schedule / notes / config_file",
            isinstance(saved.get("notes"), list)
            and isinstance(saved.get("schedule"), dict)
            and saved.get("config_file") == str(cfg_path),
            f"notes={saved.get('notes')} schedule={saved.get('schedule')} file={saved.get('config_file')}",
        )
        s_scan = saved.get("scan") or {}
        norm1 = str(Path(r1))
        norm2 = str(Path(r2))
        check(
            "目录去重 / 规范化（去尾分隔符）",
            s_scan.get("roots") == [norm1, norm2],
            str(s_scan.get("roots")),
        )
        check(
            "scan 新值生效",
            s_scan.get("recursive") is False
            and s_scan.get("concurrency") == 5
            and s_scan.get("timeout") == 45
            and s_scan.get("probe_timeout") == 10
            and s_scan.get("mode") == "auto"
            and s_scan.get("schedule_mode") == "full"
            and s_scan.get("interval_minutes") == 120,
            str(s_scan),
        )
        s_scrape = saved.get("scrape") or {}
        check(
            "scrape 新值生效（thumb 关闭后 images 不再列 thumb）",
            s_scrape.get("poster_mode") == "blur"
            and s_scrape.get("overwrite") == "always"
            and s_scrape.get("jpeg_quality") == 85
            and s_scrape.get("frames") == 3
            and s_scrape.get("write_nfo") is False
            and s_scrape.get("write_poster") is True
            and s_scrape.get("write_fanart") is False
            and s_scrape.get("thumb") is False
            and s_scrape.get("images") == "poster 1000×1500（2:3），fanart 1920×1080（16:9）",
            str(s_scrape),
        )
        s_links = saved.get("links") or {}
        check(
            "links 新值与 host_map 清洗",
            s_links.get("max_inflight") == 4
            and s_links.get("per_host_inflight") == 3
            and s_links.get("rate_per_minute") == 120
            and s_links.get("min_gap_ms") == 500
            and s_links.get("batch_size") == 15
            and s_links.get("retry_base_seconds") == 45
            and s_links.get("retry_max_attempts") == 7
            and s_links.get("link_ttl_minutes") == 240
            and s_links.get("host_map")
            == {
                "example.com": "http://127.0.0.1:1",
                "localhost:8080": "http://127.0.0.1:8080",
            },
            str(s_links),
        )
        s_srv = saved.get("servers") or []
        check(
            "服务器：旧密钥沿用 + 新服务器默认布尔值 + 地址去尾斜杠",
            len(s_srv) == 2
            and s_srv[0].get("name") == "emby-main"
            and s_srv[0].get("api_key") == ""
            and s_srv[0].get("has_key") is True
            and s_srv[0].get("verify_after") is False
            and s_srv[0].get("scan_after") is True
            and s_srv[0].get("insecure") is True
            and s_srv[0].get("path_map") == {r1: "/mnt/media"}
            and s_srv[1].get("name") == "new-one"
            and s_srv[1].get("type") == "jellyfin"
            and s_srv[1].get("enabled") is False
            and s_srv[1].get("url") == "http://127.0.0.1:1"
            and s_srv[1].get("has_key") is True
            and s_srv[1].get("timeout") == 20
            and s_srv[1].get("refresh_after") is True
            and s_srv[1].get("verify_after") is True
            and s_srv[1].get("scan_after") is False
            and s_srv[1].get("insecure") is False,
            str(s_srv)[:400],
        )

        r = client.request("GET", "/api/config")
        cfg_saved = r.json()
        raw_saved = r.text
        srv_saved = cfg_saved.get("servers") or []
        check(
            "新配置脱敏：旧长密钥打码、新密钥打码、短密钥仍在",
            r.status == 200
            and srv_saved[0].get("api_key") == "abcdef…cret"
            and srv_saved[1].get("api_key") == "newsup…2345"
            and (cfg_saved.get("links") or {}).get("refresh_token") == "已配置",
            str([s.get("api_key") for s in srv_saved]),
        )
        check(
            "/api/config 不再出现旧密钥 / 新密钥明文",
            LONG_KEY not in raw_saved and NEW_KEY not in raw_saved,
            "发现明文密钥",
        )

        written = yaml.safe_load(cfg_path.read_text(encoding="utf-8"))
        check(
            "配置文件已重写（带注释头）",
            cfg_path.read_text(encoding="utf-8").startswith("# 由网页「设置」页保存"),
            cfg_path.read_text(encoding="utf-8")[:60],
        )
        check(
            "落盘 scan / scrape 内容正确",
            written["scan"]["roots"] == [norm1, norm2]
            and written["scan"]["concurrency"] == 5
            and written["scan"]["timeout"] == 45
            and written["scan"]["mode"] == "auto"
            and written["scan"]["schedule_mode"] == "full"
            and written["scrape"]["poster"]["mode"] == "blur"
            and written["scrape"]["thumb"]["enabled"] is False
            and written["scrape"]["jpeg_quality"] == 85,
            str(written["scan"]),
        )
        wsrv = written["servers"]
        check(
            "落盘服务器：旧密钥保留明文、新密钥为完整输入、映射已整理",
            wsrv[0]["api_key"] == LONG_KEY
            and wsrv[0]["verify_after"] is False
            and wsrv[0]["path_map"] == {r1: "/mnt/media"}
            and wsrv[1]["api_key"] == NEW_KEY
            and wsrv[1]["url"] == "http://127.0.0.1:1"
            and wsrv[1]["refresh_after"] is True
            and wsrv[1]["verify_after"] is True
            and written["links"]["host_map"]
            == {
                "example.com": "http://127.0.0.1:1",
                "localhost:8080": "http://127.0.0.1:8080",
            },
            str(wsrv)[:400],
        )

        r = client.request("GET", "/api/status")
        st_after = r.json()
        imgs = st_after.get("images") or {}
        check(
            "立即生效：/api/status 并发 / 模式 / 间隔 / images",
            r.status == 200
            and st_after.get("concurrency") == 5
            and st_after.get("effective_concurrency") == 5
            and st_after.get("mode_config") == "auto"
            and st_after.get("interval") == 120
            and st_after.get("overwrite") == "always"
            and st_after.get("images", {}).get("thumb") is None,
            f"concurrency={st_after.get('concurrency')} mode={st_after.get('mode_config')} "
            f"interval={st_after.get('interval')} images={imgs}",
        )
        st_srv = st_after.get("servers") or []
        check(
            "立即生效：状态页服务器反映新配置（path_map / 仅启用项）",
            len(st_srv) == 1
            and st_srv[0].get("name") == "emby-main"
            and st_srv[0].get("path_map") == {r1: "/mnt/media"},
            str(st_srv)[:300],
        )

        r = client.request("GET", "/api/links")
        lj = r.json()
        gate = lj.get("gate") or {}
        link_cfg = lj.get("config") or {}
        check(
            "立即生效：/api/links 闸门参数已更新",
            r.status == 200
            and gate.get("max_inflight") == 4
            and gate.get("per_host_inflight") == 3
            and gate.get("rate_per_minute") == 120
            and link_cfg.get("max_inflight") == 4
            and link_cfg.get("batch_size") == 15,
            f"gate={gate} config={link_cfg}",
        )

        print("\n[5] 二次保存：目录收窄触发自动化重排 + 服务器清缓存")
        # 监控目录被删掉后再保存设置：reconfigure 会把范围失效的任务标出来
        shutil.rmtree(sub2, ignore_errors=True)
        r = client.request(
            "POST",
            "/api/settings",
            {
                "scan": {"roots": [r1]},
                "servers": [
                    {
                        "name": "emby-main",
                        "type": "emby",
                        "enabled": False,
                        "url": fake.url,
                        "api_key": "",
                        "path_map": {},
                    }
                ],
            },
        )
        second = r.json()
        check(
            "二次保存部分更新",
            r.status == 200
            and second.get("ok") is True
            and second.get("message") == "设置已保存并立即生效"
            and second.get("scan", {}).get("roots") == [norm1],
            f"{r.status} {second.get('message')} {second.get('scan', {}).get('roots')}",
        )
        check(
            "未提交的字段保持上次保存的值",
            second.get("scan", {}).get("concurrency") == 5
            and second.get("scan", {}).get("recursive") is False
            and second.get("scrape", {}).get("poster_mode") == "blur"
            and second.get("links", {}).get("max_inflight") == 4
            and second.get("links", {}).get("host_map")
            == {
                "example.com": "http://127.0.0.1:1",
                "localhost:8080": "http://127.0.0.1:8080",
            },
            str(second.get("scan")),
        )
        check(
            "服务器列表只剩停用项且密钥沿用",
            len(second.get("servers") or []) == 1
            and second["servers"][0].get("enabled") is False
            and second["servers"][0].get("has_key") is True
            and second["servers"][0].get("path_map") == {},
            str(second.get("servers"))[:300],
        )

        r = client.request("GET", "/api/automation")
        auto = r.json()
        task = next((t for t in auto.get("tasks") or [] if t.get("name") == "范围二"), None)
        check(
            "自动化任务范围已不在库里 → 标明等改设置",
            task is not None
            and task.get("last_result") == "监控目录已不在媒体库内，等改设置",
            str(task)[:300],
        )
        check(
            "自动化页 roots 同步为新目录",
            auto.get("roots") == [norm1],
            str(auto.get("roots")),
        )

        r = client.request("GET", "/api/status")
        check(
            "ServerPool 清缓存后状态页服务器为空",
            r.status == 200 and r.json().get("servers") == [],
            str(r.json().get("servers"))[:200],
        )
        r = client.request("GET", "/api/servers")
        check(
            "/api/servers 同步为空",
            r.status == 200 and r.json().get("servers") == [],
            r.text[:200],
        )

        log_text = (log_dir / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        check(
            "日志含设置保存与自动化重排",
            "设置已保存并生效：" in log_text
            and "自动化任务已按新设置重新排期（共 1 条）" in log_text,
            "日志缺少设置保存 / 重排记录",
        )

        print("\n[6] 重启后配置保留")
        stop_rust(procs.pop(), handles.pop())
        proc, base, anon, log_handle = start_rust(
            binary, cfg_path, work / "server2.out", env, port, work
        )
        procs.append(proc)
        handles.append(log_handle)
        client = Client(base)
        login(client)
        r = client.request("GET", "/api/settings")
        st2 = r.json()
        scan2 = st2.get("scan") or {}
        scrape2 = st2.get("scrape") or {}
        links2 = st2.get("links") or {}
        srv2 = st2.get("servers") or []
        check(
            "重启后设置页保留全部改动",
            r.status == 200
            and scan2.get("roots") == [norm1]
            and scan2.get("recursive") is False
            and scan2.get("concurrency") == 5
            and scan2.get("timeout") == 45
            and scan2.get("mode") == "auto"
            and scan2.get("schedule_mode") == "full"
            and scan2.get("interval_minutes") == 120
            and scrape2.get("poster_mode") == "blur"
            and scrape2.get("overwrite") == "always"
            and scrape2.get("frames") == 3
            and scrape2.get("thumb") is False
            and links2.get("max_inflight") == 4
            and links2.get("host_map")
            == {
                "example.com": "http://127.0.0.1:1",
                "localhost:8080": "http://127.0.0.1:8080",
            }
            and len(srv2) == 1
            and srv2[0].get("name") == "emby-main"
            and srv2[0].get("enabled") is False
            and srv2[0].get("has_key") is True,
            f"{scan2} {scrape2} {links2} {srv2}",
        )
        r = client.request("GET", "/api/config")
        raw2 = r.text
        check(
            "重启后 /api/config 仍脱敏",
            r.status == 200
            and LONG_KEY not in raw2
            and NEW_KEY not in raw2
            and REFRESH_TOKEN not in raw2
            and r.json()["servers"][0].get("api_key") == "abcdef…cret",
            r.text[:200],
        )
        r = client.request("GET", "/api/automation")
        tasks2 = r.json().get("tasks") or []
        check(
            "重启后自动化任务保留",
            len(tasks2) == 1 and tasks2[0].get("name") == "范围二",
            str(tasks2)[:200],
        )
    finally:
        for proc in procs:
            stop_rust(proc, None)
        for handle in handles:
            try:
                handle.close()
            except Exception:  # noqa: BLE001
                pass
        shutil.rmtree(work, ignore_errors=True)

    print(f"\n===== 设置页与脱敏验收：{PASSES} 项通过，{len(FAILS)} 项失败 =====")
    for fail in FAILS:
        print(f"  - {fail}")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
