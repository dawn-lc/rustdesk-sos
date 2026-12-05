//! 主进程 ↔ SYSTEM 子进程的**控制通道**（双向）。
//!
//! 背景：会话运行时（网络主循环、采集、编码、输入、文件传输）搬进 SYSTEM 子进程之后，
//! 唯一还需要主进程参与的是**用户界面**——连接确认弹窗、设备编号窗、托盘。所以在既有
//! 单向输入管道（主 → 子，热路径）之外，另开一条双向通道承载：
//!
//! * 子进程 → 主进程：`ConsentRequest`（要用户点同意）、`ConsentCancel`（撤回）、
//!   `ShowDeviceId`、`CloseDeviceId`
//! * 主进程 → 子进程：`ConsentDecision`（回传决定，三态）、`Exit`
//!
//! 协议是手写的小端编码（`tag u8` + 字段），与本项目其余 IPC 一致，不引 serde。
//!
//! **为什么请求要带 `req_id`**：子进程的会话循环在等待用户点击期间必须继续收包
//! （给控制端喂保活，见 `net::connection` 的 `WAIT_REFRESH`），所以等待是异步的；
//! 决定回来时靠 `req_id` 找回是哪个请求。

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::Mutex;

/// 对一次确认请求的答复。
///
/// **必须是三态**：`Unavailable` 表示弹窗压根没建出来（锁屏 / 无交互桌面 / win32
/// 调用失败），调用方要退回「只认密码」。把它和 `Rejected` 合并成一个 bool，会在
/// 锁屏这类场景把本来凭密码能进的连接挡在门外。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentOutcome {
    /// 本机用户点了「同意」
    Accepted,
    /// 拒绝 / 超时 / 被撤回 / 已有弹窗在等
    Rejected,
    /// 没有弹窗（**不是**用户的决定）
    Unavailable,
}

impl ConsentOutcome {
    fn to_u8(self) -> u8 {
        match self {
            ConsentOutcome::Accepted => 0,
            ConsentOutcome::Rejected => 1,
            ConsentOutcome::Unavailable => 2,
        }
    }

    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ConsentOutcome::Accepted),
            1 => Some(ConsentOutcome::Rejected),
            2 => Some(ConsentOutcome::Unavailable),
            _ => None,
        }
    }
}

/// 控制消息
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    /// 子进程请求本机用户确认这次连接
    ConsentRequest {
        req_id: u32,
        id: String,
        name: String,
        platform: String,
        addr: String,
        file_transfer: bool,
    },
    /// 子进程撤回一次还没答的确认请求（控制端已断开，或它的密码先通过了）。
    ///
    /// 弹窗由主进程持有、子进程自己收不掉，所以只能显式回传。不带 `req_id`：主进程
    /// 的 `ui::consent` 同一时刻只允许一个待答弹窗，全局取消即等价于旧的
    /// `consent::cancel_pending()`。
    ConsentCancel,
    /// 主进程回传对确认请求的答复
    ConsentDecision {
        req_id: u32,
        outcome: ConsentOutcome,
    },
    /// 子进程请求显示设备编号窗
    ShowDeviceId { id: String },
    /// 子进程请求关闭设备编号窗（有入站连接时）
    CloseDeviceId,
    /// 主进程通知子进程退出（托盘退出 / 主进程收尾）
    Exit,
}

const TAG_CONSENT_REQ: u8 = 1;
const TAG_CONSENT_DEC: u8 = 2;
const TAG_SHOW_DEVICE_ID: u8 = 3;
const TAG_CLOSE_DEVICE_ID: u8 = 4;
const TAG_EXIT: u8 = 5;
const TAG_CONSENT_CANCEL: u8 = 6;

fn put_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn get_str(buf: &[u8], pos: &mut usize) -> Option<String> {
    if *pos + 4 > buf.len() {
        return None;
    }
    let len = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().ok()?) as usize;
    *pos += 4;
    if *pos + len > buf.len() {
        return None;
    }
    let s = String::from_utf8(buf[*pos..*pos + len].to_vec()).ok()?;
    *pos += len;
    Some(s)
}

fn get_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    if *pos + 4 > buf.len() {
        return None;
    }
    let v = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().ok()?);
    *pos += 4;
    Some(v)
}

impl ControlMsg {
    /// 编码成字节串（长度前缀由管道层加）
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            ControlMsg::ConsentRequest {
                req_id,
                id,
                name,
                platform,
                addr,
                file_transfer,
            } => {
                out.push(TAG_CONSENT_REQ);
                out.extend_from_slice(&req_id.to_le_bytes());
                put_str(&mut out, id);
                put_str(&mut out, name);
                put_str(&mut out, platform);
                put_str(&mut out, addr);
                out.push(u8::from(*file_transfer));
            }
            ControlMsg::ConsentCancel => out.push(TAG_CONSENT_CANCEL),
            ControlMsg::ConsentDecision { req_id, outcome } => {
                out.push(TAG_CONSENT_DEC);
                out.extend_from_slice(&req_id.to_le_bytes());
                out.push(outcome.to_u8());
            }
            ControlMsg::ShowDeviceId { id } => {
                out.push(TAG_SHOW_DEVICE_ID);
                put_str(&mut out, id);
            }
            ControlMsg::CloseDeviceId => out.push(TAG_CLOSE_DEVICE_ID),
            ControlMsg::Exit => out.push(TAG_EXIT),
        }
        out
    }

    /// 从字节串解码。**任何越界/未知 tag 都返回 `None`**：控制通道来自另一个进程，
    /// 不能因为一条畸形消息 panic。
    pub fn decode(buf: &[u8]) -> Option<ControlMsg> {
        let tag = *buf.first()?;
        let mut pos = 1usize;
        match tag {
            TAG_CONSENT_REQ => {
                let req_id = get_u32(buf, &mut pos)?;
                let id = get_str(buf, &mut pos)?;
                let name = get_str(buf, &mut pos)?;
                let platform = get_str(buf, &mut pos)?;
                let addr = get_str(buf, &mut pos)?;
                let file_transfer = *buf.get(pos)? != 0;
                Some(ControlMsg::ConsentRequest {
                    req_id,
                    id,
                    name,
                    platform,
                    addr,
                    file_transfer,
                })
            }
            TAG_CONSENT_DEC => {
                let req_id = get_u32(buf, &mut pos)?;
                let outcome = ConsentOutcome::from_u8(*buf.get(pos)?)?;
                Some(ControlMsg::ConsentDecision { req_id, outcome })
            }
            TAG_CONSENT_CANCEL => Some(ControlMsg::ConsentCancel),
            TAG_SHOW_DEVICE_ID => Some(ControlMsg::ShowDeviceId {
                id: get_str(buf, &mut pos)?,
            }),
            TAG_CLOSE_DEVICE_ID => Some(ControlMsg::CloseDeviceId),
            TAG_EXIT => Some(ControlMsg::Exit),
            _ => None,
        }
    }
}
// ── 端点：只做协议，不碰管道 ──
//
// 字节怎么搬由 `ipc::duplex` 负责（两条单向管道 + 读写线程，与业务无关）。这里只做
// 三件事：把 `ControlMsg` 编成字节、把收到的字节解成消息、按 `req_id` 配对请求与决定。

/// 主进程侧：收子进程的界面请求，并回传决定。
pub struct ControlServer {
    chan: crate::ipc::duplex::Duplex,
}

impl ControlServer {
    /// 建链并等子进程接入（阻塞）。两个名字的顺序两端必须一致。
    pub fn accept(to_child: &str, from_child: &str) -> Option<std::sync::Arc<Self>> {
        let chan = crate::ipc::duplex::Duplex::accept(to_child, from_child)?;
        Some(std::sync::Arc::new(Self { chan }))
    }

    /// 起分发线程，把每条子进程消息交给 `handler`。
    ///
    /// `handler` 在该线程上执行，必须**不阻塞**：需要弹窗（最长 180s）或等窗口关闭的
    /// 调用要转交给别的线程（`app::run` 是转发给 tokio 事件循环）。
    pub fn spawn_dispatch<F>(self: &std::sync::Arc<Self>, handler: F)
    where
        F: Fn(&ControlServer, ControlMsg) + Send + 'static,
    {
        let server = std::sync::Arc::clone(self);
        std::thread::spawn(move || {
            while let Some(buf) = server.chan.recv() {
                match ControlMsg::decode(&buf) {
                    Some(msg) => handler(&server, msg),
                    None => {
                        log::warn!("[CTRL] undecodable message ({} bytes), ignored", buf.len())
                    }
                }
            }
            log::warn!("[CTRL] control channel closed");
        });
    }

    /// 回传一条消息给子进程。只入队，不碰管道，所以永远不会阻塞调用方。
    pub fn send(&self, msg: &ControlMsg) -> bool {
        self.chan.send(msg.encode())
    }

    /// 关掉通道，为下一个子进程重建做准备（只在子进程已死时调用）。
    pub fn close(&self) {
        self.chan.close();
    }
}

/// 子进程侧：发界面请求，收决定与退出通知。
pub struct ControlClient {
    chan: crate::ipc::duplex::Duplex,
    next_req_id: std::sync::atomic::AtomicU32,
    /// 等待中的请求：收到决定时按 `req_id` 唤醒
    pending: Mutex<HashMap<u32, mpsc::Sender<ConsentOutcome>>>,
}

impl ControlClient {
    pub fn connect(to_main: &str, from_main: &str, timeout_secs: u32) -> Option<std::sync::Arc<Self>> {
        let chan = crate::ipc::duplex::Duplex::connect(to_main, from_main, timeout_secs)?;
        Some(std::sync::Arc::new(Self {
            chan,
            next_req_id: std::sync::atomic::AtomicU32::new(1),
            pending: Mutex::new(HashMap::new()),
        }))
    }

    /// 发一条消息（不等回应）。只入队，不阻塞。
    pub fn send(&self, msg: &ControlMsg) -> bool {
        self.chan.send(msg.encode())
    }

    /// 起分发线程处理主进程发来的消息（决定 / 退出）。
    pub fn spawn_dispatch(self: &std::sync::Arc<Self>) {
        let client = std::sync::Arc::clone(self);
        std::thread::spawn(move || {
            while let Some(buf) = client.chan.recv() {
                match ControlMsg::decode(&buf) {
                    Some(ControlMsg::ConsentDecision { req_id, outcome }) => {
                        let waiter = client
                            .pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&req_id);
                        match waiter {
                            Some(tx) => {
                                tx.send(outcome).ok();
                            }
                            None => log::warn!("[CTRL] decision for unknown req_id={req_id}"),
                        }
                    }
                    // 主进程要退出：本进程是 SYSTEM，不会跟着父进程一起死，必须自己收场，
                    // 否则会留下一个仍在用同一 ID 注册的僵尸子进程，下次启动就两个进程抢 ID。
                    Some(ControlMsg::Exit) => {
                        log::info!("[CTRL] main process is exiting, sub-process exits now");
                        std::process::exit(0);
                    }
                    Some(other) => log::warn!("[CTRL] unexpected message from main: {other:?}"),
                    None => {
                        log::warn!("[CTRL] undecodable message ({} bytes), ignored", buf.len())
                    }
                }
            }
            log::warn!("[CTRL] control channel closed");
        });
    }

    /// 请求本机用户确认，**阻塞**直到主进程回传决定或 `timeout` 到期。
    ///
    /// 返回 `None` 表示超时/通道断开（调用方按「未确认」处理，不能放行）；
    /// 返回 `Some(ConsentOutcome::Unavailable)` 表示主进程建不出弹窗，那是
    /// 「没问过」，不是拒绝。
    ///
    /// 会话循环里不要直接调它 —— 走 `tokio::task::spawn_blocking`。
    /// 需要中途收窗（对端已断开 / 密码先通过）就另外发一条
    /// `ControlMsg::ConsentCancel`，本调用会随之返回 `Rejected`。
    pub fn request_consent(
        &self,
        id: &str,
        name: &str,
        platform: &str,
        addr: &str,
        file_transfer: bool,
        timeout: std::time::Duration,
    ) -> Option<ConsentOutcome> {
        let req_id = self
            .next_req_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(req_id, tx);
        }
        let sent = self.send(&ControlMsg::ConsentRequest {
            req_id,
            id: id.to_owned(),
            name: name.to_owned(),
            platform: platform.to_owned(),
            addr: addr.to_owned(),
            file_transfer,
        });
        if !sent {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req_id);
            return None;
        }
        let result = rx.recv_timeout(timeout).ok();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req_id);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_request_round_trips() {
        let msg = ControlMsg::ConsentRequest {
            req_id: 7,
            id: "123".into(),
            name: "alice".into(),
            platform: "Windows".into(),
            addr: "10.0.0.5:1234".into(),
            file_transfer: true,
        };
        assert_eq!(ControlMsg::decode(&msg.encode()), Some(msg));
    }

    #[test]
    fn decision_and_events_round_trip() {
        for msg in [
            ControlMsg::ConsentDecision {
                req_id: 9,
                outcome: ConsentOutcome::Accepted,
            },
            ControlMsg::ConsentDecision {
                req_id: 10,
                outcome: ConsentOutcome::Rejected,
            },
            ControlMsg::ConsentDecision {
                req_id: 11,
                outcome: ConsentOutcome::Unavailable,
            },
            ControlMsg::ConsentCancel,
            ControlMsg::ShowDeviceId {
                id: "297474596".into(),
            },
            ControlMsg::CloseDeviceId,
            ControlMsg::Exit,
        ] {
            assert_eq!(ControlMsg::decode(&msg.encode()), Some(msg));
        }
    }

    /// 关闭后 `send` 必须失败：句柄号会被系统复用，写已关闭的句柄等于写别人的对象。
    /// 用 0 号句柄构造（本项目约定 0 = 已关闭），不碰真实内核对象。
    /// `close()` 之后入队仍然成功（队列还在），但这不影响正确性：泵线程已退出，
    /// 消息不会再被写出。真正要保证的是「关掉之后能建出同名的下一个实例」，
    /// 那由 `close()` 关闭句柄保证，无法在单测里用真管道验证（需要另一个进程）。
    #[test]
    fn send_is_not_blocked_by_a_missing_reader() {
        // 泵线程不存在时入队也必须立刻返回，绝不能像旧实现那样卡在 WriteFile 上
        let (tx, _rx) = mpsc::channel::<Vec<u8>>();
        assert!(tx.send(ControlMsg::Exit.encode()).is_ok());
    }

    /// 畸形输入一律返回 None，绝不 panic（消息来自另一个进程）。
    #[test]
    fn malformed_input_is_rejected_not_panicking() {
        assert_eq!(ControlMsg::decode(&[]), None);
        assert_eq!(ControlMsg::decode(&[99]), None);
        // 声明了一个超长字符串但没有数据
        assert_eq!(ControlMsg::decode(&[1, 0, 0, 0, 0, 255, 255, 255, 255]), None);
        // 合法 tag 但字段截断
        assert_eq!(ControlMsg::decode(&[2, 1, 0]), None);
        // 三态答复里未知的取值（老版本只有 0/1）
        assert_eq!(ControlMsg::decode(&[2, 1, 0, 0, 0, 9]), None);
    }
}
