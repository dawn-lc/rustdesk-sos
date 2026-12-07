//! 命名管道工具模块

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

const INVALID_HANDLE_VALUE: isize = -1;

// ── raw FFI ──

#[repr(C)]
struct SecurityAttributes {
    n_length: u32,
    lp_security_descriptor: *mut u8,
    b_inherit_handle: i32,
}

extern "system" {
    fn CreateNamedPipeW(
        p: *const u16,
        open: u32,
        mode: u32,
        max: u32,
        ob: u32,
        ib: u32,
        t: u32,
        sa: *const SecurityAttributes,
    ) -> isize;
    fn ConnectNamedPipe(h: isize, ol: *const u8) -> i32;
    fn CreateFileW(n: *const u16, a: u32, s: u32, sa: *const u8, c: u32, f: u32, t: isize)
        -> isize;
    fn ReadFile(h: isize, b: *mut u8, n: u32, r: *mut u32, ol: *const u8) -> i32;
    fn WriteFile(h: isize, b: *const u8, n: u32, w: *mut u32, ol: *const u8) -> i32;
    fn CloseHandle(h: isize) -> i32;
    fn GetLastError() -> u32;
    fn SetNamedPipeHandleState(
        h: isize,
        mode: *const u32,
        max_collection: *const u32,
        collect_data_timeout: *const u32,
    ) -> i32;
    fn GetNamedPipeServerProcessId(h: isize, pid: *mut u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
    fn QueryFullProcessImageNameW(h: isize, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
}

// SDDL 解析在 advapi32，不在默认链接的 kernel32 里，必须显式声明。
#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        s: *const u16,
        rev: u32,
        sd: *mut *mut u8,
        size: *mut u32,
    ) -> i32;
}

pub const PIPE_ACCESS_OUTBOUND: u32 = 2;
/// 只读方向：主进程接收子进程请求。
pub const PIPE_ACCESS_INBOUND: u32 = 1;

const PIPE_TYPE_MESSAGE: u32 = 4;
const PIPE_READMODE_MESSAGE: u32 = 2;
/// 字节读模式：`ReadFile` 按请求长度返回，不等整条消息。上层用「4 字节长度前缀」
/// 自己分帧，消息模式下小缓冲读大消息会 ERROR_MORE_DATA（实机 2026-12-06 因此刚建链就断）。
const PIPE_READMODE_BYTE: u32 = 0;
const PIPE_WAIT: u32 = 0;

/// `dwOpenMode` 标志：声明自己必须是同名管道的**第一个**实例。
/// 第二个 server 用同一个名字创建会直接失败（ERROR_ACCESS_DENIED），
/// 而不是静默地再开一个实例、把客户端从原有实例那里抢走。
///
/// 之前用的是 `PIPE_UNLIMITED_INSTANCES`（255），两个 rustdesk-sos 实例
/// 可以同时创建 `\\.\pipe\input` 而谁都不报错，各自的 SYSTEM 子进程
/// 各接一半客户端，最终互相把对方踢掉。
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
/// `dwPipeMode` 标志：拒绝**远端**客户端。
///
/// 不设它时，同机之外的人可以经 SMB 走 `\\主机名\pipe\名字` 连接到这条管道；
/// 而我们的控制通道不做任何消息认证，能连上就等于能伪造「用户已同意」。
/// 两端都是本机进程，没有任何理由允许远端接入。
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;

/// 单实例管道的最大实例数（配合上面的标志）。
const PIPE_SINGLE_INSTANCE: u32 = 1;

/// 建管道失败时的重试次数与间隔。
/// 看门狗重建管道时，上一轮的服务线程可能还没走到 `CloseHandle`，
/// 此时 FIRST_PIPE_INSTANCE 会让创建失败；短暂重试即可恢复。
const PIPE_CREATE_RETRY: u32 = 50;
const PIPE_CREATE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);
pub const GENERIC_READ: u32 = 0x8000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const ERROR_PIPE_CONNECTED: u32 = 535;


/// 管道 DACL：只给 **SYSTEM** 与 **内置管理员** 完全访问。
///
/// 不显式指定时用的是「创建者令牌的默认 DACL」，其中包含创建者用户本身的 SID ——
/// 于是同一个用户在**中完整性**下跑的任何程序都能打开这条管道。
/// 那意味着：读走确认请求里的对端信息、读到控制通道里的剪贴板内容（可能含密码）、
/// 甚至伪造「用户已同意」来绕过本机点按确认。
///
/// 主进程强制以管理员运行（`run::run` 里非管理员直接退出），子进程是 SYSTEM，
/// 所以收紧到这两个 SID 不影响任何正常路径。
const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)";

/// 安全描述符只建一次并常驻：它不可变，且每条管道都要用同一个。
static PIPE_SD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

fn pipe_security_descriptor() -> *const u8 {
    let raw = PIPE_SD.get_or_init(|| {
        let sddl = to_wide(PIPE_SDDL);
        let mut sd: *mut u8 = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1, // SECURITY_DESCRIPTOR_REVISION
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            log::error!("[PIPE] cannot build the pipe DACL, falling back to the default");
            return 0;
        }
        sd as usize
    });
    *raw as *const u8
}

/// 构造创建管道用的 `SECURITY_ATTRIBUTES`。
///
/// **只返回值，别返回指向它的指针**：指针必须在调用者的栈帧里取，否则函数一返回就
/// 失效了（实测症状：`CreateNamedPipeW` 返回 998 `ERROR_NOACCESS`）。
fn pipe_security_attributes() -> SecurityAttributes {
    SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as u32,
        lp_security_descriptor: pipe_security_descriptor() as *mut u8,
        b_inherit_handle: 0,
    }
}

/// 取 `lpSecurityAttributes` 参数：描述符为空（SDDL 建失败）时退回 `NULL`（默认 DACL）。
fn sa_ptr(sa: &SecurityAttributes) -> *const SecurityAttributes {
    if sa.lp_security_descriptor.is_null() {
        std::ptr::null()
    } else {
        sa as *const SecurityAttributes
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 从管道读取一条完整消息（4B 长度 + payload）。失败返回 None（管道断开）。
pub unsafe fn read_message(handle: isize) -> Option<Vec<u8>> {
    let mut len = [0u8; 4];
    let mut read = 0u32;
    if ReadFile(handle, len.as_mut_ptr(), 4, &mut read, std::ptr::null()) == 0 || read != 4 {
        return None;
    }
    let pl = u32::from_le_bytes(len) as usize;
    if pl == 0 {
        return Some(Vec::new());
    }
    if pl > 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; pl];
    let mut total = 0usize;
    while total < pl {
        let mut chunk = 0u32;
        if ReadFile(
            handle,
            buf.as_mut_ptr().add(total),
            (pl - total) as u32,
            &mut chunk,
            std::ptr::null(),
        ) == 0
            || chunk == 0
        {
            return None;
        }
        total += chunk as usize;
    }
    Some(buf)
}

/// 连接成功后校验**服务端进程**就是我们自己的映像（防止「假主进程」）。
///
/// 管道名是固定的，同机任何进程都能抢先创建同名管道；`FILE_FLAG_FIRST_PIPE_INSTANCE`
/// 只保证创建之后别人抢不走，**不能**阻止别人先建。若攻击者先建好 `sos_control_to_sub`，
/// 主进程建管失败、SYSTEM 子进程却会连上攻击者的管道，然后被伪造的
/// `ConsentDecision(Accepted)` 绕过本机点按确认。
///
/// 这里只做映像名比对（主/子进程是同一个 exe），能挡住冒充者；DACL 收紧是另一道防线。
pub fn verify_pipe_server(handle: isize) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    unsafe {
        let mut pid = 0u32;
        if GetNamedPipeServerProcessId(handle, &mut pid) == 0 || pid == 0 {
            log::error!("[PIPE] cannot resolve the pipe server process, refusing the channel");
            return false;
        }
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc == 0 || proc == INVALID_HANDLE_VALUE {
            log::error!("[PIPE] cannot open the pipe server process {pid}, refusing the channel");
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(proc);
        if !ok {
            log::error!("[PIPE] cannot query the pipe server image, refusing the channel");
            return false;
        }
        let server = String::from_utf16_lossy(&buf[..len as usize]);
        let own = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let same = !own.is_empty() && server.eq_ignore_ascii_case(&own);
        if !same {
            log::error!("[PIPE] refusing the channel: server is not this executable ({server})");
        }
        same
    }
}

// ── 管道客户端 / 服务器 ──

/// 连接到命名管道（客户端），重试直到成功或超时。
/// `timeout_secs` 秒内每 100ms 尝试一次；成功返回句柄。
pub fn connect_pipe_client(name: &str, timeout_secs: u32) -> Option<isize> {
    let wide = to_wide(name);
    for _ in 0..timeout_secs * 10 {
        unsafe {
            let h = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            );
            if h != INVALID_HANDLE_VALUE {
                return Some(h);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// 创建命名管道服务器，返回 (发送端, 线程句柄)。
/// 后台线程 accept 一个客户端后，循环将 `Sender` 收到的数据写入管道。
/// 管道断开或 `Sender` 关闭时线程退出。
pub fn create_pipe_server(
    name: &str,
    access: u32,
) -> (
    std::sync::mpsc::Sender<Vec<u8>>,
    std::thread::JoinHandle<()>,
) {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let name = name.to_owned();
    let handle = std::thread::spawn(move || unsafe {
        let wide = to_wide(&name);
        let mut pipe = INVALID_HANDLE_VALUE;
        let mut attempt = 0u32;
        while attempt < PIPE_CREATE_RETRY {
            let sa = pipe_security_attributes();
            let sa_ptr = sa_ptr(&sa);
            pipe = CreateNamedPipeW(
                wide.as_ptr(),
                access | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE
                    | PIPE_READMODE_MESSAGE
                    | PIPE_WAIT
                    | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_SINGLE_INSTANCE,
                4096,
                4096,
                0,
                sa_ptr,
            );
            if pipe != INVALID_HANDLE_VALUE {
                break;
            }
            attempt += 1;
            if attempt < PIPE_CREATE_RETRY {
                std::thread::sleep(PIPE_CREATE_RETRY_DELAY);
            }
        }
        if pipe == INVALID_HANDLE_VALUE {
            // 坚持到这里失败，通常意味着**另一个实例**正占着这个名字。
            log::error!(
                "[PIPE] CreateNamedPipeW({name}) failed after {PIPE_CREATE_RETRY} tries: {} ({}ms)",
                GetLastError(),
                PIPE_CREATE_RETRY as u64 * PIPE_CREATE_RETRY_DELAY.as_millis() as u64
            );
            return;
        }
        log::info!("[PIPE] Server: {name}");
        if ConnectNamedPipe(pipe, std::ptr::null()) == 0 && GetLastError() != ERROR_PIPE_CONNECTED {
            CloseHandle(pipe);
            return;
        }
        log::info!("[PIPE] Client connected on {name}");
        while let Ok(data) = rx.recv() {
            if !send_pipe_message(pipe, &data) {
                break;
            }
        }
        CloseHandle(pipe);
    });
    (tx, handle)
}

/// 向管道写入一条消息（4B 长度前缀 + 数据体）。成功返回 true。
pub(crate) unsafe fn send_pipe_message(pipe: isize, data: &[u8]) -> bool {
    let mut packet = Vec::with_capacity(4 + data.len());
    packet.extend_from_slice(&(data.len() as u32).to_le_bytes());
    packet.extend_from_slice(data);
    let mut written = 0u32;
    WriteFile(
        pipe,
        packet.as_ptr(),
        packet.len() as u32,
        &mut written,
        std::ptr::null(),
    ) != 0
}

// ── 全局发送端（main → net::connection → pipe）─

static DOWN_TX: std::sync::RwLock<Option<std::sync::mpsc::Sender<Vec<u8>>>> =
    std::sync::RwLock::new(None);

pub fn set_down_tx(tx: std::sync::mpsc::Sender<Vec<u8>>) {
    *DOWN_TX.write().unwrap() = Some(tx);
}

pub fn try_send_input(msg: Vec<u8>) {
    if let Some(tx) = DOWN_TX.read().unwrap().as_ref() {
        tx.send(msg).ok();
    }
}

// ── 裸管道句柄（供 `ipc::duplex` 组装双工链路） ──


/// 只**创建**一条单向管道实例（不等待对端），返回裸句柄。
///
/// `access` 取 [`PIPE_ACCESS_INBOUND`]（本端只读）或 [`PIPE_ACCESS_OUTBOUND]
/// （本端只写）。
///
/// **为什么要把「创建」和「等待接入」分开**：双工链路由两条管道组成，如果先创建 A 并
/// 在那里等对端接入，而对端碰巧先去连 B，双方就死锁了（实机 2026-12-06：主进程建 A
/// 时阻塞，子进程连 B 时等不到实例，6 秒超时）。先把两条实例都建出来，再分别等接入，
/// 对端先连哪条都能成功。
pub fn create_pipe_instance(name: &str, access: u32) -> Option<isize> {
    let wide = to_wide(name);
    let mut pipe = INVALID_HANDLE_VALUE;
    let mut attempt = 0u32;
    while attempt < PIPE_CREATE_RETRY {
        unsafe {
                let sa = pipe_security_attributes();
                let sa_ptr = sa_ptr(&sa);
            pipe = CreateNamedPipeW(
                wide.as_ptr(),
                access | FILE_FLAG_FIRST_PIPE_INSTANCE,
                // 写侧保持 message（一次 WriteFile 是一条原子消息，不会交错），读侧必须用字节模式：
                // 上层 `read_message` 先读 4 字节长度前缀，消息模式下这个小缓冲读会报
                // ERROR_MORE_DATA，被它当成「管道断开」（实机 2026-12-06 因此刚建链就断）。
                PIPE_TYPE_MESSAGE
                    | PIPE_READMODE_BYTE
                    | PIPE_WAIT
                    | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_SINGLE_INSTANCE,
                4096,
                4096,
                0,
                sa_ptr,
            );
        }
        if pipe != INVALID_HANDLE_VALUE {
            break;
        }
        attempt += 1;
        if attempt < PIPE_CREATE_RETRY {
            std::thread::sleep(PIPE_CREATE_RETRY_DELAY);
        }
    }
    if pipe == INVALID_HANDLE_VALUE {
        log::error!("[PIPE] CreateNamedPipeW({name}) failed after retries");
        return None;
    }
    Some(pipe)
}

/// 等对端接入一个已创建的管道实例（可阻塞）。失败返回 false。
pub fn accept_pipe_instance(pipe: isize) -> bool {
    unsafe {
        if ConnectNamedPipe(pipe, std::ptr::null()) == 0 {
            // 实例建好之后对端抢先连上了，`ConnectNamedPipe` 就会返回这个错误 —— 那是成功。
            return GetLastError() == ERROR_PIPE_CONNECTED;
        }
    }
    true
}



/// 连到对端已建好的单向管道，返回裸句柄。
///
/// `access` 取 [`GENERIC_READ`]（读对端写的）或 [`GENERIC_WRITE`]（写给对端）。
pub fn connect_pipe_handle(name: &str, access: u32, timeout_secs: u32) -> Option<isize> {
    let wide = to_wide(name);
    for _ in 0..timeout_secs * 10 {
        unsafe {
            let h = CreateFileW(
                wide.as_ptr(),
                access,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            );
            if h != INVALID_HANDLE_VALUE {
                return Some(h);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// 关闭一个管道句柄。调用方必须保证此后再也没有线程用它读写。
pub(crate) unsafe fn close_pipe_handle(handle: isize) {
    if handle != 0 && handle != INVALID_HANDLE_VALUE {
        CloseHandle(handle);
    }
}

/// 把管道句柄的读模式设为字节流。
///
/// 客户端 `CreateFileW` 拿到的句柄读模式不保证与服务器一致，所以读写双方都要显式设一次。
/// 为什么必须是字节模式：上层用「4 字节长度前缀 + 数据体」自己分帧，而消息模式下
/// 用小缓冲读大消息会返回 `ERROR_MORE_DATA`（实机 2026-12-06 因此让控制通道刚建好就断）。
pub(crate) unsafe fn set_pipe_read_mode_byte(handle: isize) -> bool {
    const PIPE_READMODE_BYTE: u32 = 0;
    let mode = PIPE_READMODE_BYTE;
    SetNamedPipeHandleState(
        handle,
        &mode,
        std::ptr::null(),
        std::ptr::null(),
    ) != 0
}

#[cfg(test)]
mod pipe_security_tests {
    use super::*;

    /// SDDL 必须能解析成安全描述符。解析失败会让我们静默退回默认 DACL ——
    /// 那样加固看起来「没报错」，实际完全没生效。
    #[test]
    fn sddl_builds_a_security_descriptor() {
        let sd = pipe_security_descriptor();
        assert!(!sd.is_null(), "SDDL 解析失败，DACL 会退回默认值");
    }

    /// 带 `SECURITY_ATTRIBUTES` 建管道必须成功。
    ///
    /// 这条测试钉住的是一个真实事故：`pipe_security_attributes()` 曾经返回指向**函数
    /// 自身栈帧**的指针，调用发起时那块内存已失效，`CreateNamedPipeW` 返回
    /// 998（`ERROR_NOACCESS`），表现为「管道名被占用」—— 与真实原因完全不符。
    #[test]
    fn creating_a_pipe_with_a_dacl_succeeds() {
        let name = format!("\\\\.\\pipe\\sos-test-dacl-{}", std::process::id());
        let wide = to_wide(&name);
        let sa = pipe_security_attributes();
        assert!(!sa.lp_security_descriptor.is_null());
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_SINGLE_INSTANCE,
                4096,
                4096,
                0,
                sa_ptr(&sa),
            )
        };
        let err = unsafe { GetLastError() };
        if handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(handle) };
        }
        assert_ne!(
            handle, INVALID_HANDLE_VALUE,
            "带 DACL 建管道失败，GetLastError={err}（998 表示 SECURITY_ATTRIBUTES 指针失效）"
        );
    }
}
