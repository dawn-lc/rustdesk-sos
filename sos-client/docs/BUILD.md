# 构建（可复现）

`sos-client/` 是 Windows x64 单文件受控端，构建期依赖一批 vcpkg **静态库**。目标是：
**三种环境、同一条命令、同一份输入清单，产出可审计的交付物。**

| 环境 | 前置 | 入口 |
| --- | --- | --- |
| 开发者本机 | 已装过下面的构建依赖 | `cargo xtask` |
| GitHub Actions | `sos-build.yml`（windows-2022） | 同一句 `cargo xtask` |
| 全新 Windows | 一次性前置（见 §1） | 同一句 `cargo xtask` |

每次构建都会在产物旁边写 `dist\BUILD-INFO.txt`：构建时间(UTC)、构建参数、git 提交/分支/
工作区是否干净、`rustc -Vv`、cargo 版本、MSVC、Windows SDK、libclang、vcpkg 根/提交/版本/
baseline、本次用到的 vcpkg 包版本、UPX 路径与版本、产物路径/大小/sha256。
拿到 exe 的人据此判断它由什么造出来，换机器复现时照着对一遍即可。

> **别名只在本目录有效。** `cargo xtask` 来自 `sos-client/.cargo/config.toml` 的
> `[alias]`，而 cargo 只从**当前工作目录**向上找 `.cargo/config.toml`。
> 所以所有命令都先 `cd sos-client`；在仓库根执行会报 `no such command`。

## 1. 全新 Windows 一次性前置

四条命令，PowerShell / cmd 都能直接粘贴。装完**开一个新终端**（PATH 才会刷新）。

| 依赖 | 命令 | 为什么需要 |
| --- | --- | --- |
| VS Build Tools + C++ | `winget install --id Microsoft.VisualStudio.BuildTools -e --override "--wait --quiet --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"` | MSVC 链接器；`--includeRecommended` 会带上 Windows SDK（`winres` 编图标/版本资源要 `rc.exe`） |
| LLVM | `winget install --id LLVM.LLVM -e` | `bindgen` 生成 libvpx/libyuv 绑定要 `libclang.dll` |
| Rustup | `winget install --id Rustlang.Rustup -e` | 提供 cargo；工具链版本由 `rust-toolchain.toml` 钉死，rustup 会自动下载对应版本 |
| Git | `winget install --id Git.Git -e` | 取 `libs/hbb_common` 子模块、按 baseline 拉 vcpkg |

**vcpkg 不用手动装。** `cargo xtask` 发现没有 vcpkg 时，会按 `vcpkg.json` 里的
baseline 提交浅克隆到 `sos-client\.sos-build\vcpkg`，再按仓库里 `scripts/vcpkg-tool-metadata.txt`
记录的版本用 `curl` 下载 `vcpkg.exe`，最后用 manifest 模式装依赖。
想用现成的 vcpkg 树就设 `VCPKG_ROOT` 或传 `--vcpkg-root`。

## 2. 三条命令

```powershell
cd sos-client
cargo xtask doctor    # 只自检：不下载 / 不安装 / 不编译，缺什么直接给修复命令
cargo xtask           # 完整构建（见下）
```

`cargo xtask` 的顺序是固定的：准备 vcpkg 静态依赖（manifest 模式、幂等）→
`cargo build --release` → 复制到 `dist\` → `UPX --best --lzma` 压副本 →
PE 头校验 + `upx -t` 回读 → 写 `dist\BUILD-INFO.txt`。

| 产物 | 说明 |
| --- | --- |
| `dist\rustdesk-sos.exe` | 交付物，UPX 压缩后 |
| `dist\BUILD-INFO.txt` | 复现凭据（见文首） |
| `target\release\rustdesk-sos.exe` | cargo 原样输出，**保持不压缩**，留给增量编译 |

`doctor` 只读：打印项目目录、目标（`x64-windows-static`，硬件编码开/关）、rustc、
cargo、MSVC（含版本）、Windows SDK 的 `rc.exe`、libclang（含 clang 版本）、git、
vcpkg 根/提交/版本、baseline、静态库 x/y 就绪、子模块是否初始化。有问题时**退出码非 0**，
每项都带可粘贴的修复命令。

只想先把几个 GB 的静态依赖装好、不编译：`cargo xtask deps`（首次要编 FFmpeg，约 30-40 分钟；
装好之后就是幂等的，几秒返回）。

## 3. 为什么依赖准备在 Rust 里，而不是 `.ps1`

| 原因 | 具体后果 |
| --- | --- |
| 一条命令覆盖三种环境 | 三者唯一共有的入口就是 Rust 工具链；有 cargo 就能准备依赖 |
| 不受脚本环境差异影响 | PowerShell 版本、`ExecutionPolicy`、控制台代码页、UTF-8 BOM 都会让同一份脚本在两台机器上表现不同 |
| CI 与本机同一路径 | 脚本一进来就多出「CI 跑的是不是本机那条命令」这个变量 —— 这正是「本机能编、换台机器编不出来」的来源 |

所以 `xtask` 是一个**零依赖**的小 crate（`sos-client/xtask/`，自带
`[workspace]`）：`cargo xtask` 上线前不需要先编几十个 crate。

## 4. 依赖与可复现性

| 输入 | 位置 | 固定的是什么 |
| --- | --- | --- |
| vcpkg 依赖清单 | `sos-client/vcpkg.json` | `dependencies`（libvpx/libyuv/aom/opus + ffmpeg 的 avcodec/avformat/swresample 与 amf/nvcodec/qsv）、`vcpkg-configuration.overlay-ports ./vcpkg`、`default-registry.baseline` 固定提交 |
| 静态库安装树 | `$VCPKG_ROOT\installed\x64-windows-static` | **必须是这里**：hwcodec 的 `build.rs` 写死读 `$VCPKG_ROOT/installed/<triplet>`（scrap 与 sos 自己的 `build.rs` 同理） |
| Rust 版本 | `sos-client/rust-toolchain.toml` | 唯一版本来源；CI 与本机都读它，工作流里**不再写第二处** |
| 依赖锁 | `sos-client/Cargo.lock` | 自带锁文件（独立 Cargo 项目） |
| CI 的 action | `.github/workflows/sos-build.yml` | action 钉提交 SHA |
| `VCPKG_ROOT` | `sos-client/.cargo/config.toml` 的 `[env]` | 指向 `.sos-build/vcpkg`（`relative = true`）。**不需要**机器级环境变量；显式设了环境变量时以环境变量为准（`cargo xtask --vcpkg-root` 走这条） |

vcpkg 相关的三个开关，按场景选一个：

| 场景 | 用法 |
| --- | --- |
| 默认（本机 / CI） | 什么都不传：按 `vcpkg.json` 的 baseline 准备到 `.sos-build\vcpkg` |
| 已有现成 vcpkg 树 | `cargo xtask --vcpkg-root D:\vcpkg`（等价于设 `VCPKG_ROOT`） |
| 临时换 baseline 验证 | `cargo xtask --vcpkg-commit <SHA>`（覆盖清单里的 baseline，不改文件） |
| 自己管 vcpkg / 已装好 | `cargo xtask --no-deps`（跳过安装，但仍只读探测环境并写进 BUILD-INFO） |
| 怀疑已装树损坏 / ABI 混乱 | `cargo xtask deps --force`（先删 `installed/<triplet>` 再重装，慢） |
| 明知版本不一致仍要编 | `cargo xtask --allow-mismatched-vcpkg`（见下「检出必须等于 baseline」） |

### 检出必须等于 baseline（2026-12 事故的防线）

`vcpkg.json` 的 baseline 只对**用它的那棵树**生效：如果 `VCPKG_ROOT` 指着另一份检出，
装出来的就是那份检出自己的 port 版本。**文件齐 ≠ 版本对** —— 这条以前没被检查。

实测后果（2026-12-08）：本机 `VCPKG_ROOT=D:\code\vcpkg` 停在旧提交，装的是
libvpx **1.15.2** / aom 3.12.1 / libyuv 1857；而清单 baseline 要 libvpx **1.16.0** /
aom 3.13.3 / libyuv 1916。`ensure()` 只检查 `vpx.lib` 等文件在不在，于是「依赖就绪」
直接放行 → 本地编出的 `.text` 与 CI 发布版差 **190 KB**：测试用一套依赖、发布用另一套。

另外，**安装本身每次都跑**（和上游 `build.py` / CI 一样）：`vcpkg install` 会按 ABI 哈希
（端口配方 + 三元组 + 编译器）判断哪些包要重装，已一致时是空操作。所以「静态库齐全但由
上一代编译器编出」这种更隐蔽的漂移也会被纠正 —— 只看 `.lib` 在不在是发现不了的。

`cargo xtask` 还会比对「检出提交」与「baseline」，并按这棵树**是谁的**分别处置：

| 树来源 | 不一致时 |
| --- | --- |
| 工作区内 `.sos-build\vcpkg`（自管） | 自动 `checkout` 到 baseline 再装，无人值守即可对齐 |
| `--vcpkg-root` / `VCPKG_ROOT`（外部） | **拒绝构建**，并说明这棵树停在哪个提交、清单要哪个；不动它（可能被别的项目共用） |
| 外部树且没有 git 检出（缓存恢复的裸 `installed/`） | 无法核对，沿用并提示 |

放行办法只有一个显式开关：`--allow-mismatched-vcpkg`（产物不再等于发布版，日志里会写明）。
`cargo xtask doctor` 会把不一致列为**未通过项**，退出码 1。

> 这也是照上游的做法：上游每次构建都无条件跑 `vcpkg install`，让 vcpkg 用 ABI 哈希
> 判断哪些包要重装，而不是「看文件在不在」；它另外用 `VCPKG_COMMIT_ID` 把工具提交也钉住。
> 我们保留自己的一套（xtask + baseline），但补上了同样的「版本必须对得上」这条。

### 对齐依赖之后仍不一致的部分（实测）

上面那条校验只保证**依赖版本**一致。2026-12-08 按 baseline 重装依赖后再比一次，
剩余的 `.text` 差异从 190 KB 变成 **227 KB**（本地 22,262,272 / CI 22,035,456），
`.rsrc`、`.reloc` 已完全一致。剩下的差异来自**没被钉住的工具链**：

| 未钉住的东西 | 本次实测差异 | 为什么没钉 |
| --- | --- | --- |
| MSVC 工具集 | 本机 VS 18 Community（14.51.36231） / CI VS 2022 17.14.45 | 上游也不钉；钉死会让「换台机器」变成「先装指定版本 VS」。编译器的代码生成差异无法靠源码消除 |
| Windows SDK | 10.0.26100（本机） | 同上 |
| UPX 版本 | 本机 5.3.0 / CI 5.3.1 | 刻意跟随最新版（见下），只影响压缩后字节 |
| 源码绝对路径 | `D:\code\rustdesk` vs `D:\a\rustdesk-sos\…` | 进 `.rdata` 与 panic 信息 |
| PE 链接时间戳 | 必然不同 | 逐字节相同的前提是 `/Brepro`，Cargo 不传 |

所以：**「依赖一致」不等于「逐字节一致」**。发布产物以 CI 为准 —— 本机构建用来验证功能，
不要用它的哈希去对发布版。真要逐字节复现，得再补上一整套（钉 VS 版本、`/Brepro`、
`--remap-path-prefix`），上游没做，我们也不做。

**只编 Release**：`vcpkg-triplets/x64-windows-static.cmake` 用同名 overlay 三元组覆盖内置的
`x64-windows-static`，设 `VCPKG_BUILD_TYPE release`。内置三元组会把每个包**编两遍**
（Release + Debug），而我们只链接 `installed/<triplet>/lib` 的 release 库 —— 实测 FFmpeg
一家 release 9 分钟 + debug 11.5 分钟，libvpx 同样各编一遍。名字必须与内置三元组一致，
因为 `hwcodec` / `scrap` 的 `build.rs` 把 `installed/<arch>-windows-static` 写死了。

**FFmpeg 只编要用的组件**：`vcpkg.json` 里 ffmpeg 关掉了默认特性，只留 `avcodec` /
`avformat` / `swresample` 与三种硬件编码器（amf / nvcodec / qsv）。`hwcodec` 的 C++ 与
Rust 侧都没有用到 `swscale` / `avfilter` / `avdevice`，编它们纯属浪费 —— 实测冷构建里
FFmpeg 一家占 19 分钟，裁掉后明显变短，已装静态库也一并变小。

**UPX 版本按项目策略不固定**：永远跟随上游最新 release，并强制校验该 release 公布的
sha256。理由是压缩器只影响体积，钉死会让有已知问题的旧二进制长期留在发布链上。
代价是**产物字节可能随 UPX 版本略变**，所以实际用到的版本记在 `BUILD-INFO.txt` 里。

## 5. 变体

| 目的 | 命令 |
| --- | --- |
| 纯软件编码（不链接 FFmpeg，体积更小） | `cargo xtask -- --no-default-features` |
| 不压缩（交付未压缩 exe） | `cargo xtask --no-upx` |
| 换输出目录 | `cargo xtask --out-dir out` |
| 离线 / 内网（vcpkg 现成 + 不下载 UPX） | `cargo xtask --vcpkg-root D:\vcpkg --no-upx-fetch --upx-path C:\upx\upx.exe` |
| 只装依赖不编译 | `cargo xtask deps` |
| 压缩等级 / 不用 LZMA | `cargo xtask --level fast` / `cargo xtask --no-lzma` |

`--` 之后的内容**原样透传**给 `cargo build`（例：`-- --no-default-features`、
`-- --locked`、`-- --offline`）。完整选项见 `cargo xtask --help`。

## 6. CI

工作流 `.github/workflows/sos-build.yml`（job `windows-x64`，`runs-on: windows-2022`）
跑的就是上面那条 `cargo xtask`：**每个 run 步骤都是 `shell: bash`，文件里没有一句
PowerShell**，也不复制编译 / 压缩 / 校验逻辑。

| 触发 | 条件 |
| --- | --- |
| `push`（分支） | 分支 `sos`，且改动落在 `sos-client/**` 或工作流自身 |
| `push`（tag） | `v*` tag。**不过路径过滤**（GitHub 的 `paths` 只作用于分支推送） |
| `pull_request` | 同上路径过滤 |
| `workflow_dispatch` | 手动；可勾 `no_upx`（交付未压缩版） |

工作流只做环境与缓存；Rust 与 vcpkg 的版本一律回清单文件取（只有 LLVM 版本写在
工作流的 `env` 里）：

- `submodules: recursive`（`libs/hbb_common` 缺失时构建直接失败）；
- 工具链两步：`rustup toolchain install`（不带参数，读 `rust-toolchain.toml` 幂等安装）
  再 `rustup show active-toolchain` 留档 —— `show` 只显示不安装，单独用它会在新机器上报
  `toolchain ... is not installed`；LLVM 由 action 装（`bindgen` 要 libclang）；
- `VCPKG_ROOT` 被显式置空 —— `windows-2022` 镜像自带 `C:\vcpkg`，漏出来就会用镜像
  那份而不是 `vcpkg.json` 的 baseline；
- 两级缓存：`actions/cache` 存 `.sos-build/vcpkg/installed` + `downloads`，key 由
  `vcpkg.json` 与 `vcpkg/**` 的哈希决定，且**刻意不配 `restore-keys`** —— 命中一份
  旧依赖版本的已装树时，xtask 会以为依赖就绪而跳过安装，正好毁掉可复现；
  `Swatinem/rust-cache` 存 `sos-client/target`，重编 FFmpeg 由 vcpkg 的 `x-gha` 二进制缓存兜底；
- 产物 `sos-client/dist/` 作为 artifact `rustdesk-sos-windows-x64` 上传（exe +
  `BUILD-INFO.txt`），`BUILD-INFO.txt` 同时贴进 job summary。

**Nightly 发布**：每次 **push 到 `sos`** 都会构建并发一个**新版本**的 Nightly
release（tag 形如 `nightly-YYYYMMDD-<短提交>`，标记为 pre-release，资产只有
`rustdesk-sos-windows-x64.exe`）。`BUILD-INFO.txt` 不进资产：它的内容已整份贴进发布
说明，原文件仍在本 run 的 artifact 里。PR **只编译不发布**；手动
`workflow_dispatch` 默认也不发布，需要时勾 `publish_nightly`。发布 job 与构建 job 分开：
构建 job 只要 `contents: read`，写权限只在发布 job 内。只用 `gh` CLI，不引第三方 release
action。仓库里只保留最近 `KEEP_NIGHTLIES`（默认 30）个 Nightly，更旧的连同 tag 自动删除；
正式发布（非 `nightly-` 前缀）永不被清理。

**正式发布**：推一个 `v1.4.9-sos.N` tag 即触发 `publish-release` job（`--prerelease`
**不加**、`--latest` 加上、**永不被清理**）。发布说明 = `BUILD-INFO.txt` 原文 + 上一个
正式版以来 `sos-client` 的提交列表。三个硬性约束：

1. **tag 必须与 `sos-client/Cargo.toml` 的 `version` 一致**（`v<版本>-sos.<N>`）。
   `app::constants::VERSION` 就是 `env!("CARGO_PKG_VERSION")`，会作为 `PeerInfo.version`
   上报并驱动控制端特性开关 —— 版本号标错会直接改变控制端行为，所以 job 里有闸门，
   不一致直接失败。**不要为了发版去改 Cargo 版本**：SOS 刻意停在 1.4.9（见 `AGENTS.md` §5），
   序号放在 tag 的 `-sos.N` 后缀里。
2. **tag 由人推**，job 用 `gh release create --verify-tag`，不会自己造 tag。
3. Nightly 的 `if` **排除了 tag 推送**：打正式版不会顺带发一个 nightly。

```powershell
# 发一个正式版（N 递增）
git tag v1.4.9-sos.1 && git push origin v1.4.9-sos.1
# 推错了：删 tag 后重推（release 也要一起删）
gh release delete v1.4.9-sos.1 --yes --cleanup-tag
```

**首次为什么慢**：缓存是空的，其中 **30-40 分钟用于编 FFmpeg 依赖**（含 AMF/NVENC/QSV 特性）
+ libvpx/aom/libyuv/opus。**首次整体运行更久**：依赖之外还要从源码编整个 librustdesk（含
WebRTC 等），所以工作流给构建步骤 90 分钟上限、job 120 分钟。之后 `installed` 与 `target`
命中缓存就快得多；同一个分支上新的运行会取消旧的（`concurrency`），不白占一次 FFmpeg 构建。

## 7. 故障排查

| 症状 | 原因 | 修复 |
| --- | --- | --- |
| `libclang.dll` 找不到 / bindgen 报 `Unable to find libclang` | 没装 LLVM，或装了但 PATH 未刷新 | `winget install --id LLVM.LLVM -e`，开新终端；或设 `LIBCLANG_PATH=<LLVM>\bin`（xtask 也会自动补） |
| `rc.exe` 找不到 / winres 编译失败 | 没有 Windows SDK（Build Tools 没带 Recommended） | 按 §1 重装 Build Tools（`--includeRecommended`） |
| `libs/hbb_common/Cargo.toml` 不存在 | 子模块没初始化 | `git submodule update --init --recursive` |
| `rustup show active-toolchain` 报 `toolchain ... is not installed` | `rust-toolchain.toml` 钉的版本还没装，而 `show` 只显示不安装 | `rustup toolchain install`（不带参数，在 `sos-client` 内执行） |
| vcpkg 拉取失败（clone / fetch / 下载 vcpkg.exe 报网络错） | 代理或离线 | 设 `HTTPS_PROXY`；xtask 对下载有 3 次重试，仍失败则 `--vcpkg-root` 指向已装好的 vcpkg（可配 `--no-deps`） |
| `cargo xtask` 卡在 `vcpkg install` 很久 | 首次编 FFmpeg，属正常 | 等；构建日志在 `<vcpkg>\buildtrees\`。想单独先装：`cargo xtask deps` |
| `doctor` 提示「vcpkg 检出不在 baseline 上」 | 复用了别的检出（`VCPKG_ROOT` 指向旧树），或该树不是 git 检出 | 去掉 `VCPKG_ROOT` 让 xtask 自备一份（推荐）；或 `--vcpkg-root` 到干净目录；确认要混用再加 `--allow-mismatched-vcpkg` |
| 冷装依赖报 `curl operation failed with error code 35 (SSL connect error)`，卡在某个 port 的 `vcpkg_download_distfile` | 该 port 从 `raw.githubusercontent.com` 取文件，而本机连不上它（无代理时常见） | 配代理（`HTTPS_PROXY=http://127.0.0.1:<端口>`，注意是 `http://` 前缀）；或把已有的 `installed/` 树整份搬到 `.sos-build/vcpkg/installed` 复用（`vcpkg.exe` 会被缓存，不必重下） |
| UPX 被安全软件拦 / `upx -t` 失败 | 杀软启发式拦截（UPX 壳 + 远程控制程序是经典组合） | `cargo xtask --no-upx` 出未压缩版；或把 `tools\upx\` 加白名单 |
| `cargo test` / `cargo check` 报 `could not find native static library vpx` | 静态库目录没找到：`.cargo/config.toml` 的 `[env]` 指向 `.sos-build/vcpkg`，而那里还没装依赖 | 先 `cargo xtask deps`。若外部环境变量 `VCPKG_ROOT` 指向了别的树，会覆盖 config —— 清掉它（`Remove-Item Env:\VCPKG_ROOT`）|
| `no such command: xtask` | 没在 `sos-client` 目录里执行 | `cd sos-client` 后重试（别名只在本目录生效） |

更多设计取舍（为什么压副本而不是原地压、为什么不用 `build.rs` 压缩、签名必须在压缩之后）
见 [`README.md`](../README.md)「构建」一节；实机踩坑见
[`PITFALLS.md`](PITFALLS.md)。
