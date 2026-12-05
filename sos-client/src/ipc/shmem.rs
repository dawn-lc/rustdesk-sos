//! 跨会话内核对象命名。
//!
//! 原来这里还负责帧共享内存（`SosShmem`），架构反转后采集与编码同在 SYSTEM 子进程内，
//! 那条「子进程写帧、主进程读出来编码」的中转已删除，只剩命名规则：
//! 跨会话对象必须带 `Global\` 前缀，创建方缺 `SeCreateGlobalPrivilege` 时要能退回会话内命名。

use windows::Win32::Foundation::{CloseHandle, HANDLE};

/// 是否使用 `Global\` 命名空间（跨会话可见）。
///
/// 主进程创建成功后由后续的 `open_existing`（SYSTEM 子进程）复用同一名字。
/// 若创建时因缺少 `SeCreateGlobalPrivilege` 失败，会自动退回会话内命名空间，
/// 此时子进程必须留在同一会话 —— 由 `app::system` 侧读 [`uses_global_namespace`] 决定。
static USE_GLOBAL_NAMESPACE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// 当前共享内存是否在 `Global\` 命名空间里（即能否跨会话打开）。
pub fn uses_global_namespace() -> bool {
    USE_GLOBAL_NAMESPACE.load(std::sync::atomic::Ordering::Relaxed)
}

/// 由 `--service` 子进程根据命令行开关设定，保证两侧命名空间一致。
///
/// 主进程创建 SHMEM 时可能因缺少 `SeCreateGlobalPrivilege` 退回会话内名字；
/// 此时若子进程仍按 `Global\` 去打开就会全部失败，所以主进程用开关把
/// 实际策略传给子进程。
pub fn set_global_namespace(on: bool) {
    USE_GLOBAL_NAMESPACE.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// 按当前命名空间策略返回内核对象名（`Global\` 前缀的去留）。
pub fn scoped_name(name: &str) -> String {
    if uses_global_namespace() {
        name.to_string()
    } else {
        name.strip_prefix(r"Global\").unwrap_or(name).to_string()
    }
}

/// 启用 `SeCreateGlobalPrivilege`。
///
/// MSDN: <https://learn.microsoft.com/en-us/windows/win32/termserv/kernel-object-namespaces>
/// "The creation of a file-mapping object in the global namespace from a
///  session other than session zero is a privileged operation."
///
/// 管理员令牌里**持有**该特权但默认**未启用**，必须显式开一次。
/// SYSTEM 令牌里默认已启用，所以子进程侧只打开、不创建。
///
/// 返回是否成功启用（失败不影响同会话路径）。
///
/// 帧共享内存删除后仍保留：主进程创建 `Global\` 命名事件/管道之前调用它，
/// 与改造前「先启用特权、再建全局对象」的顺序保持一致，避免跨会话对象创建
/// 因权限不足静默失败。
#[cfg(windows)]
pub(crate) fn enable_create_global_privilege() -> bool {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Luid {
        low: u32,
        high: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct LuidAndAttributes {
        luid: Luid,
        attributes: u32,
    }
    #[repr(C)]
    struct TokenPrivileges {
        count: u32,
        privileges: [LuidAndAttributes; 1],
    }

    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn OpenProcessToken(process: isize, access: u32, token: *mut isize) -> i32;
        fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut Luid) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn AdjustTokenPrivileges(
            token: isize,
            disable_all: i32,
            new_state: *const TokenPrivileges,
            buffer_len: u32,
            prev_state: *mut TokenPrivileges,
            ret_len: *mut u32,
        ) -> i32;
        fn GetLastError() -> u32;
    }
    const TOKEN_ADJUST_PRIVILEGES: u32 = 0x0020;
    const TOKEN_QUERY: u32 = 0x0008;
    const SE_PRIVILEGE_ENABLED: u32 = 0x0002;
    /// `AdjustTokenPrivileges` 即使「部分特权没授予」也会返回成功，
    /// 必须再查 `GetLastError()` —— 见 MSDN 的说明。
    const ERROR_NOT_ALL_ASSIGNED: u32 = 1300;

    unsafe {
        let mut token: isize = 0;
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            log::warn!("[SHMEM] OpenProcessToken failed: {}", GetLastError());
            return false;
        }

        let name: Vec<u16> = "SeCreateGlobalPrivilege\0".encode_utf16().collect();
        let mut luid = Luid { low: 0, high: 0 };
        if LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) == 0 {
            log::warn!("[SHMEM] LookupPrivilegeValue failed: {}", GetLastError());
            let _ = CloseHandle(HANDLE(token as _));
            return false;
        }

        let tp = TokenPrivileges {
            count: 1,
            privileges: [LuidAndAttributes {
                luid,
                attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let ok =
            AdjustTokenPrivileges(token, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut());
        let err = GetLastError();
        let _ = CloseHandle(HANDLE(token as _));

        if ok == 0 || err == ERROR_NOT_ALL_ASSIGNED {
            log::warn!(
                "[SHMEM] SeCreateGlobalPrivilege not enabled (ok={} err={}), \
                 falling back to session-local names",
                ok,
                err
            );
            return false;
        }
        log::info!("[SHMEM] SeCreateGlobalPrivilege enabled");
        true
    }
}

#[cfg(not(windows))]
fn enable_create_global_privilege() -> bool {
    false
}
