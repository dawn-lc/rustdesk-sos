//! 文件剪贴板（cliprdr / OLE）的**用户会话侧**宿主。
//!
//! 为什么在���进程：OLE 剪贴板上下文与 cliprdr C 引擎都必须跑在**用户身份**的进程里。
//! 实测结论（2026-12-07）：SYSTEM 子进程读交互桌面剪贴板 3/3 失败，文本剪贴板因此
//! 已搬到主进程；文件剪贴板是同一个根因 —— 上游 Windows 的分工也是「SYSTEM 服务经
//! IPC 向用户会话进程索取」（`server/clipboard_service.rs` 的 `is_server() && is_root()`
//! 分支 ↔ CM 侧 `check_clipboard_cm()`）。
//!
//! 数据形状：`Cliprdr` 协议全部内联（`bytes format_data` / `bytes requested_data`），
//! 没有 raw 帧，所以整条 `Message` 序列化后走控制通道即可，不需要额外二进制通道。

use hbb_common::protobuf::Message as _;

/// 启用 OLE 剪贴板上下文（幂等）。必须早于任何 `open`。
pub fn enable_engine() {
    clipboard::ContextSend::enable(true);
    if clipboard::ContextSend::is_enabled() {
        log::info!("[CLIP] cliprdr OLE engine ready in the main process");
    } else {
        log::warn!("[CLIP] cliprdr OLE engine failed to initialize, file clipboard unavailable");
    }
}

/// 会话开始：按 `conn_id` 注册通道，并把 OLE 引擎产出的消息转发给子进程。
///
/// 引擎侧的接收端是「按 conn_id 取的单消费者通道」，所以这里起一个任务独占它；
/// 转发走控制通道的服务端（只入队，不阻塞）。
pub fn open(conn_id: i32) {
    let rx = clipboard::get_rx_cliprdr_server(conn_id);
    log::info!("[CLIP] cliprdr channel open for conn #{conn_id}");
    tokio::spawn(async move {
        let mut guard = rx.lock().await;
        while let Some(clip) = guard.recv().await {
            let msg = librustdesk::clipboard_file::clip_2_msg(clip);
            match msg.write_to_bytes() {
                Ok(bytes) => {
                    if let Some(server) = super::run::control_server() {
                        server.send(&crate::ipc::control::ControlMsg::CliprdrFromHost { data: bytes });
                    }
                }
                Err(e) => log::warn!("[CLIP] cannot serialize cliprdr: {e}"),
            }
        }
    });
}

/// 会话结束：摘掉该连接的通道。
pub fn close(conn_id: i32) {
    clipboard::remove_channel_by_conn_id(conn_id);
    log::info!("[CLIP] cliprdr channel closed for conn #{conn_id}");
}

/// 控制端发来的 cliprdr 消息 → 喂给 OLE 引擎。
///
/// 在独立线程执行：`ContextSend::proc` 会去 C 引擎里走一趟，不能占用 tokio 事件循环。
pub fn apply_from_child(conn_id: i32, data: &[u8]) {
    let data = data.to_vec();
    std::thread::spawn(move || {
        let msg = match base::protos::message::Message::parse_from_bytes(&data) {
            Ok(m) => m,
            Err(e) => {
                log::warn!("[CLIP] undecodable cliprdr from sub-process: {e}");
                return;
            }
        };
        if !msg.has_cliprdr() {
            return;
        }
        let Some(clip) = librustdesk::clipboard_file::msg_2_clip(msg.cliprdr().clone()) else {
            return;
        };
        if let Err(e) = clipboard::ContextSend::proc(|context| {
            context.server_clip_file(conn_id, clip).map_err(|e| e.into())
        }) {
            log::warn!("[CLIP] cliprdr apply failed for conn #{conn_id}: {e}");
        }
    });
}
