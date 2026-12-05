//! 采集器构建模块。
//!
//! 只负责「在当前桌面建出一个可用采集器」：DXGI 优先，失败逐档回退到 GDI。
//! 帧的去向由调用方（`video` 的采集线程）决定 —— 采集与编码同在 SYSTEM 子进程内，
//! 原来那条「GDI 抓屏写 SHMEM 供主进程读取」的中转链路已随架构反转删除。

pub mod display;
#[cfg(sos_vpx)]
pub mod dxgi;
pub mod gdi;
pub mod uac;

#[cfg(windows)]
extern "C" {
    fn SosSwitchToInputDesktop() -> i32;
}

/// 把**调用线程**切到当前输入桌面（安全桌面期间就是 Winlogon）。
///
/// `SetThreadDesktop` 是线程级且不可逆，哪个线程要抓安全桌面就得自己切；
/// 这里导出给 `video` 的采集线程复用，避免两个模块各声明一份 extern。
#[cfg(windows)]
pub(crate) fn switch_to_input_desktop() -> bool {
    unsafe { SosSwitchToInputDesktop() != 0 }
}

use scrap::{Capturer, TraitCapturer};
use std::sync::atomic::{AtomicBool, Ordering};

/// 一旦 DXGI 在安全桌面上被证伪，本次激活期间不再重试，直接走 GDI。
/// 安全桌面结束时（capture 暂停）复位，下次锁屏重新试一次。
static FORCE_GDI: AtomicBool = AtomicBool::new(false);

// 安全桌面上先试 DXGI 现在是**默认行为**，不再需要开关：
//
// 实测（2026-12-06，session 1 物理登录，锁屏 4 次）`SosSwitchToInputDesktop()` 切到
// Winlogon 之后，自建 DXGI 采集器能正常建立并在 107ms 内出首帧（1600x900），全程零
// 回退。此前「安全桌面上 DXGI 拿不到像素」的结论来自一个 `Disconnected` 会话
// （没有 framebuffer），被误当成了安全桌面的普遍属性。
//
// 仍保留 3 秒宽限期看门狗：别的机器/驱动上若确实出不了帧，会自动落到 GDI。

/// 在当前桌面（SYSTEM 子进程通常已切到 Winlogon）用自建 DXGI 采集器建一帧。
///
/// 返回 `Some` 表示**已成功建起采集器**（不代表能出帧 —— 出帧与否由调用方的
/// 宽限期看门狗判定）；`None` 表示这条桌面根本建不起来，直接回 GDI。
fn dxgi_on_current_desktop() -> Option<(Box<dyn TraitCapturer>, usize, usize, bool)> {
    // 只认枚举得到的主显示器名：安全桌面上 `Display::all()` 常为空，
    // 那就没法定位 output，交给 GDI 的 `CreateDCW(L"DISPLAY")` 更可靠。
    let displays = scrap::Display::all().ok()?;
    let display = displays.into_iter().next()?;
    let name = display.name();
    let dw = display.width() as usize;
    let dh = display.height() as usize;
    drop(display);
    if name.is_empty() {
        log::info!("[CAP] DXGI probe skipped: display name unknown");
        return None;
    }
    match crate::capture::dxgi::create(&name) {
        Ok(cap) => {
            log::info!("[CAP] DXGI capturer created on {} ({}x{})", name, dw, dh);
            Some((Box::new(cap), dw, dh, true))
        }
        Err(e) => {
            log::info!("[CAP] DXGI create failed on {}: {}", name, e);
            None
        }
    }
}

/// 在当前线程所在桌面上建采集器，供 `video` 在**枚举不到显示器**时复用（安全桌面）。
///
/// 复用的理由：采集器选择策略（DXGI 优先 / GDI 兜底 / `FORCE_GDI` 判定）必须
/// 全进程唯一。同一次安全桌面里，一处已经证明 DXGI 出不了帧，另一处不该再撞一次；
/// 在 `video` 里另写一套降级就会产生两套判定、两次探测。
pub(crate) fn build_on_current_desktop(
) -> Result<(Box<dyn TraitCapturer>, usize, usize, bool), String> {
    // 先试 DXGI：实测安全桌面上它能正常出帧（见文件顶部说明），比 GDI 省掉
    // `BitBlt` 每帧 7-8ms 的 win32k 往返。一旦本次激活期间被证伪（宽限期内无帧），
    // FORCE_GDI 置位后不再重试，直到安全桌面结束。
    if !FORCE_GDI.load(Ordering::Relaxed) {
        match dxgi_on_current_desktop() {
            Some(found) => return Ok(found),
            None => {
                FORCE_GDI.store(true, Ordering::Relaxed);
                log::warn!("[CAP] DXGI unavailable on this desktop, falling back to GDI");
            }
        }
    }

    match scrap::Display::all() {
        Ok(mut displays) if !displays.is_empty() => {
            let display = displays.remove(0);
            let dw = display.width() as usize;
            let dh = display.height() as usize;
            match Capturer::new(display) {
                Ok(mut c) => {
                    if c.set_gdi() {
                        log::info!("[CAP] Capturer ready (scrap GDI) {}x{}", dw, dh);
                        return Ok((Box::new(c), dw, dh, false));
                    }
                    log::warn!("[CAP] scrap set_gdi() failed, falling back to primary");
                }
                Err(e) => log::warn!("[CAP] scrap Capturer::new failed ({:?}), falling back", e),
            }
        }
        // 安全桌面：`EnumDisplayDevicesW` / `EnumDisplaySettingsExW` 拿不到设备
        Ok(_) => {}
        Err(e) => log::warn!("[CAP] Display::all() failed: {}", e),
    }

    let (cap, w, h) =
        crate::capture::gdi::primary().map_err(|e| format!("gdi primary failed: {}", e))?;
    log::info!("[CAP] Capturer ready (GDI primary) {}x{}", w, h);
    Ok((cap, w, h, false))
}
