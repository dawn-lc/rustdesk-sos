//! SYSTEM 会话 1 特权模块
//!
//! SYSTEM 子进程入口。架构反转后**会话运行时**都在这里：信令/网络主循环、采集与编码、
//! 输入注入、剪贴板、桌面切换；主进程只保留托盘/窗口/看门狗 + 控制通道服务端。
//! 另外仍保留管道通信与 GDI 帧捕获写 SHMEM（安全桌面旧链路）。

use hbb_common::ResultType;

#[cfg(windows)]
extern "C" {
    /// 以 SYSTEM 身份启动进程，可优先选控制台会话。
    /// `prefer_console` 仅在跨会话 IPC（`Global\` 命名）可用时才应为真。
    /// `out_session` / `out_pid` / `out_console_session` 可选，回传诊断信息。
    /// 返回子进程句柄（调用者负责 CloseHandle），失败返回 0。
    pub fn SosRunAsSystemInSession1(
        cmd: *const u16,
        prefer_console: i32,
        out_session: *mut u32,
        out_pid: *mut u32,
        out_console_session: *mut u32,
    ) -> isize;

    /// 阻塞等待下一次桌面切换，或 dwTimeout 毫秒超时。
    /// 返回 1=桌面已切换，0=超时，-1=错误。
    /// 内部使用 SetWinEventHook(WINEVENT_INTOUTCONTEXT) + 消息泵。
    pub fn SosWaitForDesktopSwitch(timeout_ms: u32) -> i32;
}

// ── 令牌诊断 ──

/// 检查当前进程是否以 SYSTEM 身份运行
#[cfg(windows)]
pub fn is_system_process() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{
        GetTokenInformation, IsWellKnownSid, TokenUser, WinLocalSystemSid, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut size = 0u32;
        GetTokenInformation(token, TokenUser, None, 0, &mut size).ok();
        let mut buf = vec![0u8; size as usize];
        if GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            size,
            &mut size,
        )
        .is_err()
        {
            return false;
        }
        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        IsWellKnownSid(token_user.User.Sid, WinLocalSystemSid).as_bool()
    }
}

/// 输出当前进程的令牌/权限诊断信息
#[cfg(windows)]
pub fn log_token_info(stage: &str) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{
        GetTokenInformation, IsWellKnownSid, TokenElevation, TokenIntegrityLevel, TokenStatistics,
        TokenUser, WinLocalSystemSid, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TOKEN_STATISTICS, TOKEN_USER,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
    };

    unsafe {
        let mut session_id = 0u32;
        let pid = GetCurrentProcessId();
        // 失败就保持 0：这只是诊断日志，不该影响启动流程
        let _ = ProcessIdToSessionId(pid, &mut session_id);

        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            log::warn!(
                "[TOKEN:{}] PID={} Session={} CANNOT_OPEN_TOKEN",
                stage,
                pid,
                session_id
            );
            return;
        }

        // User SID + SYSTEM check
        let mut size = 0u32;
        GetTokenInformation(token, TokenUser, None, 0, &mut size).ok();
        let mut buf = vec![0u8; size as usize];
        let user_info = if GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            size,
            &mut size,
        )
        .is_ok()
        {
            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
            let is_sys = IsWellKnownSid(token_user.User.Sid, WinLocalSystemSid).as_bool();
            format!("is_system={}", is_sys)
        } else {
            "SID_UNKNOWN".to_string()
        };

        // Integrity level
        let mut il_size = 0u32;
        GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut il_size).ok();
        let il_str = if il_size > 0 {
            let mut il_buf = vec![0u8; il_size as usize];
            if GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(il_buf.as_mut_ptr() as *mut _),
                il_size,
                &mut il_size,
            )
            .is_ok()
            {
                let label = &*(il_buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
                let sid = label.Label.Sid;
                let sub_auth = windows::Win32::Security::GetSidSubAuthority(sid, 0);
                match *sub_auth {
                    0x0000 => "Untrusted",
                    0x1000 => "Low",
                    0x2000 => "Medium",
                    0x3000 => "High",
                    0x4000 => "System",
                    _ => "Other",
                }
            } else {
                ""
            }
        } else {
            ""
        };
        let il_str = il_str.to_string();

        // Elevation
        let mut elev = TOKEN_ELEVATION::default();
        let mut elev_size = 0u32;
        let elev_str = if GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut elev_size,
        )
        .is_ok()
        {
            if elev.TokenIsElevated != 0 {
                "elevated"
            } else {
                "not_elevated"
            }
        } else {
            "unknown"
        };

        // Token type (primary/impersonation)
        let mut stats = TOKEN_STATISTICS::default();
        let mut stats_size = 0u32;
        let type_str = if GetTokenInformation(
            token,
            TokenStatistics,
            Some(&mut stats as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_STATISTICS>() as u32,
            &mut stats_size,
        )
        .is_ok()
        {
            match stats.TokenType.0 {
                1 => "Primary",
                2 => "Impersonation",
                _ => "Other",
            }
        } else {
            "unknown"
        };

        log::info!(
            "[TOKEN:{}] PID={} Session={} {} Integrity={} Elevation={} Type={}",
            stage,
            pid,
            session_id,
            user_info,
            il_str,
            elev_str,
            type_str,
        );
    }
}

/// 服务模式入口：由主进程以 SYSTEM 身份启动。
///
/// 会话运行时（信令 + 网络会话、采集编码、输入注入、剪贴板）都在本进程；主进程只
/// 保留界面，两边通过双向控制通道交换「弹确认窗 / 显示设备编号」这类 UI 请求。
///
/// 线程模型：本函数是**同步阻塞**入口（末尾 join 采集/输入线程），网络栈因为全是
/// async 而跑在专用线程自己的 tokio runtime 上 —— 那个线程没有活动 runtime 上下文，
/// 建 runtime 不构成嵌套；也不依赖 `main` 的 `#[tokio::main]` worker 是否被这里的阻塞
/// join 占住（单核机器上共用同一个 runtime 会把网络栈直接饿死）。
///
/// `config`：主进程透传的 CLI 配置（见 [`launch_system_sub_process`]）；子进程也会从
/// 转发来的 argv 再解析一遍，两边拿到的是同一份。
pub fn run_service(config: crate::app::config::SosConfig) -> ResultType<()> {
    #[cfg(windows)]
    if !is_system_process() {
        log::info!("Non-SYSTEM process, exiting");
        return Ok(());
    }

    use crate::app::constants::{CAPTURE_START_EVENT, CAPTURE_STOP_EVENT, CONTROL_TO_MAIN, CONTROL_TO_SUB, INPUT_PIPE};
    use crate::ipc::pipe::{connect_pipe_client, read_message};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    log_token_info("SUB_INIT");

    // 连接输入管道
    log::info!("Connecting to input pipe: {}", INPUT_PIPE);
    let input_pipe = match connect_pipe_client(INPUT_PIPE, 6) {
        // 输入管道同样要校验服务端：伪造的输入管道能让我们以 SYSTEM 身份注入任意
        // 鼠标/键盘事件（等于把攻击者的输入提升到 SYSTEM 上下文）。
        Some(h) if crate::ipc::pipe::verify_pipe_server(h) => h,
        Some(h) => {
            log::error!("Input pipe server is not this executable, refusing: {INPUT_PIPE}");
            unsafe { crate::ipc::pipe::close_pipe_handle(h) };
            return Ok(());
        }
        None => {
            log::error!("Failed to connect input pipe");
            return Ok(());
        }
    };

    // ── 控制通道（双向）：子进程 → 主进程的 UI 请求，主进程 → 决定/退出 ──
    //
    // 必须早于 `net::rendezvous::run` 装好单例：那条循环会在注册成功后要求主进程显示
    // 设备编号窗、在有连接时要求弹确认窗，拿不到通道就只能静默降级（设备编号不显示、
    // 确认退化成「只认密码」）。
    log::info!("Connecting to control pipes: {} / {}", CONTROL_TO_MAIN, CONTROL_TO_SUB);
    // 两条单向管道：一条写（子 → 主）、一条读（主 → 子）。不要合成一条双向管道 ——
    // 同步句柄上「读挂起时写排不上队」，那正是之前两次卡死的成因。
    match crate::ipc::control::ControlClient::connect(CONTROL_TO_MAIN, CONTROL_TO_SUB, 6) {
        Some(control_client) => {
            // 剪贴板归主进程：本进程只把它转给控制端（`deliver_host_clipboard`）。
            control_client.spawn_dispatch_with(|msg| match msg {
                crate::ipc::control::ControlMsg::ClipboardFromHost { data } => {
                    crate::net::connection::deliver_host_clipboard(&data)
                }
                crate::ipc::control::ControlMsg::CliprdrFromHost { data } => {
                    crate::net::connection::deliver_host_cliprdr(&data)
                }
                crate::ipc::control::ControlMsg::SetPassword { password } => {
                    // 只影响后续登录鉴权，不打断已在进行的会话。
                    log::info!("[AUTH] temporary password updated by the user");
                    crate::app::config::set_current_password(password);
                }
                other => log::warn!("[CTRL] unexpected message from main: {other:?}"),
            });
            crate::net::rendezvous::install_control_client(Arc::clone(&control_client));
        }
        // 连不上只降级，不退出：net 侧把「没有通道」当「本进程没有界面可用」，退回
        // 「只认密码」继续工作。选择退出会让看门狗进入重启循环（每轮都连不上），
        // 受控端彻底不可用 —— 少了确认弹窗总好过完全连不上。
        None => log::error!(
            "Failed to connect control pipes, continuing without UI (password-only auth)"
        ),
    }

    // ── 会话运行时装配（顺序与旧的主进程一致：硬件探测 → 采集编码 → 剪贴板 → 网络）──
    //
    // 硬件编码探测是后台线程，探测完成前一律按「没有硬件」走 VP9。
    crate::video::hwenc::probe_async();

    // 密码：会话运行时在本进程，而显示密码的托盘在父进程。主进程启动时按 `--password` /
    // 临时密码决定好这一份并透传下来，本进程原样使用。
    //
    // 默认**不**随连接断开自动轮换：轮换出来的新密码没法主动告诉用户（用户正照着托盘
    // 上那个念），会把人锁在门外。改为用户从托盘右键「更换密码」显式触发 —— 那条路径
    // 会同时刷新托盘显示（见 `ControlMsg::SetPassword` 的处理），用户看得到新密码。
    crate::app::config::set_current_password(config.password.clone());
    log::info!(
        "Session runtime password: {}",
        if config.password.is_empty() {
            "empty (not inherited? authentication will reject)"
        } else {
            "inherited from the main process (changeable from the tray)"
        }
    );

    // 采集/编码管线：订阅表为空，真正的线程由 `net` 侧 subscribe 后拉起。
    crate::video::start();
    log::info!("SOS video pipeline started ({})", crate::video::describe());

    // 文本剪贴板与文件剪贴板（cliprdr / OLE）**都不在这里起**：
    // 两者都是「用户身份」能力 —— 本进程是 SYSTEM，读写不到交互用户的剪贴板
    // （实机自检 3/3 失败）。服务与 OLE 上下文由主进程（用户会话、用户身份）持有，
    // 两边通过控制通道转发，见 `ipc::control` 的 `Clipboard*` / `Cliprdr*` 消息。

    // 输入事件分派：`net::connection` 把远程鼠标/键盘交给 `ipc::pipe::try_send_input`，
    // 那条链路原本是「主进程写管道 → 子进程注入」。现在会话循环也在本进程，必须把
    // DOWN_TX 改指本进程的分派，否则远程输入会被静默丢弃（`try_send_input` 无返回值）。
    // 主进程那条输入管道保留：它仍是「主进程 → 子进程」方向的兜底通道。
    let (input_tx, input_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    crate::ipc::pipe::set_down_tx(input_tx);
    let input_spawned = std::thread::Builder::new()
        .name("sos-input".into())
        .spawn(move || {
            while let Ok(data) = input_rx.recv() {
                if data.len() < 5 {
                    continue;
                }
                let msg_type = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
                if !crate::input::dispatch(msg_type, &data[4..]) {
                    log::warn!("[INPUT] dispatch rejected the event, dropping further input");
                    return;
                }
            }
        });
    if let Err(e) = input_spawned {
        log::error!("Failed to spawn input dispatch thread: {}", e);
        return Ok(());
    }
    // `rendezvous::run` 的签名里要求一个密码刷新通道；本进程的密码是固定的（见上），
    // 所以接收端直接丢掉 —— 发送方的 `let _ = tx.send(())` 静默失败正是期望的行为。
    let (pwd_refresh_tx, _) = tokio::sync::mpsc::unbounded_channel::<()>();
    // 托盘在父进程里，子进程没有可发送的对象；`rendezvous::run` 目前不使用这个参数。
    let (tray_tx, _tray_rx) = tokio::sync::mpsc::unbounded_channel::<crate::app::tray::TrayCommand>();

    // 网络栈跑在自己的 runtime 上：见 `run_service` 文档里的线程模型说明。
    let spawned = std::thread::Builder::new()
        .name("sos-net".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("[NET] cannot build tokio runtime: {}", e);
                    return;
                }
            };
            rt.block_on(async move {
                if let Err(e) = crate::net::rendezvous::run(config, tray_tx, pwd_refresh_tx).await {
                    log::error!("[NET] rendezvous service error: {}", e);
                }
            });
        });
    if let Err(e) = spawned {
        log::error!("Failed to spawn net thread: {}", e);
        return Ok(());
    }
    // 打开捕获启停命名事件（替代原 CONTROL_PIPE，统一为内核事件模型）
    let (start_event, stop_event) = unsafe {
        extern "system" {
            fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> isize;
        }
        // SYNCHRONIZE 给 `WaitForMultipleObjects`，EVENT_MODIFY_STATE 给本进程的
        // `secure_watch::SetEvent`（桌面切换信号现在由子进程自己发；只开 SYNCHRONIZE
        // 的话 SetEvent 会一直失败）。
        const EVENT_ACCESS: u32 = 0x00100000 | 0x0002;
        let to_wide = |s: &str| {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let se = OpenEventW(
            EVENT_ACCESS,
            0,
            to_wide(&crate::ipc::shmem::scoped_name(CAPTURE_START_EVENT)).as_ptr(),
        );
        let pe = OpenEventW(
            EVENT_ACCESS,
            0,
            to_wide(&crate::ipc::shmem::scoped_name(CAPTURE_STOP_EVENT)).as_ptr(),
        );
        if se == 0 || pe == 0 {
            log::error!("Failed to open capture start/stop events");
            return Ok(());
        }
        (se, pe)
    };

    // 捕获启停标志：初始为 false（暂停）
    let capture_active = Arc::new(AtomicBool::new(false));
    // 捕获线程句柄：事件线程在收到 START 时 unpark 以实现零延迟唤醒
    let cap_thread_handle: Arc<std::sync::Mutex<Option<std::thread::Thread>>> =
        Arc::new(std::sync::Mutex::new(None));

    // 输入线程：读输入管道 → 分派输入事件
    let input_thread = std::thread::spawn(move || {
        loop {
            let data = match unsafe { read_message(input_pipe) } {
                Some(d) => d,
                None => break,
            };
            if data.len() < 5 {
                continue;
            }
            let msg_type = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
            if !crate::input::dispatch(msg_type, &data[4..]) {
                return;
            }
        }
        log::warn!("[PIPE] Input pipe disconnected");
        std::process::exit(0);
    });

    // 事件线程：WaitForMultipleObjects 等待启停事件 → 更新 AtomicBool + unpark 捕获线程
    let cap_active = capture_active.clone();
    let cap_handle = cap_thread_handle.clone();
    let event_thread = std::thread::spawn(move || {
        extern "system" {
            fn WaitForMultipleObjects(
                count: u32,
                handles: *const isize,
                wait_all: i32,
                ms: u32,
            ) -> u32;
        }
        const INFINITE: u32 = 0xFFFFFFFF;
        const WAIT_OBJECT_0: u32 = 0;

        let handles = [start_event, stop_event];
        loop {
            let ret = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if ret == WAIT_OBJECT_0 {
                // CAPTURE_START
                //
                // 主进程在安全桌面期间每秒重复 SetEvent（幂等，用于兜住
                // 「子进程刚被看门狗重启、错过了最初的信号」），所以这里
                // 只在状态**真的变化**时记日志，否则日志会被刷屏。
                if !cap_active.swap(true, Ordering::SeqCst) {
                    log::info!("[EVENT] Received CAPTURE_START");
                }
                if let Some(t) = cap_handle.lock().unwrap().as_ref() {
                    t.unpark();
                }
            } else if ret == WAIT_OBJECT_0 + 1 {
                // CAPTURE_STOP
                if cap_active.swap(false, Ordering::SeqCst) {
                    log::info!("[EVENT] Received CAPTURE_STOP");
                }
            } else {
                log::error!("[EVENT] WaitForMultipleObjects failed, ret={}", ret);
                break;
            }
        }
        cap_active.store(false, Ordering::SeqCst);
        std::process::exit(0);
    });

    // 安全桌面监听：桌面切换检测与 `video::set_uac_active` 都必须在本进程做（会话运行时
    // 在这里）。它同步创建 CAPTURE_READY_EVENT，所以必须在捕获线程打开该事件之前调用。
    crate::app::secure_watch::spawn();

    // 采集不再有独立线程：采集器属于 `video` 的采集线程（与编码同进程），
    // 原来那条「按需把 GDI 帧写进 SHMEM」的线程已随 SHMEM 帧中转一起删除。

    let _ = input_thread.join();
    let _ = event_thread.join();
    Ok(())
}

// ── 主进程中启动 SYSTEM 子进程 ──

/// 子进程必须继承的 CLI 配置。
///
/// 子进程会自己重新 `Cli::parse()`，但拿到的 argv 只有 `--service` 等开关；会话运行时在
/// 它里面，连的服务器、公网密钥和密码都必须与主进程（托盘显示的那一份）一致，所以由
/// 主进程把这几项透传下去。
#[derive(Clone)]
pub struct SubProcessArgs {
    pub manager: String,
    pub relay: String,
    pub key: String,
    pub password: String,
}

impl SubProcessArgs {
    /// 拼成追加到子进程命令行的 `-m/-r/-k/-p` 片段（空值不传）。
    fn to_cli(&self) -> String {
        let mut out = String::new();
        for (flag, value) in [
            ("-m", &self.manager),
            ("-r", &self.relay),
            ("-k", &self.key),
            ("-p", &self.password),
        ] {
            if value.is_empty() {
                continue;
            }
            out.push_str(&format!(" {} {}", flag, quote_arg(value)));
        }
        out
    }
}

/// 按 `CommandLineToArgvW` 的规则给单个参数加引号。
///
/// 这几个值来自本机管理员自己的命令行，正常只有主机名/地址/Base64/数字，但密码可能是
/// 任意字符串；引号必须转义，否则 argv 会错位、子进程会拿不到（或篡改）后面的密码。
/// 反斜杠只在紧跟引号时才有特殊含义，这里产生的转义序列是 `\"`，不额外处理反斜杠。
fn quote_arg(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\\\""))
}


/// 以 SYSTEM 身份启动自身副本，**优先放在控制台会话**。
///
/// # 为什么优先控制台会话
///
/// 现场使用方式是「在 RDP 会话里启动 SOS → 退出 RDP → 从控制端连接」。
/// 退出后该会话变成 `WTSDisconnected`，Windows **不再为它合成桌面**，
/// 任何抓屏 API 都拿不到像素（现场日志：`E_ACCESSDENIED` 连续 30 秒）。
/// 控制台会话则始终绑定物理显示输出，即使停在登录界面也在合成画面。
///
/// `global_namespace`：共享内存/命名事件是否在 `Global\` 命名空间里。
/// 若主进程没能启用 `SeCreateGlobalPrivilege`，就必须让子进程留在**同一会话**
/// 并使用会话内名字，因此要把它开关透传下去。
///
/// `inherit`：会话运行时配置（服务器/公钥/密码），见 [`SubProcessArgs`]。
pub fn launch_system_sub_process(
    debug: bool,
    global_namespace: bool,
    inherit: &SubProcessArgs,
) -> isize {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rustdesk-sos.exe".into());
        let mut args = String::from("--service");
        if debug {
            args.push_str(" --debug");
        }
        if !global_namespace {
            // 子进程据此把事件/共享内存名去掉 `Global\` 前缀（见 `crate::ipc::shmem::scoped_name`）
            args.push_str(" --no-global");
        }
        // 会话运行时在子进程里：服务器/公钥/密码必须与主进程一致。
        //
        // 密码在这里**现取**，不用 `inherit.password`：那是主进程启动时的快照，而用户
        // 可以从托盘「更换密码」。看门狗重启子进程时用的也是本函数，若照抄快照，
        // 重启后子进程会悄悄退回旧密码，而托盘还显示新密码 —— 用户念出去的密码失效。
        let live = SubProcessArgs {
            password: crate::app::config::get_current_password(),
            ..inherit.clone()
        };
        args.push_str(&live.to_cli());

        let cmd = format!("\"{}\" {}", exe, args);
        log::info!(
            "Starting SYSTEM sub-process (global_namespace={}): {}",
            global_namespace,
            cmd
        );

        let cmd_wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let mut winlogon_session = 0u32;
        let mut winlogon_pid = 0u32;
        let mut console_session = 0u32;
        let handle = unsafe {
            SosRunAsSystemInSession1(
                cmd_wide.as_ptr(),
                // 只有用 `Global\` 命名时子进程才能跨会话连上 IPC；否则必须同会话
                if global_namespace { 1 } else { 0 },
                &mut winlogon_session,
                &mut winlogon_pid,
                &mut console_session,
            )
        };
        if handle != 0 {
            log::info!(
                "SYSTEM sub-process created via CreateProcessWithTokenW, handle=0x{:x} \
                 winlogon_pid={} session={} console_session={} (main {})",
                handle,
                winlogon_pid,
                winlogon_session,
                console_session,
                crate::capture::uac::desktop_state()
            );
            if global_namespace && winlogon_session != console_session {
                log::warn!(
                    "[SESSION] console session {} unavailable, sub-process runs in session {} — \
                     its screen may differ from the console display",
                    console_session,
                    winlogon_session
                );
            } else if !global_namespace {
                log::warn!(
                    "[SESSION] cross-session IPC unavailable (Global\\ namespace not created), \
                     sub-process stays in session {} — if this session gets disconnected \
                     there will be no picture",
                    winlogon_session
                );
            }
            return handle;
        }
        log::error!("SosRunAsSystemInSession1 failed, fallback to run_as_system");
        match librustdesk::platform::run_as_system(&args) {
            Ok(()) => {
                log::info!("fallback run_as_system succeeded (no handle for monitor)");
                0
            }
            Err(e) => {
                log::error!("fallback also failed: {}", e);
                0
            }
        }
    }
    #[cfg(not(windows))]
    0
}
