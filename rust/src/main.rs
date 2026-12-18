//! strm-scraper-rs 启动入口（配置 + 状态库 + 网页控制台 + 刮削/自动化/设置/文件管理/日志/台账）。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use strm_scraper_rs::auth::{AuthStore, LoginThrottle};
use strm_scraper_rs::config::{Config, SharedConfig};
use strm_scraper_rs::links;
use strm_scraper_rs::logs::{log_error, log_info, log_warn, setup_logging, LogFiles};
use strm_scraper_rs::mediaserver::ServerPool;
use strm_scraper_rs::picker::{FrameAborts, FramePicker};
use strm_scraper_rs::scheduler::Scheduler;
use strm_scraper_rs::state::StateStore;
use strm_scraper_rs::thumbs::ThumbCache;
use strm_scraper_rs::web::{build_app, find_static_dir, AppState, ManualRefresh};
use strm_scraper_rs::worker::Runner;
use strm_scraper_rs::{media, probe, specs, VERSION};

const HELP: &str = "\
strm-scraper-rs — strm-scraper 的 Rust 移植版（扫描、刮削、网页控制台、自动化调度与命令行模式）

用法: strm-scraper-rs [选项]

选项:
  -c, --config <路径>   配置文件路径（默认 ./config.yaml，其次 /config/config.yaml）
      --full            本次强制全量重刮
      --once            跑完一轮就退出，不常驻
      --no-web          不启动网页控制台
      --scan-only       只扫描登记文件，不刮削
      --doctor          自检环境与配置后退出
      --log-level <级别> 临时覆盖日志级别（DEBUG/INFO/WARNING/ERROR）
  -h, --help            显示本帮助

已包含：配置加载与迁移、SQLite 状态库、鉴权、/api/health、登录/账号、
任务列表、状态快照、扫描与刮削队列（ffprobe 探测、抓帧、海报/背景图/
缩略图、NFO、直链台账与请求闸门、失败退避），以及任务控制接口
（/api/task/start|pause|resume|cancel、/api/scan、/api/stop、
/api/retry-failed、/api/redo），以及手动选帧（候选帧规划、按需抓帧缓存、
取景框裁切预览、用选中帧重出图与恢复自动选帧），以及图片与缩略图缓存
（/api/files/image、/api/files/art-image），以及文件夹封面（多层目录补
folder.jpg / poster.jpg / fanart.jpg 并压上目录名、候选封面与指定封面：
/api/files/folder-poster、/api/files/art-candidates、/api/files/art-pin），
以及媒体服务器联动（Emby / Jellyfin 连接测试、刮削后与选帧后自动刷新图片、
补文件夹封面 / 指定封面后通知目录重扫、媒体库扫描与手动补图：
/api/servers、/api/servers/test、/api/servers/scan、/api/servers/refresh），
以及自动化调度（定时任务增删改 / 启停 / 立即执行 / 启动后首轮开关、监控目录
浏览，实时监听文件落地自动入队与收不到事件时降级：/api/automation、
/api/automation/browse、/api/automation/save、/api/automation/delete、
/api/automation/toggle、/api/automation/run、/api/automation/autostart），
以及设置页读写与配置脱敏（/api/config、/api/settings：逐项校验后写回 yaml，
并立即作用于运行中的刮削队列、自动化重排、媒体服务器与 115 闸门），
以及日志页（/api/logs 环形缓冲筛选、/api/logs/file 文件尾行、
/api/logs/download 下载主日志或错误日志），以及文件管理（/api/files 目录浏览与
汇总、/api/files/expand 展开目录、/api/files/delete 删除产物并重置记录、
/api/files/scrape 单条立即刮削或交给批量队列），以及任务列表的按文件夹分组 /
目录树 / 移除记录（/api/items/groups、/api/items/tree、/api/items/delete），
以及直链台账明细 / 重试 / 刷新（/api/links/list、/api/links/retry、
/api/links/refresh）。

Python 版的 55 条 /api 路由与无网页命令行模式（--full / --once / --scan-only / --doctor）
均已接入。";

struct Cli {
    config: Option<PathBuf>,
    log_level: Option<String>,
    full: bool,
    once: bool,
    no_web: bool,
    scan_only: bool,
    doctor: bool,
}

fn parse_args() -> Result<Option<Cli>, String> {
    let mut cli = Cli {
        config: None,
        log_level: None,
        full: false,
        once: false,
        no_web: false,
        scan_only: false,
        doctor: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "-c" | "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| "选项 --config 需要一个路径参数".to_string())?;
                cli.config = Some(PathBuf::from(value));
            }
            "--log-level" => {
                let value = args
                    .next()
                    .ok_or_else(|| "选项 --log-level 需要一个级别参数".to_string())?;
                cli.log_level = Some(value);
            }
            "--full" => cli.full = true,
            "--once" => cli.once = true,
            "--no-web" => cli.no_web = true,
            "--scan-only" => cli.scan_only = true,
            "--doctor" => cli.doctor = true,
            other => return Err(format!("未知参数：{other}（用 --help 查看用法）")),
        }
    }
    Ok(Some(cli))
}

/// 跑一下 `ffmpeg -version` / `ffprobe -version`，取第一行做版本说明。
///
/// 在临时目录里执行：真正的二进制不看工作目录，也能避免把测试桩的输出写进当前目录。
async fn run_version(path: &str) -> Result<String, String> {
    let path = path.to_string();
    let task = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let mut command = std::process::Command::new(&path);
        command.arg("-version");
        command.current_dir(std::env::temp_dir());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let output = command.output().map_err(|exc| exc.to_string())?;
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    });
    match tokio::time::timeout(std::time::Duration::from_secs(10), task).await {
        Ok(Ok(result)) => result,
        Ok(Err(exc)) => Err(exc.to_string()),
        Err(_) => Err("执行超时（10 秒）".to_string()),
    }
}

fn first_line_70(text: &str) -> String {
    let first: String = text.lines().next().unwrap_or("").chars().take(70).collect();
    if first.trim().is_empty() {
        "版本未知".to_string()
    } else {
        first
    }
}

/// 启动时把环境信息打一遍，出问题看日志第一段就有线索。
async fn log_environment(cfg: &Config, log_files: &LogFiles) {
    log_info(
        "main",
        &format!(
            "Rust {} / {}-{}",
            VERSION,
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );
    for name in ["ffmpeg", "ffprobe"] {
        match probe::find_binary(name) {
            Ok(path) => match run_version(&path).await {
                Ok(text) => {
                    let version = first_line_70(&text);
                    log_info("main", &format!("{name}：{path}（{version}）"));
                }
                Err(exc) => log_error("main", &format!("{name} 不可用：{exc}")),
            },
            Err(exc) => log_error("main", &format!("{name} 不可用：{}", exc.0)),
        }
    }
    log_info("main", &format!("图片规格：{}", cfg.image_summary()));
    log_info("main", &format!("日志文件：{}", log_files.describe()));
}

/// 等一轮任务跑完；期间收到 Ctrl+C 就像 Python 版一样先停任务再收尾。
async fn wait_idle(runner: &Arc<Runner>) {
    let stopper = Arc::clone(runner);
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            log_info("main", "收到退出信号，正在收尾…");
            stopper.stop();
        }
    });
    while runner.busy() {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    signal.abort();
}

/// 按配置决定这一轮是全量还是增量。
fn decide_full(cfg: &Config, store: &StateStore) -> bool {
    match cfg.scan.mode.to_lowercase().as_str() {
        "full" => true,
        "incremental" => false,
        "auto" => store
            .get_meta("first_run_done", "")
            .map(|v| v != "1")
            .unwrap_or(true),
        _ => false,
    }
}

/// 自动化任务启停状态在启动日志里说一句。
fn log_scheduler_state(scheduler: &Scheduler) {
    let active = scheduler
        .tasks()
        .iter()
        .filter(|t| {
            t.get("enabled")
                .map(|v| v.as_bool().unwrap_or(false))
                .unwrap_or(false)
        })
        .count();
    if active > 0 {
        log_info(
            "main",
            &format!("自动化已启用：{active} 条任务（网页「自动化」页可改）"),
        );
    } else {
        log_info("main", "自动化未启用任何任务（网页「自动化」页可以新建）");
    }
}

/// 首轮结束后记录标记，下次就是增量。manual 模式没跑首轮，不能打这个标记。
fn spawn_first_run_marker(store: Arc<StateStore>, runner: Arc<Runner>) {
    tokio::spawn(async move {
        while runner.busy() {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let done = store
            .get_meta("first_run_done", "")
            .map(|v| v == "1")
            .unwrap_or(false);
        if !done {
            match store.set_meta("first_run_done", "1") {
                Ok(()) => log_info("main", "首轮完成，之后按增量模式运行"),
                Err(exc) => log_warn("main", &format!("记录首轮完成失败：{exc}")),
            }
        }
    });
}

/// 自检：把常见故障点逐项检查一遍，返回退出码。
async fn doctor(shared: &SharedConfig, log_files: &LogFiles) -> ExitCode {
    let cfg = shared.load();
    let mut problems: i32 = 0;
    let divider = "=".repeat(68);
    log_info("main", &divider);
    log_info("main", "自检开始");
    log_info("main", &divider);

    log_info(
        "main",
        &format!(
            "Rust：{}（{} / {}）",
            VERSION,
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );

    for name in ["ffmpeg", "ffprobe"] {
        match probe::find_binary(name) {
            Ok(path) => match run_version(&path).await {
                Ok(text) => {
                    let version = first_line_70(&text);
                    log_info("main", &format!("{name}：OK {path}（{version}）"));
                }
                Err(exc) => {
                    log_error("main", &format!("{name}：失败 {exc}"));
                    problems += 1;
                }
            },
            Err(exc) => {
                log_error("main", &format!("{name}：失败 {}", exc.0));
                problems += 1;
            }
        }
    }

    let poster = &cfg.scrape.poster;
    let fanart = &cfg.scrape.fanart;
    log_info(
        "main",
        &format!(
            "海报规格：{}×{}（2:3，{} 模式）",
            poster.width, poster.height, poster.mode
        ),
    );
    log_info(
        "main",
        &format!("背景规格：{}×{}（16:9）", fanart.width, fanart.height),
    );
    if !specs::is_conforming(poster.width, poster.height, "poster") {
        log_error("main", "海报比例不符合 2:3，Emby/Jellyfin 会拉伸显示");
        problems += 1;
    }
    if !specs::is_conforming(fanart.width, fanart.height, "fanart") {
        log_error("main", "背景图比例不符合 16:9，Emby/Jellyfin 会裁切显示");
        problems += 1;
    }

    for root in &cfg.scan.roots {
        if !Path::new(root).is_dir() {
            log_error(
                "main",
                &format!("扫描目录不存在：{root}（检查 docker volume 挂载）"),
            );
            problems += 1;
            continue;
        }
        let count = media::iter_sources(
            std::slice::from_ref(root),
            &cfg.scan.extensions,
            cfg.scan.recursive,
        )
        .len();
        log_info(
            "main",
            &format!("扫描目录：{root} 存在，找到 {count} 个可刮削文件"),
        );
    }

    let db_path = Path::new(&cfg.storage.state_db);
    let db_check = (|| -> Result<(i64, i64, i64), String> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|exc| exc.to_string())?;
            }
        }
        let store = StateStore::open(db_path).map_err(|exc| exc.to_string())?;
        let stats = store.stats().map_err(|exc| exc.to_string())?;
        Ok((stats.total, stats.ok + stats.skipped, stats.failed))
    })();
    match db_check {
        Ok((total, ok, failed)) => log_info(
            "main",
            &format!(
                "状态库：{} 可写，已有记录 {total}（成功 {ok} / 失败 {failed}）",
                db_path.display()
            ),
        ),
        Err(exc) => {
            log_error("main", &format!("状态库不可用：{exc}（检查卷权限）"));
            problems += 1;
        }
    }

    log_info("main", &format!("日志文件：{}", log_files.describe()));
    if log_files.main.is_none() {
        log_warn("main", "日志没有写文件，出问题只能看 docker logs");
    }

    if !cfg.links.host_map.is_empty() {
        let pairs = cfg
            .links
            .host_map
            .iter()
            .map(|(k, v)| format!("{k} → {v}"))
            .collect::<Vec<_>>()
            .join("，");
        log_info(
            "main",
            &format!(
                "地址改道 {} 条（探测 / 抓帧直连内网，strm 与台账不变）：{pairs}",
                cfg.links.host_map.len()
            ),
        );
    }

    if !cfg.web.auth.enabled {
        log_warn(
            "main",
            "网页登录已关闭（web.auth.enabled=false），能访问端口的人都能操作",
        );
    } else {
        match AuthStore::open(&cfg.web.auth.file, cfg.web.auth.session_hours) {
            Ok(account) => {
                log_info(
                    "main",
                    &format!(
                        "登录账号：{}（文件 {}）",
                        account.describe(),
                        account.path().display()
                    ),
                );
                if account.default_password() {
                    log_warn(
                        "main",
                        "还在用默认密码 admin / admin，登录后请到右上角「账号」里改掉",
                    );
                }
            }
            Err(exc) => {
                log_error(
                    "main",
                    &format!(
                        "账号文件不可用：{exc}（检查 {} 所在目录的写权限）",
                        cfg.web.auth.file
                    ),
                );
                problems += 1;
            }
        }
    }

    let pool = ServerPool::new(shared.clone());
    let servers = cfg.servers.clone();
    // reqwest 阻塞客户端会自己开一个内部运行时，不能在 async 上下文里创建/销毁
    let server_problems = tokio::task::spawn_blocking(move || -> i32 {
        let mut problems = 0;
        if servers.is_empty() {
            log_info(
                "main",
                "媒体服务器：未配置（只生成文件，不联动 Emby / Jellyfin）",
            );
        }
        for server in &servers {
            if !server.enabled {
                log_info("main", &format!("媒体服务器 {}：未启用", server.name));
                continue;
            }
            let info = pool.test(server, true);
            if info.ok {
                let kind = if info.kind.is_empty() {
                    server.r#type.clone()
                } else {
                    info.kind.clone()
                };
                let style = pool
                    .client(server)
                    .ok()
                    .and_then(|client| client.auth_style())
                    .unwrap_or_else(|| "未知".to_string());
                log_info(
                    "main",
                    &format!(
                        "媒体服务器 {}：OK {}（{}，鉴权 {}）",
                        server.name, info.detail, kind, style
                    ),
                );
                if server.path_map.is_empty() {
                    log_warn(
                        "main",
                        &format!(
                            "{} 没配 path_map。如果容器内路径和服务端不一样，刷新会匹配不到条目",
                            server.name
                        ),
                    );
                }
            } else {
                log_error(
                    "main",
                    &format!("媒体服务器 {}：失败 {}", server.name, info.detail),
                );
                problems += 1;
            }
        }
        problems
    })
    .await
    .unwrap_or(0);
    problems += server_problems;

    log_info("main", &divider);
    if problems > 0 {
        log_warn(
            "main",
            &format!("自检完成，发现 {problems} 个问题，见上面 ERROR"),
        );
        ExitCode::from(1)
    } else {
        log_info("main", "自检完成，全部正常");
        ExitCode::SUCCESS
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match parse_args() {
        Ok(Some(cli)) => cli,
        Ok(None) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };

    let shared = match Config::load(cli.config.as_deref()) {
        Ok(cfg) => SharedConfig::new(cfg),
        Err(exc) => {
            eprintln!("配置加载失败：{}", exc.0);
            return ExitCode::from(1);
        }
    };
    let cfg = shared.load();

    let log_files = setup_logging(
        cli.log_level.as_deref().unwrap_or(&cfg.log.level),
        if cfg.log.dir.trim().is_empty() {
            None
        } else {
            Some(Path::new(cfg.log.dir.as_str()))
        },
        &cfg.log.file,
        cfg.log.max_mb,
        cfg.log.backups,
        cfg.log.console,
    );

    log_info(
        "main",
        &format!("strm-scraper-rs {VERSION}（扫描、刮削、网页控制台、自动化调度与命令行模式）"),
    );
    log_info("main", &format!("配置：{}", cfg.describe()));
    for note in &cfg.migration_notes {
        log_info("main", &format!("配置调整：{note}"));
    }
    log_environment(&cfg, &log_files).await;
    for root in &cfg.scan.roots {
        if !Path::new(root).is_dir() {
            log_warn(
                "main",
                &format!("扫描目录不存在：{root}（检查 docker volume 挂载）"),
            );
        }
    }

    if cli.doctor {
        return doctor(&shared, &log_files).await;
    }

    let store = match StateStore::open(&cfg.storage.state_db) {
        Ok(store) => Arc::new(store),
        Err(exc) => {
            log_error(
                "main",
                &format!("状态库打不开：{}（{exc}）", cfg.storage.state_db),
            );
            return ExitCode::from(1);
        }
    };
    // 上次被 kill / 容器重启时正在跑的文件会停在 running，不清理就永远是「处理中」
    match store.reset(&["running".to_string()]) {
        Ok(stale) if stale > 0 => {
            log_warn(
                "main",
                &format!("上次退出时有 {stale} 个文件卡在「处理中」，已退回待处理"),
            );
        }
        Ok(_) => {}
        Err(exc) => log_warn("main", &format!("清理卡住的任务失败：{exc}")),
    }

    // 115 直链台账挂到同一个 state.db 上，闸门参数在这里装配一次
    links::configure(&cfg, Some(store.clone()));
    let servers = ServerPool::new(shared.clone());
    let runner = Runner::new(shared.clone(), store.clone());
    if !servers.servers().is_empty() {
        // 刮削完成后刷新各台媒体服务器的图片
        let refresh_pool = Arc::clone(&servers);
        runner.set_on_refresh(Arc::new(move |paths: &[String]| {
            refresh_pool.refresh(paths);
        }));
    }

    if servers.servers().is_empty() {
        log_info("main", "未配置媒体服务器，只生成文件");
    } else {
        // 启动时做一次连通性验证，状态页可直接看到结果（缓存 60 秒）
        let pool_for_test = Arc::clone(&servers);
        let _ = tokio::task::spawn_blocking(move || pool_for_test.test_all(false)).await;
    }

    // 自动化调度：定时轮询 + 实时监听，任务落 state.db 的 meta
    let scheduler = Scheduler::new(shared.clone(), Arc::clone(&runner), Arc::clone(&store));

    // 只扫描登记文件，不刮削，跑完就退出
    if cli.scan_only {
        let full = cli.full || decide_full(&cfg, &store);
        runner.start(full, None, false, true);
        wait_idle(&runner).await;
        return ExitCode::SUCCESS;
    }

    // 默认不自动开跑：打开网页点「开始任务」才开始。要开机就跑就把
    // scan.autostart 设为 true（网页「自动化」页上也能直接开关）。
    let auto_start =
        cli.full || cli.once || (cfg.scan.autostart && cfg.scan.mode.to_lowercase() != "manual");
    if auto_start {
        let full = cli.full || decide_full(&cfg, &store);
        log_info(
            "main",
            &format!(
                "按配置自动开始首轮刮削（{}）",
                if full { "全量" } else { "增量" }
            ),
        );
        runner.start(full, None, false, true);
        if cli.once {
            wait_idle(&runner).await;
            if let Err(exc) = store.set_meta("first_run_done", "1") {
                log_warn("main", &format!("记录首轮完成失败：{exc}"));
            }
            return ExitCode::SUCCESS;
        }
    } else {
        log_info(
            "main",
            "未自动开始刮削，打开网页控制台点「开始任务」即可（scan.autostart=false）",
        );
    }
    if scheduler.tasks().is_empty() && !auto_start {
        log_info("main", "还没有自动化任务，需要定时扫库就在网页「自动化」页新建一条");
    }

    if cli.no_web || !cfg.web.enabled {
        scheduler.start();
        log_scheduler_state(&scheduler);
        if auto_start {
            spawn_first_run_marker(Arc::clone(&store), Arc::clone(&runner));
        }
        log_info("main", "网页控制台已关闭，进程常驻等待信号");
        let _ = tokio::signal::ctrl_c().await;
        log_info("main", "收到退出信号，正在收尾…");
        scheduler.stop();
        runner.stop();
        return ExitCode::SUCCESS;
    }

    let auth = match AuthStore::open(&cfg.web.auth.file, cfg.web.auth.session_hours) {
        Ok(auth) => auth,
        Err(exc) => {
            log_error(
                "main",
                &format!("账号文件无法写入：{}（{exc}）", cfg.web.auth.file),
            );
            log_error(
                "main",
                "把 web.auth.file 改成可写路径，本地运行可用 ./data/auth.json；\
                 或者临时设 web.auth.enabled=false 关闭登录",
            );
            return ExitCode::from(2);
        }
    };
    if cfg.web.auth.enabled {
        log_info("main", &format!("网页登录：已启用，{}", auth.describe()));
        if auth.default_password() {
            log_warn(
                "main",
                "默认账号 admin / admin，登录后请到右上角「账号」里改掉",
            );
        }
    } else {
        log_warn(
            "main",
            "网页登录已关闭，任何能访问端口的人都能操作控制台",
        );
    }

    let display_host = cfg.web.host.clone();
    let port = cfg.web.port;
    let bind_addr = format!("{}:{}", cfg.web.host, cfg.web.port);
    let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
        Ok(listener) => listener,
        Err(exc) => {
            log_error("main", &format!("网页控制台监听失败 {bind_addr}：{exc}"));
            return ExitCode::from(1);
        }
    };

    // 选帧缓存放在 state.db 旁边，跟着 /config 一起持久化
    let cache_dir = Path::new(&cfg.storage.state_db)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default()
        .join("framecache");
    let picker = Arc::new(FramePicker::new(shared.clone(), cache_dir));
    // 列表缩略图缓存与 Python 版同一个 thumbs/ 目录，文件命名算法一致
    let thumb_dir = Path::new(&cfg.storage.state_db)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default()
        .join("thumbs");
    let thumbs = Arc::new(ThumbCache::new(thumb_dir));

    let state = AppState {
        cfg: shared.clone(),
        store: Arc::clone(&store),
        auth: Arc::new(auth),
        throttle: Arc::new(LoginThrottle::new(5, 300.0, 30)),
        log_files: Arc::new(log_files),
        static_dir: find_static_dir(),
        version: VERSION.to_string(),
        runner: Arc::clone(&runner),
        picker,
        frame_aborts: Arc::new(FrameAborts::new()),
        thumbs,
        servers,
        manual_refresh: Arc::new(Mutex::new(ManualRefresh::default())),
        scheduler: Arc::clone(&scheduler),
    };
    let app = build_app(state);

    scheduler.start();
    log_scheduler_state(&scheduler);
    if auto_start {
        spawn_first_run_marker(Arc::clone(&store), Arc::clone(&runner));
    }
    log_info("main", &format!("网页控制台：http://{display_host}:{port}"));
    let shutdown_runner = Arc::clone(&runner);
    let shutdown_scheduler = Arc::clone(&scheduler);
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        log_info("main", "收到退出信号，正在收尾…");
        shutdown_scheduler.stop();
        shutdown_runner.stop();
    });
    match server.await {
        Ok(()) => ExitCode::SUCCESS,
        Err(exc) => {
            log_error("main", &format!("网页控制台异常退出：{exc}"));
            ExitCode::from(1)
        }
    }
}
