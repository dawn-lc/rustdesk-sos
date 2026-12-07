//! 全双工消息通道（两条单向命名管道拼成）。
//!
//! **与业务无关**：这里只搬 `Vec<u8>` 帧，不认识任何消息格式。主进程与子进程用的是
//! 同一份代码 —— 一侧 [`Duplex::accept`]（自己建两条管道并等对端接入），另一侧
//! [`Duplex::connect`]（连过去）。上层的 `ipc::control` 只负责编解码与请求应答配对。
//!
//! ## 为什么是两条单向管道，而不是一条双向的
//!
//! 同步命名管道句柄同一时刻只允许**一个**挂起的 I/O。若共用一条双工句柄，读线程长期
//! 阻塞在 `ReadFile` 上时，另一条线程的 `WriteFile` 会永远排不上队：
//!
//! * 子进程注册成功后要发「显示设备编号」，卡在写 ⇒ 会话循环再也处理不了 PunchHole，
//!   控制端连不上且日志没有任何记录；
//! * 主进程托盘退出要发 `Exit`，卡在写 ⇒ 进程退不掉。
//!
//! 拆成两条后，每个句柄只有一条线程、只走一个方向，阻塞读完全无害，也**不需要轮询**。
//!
//! ## 可移植性边界
//!
//! 平台差异只在本文件的 `open_pair` / [`Duplex::accept`] / [`Duplex::connect`] 里：
//! 换成 Unix `socketpair` 或本地 socket 只需要替换这三处的建链方式，`send` / `recv` /
//! `close` 的语义对上层不变。

use std::sync::mpsc;
use std::sync::Mutex;

use crate::ipc::pipe::{
    accept_pipe_instance, close_pipe_handle, connect_pipe_handle, create_pipe_instance,
    verify_pipe_server,
    set_pipe_read_mode_byte,
    read_message, send_pipe_message,
    GENERIC_READ, GENERIC_WRITE, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};

/// 一端已建立的全双工通道。
pub struct Duplex {
    /// 本端 → 对端。只入队，永不阻塞调用方；`close` 时 `take` 掉以让写线程退出。
    out: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    /// 对端 → 本端。读线程往里投，`recv` 取出。
    inbound: Mutex<mpsc::Receiver<Vec<u8>>>,
    /// 读写线程句柄：`close` 时 join，确保句柄释放后才允许重建同名管道。
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// 本端要写的管道名（重连时用不到，只用于日志与排障）
    to_peer_name: String,
}

/// 已创建、尚未接入的管道对。
///
/// 存在的意义：让调用方能把「建实例」（同步、可失败、用来决定是否继续启动）与
/// 「等接入」（阻塞）分成两步。
pub struct PendingDuplex {
    write_h: isize,
    read_h: isize,
    to_peer: String,
    from_peer: String,
}


impl Duplex {
    /// 主进程侧：自己创建两条管道，**阻塞**到对端全部接入。
    ///
    /// `to_peer` 是本端写入的那条（对端读），`from_peer` 是对端写入的那条（本端读）。
    /// 两端必须按同样的顺序命名与连接，否则会对不上。
    pub fn accept(to_peer: &str, from_peer: &str) -> Option<Self> {
        Self::accept_instances(Self::create_instances(to_peer, from_peer)?)
    }

    /// 只**创建**两条管道实例，不等待对端（不阻塞）。
    ///
    /// 单独拆出来的用途：主进程要在拉起 SYSTEM 子进程**之前**就知道管道能不能建起来。
    /// 管道名是固定的，若已有别的进程抢先占用（`FILE_FLAG_FIRST_PIPE_INSTANCE` 会让创建
    /// 失败），继续启动子进程就等于让子进程去连一个不受我们控制的「主进程」。
    pub fn create_instances(to_peer: &str, from_peer: &str) -> Option<PendingDuplex> {
        // 先把两条实例都建出来，再分别等接入：否则「先建 A 就等接入」而对方先去连 B
        // 会互相等待（实机 6 秒超时的死锁）。
        let write_h = create_pipe_instance(to_peer, PIPE_ACCESS_OUTBOUND)?;
        let read_h = create_pipe_instance(from_peer, PIPE_ACCESS_INBOUND).or_else(|| {
            unsafe { close_pipe_handle(write_h) };
            None
        })?;
        Some(PendingDuplex {
            write_h,
            read_h,
            to_peer: to_peer.to_owned(),
            from_peer: from_peer.to_owned(),
        })
    }

    /// 等待对端接入已创建的两条实例（阻塞），成功后拆成读写线程。
    pub fn accept_instances(pending: PendingDuplex) -> Option<Self> {
        let PendingDuplex {
            write_h,
            read_h,
            to_peer,
            from_peer,
        } = pending;
        // 两个实例都已存在，对端可以先连任意一条；这里阻塞到两条都接上为止。
        if !accept_pipe_instance(write_h) || !accept_pipe_instance(read_h) {
            unsafe {
                close_pipe_handle(write_h);
                close_pipe_handle(read_h);
            }
            log::error!("[DUPLEX] accept failed");
            return None;
        }
        // 读句柄显式设字节模式：上层用长度前缀自己分帧，消息模式下会读失败。
        if !unsafe { set_pipe_read_mode_byte(read_h) } {
            log::info!(
                "[DUPLEX] read handle left at its creation mode (already byte mode)"
            );
        }
        log::info!("[DUPLEX] accepted {to_peer} / {from_peer}");
        Some(Self::spawn(write_h, read_h, &to_peer))
    }


    /// 子进程侧：连到对端已建好的两条管道。
    pub fn connect(to_peer: &str, from_peer: &str, timeout_secs: u32) -> Option<Self> {
        let write_h = connect_pipe_handle(to_peer, GENERIC_WRITE, timeout_secs)?;
        let read_h = connect_pipe_handle(from_peer, GENERIC_READ, timeout_secs).or_else(|| {
            unsafe { close_pipe_handle(write_h) };
            None
        })?;
        // 连上之后先校验对端就是**我们自己这个可执行文件**：管道名固定，任何本机进程都能
        // 抢先创建同名管道，只靠 `FILE_FLAG_FIRST_PIPE_INSTANCE` 防不住「先建者」。
        if !verify_pipe_server(read_h) {
            unsafe {
                close_pipe_handle(write_h);
                close_pipe_handle(read_h);
            }
            return None;
        }
        // 客户端句柄的读模式不保证与服务器一致，显式设一次。
        if !unsafe { set_pipe_read_mode_byte(read_h) } {
            log::info!(
                "[DUPLEX] read handle left at its creation mode (already byte mode)"
            );
        }
        Some(Self::spawn(write_h, read_h, to_peer))
    }

    fn spawn(write_h: isize, read_h: isize, to_peer_name: &str) -> Self {
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();

        // 写线程：本端是这条句柄唯一的写者，所以 `WriteFile` 不会被挂起的读挡住。
        let writer = std::thread::spawn(move || {
            while let Ok(data) = out_rx.recv() {
                if !unsafe { send_pipe_message(write_h, &data) } {
                    log::warn!("[DUPLEX] write failed, writer exits");
                    break;
                }
            }
            unsafe { close_pipe_handle(write_h) };
        });

        // 读线程：本端是这条句柄唯一的读者，阻塞读不会妨碍任何人。
        let reader = std::thread::spawn(move || {
            while let Some(buf) = unsafe { read_message(read_h) } {
                if in_tx.send(buf).is_err() {
                    break;
                }
            }
            log::info!("[DUPLEX] peer closed the read channel");
            unsafe { close_pipe_handle(read_h) };
        });

        Self {
            out: Mutex::new(Some(out_tx)),
            inbound: Mutex::new(in_rx),
            workers: Mutex::new(vec![writer, reader]),
            to_peer_name: to_peer_name.to_owned(),
        }
    }

    /// 发一帧。只入队，**不会阻塞**；通道已关闭时返回 `false`。
    pub fn send(&self, data: Vec<u8>) -> bool {
        match self.out.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(tx) => tx.send(data).is_ok(),
            None => false,
        }
    }

    /// 阻塞收一帧。对端关闭后返回 `None`。
    pub fn recv(&self) -> Option<Vec<u8>> {
        self.inbound
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv()
            .ok()
    }

    /// 带超时收一帧。
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<Vec<u8>> {
        self.inbound
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(timeout)
            .ok()
    }

    /// 关闭通道并等两个工作线程收尾。
    ///
    /// **只在确认对端已死之后调**（看门狗重启路径）：读线程阻塞在 `ReadFile` 上，
    /// 对端还活着时它不会返回，`join` 就会一直等。命名管道是单实例的，旧实例
    /// 不释放就建不出同名的新实例，所以这里的顺序不能省。
    pub fn close(&self) {
        // 先丢掉发送端：写线程 `recv` 得到 Err 后退出并关闭写句柄。
        self.out.lock().unwrap_or_else(|e| e.into_inner()).take();
        let workers = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
        for w in workers {
            let _ = w.join();
        }
        log::info!("[DUPLEX] {} closed", self.to_peer_name);
    }
}

impl Drop for Duplex {
    fn drop(&mut self) {
        // 丢掉发送端让写线程自然退出；读句柄由读线程在返回时关闭。
        self.out.get_mut().unwrap_or_else(|e| e.into_inner()).take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 没建链时 `send` 必须立刻返回 false，绝不能阻塞或 panic。
    #[test]
    fn send_without_channel_is_refused() {
        let (tx, _rx) = mpsc::channel::<Vec<u8>>();
        drop(tx);
        let (tx2, rx2) = mpsc::channel::<Vec<u8>>();
        drop(tx2);
        let d = Duplex {
            out: Mutex::new(None),
            inbound: Mutex::new(rx2),
            workers: Mutex::new(Vec::new()),
            to_peer_name: String::from("test"),
        };
        assert!(!d.send(vec![1, 2, 3]));
    }
}
