//! 安全桌面（锁屏 / UAC）监听线程。
//!
//! 从 `app::run` 抽出：这段是全项目最容易踩坑的一处 —— 钩子只是加速器，
//! 必须保留有限超时轮询；`secure_desktop()` 检查的是**调用线程**的桌面，
//! 所以本线程永远不能调 `SetThreadDesktop`。详见各常量与下文注释。

/// 桌面切换钩子不可用时的轮询间隔。
///
/// `SosWaitForDesktopSwitch` 在钩子注册失败时会**立刻**返回 -1，
/// 调用方若直接在循环里重试就变成忙等 —— 实测这种状态下单个线程能吃掉
/// 整个核心（4 核机器上正好 25%），并且每轮还附带一次全进程快照。
const UAC_FALLBACK_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// watcher 线程等待桌面切换的**上限**。
///
/// 钩子（`EVENT_SYSTEM_DESKTOPSWITCH`）只作为「加速器」：事件到了立刻醒，
/// 没事件也必须每秒醒一次重新评估。
///
/// 现场日志证明只靠事件会失效：机器在 570s 左右锁屏，`video` 在
/// 583s 已经判定安全桌面，而 watcher 一直静默到 606s（客户端断开时才收到
/// 事件）—— 25 秒内 SYSTEM 采集从未启动，控制端全程黑屏。
///
/// 会话被锁 / RDP 断开后，本会话不再收到 WinEvent，这是可复现的行为，
/// 不是偶发丢事件。所以这里的上限是**必须**的，不能退回 `INFINITE`。
const SECURE_POLL_INTERVAL_MS: u32 = 1000;

/// 安全桌面监视线程。
///
/// 职责只剩两件：**判定**当前是否处于安全桌面（锁屏 / UAC），并据此设置
/// [`crate::video::set_uac_active`]（抑制 DXGI 重探与尺寸重查）。
///
/// 采集与编码现在同在 SYSTEM 子进程内，采集器由 `video` 的采集线程自己按
/// `desktop_changed()` 切桌面重建 —— 原来那套「主进程 SetEvent 通知子进程往 SHMEM
/// 写帧、再等 CAPTURE_READY_EVENT 首帧」的内核事件通信已随 SHMEM 中转一起删除：
/// 同一进程里两个线程不需要用命名事件对话，直接读一个 `AtomicBool` 就够了。
///
/// 判据与轮询上限的理由见 [`SECURE_POLL_INTERVAL_MS`] 的文档（必须有限超时，
/// 锁屏 / RDP 断开后本会话收不到任何 WinEvent）。
#[cfg(windows)]
pub fn spawn() {
    std::thread::spawn(move || {
        // 判据是 `crate::capture::uac::secure_desktop()`：
        // 1. 主判据 `desktop_changed()`（本线程桌面名 != 输入桌面名），
        //    与上游一致，锁屏与 UAC 一并覆盖；
        // 2. 兜底 `consent_running()`，也就是自建进程快照。上游这里写的是
        //    `cmd /C tasklist | findstr consent.exe` —— 每次要创建
        //    cmd.exe + tasklist.exe + findstr.exe 并等它们退出，实测单次
        //    205ms；快照版 1-3ms。
        //
        // 为什么这件事不只是"慢"：每次进程创建/销毁都会产生一次
        // 进程实例事件，系统上任何注册了 `Win32_Process` 变更通知的
        // 组件（杀毒、EDR、SCCM/Intune、OEM 管理软件）都会被唤醒，
        // 这些回调在 WmiPrvSE.exe 里执行。桌面切换事件在锁屏/解锁、
        // UAC 弹出、RDP 连接与断开时都会触发，反复拉进程会让
        // WmiPrvSE 的 CPU 占用明显抬头。
        //
        // 注意 `secure_desktop()` 检查的是**调用线程**的桌面，所以这个
        // 线程永远不能调用 `SetThreadDesktop`。
        let mut was_uac = crate::capture::uac::secure_desktop();
        // 钩子是否处于可用状态。诊断用的坑，但也是节流闸门：
        // 不可用时只打一条日志，之后退化成定时轮询。
        let mut hook_ok = true;

        if was_uac {
            log::info!(
                "[SECURE] 启动时已处于安全桌面 ({})",
                crate::capture::uac::desktop_state()
            );
            #[cfg(sos_vpx)]
            crate::video::set_uac_active(true);
        }

        loop {
            // **永远**用有限超时，不能再用 INFINITE。
            //
            // 钩子只是「加速器」，不能当唯一信号源。只靠事件会漏掉两种
            // 真实情况，而且都发生在最需要采集的时候：
            //
            // 1. 进程启动时就已经是安全桌面 —— 切换事件早就过去了；
            // 2. **会话被锁 / RDP 断开后，本会话不再收到任何 WinEvent**。
            //
            // 现场日志就是第 2 种：`video` 在 583s 已经判定
            // `secure desktop active = true`，而这里的钩子一直静默，
            // 直到 606s 客户端断开后才第一次触发。
            //
            // 代价：每秒一次 `desktop_changed()`（几个句柄操作）+ 最坏
            // 每秒一次进程快照（已限流到 1s）。远小于一次白跑的显示器枚举。
            let sw = unsafe { crate::app::system::SosWaitForDesktopSwitch(SECURE_POLL_INTERVAL_MS) };
            if sw < 0 {
                if hook_ok {
                    hook_ok = false;
                    log::error!(
                        "[UAC] 桌面切换钩子不可用，退化为 {:?} 定时轮询（安全桌面仍可检测）",
                        UAC_FALLBACK_POLL_INTERVAL
                    );
                }
                std::thread::sleep(UAC_FALLBACK_POLL_INTERVAL);
            } else if !hook_ok {
                hook_ok = true;
                log::info!("[UAC] 桌面切换钩子已恢复");
            }

            let uac = crate::capture::uac::secure_desktop();

            if uac && !was_uac {
                log::info!(
                    "[SECURE] 安全桌面激活（锁屏 / UAC）({})",
                    crate::capture::uac::desktop_state()
                );
                was_uac = true;
                // 只设标志：采集器切换由 `video` 的采集线程自己按 `desktop_changed()` 做，
                // 它才是真正持有采集器、需要切换桌面上下文的那个线程。
                #[cfg(sos_vpx)]
                crate::video::set_uac_active(true);
            } else if !uac && was_uac {
                log::info!(
                    "[SECURE] 安全桌面结束 ({})",
                    crate::capture::uac::desktop_state()
                );
                was_uac = false;
                #[cfg(sos_vpx)]
                crate::video::set_uac_active(false);
            }
        }
    });
}
