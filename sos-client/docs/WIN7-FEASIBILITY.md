# Windows 7 可行性调研（2026-12-08）

> **这是调研报告，不是产品决定。** 结论是「当前构建在 Win7 上启动不了」，
> 以及「如果要做，需要动哪些地方」。放这里供后续研究，暂不进入 AGENTS 的文档索引
> （那份文件有字节预算，且本文不是改代码时必须遵守的规则）。

## 0. 结论速览

| 问题 | 答案 |
| --- | --- |
| 当前 `dist/rustdesk-sos.exe` 能在 Win7 跑吗 | **不能。** 加载阶段就失败，不是功能受限 |
| 卡在哪 | 工具链。`rust-toolchain.toml` 钉 Rust **1.96.1**，而 Rust **1.78 起** `*-pc-windows-*` 目标最低要求 **Windows 10** |
| 上游有「Win7 特供版」吗 | **没有单独的包。** 它让**标准构建**继续兼容 Win7：工具链钉在 **1.75** + 自家 Flutter 引擎 + 一批版本守卫 |
| 我们改成 1.75/1.77 就够了吗 | **不够。** 还要重编全部 C/C++ 静态依赖，并处理 `rust-version = "1.80"` 及依赖链 MSRV |
| 上游那套最难的部分对我们有影响吗 | **没有。** 那是 Flutter/Sciter UI 层的事，SOS 是纯 Win32 Rust，不用 Flutter 也不用 Sciter |
| 建议 | 先跑 §5 的可行性探针（只 `cargo check`，不写产品代码），拿到「有多少依赖挡路」这个数字再决定 |

---

## 1. 当前的硬证据：Win7 上会发生什么

分析对象：`sos-client/target/release/rustdesk-sos.exe`（30,274,560 字节，UPX 前的原件）。

### 1.1 静态导入里有两个 Win8+ 符号

| 导入 | 最低系统 | Win7 上的表现 |
| --- | --- | --- |
| `api-ms-win-core-synch-l1-2-0.dll`：`WaitOnAddress` / `WakeByAddress*` | **Windows 8** | Win7 没有这个 API Set DLL → 「计算机中丢失 …dll」，进程起不来 |
| `bcryptprimitives.dll`：`ProcessPrng` | **Windows 8** | Win7 有 DLL 但无该导出 → 「无法定位程序输入点」 |

（两条最低系统要求均来自微软官方文档的 “Minimum supported client” 字段，链接见 §7。）

关键点：**这两个是静态导入**，不是延迟加载。数据目录 `delay_import` 的 RVA 和大小都是 **0**，
所以加载器在进程启动时就要解析，没有任何「用到才加载」的余地。

这两个符号都来自 **Rust 标准库自己**（std 用 `WaitOnAddress` 实现同步原语、用 `ProcessPrng` 取随机数）。
也就是说：**用 1.77 及更早的 Rust 重编，它们会自然消失，不需要改一行我们的代码。**

### 1.2 不是 PE 头的问题

| 字段 | 值 | 说明 |
| --- | --- | --- |
| 子系统版本 | **6.0** | 低于 Win7 的 6.1，加载器的版本检查能过 |
| OS 版本字段 | 6.0 | 同上 |
| `CreateDXGIFactory1` / `D3D11CreateDevice` | 有 | Win7 都有（D3D11 需 Platform Update） |
| Win10+ 的 DPI API | **无** | 没有 `SetProcessDpiAwarenessContext` 之类 |

所以卡点非常集中：就是那两个同步/随机数符号。

### 1.3 就算解决了加载，运行时还缺什么

| 能力 | Win7 情况 | 影响 |
| --- | --- | --- |
| **DXGI Desktop Duplication** | Win8+ 功能。`capture::dxgi` 走 `IDXGIOutput5::DuplicateOutput1` | 建不出来 → 自动降级 GDI（`capture::FORCE_GDI` + `MIN_TIER` 逐档降级本来就是为这种场景设计的）。能出画面，但 CPU 更高、帧率更低 |
| 硬件编码（AMF/QSV/NVENC） | Win7 驱动基本不带现代 AMF/QSV 运行时 | 实际只有软件 VP9 |
| 其余（UAC/锁屏、剪贴板、输入注入、文件传输） | 都是 Vista/Win7 时代 API | 不受影响 |

---

## 2. 上游是「怎么实现的」—— 没有特供版，是让标准构建兼容 Win7

先把一个容易误解的点说清：**上游发布页上没有 Win7 专用包。**
1.5.4 的 Windows 资产只有 `x86_64.exe` / `x86_64.msi` / `aarch64.exe` / `aarch64.msi`，
外加一个标着 **(Legacy)** 的 `x86-sciter.exe`（32 位旧 UI）。

> 附带澄清：`build.py` 里那个 `rustdesk-{version}-win7-install.exe` 是**历史命名**，
> 它是 `libs/portable`（便携版自解压封装器）的产物，当年叫 “install.exe”；
> 今天 CI 里同一个东西叫 `rustdesk-<ver>-x86_64.exe`。不是 Win7 专用二进制。

它靠五套手段叠出来兼容性：

### 2.1 工具链钉在 Rust 1.75（根本前提）

```yaml
# .github/workflows/flutter-build.yml
RUST_VERSION: "1.75"   # https://github.com/rustdesk/rustdesk/discussions/7503
MAC_RUST_VERSION: "1.81"
```

提交 `28b376d2d`（2024-03-27）「**stick to rust 1.75 for win7/8**」：把各 job 的
`toolchain: stable` 全改成 `${{ env.RUST_VERSION }}`。

**为什么是 1.75**：Rust 1.78（2024-05）起，`*-pc-windows-*` 目标的最低系统提到 **Windows 10**，
对工具链和产物都生效（官方博客 <https://blog.rust-lang.org/2024/02/26/Windows-7/>）。
1.77 是最后一个还能出 Win7 兼容产物的稳定版。

注意两点：

- 它**没有**用 Tier 3 的 `x86_64-win7-windows-msvc` 目标（那需要 nightly + `-Z build-std`，维护贵）；
  我们实测 `rustup target add x86_64-win7-windows-msvc` 会报 `has no prebuilt artifacts available`。
- 注释里还记了第二条理由：「1.78 有 i128 ABI 变更，把我们的 sciter 版搞坏了」
  （引用 <https://blog.rust-lang.org/2024/03/30/i128-layout-update.html>）。

### 2.2 UI 层：Flutter 按住版本 + 自家引擎 + 软件渲染（上游最重的一块）

| 手段 | 实现 |
| --- | --- |
| **Flutter 不升级** | `FLUTTER_VERSION: "3.24.5"`。注释：「Every other platform … stays on FLUTTER_VERSION (3.24.5) **until Windows 7 support is restored** after the upstream-wide Flutter bump」。只有 arm64 / macOS-arm 用 3.44 |
| **自己编 Flutter 引擎** | 提交 `b91b49229`「enable our engine to fix dart supporting win7」：从 `github.com/rustdesk/engine` 下 `windows-x64-release.zip`（sha256 钉死 `ec8cabf3…`）覆盖 Flutter 自带引擎缓存 —— 因为官方引擎新版已丢 Win7 |
| **Win7 默认软件渲染** | 提交 `773b9d664`「win7 uses soft rendering by default」：`use_texture_render()` 在 `!is_win_10_or_greater()` 时返回 false。commit message 写明原因：**Win7 虚拟机用纹理渲染会黑屏** |
| **32 位 Sciter 旧 UI 线** | `build-for-windows-sciter` job，`i686-pc-windows-msvc`，另需 nightly（`abi_thiscall`）。提交 `9f12f96ab`「ignore external resources for sciter version (Win7)」 |

**这一整块对 SOS 完全不适用** —— 我们没有 Flutter，也没有 Sciter。

### 2.3 代码层：`is_win_10_or_greater()` 守卫

上游在 `platform/windows.cc` 里包了 `IsWindows10OrGreater()`，当前 6 处在用：

| 位置 | Win7 上的降级 |
| --- | --- |
| `windows.rs` `bootstrap()` | **只在 Win10+ 调 `set_safe_load_dll()`**（`LoadLibraryEx` + `LOAD_LIBRARY_SEARCH_SYSTEM32` 需要 KB2533623 补丁）；更老系统走裸 `LoadLibraryA` |
| `windows.rs` `nt_terminate_process` | 同上，`LoadLibraryExA` → `LoadLibraryA` 回退（这就是 `d84b26a9c`「1.3.8 在 win7 sp1 上跑不起来」的修法） |
| `core_main.rs` | 远程打印机安装/卸载 → 直接 `log::error!("Win10 or greater required!")` |
| `ui_interface.rs` | 纹理渲染默认值 = `is_win_10_or_greater()` |
| `server/connection.rs:5282` | 白板 / 显示光标类特性 → 提示 `Windows 10 or greater is required.` |
| `installer_shell.rs` | `WIN7_SHELL_EXECUTE_MAX_PARAMETER_CHARS = 2048`（Win7 的 ShellExecute 参数上限，新版 32767） |

### 2.4 已知的 Win7 行为差异

- **会话锁屏标志反转**：`platform/windows.rs`
  `reversed = !is_windows_version_or_greater(6, 2, 0, 0, 0)` —— Win7 / Server 2008 R2 的
  `WTSINFOEX_LEVEL1` 把 LOCK/UNLOCK 报反了。
- **音频没有系统回环**：Win7 上 loopback 不可用，只有麦克风输入；代码注释明确「为了保留
  Win7 输入采集，接受某个调度风险，不引入独立 legacy notifier」。
- **便携封装器 stdio**：`libs/portable` 在 Win7 上从 cmd 启动时用 `Stdio::null()` 而非 `inherit()`
  （会报 invalid handle）；版本判断用 `RtlGetVersion` 而**不是** `GetVersionEx`（后者会撒谎）。
- **虚拟显示器驱动**：`libs/virtual_display/dylib/README.md` 另有 `### win7` 一节（支持有限）。

---

## 3. SOS 与上游的差异：我们少了一整块，但多了一个硬障碍

### 3.1 好消息：上游最难的部分与我们无关

Flutter 引擎自编译、Flutter 版本按住、纹理渲染回退、Sciter 32 位线 —— **全部不需要**。
SOS 是纯 Win32 Rust，UI 是托盘 + 两个 Win32 窗口。

而且上游那些 `is_win_10_or_greater()` 守卫，我们通过 `librustdesk` **已经继承**了。

### 3.2 坏消息：工具链 + 依赖链

| 障碍 | 现状 | 要做什么 |
| --- | --- | --- |
| Rust 版本 | `rust-toolchain.toml` 钉 **1.96.1** | 降到 **≤1.77**（或 nightly + `-Z build-std` 走 Tier 3） |
| MSRV 声明 | `sos-client/Cargo.toml` 写 **`rust-version = "1.80"`**，注释说明是被 build.rs 的 `cargo::rustc-check-cfg` 逼出来的（1.80+ 才支持） | 改回 `cargo:rustc-check-cfg` 存在性判断或降级写法 |
| C/C++ 静态依赖 | FFmpeg / libvpx / aom / libyuv / opus（vcpkg `x64-windows-static`，MSVC 14.51 + Win10 SDK）、`vendor/hwcodec`、WebRTC 栈 | 全部按 Win7 的 API 目标重编；这一步是**工作量和风险的主要来源** |
| 属性宏/依赖 MSRV | 未审计 | 需要逐个核对依赖是否支持 1.77；不支持的要么降版本、要么打补丁 |

### 3.3 我们自己的代码需要改什么

**几乎不用改。**

- 那两个 Win8+ 导入来自 Rust std → 换 1.77 自然消失；
- DXGI duplication 是 Win8+，但 `MIN_TIER` 降级链会自动转 GDI（设计如此，不动）；
- `app::cpu` 用 `GetSystemTimes`（Win2003+）、剪贴板用 OLE、管道用 `CreateNamedPipeW` —— 都是老 API；
- 唯一要确认的是 SOS 新增代码里有没有 Win8+ 调用，本次静态导入分析显示：没有。

---

## 4. 工作量与风险判断

| 阶段 | 内容 | 估时 | 风险 |
| --- | --- | --- | --- |
| A. 可行性探针 | 切 1.77，只跑 `cargo check`，看多少依赖挡路 | 0.5 小时 | 低。这一步就能判「可行/不可行」 |
| B. 依赖降级 | 逐个处理挡路的 crate（降版本 / 打补丁 / 上游催 MSRV） | 取决于 A 的数字 | **高**，可能无解 |
| C. 静态库重编 | vcpkg 三元组 + FFmpeg/hwcodec/WebRTC 按 Win7 目标重编 | 1-2 天（含踩坑） | 中高，隐性坑多 |
| D. 实机验证 | Win7 SP1 真机/虚拟机跑通采集、输入、剪贴板、文件传输 | 1 天+ | 中。GDI 采集性能需实测 |

**我的判断**：技术上可行（上游证明了 1.75 + 版本守卫这条路走得通），但 B 阶段的结果决定一切，
而 Win7 已 2020 年 EOL、无安全更新 —— 受控端跑在没补丁的系统上本身就是风险，需要业务侧先确认必要性
（机器数量、分辨率、是否要求 30fps）。

---

## 5. 可行性探针（建议在独立分支做，不动产品代码）

```powershell
# 1. 只在工作区改工具链，不提交
#    sos-client/rust-toolchain.toml: channel = "1.77.0"
#    sos-client/Cargo.toml:        rust-version = "1.77"
# 2. 让 rustup 装上并只做类型检查（不链接、不需要静态库）
cd d:\code\rustdesk\sos-client
rustup toolchain install 1.77.0
cargo +1.77.0 check --lib 2>&1 | Select-String "error|requires rustc" | Select-Object -First 40
```

判据：错误里出现多少个 `package X requires rustc 1.8x` —— 那就是 B 阶段的清单长度。
如果集中在少数几个可控 crate（比如可以 `cargo update --precise` 退回老版本），则可行；
如果卡在 WebRTC / windows-rs / tokio 这类核心依赖上，基本就不可行。

---

## 6. 附录：证据复现脚本

### 6.1 看 PE 头的最低系统与导入 DLL

```python
import struct
path = r'D:\code\rustdesk\sos-client\target\release\rustdesk-sos.exe'
data = open(path, 'rb').read()
e = struct.unpack_from('<I', data, 0x3C)[0]
optsz = struct.unpack_from('<H', data, e+20)[0]
opt = e + 24
print('子系统版本 :', struct.unpack_from('<HH', data, opt+48))
print('OS 版本字段:', struct.unpack_from('<HH', data, opt+40))
nsec = struct.unpack_from('<H', data, e+6)[0]
sect = opt + optsz
secs = []
for i in range(nsec):
    o = sect + i*40
    vsize, vaddr, rawsize, rawptr = struct.unpack_from('<IIII', data, o+8)
    secs.append((vaddr, vsize, rawptr, rawsize))
def rva2off(rva):
    for vaddr, vsize, rawptr, rawsize in secs:
        if vaddr <= rva < vaddr + max(vsize, rawsize):
            return rawptr + (rva - vaddr)
dd = opt + 112
imp_rva, _ = struct.unpack_from('<II', data, dd + 8)
off = rva2off(imp_rva)
while True:
    entry = data[off:off+20]
    if len(entry) < 20 or entry == b'\0'*20: break
    oft, ts, fwd, name_rva, ft = struct.unpack_from('<IIIII', entry)
    no = rva2off(name_rva); end = data.index(b'\0', no)
    print(' ', data[no:end].decode('ascii', 'replace'))
    off += 20
```

### 6.2 确认这些是静态导入（不是延迟加载）

```python
# 同一个 data 变量；delay_import 是第 14 个数据目录（索引 13）
for i in (1, 13):
    rva, size = struct.unpack_from('<II', data, dd + i*8)
    print('dir', i, 'rva=', rva, 'size=', size)   # 13 号输出 0/0 = 无延迟加载
```

### 6.3 查上游历史与现状

```powershell
cd d:\code\rustdesk
git log --oneline --all -i --grep="win7" --grep="windows 7" -20
git show 28b376d2d --stat      # 钉 Rust 1.75
git show 773b9d664             # win7 默认软件渲染
git show d84b26a9c             # win7 sp1 跑不起来的修法
git show 2c088d350             # win7 从 cmd 启动的修法
Select-String -Path .github\workflows\flutter-build.yml -Pattern "RUST_VERSION|FLUTTER_VERSION"
Select-String -Path src -Pattern "is_win_10_or_greater" -Recurse
```

### 6.4 确认当前工具链不提供预编译 win7 std

```powershell
rustc --print target-list | Select-String win7          # 目标存在
rustup target add x86_64-win7-windows-msvc              # 报 no prebuilt artifacts = Tier 3
```

---

## 7. 参考

- Rust 官方博客《Updated baseline standards for Windows targets》
  <https://blog.rust-lang.org/2024/02/26/Windows-7/>
- `WaitOnAddress`（最低 Windows 8）
  <https://learn.microsoft.com/windows/win32/api/synchapi/nf-synchapi-waitonaddress>
- `ProcessPrng`（最低 Windows 8）
  <https://learn.microsoft.com/windows/win32/seccng/processprng>
- 上游讨论：<https://github.com/rustdesk/rustdesk/discussions/7503>（钉 1.75 的原因）
- 上游开发版讨论：<https://github.com/rustdesk/rustdesk/discussions/12097>（1.3.8 在 win7 sp1 失败）
- 上游 Flutter 引擎：<https://github.com/rustdesk/engine>
- 上游 Win7 Dart 支持 issue：<https://github.com/rustdesk/rustdesk/issues/10085>