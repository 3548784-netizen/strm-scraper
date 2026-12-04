# -*- coding: utf-8 -*-
"""视频探测：把 strm 解析成真实地址，再用 ffprobe 拿媒体信息。"""
from __future__ import annotations

import json
import logging
import os
import re
import subprocess
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

from . import links, throttle

log = logging.getLogger(__name__)

# ffprobe 对网络流默认会读很多数据才出结果，收紧一点能快不少
PROBE_SIZE = "5M"
ANALYZE_DURATION = "5M"


class ProbeError(RuntimeError):
    """探测失败，消息里带可读原因。"""


class ProbeAborted(links.LinkAborted):
    """探测进行中被暂停 / 取消：和「请求没发出去」一样处理，不算失败。

    继承 :class:`links.LinkAborted` 是为了让调度线程已经有的一条
    「退回待处理、不计 attempts」的路径直接生效；单独判一次类型只是为了
    日志能说清卡在哪一步。
    """


@dataclass
class StreamInfo:
    codec: str = ""
    width: int = 0
    height: int = 0
    fps: float = 0.0
    bitrate: int = 0
    channels: int = 0
    sampling_rate: int = 0
    language: str = "und"


@dataclass
class MediaInfo:
    source: str = ""
    duration: float = 0.0
    size: int = 0
    bitrate: int = 0
    container: str = ""
    video: StreamInfo | None = None
    audio: list[StreamInfo] = field(default_factory=list)

    @property
    def width(self) -> int:
        return self.video.width if self.video else 0

    @property
    def height(self) -> int:
        return self.video.height if self.video else 0


def find_binary(name: str) -> str:
    """找 ffmpeg/ffprobe：环境变量 → PATH → 常见目录。"""
    env_key = f"WS_{name.upper()}_PATH"
    explicit = os.environ.get(env_key)
    if explicit and Path(explicit).is_file():
        return explicit
    exe = f"{name}.exe" if os.name == "nt" else name
    for directory in os.environ.get("PATH", "").split(os.pathsep):
        candidate = Path(directory) / exe
        if candidate.is_file():
            return str(candidate)
    for base in ("/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"):
        candidate = Path(base) / name
        if candidate.is_file():
            return str(candidate)
    raise ProbeError(
        f"找不到 {name}，请确认容器内已安装 ffmpeg，或用 WS_{name.upper()}_PATH 指定路径"
    )


def resolve_source(path: str | Path) -> str:
    """取一个媒体文件的播放地址。

    strm 走 :mod:`links` 的持久连接台账：同一条直链粘住复用，只有文件内容
    变了才重新解析。没装配台账时（离线脚本 / 自检）退化成直接读文件，行为
    和以前完全一致。
    """
    if links.configured():
        return links.resolve_source(path)
    return resolve_source_file(path)


def resolve_source_file(path: str | Path) -> str:
    """直接从磁盘解析，不查台账。台账内部与离线工具用这个。

    strm 是纯文本，第一行有效内容就是播放地址。有的工具会写成多行或带 BOM，
    这里取第一条以 http/https/rtsp 开头的行。
    """
    path = Path(path)
    if path.suffix.lower() != ".strm":
        return str(path)

    for encoding in ("utf-8-sig", "utf-8", "gbk", "latin-1"):
        try:
            text = path.read_text(encoding=encoding)
        except (UnicodeDecodeError, LookupError):
            continue
        except OSError as exc:
            raise ProbeError(f"读取 strm 失败：{exc}") from exc
        for line in text.splitlines():
            line = line.strip()
            if re.match(r"^(https?|rtsp|ftp)://", line, re.I):
                return line
        # 编码对了但没找到链接，不用再试别的编码
        raise ProbeError("strm 文件里没有可用的播放地址")

    raise ProbeError("strm 文件编码无法识别")


def _snippet(stderr: str, limit: int = 120) -> str:
    """从 ffprobe 的报错里抽一小段「真正的原因」。

    ffmpeg 的报错是「链接打头、原因在结尾」，而一条转直链往往就有一百多字符。
    原先兜底分支取 ``tail[:160]``（从**开头**截），直链一长，正好把
    ``I/O error`` / ``403 Forbidden`` 这类关键信息整段截掉，日志里只剩一串
    链接——线上排查时等于没记（v1.1.1 线上就踩了这个坑）。
    这里统一：先剥 URL（链接本身没有诊断价值，还带敏感 token），再压平空白，
    最后从**结尾**截，短到能进日志又不丢原因。
    """
    plain = " ".join(throttle.strip_urls(stderr or "").split())
    if not plain:
        return ""
    return plain if len(plain) <= limit else "…" + plain[-limit:]


def _with_note(reason: str, stderr: str) -> str:
    """给可读原因补一句原始报错，方便下次一眼定因。

    重复内容不补（``地址返回 403`` 已经说清楚了，再贴一遍 ``Server returned
    403`` 只是噪音）。分类走的是 :func:`links.classify`，它只认语义状态码和
    固定短语，附加的英文原文不会改变判定结果。
    """
    note = _snippet(stderr)
    if not note or note.lower() in reason.lower():
        return reason
    return f"{reason}（原始报错：{note}）"


def _classify_error(stderr: str, url: str) -> str:
    """把 ffprobe 的报错翻译成人能看懂的原因。

    状态码一律走 :func:`throttle.http_status`：它会先剥掉 URL、再按语义/独立
    token 判定，避免 ``http://host/movie.429.mp4`` 这种路径里的数字把 404
    误报成「被限流」。
    """
    text = throttle.strip_urls(stderr or "").lower()
    code = throttle.http_status(text)
    host = ""
    match = re.match(r"^[a-z]+://([^/:]+)", url, re.I)
    if match:
        host = match.group(1)
    who = host or "源站"

    if "connection refused" in text:
        reason = f"连接被拒绝：{who} 上没有服务在监听，检查地址或内网穿透"
    elif code == "429" or "too many requests" in text:
        reason = f"地址返回 429：{host} 认为请求过于频繁，已自动退避"
    elif code == "503" or "service unavailable" in text:
        reason = f"地址返回 503：{host} 可能正在限流，已自动退避"
    elif code == "504" or "gateway time" in text:
        reason = f"地址返回 504：{host} 网关超时，通常是并发太高被限流，已自动退避"
    elif "timed out" in text or "timeout" in text:
        reason = f"连接超时：{who} 响应太慢或不可达"
    elif ("name or service not known" in text or "getaddrinfo" in text
          or "temporary failure in name resolution" in text
          or "failed to resolve" in text):
        reason = f"域名解析失败：{host}"
    elif code == "404" or "not found" in text:
        reason = "地址返回 404，文件可能已被删除或移动"
    elif code == "403" or "forbidden" in text:
        reason = "地址返回 403，可能需要鉴权或链接已过期"
    elif code == "401" or "unauthorized" in text:
        reason = "地址要求鉴权，检查网盘或中转服务的登录状态"
    elif "stream ends prematurely" in text:
        # 典型形态：中转 / 网关没给视频，而是回了一个网页（访问认证页、错误页、
        # 登录页）。ffprobe 只会说「流在 N 字节就结束了」，看不出是被谁顶替的。
        reason = (f"收到的不是视频：{who} 返回的内容在中途就结束，"
                  "多半是被中转 / 网关的提示页（访问认证、错误页、登录页）顶替了")
    elif "i/o error" in text or "input/output error" in text:
        reason = f"读取中断（I/O error）：{who} 传到一半断了，检查中转服务或链接是否失效"
    elif "invalid data" in text or "moov atom" in text:
        reason = "文件结构异常，可能下载不完整或不是有效视频"
    elif "protocol not found" in text:
        reason = "不支持的协议，检查 strm 里的地址格式"
    elif "server returned 5" in text or "5xx" in text:
        reason = f"服务端 5xx：{host} 多半是并发被限流，已自动退避后重试"
    else:
        tail = stderr.strip().splitlines()[-1] if stderr.strip() else "未知错误"
        # 从结尾截：原因在最后一段，链接在开头
        reason = f"探测失败：{_snippet(tail) or '未知错误'}"
    return _with_note(reason, stderr)


def probe(source: str, timeout: int = 20,
          abort: threading.Event | None = None) -> MediaInfo:
    """对本地文件或网络地址做一次探测。网络请求统一走全局闸门。"""
    ffprobe = find_binary("ffprobe")
    cmd = [
        ffprobe,
        "-v", "error",
        "-print_format", "json",
        "-show_format",
        "-show_streams",
        "-probesize", PROBE_SIZE,
        "-analyzeduration", ANALYZE_DURATION,
        # ffprobe 的网络读写超时单位是微秒
        "-rw_timeout", str(int(timeout * 1_000_000)),
        source,
    ]
    creation = 0
    if os.name == "nt":  # 不弹黑框
        creation = 0x08000000
    # 网络源先去全局闸门领票：批量队列 / 选帧 / 单条刮削共用一份额度。
    # 退避期内会在这里排队，而不是立刻再撞一次网盘。
    with links.lease(source, abort) as ticket:
        try:
            proc = subprocess.Popen(
                cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                creationflags=creation,
            )
        except FileNotFoundError as exc:
            ticket.note(False, "ffprobe 未安装或不可执行")
            raise ProbeError("ffprobe 未安装或不可执行") from exc

        # 用 0.2 秒一片的 communicate 轮询，而不是一次性 run 到底：
        # ffprobe 卡在慢源上时，「暂停 / 取消」要能立刻杀掉它。原来这里用
        # subprocess.run(timeout=...)，abort 只在领票阶段生效，暂停要等满
        # 一个探测超时（默认 8 秒，可配到 600）才生效。
        deadline = time.monotonic() + timeout + 10
        while True:
            if abort is not None and abort.is_set():
                _kill(proc)
                raise ProbeAborted("探测阶段任务已暂停")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                _kill(proc)
                ticket.note(False, "timeout")
                raise ProbeError(f"探测超时（{timeout} 秒），网络地址可能已失效")
            try:
                out, err = proc.communicate(timeout=min(0.2, remaining))
                break
            except subprocess.TimeoutExpired:
                continue

        stderr = err.decode("utf-8", "replace")
        if proc.returncode != 0:
            # 被限流就先记一笔，让调度线程歇一会儿（这里不阻塞，网页请求照常返回）
            throttle.GUARD.report(stderr)
            ticket.note(False, stderr)
            raise ProbeError(_classify_error(stderr, source))
        # 退出码 0 只说明 ffprobe 跑完了，不代表拿到的真是视频：登录页、
        # 被替换的错误页、截断响应都可能「成功」返回但解析不出内容。
        # 必须解析校验通过才把这次请求记成成功，否则闸门会拿这种响应当
        # 健康信号，在 403 冷却后提前把并发升回去。
        try:
            info = _parse_info(out, source)
        except ProbeError as exc:
            ticket.note(False, str(exc))
            raise
        ticket.note(True)
    return info


def _kill(proc: subprocess.Popen) -> None:
    """杀掉探测进程并回收，别留僵尸进程占着管道。"""
    try:
        proc.kill()
    except OSError:
        pass
    try:
        proc.communicate(timeout=2)
    except (subprocess.TimeoutExpired, ValueError, OSError):
        pass


def _parse_info(stdout: bytes, source: str) -> MediaInfo:
    """把 ffprobe 的 JSON 输出解析成 MediaInfo，解析不出视频就抛 ProbeError。"""
    try:
        data = json.loads(stdout.decode("utf-8", "replace") or "{}")
    except json.JSONDecodeError as exc:
        raise ProbeError("ffprobe 输出无法解析") from exc

    fmt = data.get("format") or {}
    info = MediaInfo(source=source)
    info.container = (fmt.get("format_name") or "").split(",")[0]
    info.duration = _to_float(fmt.get("duration"))
    info.size = _to_int(fmt.get("size"))
    info.bitrate = _to_int(fmt.get("bit_rate"))

    for stream in data.get("streams") or []:
        kind = stream.get("codec_type")
        if kind == "video" and _is_real_video(stream):
            if info.video is None:
                info.video = StreamInfo(
                    codec=stream.get("codec_name") or "",
                    width=_to_int(stream.get("width")),
                    height=_to_int(stream.get("height")),
                    fps=_parse_fps(stream),
                    bitrate=_to_int(stream.get("bit_rate")),
                    language=(stream.get("tags") or {}).get("language") or "und",
                )
        elif kind == "audio":
            info.audio.append(
                StreamInfo(
                    codec=stream.get("codec_name") or "",
                    bitrate=_to_int(stream.get("bit_rate")),
                    channels=_to_int(stream.get("channels")),
                    sampling_rate=_to_int(stream.get("sample_rate")),
                    language=(stream.get("tags") or {}).get("language") or "und",
                )
            )

    if info.video is None:
        raise ProbeError("这个地址里没有视频轨道，可能不是视频文件")
    if info.size <= 0:
        # 部分直链不给 format.size，用码率乘时长估算
        if info.bitrate > 0 and info.duration > 0:
            info.size = int(info.bitrate / 8 * info.duration)
    return info


def _is_real_video(stream: dict) -> bool:
    """过滤掉 mp3 封面、mjpeg 缩略图这类伪视频轨道。"""
    if (stream.get("disposition") or {}).get("attached_pic"):
        return False
    return _to_int(stream.get("width")) > 0 and _to_int(stream.get("height")) > 0


def _parse_fps(stream: dict) -> float:
    for key in ("avg_frame_rate", "r_frame_rate"):
        raw = stream.get(key) or ""
        if "/" in raw:
            num, _, den = raw.partition("/")
            try:
                num_f, den_f = float(num), float(den)
                if den_f:
                    return round(num_f / den_f, 3)
            except ValueError:
                continue
        elif raw:
            try:
                return round(float(raw), 3)
            except ValueError:
                continue
    return 0.0


def _to_int(value) -> int:
    try:
        return int(float(value))
    except (TypeError, ValueError):
        return 0


def _to_float(value) -> float:
    try:
        return float(value)
    except (TypeError, ValueError):
        return 0.0


def read_strm_url(path: str | Path) -> str:
    """只取 strm 里的地址，读不到就抛错。"""
    return resolve_source(path)
