#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段四（无网页命令行模式）端到端验收。

起真实 Rust 进程（带伪 ffprobe/ffmpeg），核对：

- 参数解析：--help 文案与选项；未知参数、缺参数、损坏的配置文件退出码与报错；
- 启动环境日志：Rust 版本与平台、ffmpeg/ffprobe 路径与版本、图片规格、日志文件；
- --doctor 正常：退出码 0，自检各项（ffmpeg/ffprobe、海报/背景规格、扫描目录计数、
  状态库可写与统计、日志文件、登录账号、媒体服务器未配置），且不改动库里的
  running 记录；登录关闭时的告警文案；
- --doctor 发现问题：缺失扫描目录、账号文件不可写、媒体服务器连不上、状态库
  不可用，退出码 1 与问题计数；地址改道提示；日志目录为空时的告警；
- --scan-only：跑完一轮即退出、不启动网页、不写 first_run_done；再次运行是
  增量（0 个新登记、0 个处理）；加 --full 走全量并重置已有记录；
- --once：按配置自动开跑（manual → 增量；auto 首轮 → 全量、次轮 → 增量）、
  跑完退出、写 first_run_done；--once --full 强制全量；
- --full 带网页：照常启动网页控制台，首轮结束后自动写 first_run_done 并记
  「首轮完成，之后按增量模式运行」；
- --no-web：不监听端口，进程常驻，自动化未启用提示。

用法：
    python tools/check_rust_phase4_cli.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow、PyYAML 与 gcc。
"""
from __future__ import annotations

import json
import os
import platform
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

import yaml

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
    cargo_version,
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


def wait_for(pred, timeout: float = 30.0, step: float = 0.1) -> bool:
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


def port_open(port: int) -> bool:
    with socket.socket() as sock:
        sock.settimeout(0.2)
        return sock.connect_ex(("127.0.0.1", port)) == 0


def run_cli(binary: Path, args: list[str], cwd: Path, env: dict, timeout: float = 120.0):
    proc = subprocess.run(
        [str(binary), *args],
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    return proc


def write_config(path: Path, case: Path, root: Path, *, port: int = 0, **kw) -> Path:
    roots = kw.get("roots")
    if roots is None:
        roots = [str(root)]
    poster = kw.get("poster", (1000, 1500))
    fanart = kw.get("fanart", (1920, 1080))
    auth_file = kw.get("auth_file", str(case / "auth.json"))
    log_dir = kw.get("log_dir", str(case / "logs"))
    cfg = {
        "scan": {
            "roots": roots,
            "extensions": [".strm"],
            "recursive": True,
            "mode": kw.get("mode", "manual"),
            "autostart": kw.get("autostart", False),
            "concurrency": 2,
            "timeout": 10,
            "probe_timeout": 5,
        },
        "scrape": {
            "frames": 2,
            "frame_positions": [0.15, 0.75],
            "write_nfo": True,
            "write_poster": True,
            "write_fanart": True,
            "overwrite": "missing",
            "jpeg_quality": 90,
            "poster": {"width": poster[0], "height": poster[1], "mode": "crop"},
            "fanart": {"width": fanart[0], "height": fanart[1]},
            "thumb": {"enabled": True, "width": 1000, "height": 562},
        },
        "storage": {"state_db": kw.get("state_db", str(case / "state.db"))},
        "web": {
            "enabled": kw.get("web_enabled", True),
            "host": "127.0.0.1",
            "port": port,
            "auth": {
                "enabled": kw.get("auth_enabled", True),
                "session_hours": 168,
                "file": auth_file,
            },
        },
        "log": {
            "dir": log_dir,
            "level": "DEBUG",
            "console": kw.get("console", False),
        },
        "links": {"host_map": kw.get("host_map", {})},
        "servers": kw.get("servers", []),
    }
    path.write_text(yaml.safe_dump(cfg, allow_unicode=True, sort_keys=False), encoding="utf-8")
    return path


def read_log(case: Path) -> str:
    path = case / "logs" / "strm-scraper.log"
    return path.read_text(encoding="utf-8", errors="replace") if path.is_file() else ""


def db_meta(db: Path, key: str) -> str:
    conn = sqlite3.connect(str(db))
    try:
        row = conn.execute("SELECT value FROM meta WHERE key=?", (key,)).fetchone()
        return row[0] if row else ""
    finally:
        conn.close()


def db_statuses(db: Path) -> dict[str, int]:
    conn = sqlite3.connect(str(db))
    try:
        counts: dict[str, int] = {}
        for status, count in conn.execute("SELECT status, COUNT(*) FROM items GROUP BY status"):
            counts[status] = count
        return counts
    finally:
        conn.close()


def stop_proc(proc: subprocess.Popen | None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def crate_version(binary: Path) -> str:
    return cargo_version()


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        raise SystemExit(f"找不到二进制：{binary}（先 cd rust && cargo build）")
    version = crate_version(binary)
    os_name = {"win32": "windows", "linux": "linux", "darwin": "macos"}.get(sys.platform, sys.platform)
    arch = {"AMD64": "x86_64", "x86_64": "x86_64", "ARM64": "aarch64", "aarch64": "aarch64"}.get(
        platform.machine(), platform.machine().lower()
    )

    work = Path(tempfile.mkdtemp(prefix="strm-scraper-rs-p4-"))
    procs: list[subprocess.Popen] = []
    try:
        # ---------- 夹具 ----------
        def make_media(base: Path) -> Path:
            """每个会写产物的用例各用一份干净媒体目录，避免互相踩产物。"""
            if base.exists():
                shutil.rmtree(base, ignore_errors=True)
            (base / "sub").mkdir(parents=True)
            (base / "@eaDir").mkdir()
            files = {
                base / "a.strm": "http://127.0.0.1:9/a.mp4\n",
                base / "b.strm": "http://127.0.0.1:9/b.mp4\n",
                base / "sub" / "c.strm": "http://127.0.0.1:9/c.mp4\n",
                base / "note.txt": "not media\n",
                base / "@eaDir" / "skip.strm": "http://127.0.0.1:9/skip.mp4\n",
            }
            for path, text in files.items():
                path.write_text(text, encoding="utf-8")
            return base

        root = make_media(work / "media-doctor")
        root_scan = make_media(work / "media-scan")
        root_once = make_media(work / "media-once")
        root_auto = make_media(work / "media-auto")
        root_full = make_media(work / "media-full")
        root_noweb = make_media(work / "media-noweb")

        cache = work / "bin"
        frame = work / "sample.jpg"
        jpeg_bytes = make_jpeg(frame)
        probe_exe, ffmpeg_exe = build_fakes(cache, jpeg_bytes)
        env = dict(os.environ)
        env["WS_FFPROBE_PATH"] = str(probe_exe)
        env["WS_FFMPEG_PATH"] = str(ffmpeg_exe)

        # ==================================================================
        print("\n[1] 参数解析与帮助")
        r = run_cli(binary, ["--help"], work, env)
        check("--help 退出码 0", r.returncode == 0, f"{r.returncode} {r.stderr[:200]}")
        for token in (
            "--full", "--once", "--no-web", "--scan-only", "--doctor",
            "--config", "--log-level",
            "本次强制全量重刮", "跑完一轮就退出，不常驻", "只扫描登记文件，不刮削",
            "自检环境与配置后退出", "不启动网页控制台",
        ):
            check(f"帮助文案包含 {token}", token in r.stdout, r.stdout[:300])
        check("帮助文案不再写「尚未实现」", "尚未实现" not in r.stdout, r.stdout[-200:])

        r = run_cli(binary, ["--nope"], work, env)
        check("未知参数退出码 2 且提示用法",
              r.returncode == 2 and "未知参数：--nope" in r.stderr and "--help" in r.stderr,
              f"{r.returncode} {r.stderr!r}")

        r = run_cli(binary, ["--config"], work, env)
        check("--config 缺参数退出码 2",
              r.returncode == 2 and "选项 --config 需要一个路径参数" in r.stderr,
              f"{r.returncode} {r.stderr!r}")

        r = run_cli(binary, ["--log-level"], work, env)
        check("--log-level 缺参数退出码 2",
              r.returncode == 2 and "选项 --log-level 需要一个级别参数" in r.stderr,
              f"{r.returncode} {r.stderr!r}")

        bad_yaml = work / "bad.yaml"
        bad_yaml.write_text("scan: [unclosed\n", encoding="utf-8")
        r = run_cli(binary, ["-c", str(bad_yaml), "--doctor"], work, env)
        check("配置文件损坏：退出码 1 且提示读取失败",
              r.returncode == 1 and "配置加载失败：" in r.stderr and "读取配置文件失败" in r.stderr,
              f"{r.returncode} {r.stderr[:200]!r}")

        # ==================================================================
        print("\n[2] --doctor 正常（含启动环境日志）")
        case1 = work / "case-doctor-ok"
        case1.mkdir()
        db1 = case1 / "state.db"
        store = PyStateStore(db1)
        a = root / "a.strm"
        store.ensure([(str(a), a.stat().st_size, round(a.stat().st_mtime, 3))])
        store.close()
        conn = sqlite3.connect(str(db1))
        conn.execute("UPDATE items SET status='running'")
        conn.commit()
        conn.close()
        cfg1 = write_config(case1 / "config.yaml", case1, root)
        r = run_cli(binary, ["-c", str(cfg1), "--doctor"], work, env)
        log1 = read_log(case1)
        auth1 = case1 / "auth.json"
        log_path1 = str(case1 / "logs" / "strm-scraper.log")
        check("--doctor 正常退出码 0", r.returncode == 0, f"{r.returncode} {r.stderr[:300]}")
        check("启动环境日志：Rust 版本与平台",
              f"Rust {version} / {os_name}-{arch}" in log1,
              log1[:600])
        check("启动环境日志：ffmpeg 路径与版本",
              f"ffmpeg：{ffmpeg_exe}（版本未知）" in log1, log1[:800])
        check("启动环境日志：ffprobe 路径与版本",
              f"ffprobe：{probe_exe}（" in log1, log1[:800])
        check("启动环境日志：图片规格",
              "图片规格：poster 1000×1500（2:3），fanart 1920×1080（16:9），thumb 1000×562（16:9）" in log1,
              log1[:900])
        check("启动环境日志：日志文件",
              f"日志文件：{log_path1}" in log1, log1[:900])

        check("自检开始分隔线与标题",
              "=" * 68 in log1 and "自检开始" in log1, log1[:300])
        check("自检：Rust 版本行",
              f"Rust：{version}（{os_name} / {arch}）" in log1, log1[:500])
        check("自检：ffmpeg OK",
              f"ffmpeg：OK {ffmpeg_exe}（版本未知）" in log1, log1[:900])
        check("自检：ffprobe OK",
              f"ffprobe：OK {probe_exe}（" in log1, log1[:900])
        check("自检：海报与背景规格",
              "海报规格：1000×1500（2:3，crop 模式）" in log1 and "背景规格：1920×1080（16:9）" in log1,
              log1[:900])
        check("自检：扫描目录计数（忽略 @eaDir 与 txt）",
              f"扫描目录：{root} 存在，找到 3 个可刮削文件" in log1, log1)
        check("自检：状态库可写与统计",
              f"状态库：{db1} 可写，已有记录 1（成功 0 / 失败 0）" in log1, log1)
        check("自检：日志文件路径",
              f"日志文件：{log_path1}" in log1, log1)
        check("自检：登录账号与默认密码提示",
              f"登录账号：用户 admin（默认密码），会话 168 小时（文件 {auth1}）" in log1
              and "还在用默认密码 admin / admin，登录后请到右上角「账号」里改掉" in log1,
              log1)
        check("自检：媒体服务器未配置提示",
              "媒体服务器：未配置（只生成文件，不联动 Emby / Jellyfin）" in log1, log1)
        check("自检：全部正常结尾",
              "自检完成，全部正常" in log1 and "自检完成，发现" not in log1, log1[-300:])
        check("--doctor 不改动库里的 running 记录",
              db_statuses(db1) == {"running": 1}, str(db_statuses(db1)))

        # ==================================================================
        print("\n[3] --doctor 发现问题（退出码 1）")
        case2 = work / "case-doctor-bad"
        case2.mkdir()
        missing_root = work / "no-such-root"
        auth_dir = case2 / "authdir"
        auth_dir.mkdir()
        db_dir = case2 / "dbdir"
        db_dir.mkdir()
        cfg2 = write_config(
            case2 / "config.yaml", case2, root,
            roots=[str(root), str(missing_root)],
            auth_file=str(auth_dir),
            state_db=str(db_dir),
            log_dir="",
            console=True,
            host_map={"www-media.example.com:41034": "192.168.1.5:41034"},
            servers=[
                {"name": "dead-emby", "type": "emby", "enabled": True,
                 "url": "http://127.0.0.1:9", "api_key": "k", "timeout": 2},
                {"name": "off-jelly", "type": "jellyfin", "enabled": False,
                 "url": "http://127.0.0.1:9", "api_key": "k", "timeout": 2},
            ],
        )
        r = run_cli(binary, ["-c", str(cfg2), "--doctor"], work, env)
        out2 = r.stdout
        check("有问题时退出码 1", r.returncode == 1, f"{r.returncode} {r.stderr[:300]}")
        check("自检：缺失扫描目录报错",
              f"扫描目录不存在：{missing_root}（检查 docker volume 挂载）" in out2, out2[-1200:])
        check("自检：状态库不可用",
              "状态库不可用：" in out2 and "（检查卷权限）" in out2, out2[-1500:])
        check("自检：账号文件不可用",
              f"账号文件不可用：" in out2 and f"（检查 {auth_dir} 所在目录的写权限）" in out2, out2[-1500:])
        check("自检：地址改道提示",
              "地址改道 1 条（探测 / 抓帧直连内网，strm 与台账不变）：www-media.example.com:41034 → 192.168.1.5:41034" in out2,
              out2[-1500:])
        check("自检：日志目录为空告警",
              "日志文件：未写文件（log.dir 为空或不可写）" in out2
              and "日志没有写文件，出问题只能看 docker logs" in out2, out2[-1500:])
        check("自检：媒体服务器未启用",
              "媒体服务器 off-jelly：未启用" in out2, out2[-1500:])
        check("自检：媒体服务器连接失败",
              "媒体服务器 dead-emby：失败 " in out2, out2[-1500:])
        check("自检：正常目录仍给出计数",
              f"扫描目录：{root} 存在，找到 3 个可刮削文件" in out2, out2[-1500:])
        check("自检：问题计数 4 个",
              "自检完成，发现 4 个问题，见上面 ERROR" in out2, out2[-400:])

        # 登录关闭：只是告警，不算问题
        case3 = work / "case-doctor-noauth"
        case3.mkdir()
        cfg3 = write_config(case3 / "config.yaml", case3, root, auth_enabled=False)
        r = run_cli(binary, ["-c", str(cfg3), "--doctor"], work, env)
        log3 = read_log(case3)
        check("登录关闭时告警但不计问题",
              r.returncode == 0
              and "网页登录已关闭（web.auth.enabled=false），能访问端口的人都能操作" in log3
              and "自检完成，全部正常" in log3, f"{r.returncode} {log3[-600:]}")

        # ==================================================================
        print("\n[4] --scan-only")
        case4 = work / "case-scan"
        case4.mkdir()
        cfg4 = write_config(case4 / "config.yaml", case4, root_scan, port=free_port())
        db4 = case4 / "state.db"
        r = run_cli(binary, ["-c", str(cfg4), "--scan-only"], work, env)
        log4 = read_log(case4)
        check("--scan-only 退出码 0", r.returncode == 0, f"{r.returncode} {r.stderr[:300]}")
        check("--scan-only 不进入自动开始分支",
              "按配置自动开始首轮刮削" not in log4 and "未自动开始刮削" not in log4, log4[-1200:])
        check("--scan-only 不启动网页控制台",
              "网页控制台" not in log4, log4[-1200:])
        check("manual 模式首次按增量启动",
              "任务开始（增量）" in log4, log4[-1500:])
        check("首轮扫描登记 3 个文件并全部成功",
              "扫描完成，新登记 3 个文件，待处理 3 个" in log4
              and "本轮结束：处理 3，成功 3，失败 0" in log4, log4[-1500:])
        check("产物落盘：3 条记录为 ok", db_statuses(db4) == {"ok": 3}, str(db_statuses(db4)))
        check("--scan-only 不写 first_run_done", db_meta(db4, "first_run_done") == "",
              db_meta(db4, "first_run_done"))

        before = len(log4)
        r = run_cli(binary, ["-c", str(cfg4), "--scan-only"], work, env)
        log4b = read_log(case4)[before:]
        check("再次 --scan-only：增量不重复处理",
              r.returncode == 0 and "扫描完成，新登记 0 个文件，待处理 0 个" in log4b
              and "本轮结束：处理 0，成功 0，失败 0" in log4b, log4b[-800:])

        before = len(read_log(case4))
        r = run_cli(binary, ["-c", str(cfg4), "--scan-only", "--full"], work, env)
        log4c = read_log(case4)[before:]
        check("--scan-only --full：全量模式重置并重刮",
              r.returncode == 0 and "任务开始（全量）" in log4c
              and "全量模式：重置 3 个已有记录" in log4c
              and "本轮结束：处理 3，成功 3，失败 0" in log4c, log4c[-1000:])

        # ==================================================================
        print("\n[5] --once")
        case5 = work / "case-once"
        case5.mkdir()
        cfg5 = write_config(case5 / "config.yaml", case5, root_once, mode="manual", port=free_port())
        db5 = case5 / "state.db"
        r = run_cli(binary, ["-c", str(cfg5), "--once"], work, env)
        log5 = read_log(case5)
        check("--once 退出码 0", r.returncode == 0, f"{r.returncode} {r.stderr[:300]}")
        check("--once manual 模式按增量启动",
              "按配置自动开始首轮刮削（增量）" in log5 and "任务开始（增量）" in log5, log5[-1500:])
        check("--once 跑完一轮并成功",
              "本轮结束：处理 3，成功 3，失败 0" in log5, log5[-1500:])
        check("--once 不启动网页控制台", "网页控制台" not in log5, log5[-1500:])
        check("--once 写入 first_run_done=1", db_meta(db5, "first_run_done") == "1",
              db_meta(db5, "first_run_done"))
        check("--once 记录与产物状态", db_statuses(db5) == {"ok": 3}, str(db_statuses(db5)))

        before = len(read_log(case5))
        r = run_cli(binary, ["-c", str(cfg5), "--once", "--full"], work, env)
        log5b = read_log(case5)[before:]
        check("--once --full 强制全量",
              r.returncode == 0 and "按配置自动开始首轮刮削（全量）" in log5b
              and "全量模式：重置 3 个已有记录" in log5b
              and "本轮结束：处理 3，成功 3，失败 0" in log5b, log5b[-1000:])

        case5b = work / "case-once-auto"
        case5b.mkdir()
        cfg5b = write_config(case5b / "config.yaml", case5b, root_auto, mode="auto", port=free_port())
        db5b = case5b / "state.db"
        r = run_cli(binary, ["-c", str(cfg5b), "--once"], work, env)
        log5c = read_log(case5b)
        check("auto 模式首轮 --once 走全量",
              r.returncode == 0 and "按配置自动开始首轮刮削（全量）" in log5c
              and "全量模式：重置 0 个已有记录" in log5c
              and "本轮结束：处理 3，成功 3，失败 0" in log5c, log5c[-1200:])
        check("auto 首轮后写入 first_run_done=1", db_meta(db5b, "first_run_done") == "1",
              db_meta(db5b, "first_run_done"))
        before = len(read_log(case5b))
        r = run_cli(binary, ["-c", str(cfg5b), "--once"], work, env)
        log5d = read_log(case5b)[before:]
        check("auto 模式次轮 --once 走增量",
              r.returncode == 0 and "按配置自动开始首轮刮削（增量）" in log5d
              and "本轮结束：处理 0，成功 0，失败 0" in log5d, log5d[-800:])

        # ==================================================================
        print("\n[6] --full 带网页：首轮完成后写标记")
        case6 = work / "case-full-web"
        case6.mkdir()
        port6 = free_port()
        cfg6 = write_config(case6 / "config.yaml", case6, root_full, mode="manual", port=port6)
        db6 = case6 / "state.db"
        log_handle = (case6 / "stdout.log").open("wb")
        proc6 = subprocess.Popen(
            [str(binary), "-c", str(cfg6), "--full"],
            cwd=str(ROOT), stdout=log_handle, stderr=subprocess.STDOUT, env=env,
        )
        procs.append(proc6)

        def health_ok() -> bool:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port6}/api/health", timeout=2) as resp:
                    return resp.status == 200
            except Exception:  # noqa: BLE001
                return False

        check("--full 带网页：进程常驻并提供 /api/health", wait_for(health_ok, 25), "health 超时")
        check("--full 首轮跑完并记录「首轮完成」",
              wait_for(lambda: "首轮完成，之后按增量模式运行" in read_log(case6), 30),
              read_log(case6)[-1200:])
        log6 = read_log(case6)
        check("--full 按全量启动",
              "按配置自动开始首轮刮削（全量）" in log6
              and "本轮结束：处理 3，成功 3，失败 0" in log6, log6[-1500:])
        check("--full 启动日志带网页地址与自动化未启用提示",
              f"网页控制台：http://127.0.0.1:{port6}" in log6
              and "自动化未启用任何任务（网页「自动化」页可以新建）" in log6, log6)
        check("--full 首轮结束后 first_run_done=1", db_meta(db6, "first_run_done") == "1",
              db_meta(db6, "first_run_done"))
        stop_proc(proc6)
        log_handle.close()

        # ==================================================================
        print("\n[7] --no-web：不监听端口，常驻等待")
        case7 = work / "case-noweb"
        case7.mkdir()
        port7 = free_port()
        cfg7 = write_config(case7 / "config.yaml", case7, root_noweb, mode="manual", port=port7)
        log_handle7 = (case7 / "stdout.log").open("wb")
        proc7 = subprocess.Popen(
            [str(binary), "-c", str(cfg7), "--no-web"],
            cwd=str(ROOT), stdout=log_handle7, stderr=subprocess.STDOUT, env=env,
        )
        procs.append(proc7)
        check("--no-web 日志出现常驻等待提示",
              wait_for(lambda: "网页控制台已关闭，进程常驻等待信号" in read_log(case7), 15),
              read_log(case7)[-800:])
        time.sleep(1.0)
        log7 = read_log(case7)
        check("--no-web 进程保持运行", proc7.poll() is None, f"exit={proc7.poll()}")
        check("--no-web 不监听网页端口", not port_open(port7), f"port {port7} 有监听")
        check("--no-web 未自动开始并提示自动化未启用",
              "未自动开始刮削，打开网页控制台点「开始任务」即可（scan.autostart=false）" in log7
              and "还没有自动化任务，需要定时扫库就在网页「自动化」页新建一条" in log7
              and "自动化未启用任何任务（网页「自动化」页可以新建）" in log7, log7[-1200:])
        stop_proc(proc7)
        log_handle7.close()

    except Exception:  # noqa: BLE001
        import traceback

        traceback.print_exc()
        FAILS.append("脚本异常")
    finally:
        for proc in procs:
            stop_proc(proc)
        shutil.rmtree(work, ignore_errors=True)

    print()
    if FAILS:
        print(f"失败 {len(FAILS)} 项，通过 {PASSES} 项：")
        for item in FAILS:
            print("  -", item)
        return 1
    print(f"全部通过：{PASSES} 项检查")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
