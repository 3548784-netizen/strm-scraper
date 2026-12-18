//! strm-scraper-rs 启动入口（配置 + 状态库 + 网页控制台 + 刮削/自动化/设置/文件管理/日志/台账）。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use strm_scraper_rs::auth::{AuthStore, LoginThrottle};
use strm_scraper_rs::config::{Config, SharedConfig};
use strm_scraper_rs::links;
use strm_scraper_rs::logs::{log_error, log_info, log_warn, setup_logging};
use strm_scraper_rs::mediaserver::ServerPool;
use strm_scraper_rs::picker::{FrameAborts, FramePicker};
use strm_scraper_rs::scheduler::Scheduler;
use strm_scraper_rs::state::StateStore;
use strm_scraper_rs::thumbs::ThumbCache;
use strm_scraper_rs::web::{build_app, find_static_dir, AppState, ManualRefresh};
use strm_scraper_rs::worker::Runner;
use strm_scraper_rs::VERSION;

const HELP: &str = "\
strm-scraper-rs — strm-scraper 的 Rust 移植版（阶段二：扫描、刮削、手动选帧、缩略图缓存、文件夹封面、媒体服务器联动与自动化调度；阶段三：设置页、日志页、文件管理、任务树与直链台账）

用法: strm-scraper-rs [选项]

选项:
  -c, --config <路径>   配置文件路径（默认 ./config.yaml，其次 /config/config.yaml）
      --log-level <级别> 临时覆盖日志级别（DEBUG/INFO/WARNING/ERROR）
      --no-web          不启动网页控制台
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

Python 版的 55 条 /api 路由已全部接入；--full / --once / --scan-only / --doctor
等无网页命令行模式尚未实现。";

struct Cli {
    config: Option<PathBuf>,
    log_level: Option<String>,
    no_web: bool,
    ignored: Vec<String>,
}

fn parse_args() -> Result<Option<Cli>, String> {
    let mut cli = Cli {
        config: None,
        log_level: None,
        no_web: false,
        ignored: Vec::new(),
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
            "--no-web" => cli.no_web = true,
            "--full" | "--once" | "--scan-only" | "--doctor" => {
                cli.ignored.push(arg.clone());
            }
            other => return Err(format!("未知参数：{other}（用 --help 查看用法）")),
        }
    }
    Ok(Some(cli))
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
        &format!("strm-scraper-rs {VERSION}（阶段二：扫描、刮削、文件夹封面、媒体服务器联动与自动化调度；阶段三：设置页、日志页、文件管理、任务树与直链台账）"),
    );
    log_info("main", &format!("配置：{}", cfg.describe()));
    for note in &cfg.migration_notes {
        log_info("main", &format!("配置调整：{note}"));
    }
    for flag in &cli.ignored {
        log_warn(
            "main",
            &format!("阶段一骨架尚未包含刮削/自检功能，参数 {flag} 暂不生效"),
        );
    }
    for root in &cfg.scan.roots {
        if !Path::new(root).is_dir() {
            log_warn(
                "main",
                &format!("扫描目录不存在：{root}（检查 docker volume 挂载）"),
            );
        }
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

    // 默认不自动开跑：打开网页点「开始任务」才开始。要开机就跑就把
    // scan.autostart 设为 true（网页「自动化」页上也能直接开关）。
    let auto_start = cfg.scan.autostart && cfg.scan.mode.to_lowercase() != "manual";
    if auto_start {
        let full = match cfg.scan.mode.to_lowercase().as_str() {
            "full" => true,
            "incremental" => false,
            "auto" => store
                .get_meta("first_run_done", "")
                .map(|v| v != "1")
                .unwrap_or(true),
            _ => false,
        };
        log_info(
            "main",
            &format!(
                "按配置自动开始首轮刮削（{}）",
                if full { "全量" } else { "增量" }
            ),
        );
        runner.start(full, None, false, true);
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
    let active_tasks = scheduler
        .tasks()
        .iter()
        .filter(|t| {
            t.get("enabled")
                .map(|v| v.as_bool().unwrap_or(false))
                .unwrap_or(false)
        })
        .count();
    if active_tasks > 0 {
        log_info(
            "main",
            &format!("自动化已启用：{active_tasks} 条任务（网页「自动化」页可改）"),
        );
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
