//! 进程入口逻辑：CLI 解析、模式分发、主进程装配、SYSTEM 子进程看门狗。
//!
//! 这里是原来的 `main.rs` 主体；拆进库以后 `main.rs` 只剩 `#[tokio::main]` 三行，
//! 这段逻辑因此能被 `tests/*.rs` 当普通库代码使用（不再靠 `#[path]` 直接包含源文件）。

use clap::Parser;
use hbb_common::ResultType;

/// RustDesk SOS 精简受控端
#[derive(Parser)]
#[command(
    name = "rustdesk-sos",
    version,
    about = "RustDesk SOS 精简受控端 - 单文件远程协助客户端"
)]
struct Cli {
    /// 显示控制台窗口并输出调试日志
    #[arg(short = 'd', long, default_value_t = false)]
    debug: bool,

    /// 管理服务器地址（信令/ID 服务器），如 hbbs.example.com
    #[arg(short = 'm', long, default_value = "")]
    manager: String,

    /// 中继服务器地址（可选，未指定时由管理服务器自动下发）。
    /// 可用逗号分隔多个地址，按顺序逐个尝试。
    #[arg(short = 'r', long, default_value = "")]
    relay: String,

    /// 管理服务器公钥（Base64，可选，使用自定义服务器时必填）
    #[arg(short = 'k', long, default_value = "")]
    key: String,

    /// 固定密码（传入后永久使用，不断开刷新；不传入则每次连接后自动更换）
    #[arg(short = 'p', long, default_value = "")]
    password: String,

    /// 启动模式开关（内部使用：主进程以 SYSTEM 身份拉起自身时传入）
    #[arg(short = 's', long, default_value_t = false)]
    service: bool,

    /// 命名内核对象使用会话内命名空间（内部使用）
    ///
    /// 主进程启用 `SeCreateGlobalPrivilege` 失败时会退回会话内命名，
    /// 并通过本开关告知子进程，避免两侧名字不一致导致连不上。
    #[arg(long, default_value_t = false)]
    no_global: bool,
}

pub async fn run() -> ResultType<()> {
    init_sodium();

    // 捕获所有 panic，输出到 stderr 防止静默崩溃
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let payload = info.payload();
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            *s
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.as_str()
        } else {
            "unknown payload"
        };
        eprintln!("!!! PANIC at {}: {}", loc, msg);
        default_hook(info);
    }));

    let cli = Cli::parse();

    // ── 控制台管理 ──
    // Release 构建使用 GUI 子系统（无控制台），仅 --debug 时显示控制台。
    // AttachConsole 挂接父控制台后标准句柄仍是无效的，需要手动通过
    // CreateFile("CONOUT$") 打开控制台并用 SetStdHandle 重定向。
    crate::app::console::setup(cli.debug, cli.service);

    let log_level = if cli.debug { "info" } else { "warn" };
    // 初始化日志（所有模式都需要）
    if cli.service {
        if cli.debug {
            // SYSTEM 子进程：追加写入 rustdesk-sos-system.log
            crate::app::bootstrap::init_system_logger(log_level);
        } else {
            crate::app::bootstrap::init_logger(log_level);
        }
    } else if cli.debug {
        // 主进程 --debug：同时写控制台与 exe 同目录的 rustdesk-sos.log
        crate::app::bootstrap::init_debug_logger(log_level);
    } else {
        crate::app::bootstrap::init_logger(log_level);
    }

    // ── 模式分发：服务模式 ──
    if cli.service {
        // 与主进程保持一致：主进程启用全局命名空间失败时会传 --no-global
        crate::ipc::shmem::set_global_namespace(!cli.no_global);

        // 会话运行时要连的服务器/公钥/密码由主进程透传到本进程的 argv，这里按同一套规则
        // 再解析一遍，得到与主进程一致的一份（注册表里的设备 ID 也是同一个）。
        let config = crate::app::config::SosConfig::from_cli_and_registry(
            &cli.manager,
            &cli.relay,
            &cli.key,
            &cli.password,
        )?;
        return crate::app::system::run_service(config);
    }

    // ── 主进程模式 ──

    // 0. 硬性检查：必须以管理员权限运行
    if !crate::app::bootstrap::is_admin() {
        crate::app::bootstrap::show_admin_required_and_exit();
    }

    // 0b. 单实例保护。必须放在创建任何**全局命名对象**之前
    //     （管道 \\.\pipe\input、共享内存 RustDeskSOS_sos、捕获启停事件）。
    //     否则第二个实例会抢同一个管道，两个 SYSTEM 子进程互踢，
    //     看门狗把失败的重启刷成高频循环 —— 详见 acquire_single_instance 的文档。
    #[cfg(windows)]
    if !crate::app::bootstrap::acquire_single_instance() {
        crate::app::bootstrap::show_already_running_and_exit(cli.debug);
    }

    log::info!(
        "{} v{} starting...",
        crate::app::constants::APP_NAME,
        crate::app::constants::VERSION
    );

    // 连接确认：每次连接都要本机用户点「同意」（与密码二选一，谁先完成谁生效）。
    // 锁屏 / UAC / 会话断开时用户看不到窗口，那种情况由
    // `crate::net::connection::local_user_can_approve` 判掉、退回「密码即授权」。
    log::info!(
        "Approval mode: every remote request waits for a local click ({}s timeout), \
         skipped on the secure desktop / disconnected session",
        crate::ui::consent::CONSENT_TIMEOUT.as_secs()
    );


    // 1a. 输出主进程令牌诊断
    #[cfg(windows)]
    crate::app::system::log_token_info("MAIN_INIT");

    // 2. 读取/初始化注册表配置
    //    ID 优先级: 注册表 > MAC 地址自动生成
    //    管理服务器优先级: --manager > 注册表 > 默认
    let config = crate::app::config::SosConfig::from_cli_and_registry(
        &cli.manager,
        &cli.relay,
        &cli.key,
        &cli.password,
    )?;
    log::info!("Device ID: {}", config.id);
    log::info!("Rendezvous server: {}", config.rendezvous_server);

    // CPU 使用率采样。
    //
    // 这里**不用**上游的 `start_cpu_performance_monitor()`：它走 PDH 的
    // `\Processor(_total)\% Processor Time`，需要 `PdhCollectQueryDataEx`
    // 定时采集，会进 pdh.dll → perfos.dll 的查询链路。
    //
    // （早期版本在这里写了「每次查询 41ms / 计数器注册损坏」，那是**算错的**：
    //  两阶段 A/B 的实际时长不同（16.3s vs 15.0s），却直接拿原始 ms 差除以
    //  采集次数。做了基准差分后实测为 0.0ms，两台机器一致。
    //  PDH 本身没有问题，不要为此执行 `lodctr /R`。）
    //
    // 换掉它的真实理由只剩两个，与那 41ms 无关：
    //   1. `GetSystemTimes` 是单次内核调用，不碰 pdh.dll 的查询对象，
    //      也没有「查询句柄泄漏就永久失效」这类失效模式；
    //   2. 上游实现把结果放在全局队列里，还需要额外的补种线程。
    //
    // 采样周期仍为 2 秒，并继续把结果同步进上游缓存（按 10 秒一次，见
    // `app::cpu::SYNC_INTERVAL_SAMPLES`：上游每次同步都打一条 INFO），
    // 保证任何依赖 `cpu_uage_one_minute()` 的代码行为不变（它的过期判据是 30s）。
    #[cfg(windows)]
    crate::app::cpu::start_cpu_monitor();

    // 编码资源配置诊断。
    //
    // 注意：不能再用 `scrap::codec_thread_num()` 作为参考值。它的算法是
    // `min(cpu/2, available_memory/2)`，而 `available_memory` 是整数 GB，
    // 4GB 虚拟机上报 1G 时 `1/2 = 0`，于是恒定返回 1 线程。
    // 我们的自建编码器不用这个启发式，实测线程数对内存几乎无影响，
    // 真正的开销是分辨率决定的基础工作集（见 video::vpx 的实测表）。
    #[cfg(sos_vpx)]
    {
        let threads = crate::video::vpx::SosVpxConfig::recommended_threads();
        log::info!(
            "encoder: threads={} cpus={} total_mem={}MB avail_mem={}MB (scrap heuristic would say {})",
            threads,
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0),
            crate::video::vpx::total_phys_mb(),
            crate::video::vpx::avail_phys_mb(),
            scrap::codec::codec_thread_num(64),
        );
    }

    // 密码策略：
    //   --password 传入 → 永久固定
    //   未传入       → 启动时生成临时密码
    //
    // 会话运行时在 SYSTEM 子进程里，密码真正生效的地方在那里；本进程这一份只用于托盘显示，
    // 并要经命令行透传给子进程（见 5.）。两边必须同值 —— 用户是照托盘念给技术人员的。
    //
    // 默认**不**随连接断开自动轮换：轮换出来的新密码没法主动告诉用户，用户正照着托盘上
    // 那个念，会把人锁在门外。改为用户从托盘右键「更换密码」显式触发 —— 那条路径经
    // `ControlMsg::SetPassword` 同步给子进程，同时刷新托盘显示。
    // 传了 `--password` 就是「用户固定了这一份」：托盘据此不显示密码项、也不给更换入口。
    crate::app::config::set_password_is_fixed(!config.password.is_empty());
    let temp_pwd = if !config.password.is_empty() {
        config.password.clone()
    } else {
        crate::app::config::generate_temp_password()
    };
    crate::app::config::set_current_password(temp_pwd.clone());
    if config.password.is_empty() {
        log::info!("Temporary password (changeable from the tray): {}", temp_pwd);
    } else {
        log::info!("Using fixed CLI password");
    }

    // SHMEM 帧通道已随架构反转删除：采集与编码都在 SYSTEM 子进程内，
    // 主进程不再需要「子进程写帧、我读出来编码」那条中转。

    // 创建输入管道服务器（Main → System 输入事件）
    let (pipe_tx, _) =
        crate::ipc::pipe::create_pipe_server(crate::app::constants::INPUT_PIPE, crate::ipc::pipe::PIPE_ACCESS_OUTBOUND);
    crate::ipc::pipe::set_down_tx(pipe_tx);

    // 建 `Global\` 命名对象前先启用 SeCreateGlobalPrivilege：与改造前顺序一致
    // （那时的调用藏在建帧共享内存里），失败只影响能否跨会话，会话内命名仍可用。
    if !crate::ipc::shmem::enable_create_global_privilege() {
        log::warn!("SeCreateGlobalPrivilege unavailable, falling back to session-local names");
    }

    // 创建捕获启停命名事件。反转后事件由**子进程**打开并使用（它现在自己跑安全桌面监听），
    // 主进程只负责在拉起子进程之前把内核对象建出来 —— 否则子进程启动早期 OpenEventW 会扑空。
    let _capture_events = unsafe {
        extern "system" {
            fn CreateEventW(sa: *const u8, manual: i32, initial: i32, name: *const u16) -> isize;
        }
        let to_wide = |s: &str| {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let start = CreateEventW(
            std::ptr::null(),
            0,
            0,
            to_wide(&crate::ipc::shmem::scoped_name(crate::app::constants::CAPTURE_START_EVENT)).as_ptr(),
        );
        let stop = CreateEventW(
            std::ptr::null(),
            0,
            0,
            to_wide(&crate::ipc::shmem::scoped_name(crate::app::constants::CAPTURE_STOP_EVENT)).as_ptr(),
        );
        (start, stop)
    };

    // 4a. 控制通道：子进程的界面请求（确认弹窗 / 设备编号 / 撤回）由本进程处理。
    //     服务端必须先于拉起子进程建好，否则子进程要白等它那 6 秒的连接重试窗口。
    let (ctrl_tx, mut ctrl_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::ipc::control::ControlMsg>();
    let _ = CONTROL_TX.set(ctrl_tx);
    // 启动闸门：管道实例必须**在这里**同步建起来。管道名是固定的，若已被别的进程
    // 抢先占用（FILE_FLAG_FIRST_PIPE_INSTANCE 会让创建失败），继续拉起 SYSTEM 子进程
    // 就等于让子进程去连一个不受我们控制的「主进程」—— 伪造 ConsentDecision(Accepted)
    // 即可绕过本机点按确认。所以这里失败就拒绝启动，而不是降级。
    let Some(pending_control) = crate::ipc::control::ControlServer::create(
        crate::app::constants::CONTROL_TO_SUB,
        crate::app::constants::CONTROL_TO_MAIN,
    ) else {
        log::error!("[CTRL] cannot create the control pipes, refusing to start");
        crate::app::bootstrap::show_control_channel_failed_and_exit();
    };
    spawn_control_server_with(pending_control);

    // 5. 以 SYSTEM 身份启动子进程（常驻），获取进程句柄用于看门狗。
    //    会话运行时要连的服务器、公钥和密码都在子进程里生效，必须一起透传下去。
    let inherit = crate::app::system::SubProcessArgs {
        manager: cli.manager.clone(),
        relay: cli.relay.clone(),
        key: cli.key.clone(),
        password: temp_pwd,
    };
    #[cfg(windows)]
    let global_ns = crate::ipc::shmem::uses_global_namespace();
    #[cfg(windows)]
    let sub_proc_handle =
        crate::app::system::launch_system_sub_process(cli.debug, global_ns, &inherit);

    // 5a. SYSTEM 子进程存活看门狗：基于进程句柄的 WaitForSingleObject 监控
    //     零轮询、零心跳 — 纯事件驱动。子进程死亡时自动重建管道/控制通道 + 重启子进程。
    crate::app::watchdog::spawn(sub_proc_handle, cli.debug, inherit);

    // 6. 视频管线 / 安全桌面监听 / 信令都已搬进 SYSTEM 子进程（见 `app::system::run_service`）。
    //
    //    **剪贴板例外，它归本进程**：本进程跑在交互用户会话、用户身份下，只有它能读写
    //    用户桌面上的剪贴板。上游 Windows 的分工也是如此 —— SYSTEM 服务一侧根本不碰
    //    剪贴板，而是经 IPC 向用户会话进程索取（`server/clipboard_service.rs` 的
    //    `is_server() && is_root()` 分支 ↔ CM 的 `check_clipboard_cm()`）。
    //    实机验证：SYSTEM 子进程读交互桌面剪贴板 3/3 失败。
    let mut clip_rx = start_clipboard_bridge();
    // 文件剪贴板（cliprdr / OLE）：同样是用户身份能力，必须在本进程（用户会话）启用。
    crate::app::cliprdr::enable_engine();

    // 7. 创建托盘（tokio unbounded channel，支持异步 recv，无需轮询）
    let (tray_tx, mut tray_rx) = tokio::sync::mpsc::unbounded_channel::<crate::app::tray::TrayCommand>();
    std::thread::spawn(move || {
        if let Err(e) = crate::app::tray::run(tray_tx) {
            log::error!("Tray thread error: {}", e);
        }
    });

    log::info!(
        "SOS client is ready, ID: {}, waiting for incoming connections...",
        config.id
    );

    // 8. 主事件循环：托盘命令 + 控制通道消息（子进程的界面请求）合成一个 select。
    //    会话运行时全在子进程里，所以这里除了界面响应只剩生命周期。
    loop {
        tokio::select! {
            // 托盘命令（事件驱动，零轮询）
            cmd = tray_rx.recv() => {
                match cmd {
                    Some(crate::app::tray::TrayCommand::Exit) | None => {
                        log::info!("Exit requested via tray");
                        // 子进程是 SYSTEM 身份，不会随本进程一起退出；先让它自己收场。
                        notify_sub_process_exit();
                        break;
                    }
                    Some(crate::app::tray::TrayCommand::ShowInfo) => {
                        log::debug!("Show info requested via tray");
                        crate::app::tray::show_info();
                    }
                }
            }

            // 子进程的界面请求（确认弹窗 / 设备编号 / 撤回 / 剪贴板回写）
            Some(msg) = ctrl_rx.recv() => handle_control_msg(msg),

            // 本机剪贴板变化 → 交给子进程转给控制端
            Some(data) = clip_rx.recv() => forward_clipboard_to_sub(&data),

        }
    }

    log::info!("SOS client exiting.");
    Ok(())
}

// ── 控制通道服务端（主进程侧） ──

/// 控制通道读线程 → tokio 事件循环的转发端。
///
/// 读线程是普通 std 线程，不能在那里弹窗：`ui::consent::confirm` 最长等 180 秒，占住
/// 读线程后同一时间到达的 `ConsentCancel` 就收不到，窗口会一直挂到超时、`GATE` 也被占住。
/// 所以读线程只做转发，界面调用统一在事件循环里做。
static CONTROL_TX: std::sync::OnceLock<
    tokio::sync::mpsc::UnboundedSender<crate::ipc::control::ControlMsg>,
> = std::sync::OnceLock::new();

/// 当前控制通道服务端。看门狗重启子进程后会整体替换。
static CONTROL_SERVER: std::sync::Mutex<Option<std::sync::Arc<crate::ipc::control::ControlServer>>> =
    std::sync::Mutex::new(None);

pub(crate) fn control_server() -> Option<std::sync::Arc<crate::ipc::control::ControlServer>> {
    CONTROL_SERVER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 建立控制通道服务端并挂上读线程。
///
/// 建链（`ControlServer::accept`）整个放在后台线程：它会阻塞到子进程接入，子进程起不来时
/// 不能把主进程一起挂住；看门狗重启子进程后也是靠再调一次本函数把通道重建起来。
/// 关掉当前控制通道服务端（子进程已死，通道作废）。
///
/// 必须在重建之前调：命名管道是单实例的，旧实例句柄不关就建不出新实例，新子进程会
/// 连不上通道、接着在启动阶段退出，看门狗于是陷入重启循环。
pub(crate) fn reset_control_server() {
    let old = CONTROL_SERVER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(server) = old {
        server.close();
    }
}

/// 用**已创建**的管道实例起控制通道服务（首启路径，失败已在调用方处理）。
fn spawn_control_server_with(pending: crate::ipc::duplex::PendingDuplex) {
    std::thread::spawn(move || {
        let Some(server) = crate::ipc::control::ControlServer::accept_pending(pending) else {
            log::error!("[CTRL] cannot establish the control channel");
            return;
        };
        publish_control_server(server);
    });
}

/// 看门狗重启子进程时用：自行建实例并等接入。
///
/// 这里**不能**用首启的 fail-closed 语义：上一轮服务线程可能还没走到 `CloseHandle`，
/// 短暂撞名属于正常现象，必须靠 `PIPE_CREATE_RETRY` 重试，失败也只降级不退出。
pub(crate) fn spawn_control_server() {
    std::thread::spawn(|| {
        // 建链会阻塞到子进程接入，所以整段放后台线程：子进程起不来时不能把主进程一起挂住。
        let Some(server) = crate::ipc::control::ControlServer::accept(
            crate::app::constants::CONTROL_TO_SUB,
            crate::app::constants::CONTROL_TO_MAIN,
        ) else {
            log::error!("[CTRL] cannot establish the control channel");
            return;
        };
        // 分发线程只做转发，不弹窗：`ui::consent` 最长等 180 秒，占住它之后同一时间到达的
        // `ConsentCancel` 就收不到，窗口会一直挂到超时、`GATE` 也被占住。
        publish_control_server(server);
    });
}

/// 装上分发线程并把服务端发布给事件循环（两条路径共用）。
fn publish_control_server(server: std::sync::Arc<crate::ipc::control::ControlServer>) {
    {
        server.spawn_dispatch(|_server, msg| match CONTROL_TX.get() {
            Some(tx) => {
                if tx.send(msg).is_err() {
                    log::warn!("[CTRL] event loop is gone, dropping a control message");
                }
            }
            None => log::warn!("[CTRL] event loop not ready, dropping a control message"),
        });
        *CONTROL_SERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(server);
        log::info!("[CTRL] control channel ready");
}
}

/// 通知子进程退出（托盘退出 / 主进程收尾）。
fn notify_sub_process_exit() {
    match control_server() {
        Some(server) => {
            if !server.send(&crate::ipc::control::ControlMsg::Exit) {
                log::warn!("[CTRL] failed to send Exit to the sub-process");
            }
        }
        // 通道还没建好（子进程没起来）：子进程那边会在输入管道断开后自己退。
        None => log::warn!("[CTRL] no control channel yet, sub-process will exit with the pipe"),
    }
}

/// 处理子进程发来的界面请求。
fn handle_control_msg(msg: crate::ipc::control::ControlMsg) {
    use crate::ipc::control::ControlMsg;

    match msg {
        ControlMsg::ConsentRequest {
            req_id,
            id,
            name,
            platform,
            addr,
            file_transfer,
        } => {
            // 弹窗要等最多 CONSENT_TIMEOUT（180s），必须放独立任务，不能占住事件循环。
            let peer = crate::ui::consent::PeerHint {
                id,
                name,
                platform,
                addr,
                file_transfer,
            };
            tokio::spawn(async move {
                let decision = crate::ui::consent::confirm(peer).await;
                let Some(server) = control_server() else {
                    log::warn!("[CTRL] no control channel to answer req_id={}", req_id);
                    return;
                };
                let msg = ControlMsg::ConsentDecision {
                    req_id,
                    outcome: consent_outcome(decision),
                };
                if !server.send(&msg) {
                    log::warn!("[CTRL] failed to send the consent decision req_id={}", req_id);
                }
            });
        }
        // 控制端在等待期间断开了（或它的密码先通过）：立刻收窗，别占着 GATE 白等到超时。
        // 控制端发来的剪贴板内容：**由本进程写进用户剪贴板**（子进程是 SYSTEM，写不到）。
        ControlMsg::ClipboardToHost { data } => apply_clipboard_from_sub(&data),
        ControlMsg::CliprdrOpen { conn_id } => crate::app::cliprdr::open(conn_id),
        ControlMsg::CliprdrClose { conn_id } => crate::app::cliprdr::close(conn_id),
        ControlMsg::CliprdrToHost { conn_id, data } => {
            crate::app::cliprdr::apply_from_child(conn_id, &data)
        }
        ControlMsg::ConsentCancel => crate::ui::consent::cancel_pending(),
        ControlMsg::ShowDeviceId { id } => crate::ui::device_id::show(&id),
        ControlMsg::CloseDeviceId => crate::ui::device_id::close(),
        other => log::warn!(
            "[CTRL] ignoring a message meant for the sub-process: {:?}",
            other
        ),
    }
}

/// 把弹窗结果映射成子进程能理解的三态。
///
/// `Unavailable` 表示窗口根本没建出来（无交互桌面 / win32 失败），**不能**并进 `Rejected`：
/// 子进程要据此退回「只认密码」，并进去会把锁屏场景下凭密码本可进来的连接挡掉。
fn consent_outcome(decision: crate::ui::consent::Decision) -> crate::ipc::control::ConsentOutcome {
    use crate::ipc::control::ConsentOutcome;

    match decision {
        crate::ui::consent::Decision::Accepted => ConsentOutcome::Accepted,
        crate::ui::consent::Decision::Unavailable => ConsentOutcome::Unavailable,
        // Rejected / Cancelled / TimedOut / Busy：没拿到用户的明确同意。
        _ => ConsentOutcome::Rejected,
    }
}
/// libsodium 必须在**任何**加密调用之前初始化。
///
/// `sodium_init()` 会为库里每个原语挑选实现，而迟到的调用会把 Poly1305 换掉 ——
/// 若此时别的线程正在用，同一次计算的前后半段会落在不同实现上（上游 #16974）。
///
/// 直接调 `hbb_common::sodiumoxide` 而不是 `librustdesk::common::init_sodium()`：
/// 后者所在模块在上游是私有的，公开它得动 `src/lib.rs`，而本项目的上游补丁只减不增。
fn init_sodium() {
    if hbb_common::sodiumoxide::init().is_err() {
        log::error!("Failed to initialize libsodium");
    }
}

// ── 剪贴板桥（主进程侧）──

/// 启动上游剪贴板服务，把「本机剪贴板变化」桥到 tokio 事件循环。
///
/// 这里直接用上游 `server::clipboard_service`：它内部已经在监听系统剪贴板、按格式
/// 打包成 `Message`，没有理由自己重写一遍。返回的 `String` 是服务名句柄（仅保活用）。
/// 主进程持有的剪贴板服务句柄（drop 掉会取消订阅，所以挂在静态里）。
static CLIPBOARD_SVC_MAIN: std::sync::OnceLock<
    librustdesk::service::GenericService,
> = std::sync::OnceLock::new();

fn start_clipboard_bridge() -> tokio::sync::mpsc::UnboundedReceiver<Vec<u8>> {
    use hbb_common::protobuf::Message as _;
    let svc = librustdesk::server::clipboard_service::new("clipboard".into());
    // 订阅者通道：上游服务产出 `Message` 就投到这里。
    let (svc_tx, mut svc_rx) = tokio::sync::mpsc::unbounded_channel::<(
        tokio::time::Instant,
        std::sync::Arc<base::protos::message::Message>,
    )>();
    let inner = librustdesk::ConnInner::new(0, Some(svc_tx), None);
    librustdesk::service::Service::on_subscribe(&svc, inner);
    log::info!("[CLIP] clipboard service started in the main process (user session)");

    let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some((_ts, msg)) = svc_rx.recv().await {
            match msg.write_to_bytes() {
                Ok(bytes) => {
                    if out_tx.send(bytes).is_err() {
                        break;
                    }
                }
                Err(e) => log::warn!("[CLIP] cannot serialize local clipboard: {e}"),
            }
        }
    });
    // 服务句柄必须活到进程结束：drop 掉就取消订阅，剪贴板监听会停。
    let _ = CLIPBOARD_SVC_MAIN.set(svc);
    out_rx
}

/// 本机剪贴板变化 → 控制通道 → 子进程 → 控制端。
fn forward_clipboard_to_sub(data: &[u8]) {
    if let Some(server) = control_server() {
        server.send(&crate::ipc::control::ControlMsg::ClipboardFromHost {
            data: data.to_vec(),
        });
    }
}

/// 控制端发来的剪贴板内容 → 写进用户剪贴板。
fn apply_clipboard_from_sub(data: &[u8]) {
    use hbb_common::protobuf::Message as _;
    let msg = match base::protos::message::Message::parse_from_bytes(data) {
        Ok(m) => m,
        Err(e) => {
            log::warn!("[CLIP] undecodable clipboard from sub-process: {e}");
            return;
        }
    };
    if msg.has_multi_clipboards() {
        let clipboards = msg.multi_clipboards().clipboards.clone();
        hbb_common::throttled_log!(
            std::time::Duration::from_secs(5),
            info,
            "[CLIP] in: writing {} formats to the local clipboard",
            clipboards.len()
        );
        librustdesk::clipboard::update_clipboard(
            clipboards,
            librustdesk::clipboard::ClipboardSide::Host,
        );
    } else if msg.has_clipboard() {
        let clipboards = vec![msg.clipboard().clone()];
        log::debug!("[CLIP] in: writing 1 format to the local clipboard");
        librustdesk::clipboard::update_clipboard(
            clipboards,
            librustdesk::clipboard::ClipboardSide::Host,
        );
    }
}
