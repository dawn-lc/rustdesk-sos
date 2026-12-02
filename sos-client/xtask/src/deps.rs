//! 构建依赖的准备与自检：cargo xtask deps / cargo xtask doctor。
//!
//! # 为什么放在 Rust 里，而不是 .ps1 / .bat
//!
//! 交付目标是**同一条命令**在三种机器上跑通：开发者本机、GitHub Actions、一台刚装好
//! 系统什么都没有的 Windows。三者唯一共有的入口是 Rust 工具链（cargo），所以「准备
//! 依赖」只能放在有 Rust 就能跑的 Rust 程序里。脚本会引入脚本运行环境自身的差异
//! （PowerShell 版本 / 执行策略 / 代码页 / BOM），CI 与本机就会走成两条路径 —— 那正是
//! 「本机能编、换台机器编不出来」的来源。
//!
//! # 依赖怎么装：对齐上游 rustdesk 的做法
//!
//! 上游 build.py 的 Docker 路径是：git clone microsoft/vcpkg → bootstrap-vcpkg.sh →
//! vcpkg install --x-install-root=$VCPKG_ROOT/installed，依赖清单在仓库根的 vcpkg.json
//! （manifest 模式 + overlay-ports），安装树落在 $VCPKG_ROOT/installed/<triplet> —— 这正是
//! hwcodec / scrap / 上游 build.rs 读的那个目录。这里沿用同一套做法，清单换成
//! sos-client/vcpkg.json：
//!
//! 1. 找 vcpkg：--vcpkg-root > VCPKG_ROOT > <sos-client>/.sos-build/vcpkg；
//! 2. 没有就按 vcpkg.json 里的 baseline 提交克隆 + bootstrap。baseline 是 manifest 模式
//!    自带的版本锚点，vcpkg 用它解析每个 port 的版本 —— 固定它等于固定整条静态依赖链；
//! 3. 在 sos-client 目录跑 vcpkg install（manifest 模式，幂等：已装则不重编）；
//! 4. 逐个校验链接期真正要用的 .lib，缺一个立刻报出来，而不是等链接期 LNK2019。
//!
//! # 为什么不固定「第三方工具的版本」
//!
//! 固定的是**依赖库**（经 vcpkg baseline），不是 UPX 这类工具。UPX 的策略见 README：
//! 始终跟随上游最新 release 并强制校验 sha256，发布安全修复后下次构建就能用上。两者目的
//! 不同：依赖库的 ABI 变化会改产物行为，必须钉；压缩器只影响体积，钉死反而会让有已知
//! 问题的旧二进制长期留在发布链上。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::Options;

/// vcpkg 仓库地址。
const VCPKG_REPO: &str = "https://github.com/microsoft/vcpkg";

/// 没指定 vcpkg 位置时的默认落点（相对 sos-client，不入库）。
const LOCAL_VCPKG_DIR: &str = ".sos-build/vcpkg";

/// 目标三元组。sos-client 只交付 x64 Windows。
pub const VCPKG_TRIPLET: &str = "x64-windows-static";

/// 默认构建（含硬件编码）链接的静态库。
///
/// libmfx 是 QSV 的；swresample 不在 hwcodec/build.rs 的清单里，但它的 dec.o 引用 swr_*，
/// 链接参数由 sos-client 的 build.rs 补（见那里的注释）。
const HARDWARE_LIBS: [&str; 9] = [
    "vpx",
    "yuv",
    "aom",
    "opus",
    "avcodec",
    "avutil",
    "avformat",
    "swresample",
    "libmfx",
];

/// --no-default-features（纯软件编码）只链接这几个。
const SOFTWARE_LIBS: [&str; 4] = ["vpx", "yuv", "aom", "opus"];

/// <vcpkg>/installed/<triplet> —— 四份 build.rs 共同认的那棵树。
pub fn install_dir(vcpkg_root: &Path) -> PathBuf {
    vcpkg_root.join("installed").join(VCPKG_TRIPLET)
}

/// 静态库目录。
pub fn lib_dir(vcpkg_root: &Path) -> PathBuf {
    install_dir(vcpkg_root).join("lib")
}

fn required_libs(hwcodec: bool) -> &'static [&'static str] {
    if hwcodec {
        &HARDWARE_LIBS
    } else {
        &SOFTWARE_LIBS
    }
}

fn missing_libs(vcpkg_root: &Path, hwcodec: bool) -> Vec<String> {
    let dir = lib_dir(vcpkg_root);
    required_libs(hwcodec)
        .iter()
        .map(|name| format!("{name}.lib"))
        .filter(|file| !dir.join(file).is_file())
        .collect()
}

fn non_empty_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// 跑一个命令取第一行输出；失败返回 None，不打印任何东西。
fn first_line(exe: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

fn tool_version(name: &str) -> Option<String> {
    first_line(Path::new(name), &["--version"])
}

fn git_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "找不到 git：winget install --id Git.Git -e".to_string()
            } else {
                format!("无法启动 git：{e}")
            }
        })?;
    if !out.status.success() {
        return Err(format!(
            "git {} 失败：{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn find_msvc() -> Option<(PathBuf, Option<String>)> {
    let vswhere = ["ProgramFiles(x86)", "ProgramFiles"]
        .iter()
        .filter_map(|var| non_empty_var(var))
        .map(|base| PathBuf::from(base).join("Microsoft Visual Studio/Installer/vswhere.exe"))
        .find(|p| p.is_file())?;

    // 只认装了 C++ 工具链的实例：没有 VC.Tools 就编不了 cc、链接不了 exe。
    let query = |property: &str| -> Option<String> {
        let out = Command::new(&vswhere)
            .args([
                "-latest",
                "-products",
                "*",
                "-requires",
                "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                "-property",
                property,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    };

    let path = query("installationPath")?;
    let version = query("catalog_productDisplayVersion");
    Some((PathBuf::from(path), version))
}

/// Windows SDK 的 rc.exe：winres 编图标/版本资源要用，按版本号取最新一个。
fn find_sdk_rc() -> Option<PathBuf> {
    let mut best: Option<(String, PathBuf)> = None;
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        let base = match non_empty_var(var) {
            Some(base) => base,
            None => continue,
        };
        let bin = PathBuf::from(base).join("Windows Kits").join("10").join("bin");
        let entries = match fs::read_dir(&bin) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            let rc = dir.join("x64").join("rc.exe");
            if !rc.is_file() {
                continue;
            }
            let version = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let newer = match &best {
                Some((current, _)) => version > *current,
                None => true,
            };
            if newer {
                best = Some((version, rc));
            }
        }
    }
    best.map(|(_, rc)| rc)
}

/// libclang 所在目录 + clang 版本（bindgen 生成 vpx/libyuv 绑定要用）。
fn find_libclang() -> Option<(PathBuf, Option<String>)> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(p) = non_empty_var("LIBCLANG_PATH") {
        dirs.push(PathBuf::from(p));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = non_empty_var(var) {
            dirs.push(PathBuf::from(base).join("LLVM").join("bin"));
        }
    }
    if let Some(path) = non_empty_var("PATH") {
        for entry in path.split(';') {
            let entry = entry.trim();
            // 空串 join 会得到相对路径，被误判成「找到」
            if !entry.is_empty() {
                dirs.push(PathBuf::from(entry));
            }
        }
    }
    let dir = dirs.into_iter().find(|d| d.join("libclang.dll").is_file())?;
    let clang = dir.join("clang.exe");
    let version = if clang.is_file() {
        first_line(&clang, &["--version"])
    } else {
        tool_version("clang")
    };
    Some((dir, version))
}

/// 从 vcpkg.json 里读 baseline（manifest 模式的版本锚点）。
///
/// 不引入 JSON 依赖：xtask 刻意零依赖（否则 cargo xtask 自己要先编几十个 crate），
/// 而这里只需要一个已知键的字符串值。
pub fn read_baseline(project_root: &Path) -> Option<String> {
    let text = fs::read_to_string(project_root.join("vcpkg.json")).ok()?;
    let key = "\"baseline\"";
    let start = text.find(key)? + key.len();
    let rest = text[start..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let sha = rest[..end].trim();
    let ok = sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit());
    if ok {
        Some(sha.to_string())
    } else {
        None
    }
}

/// 一次环境自检的结果。
pub struct Env {
    pub rustc: Option<String>,
    pub cargo: Option<String>,
    pub msvc: Option<(PathBuf, Option<String>)>,
    pub sdk_rc: Option<PathBuf>,
    pub libclang: Option<(PathBuf, Option<String>)>,
    pub git: Option<String>,
    pub vcpkg_root: PathBuf,
    /// 当前检出的 vcpkg 提交
    pub vcpkg_commit: Option<String>,
    pub vcpkg_version: Option<String>,
    /// vcpkg.json 里钉的 baseline
    pub baseline: Option<String>,
    pub missing_libs: Vec<String>,
    pub hwcodec: bool,
    /// 源码仓库（sos-client 的上一级）的提交 / 分支 / 是否有未提交改动
    pub git_sha: Option<String>,
    pub git_branch: Option<String>,
    pub git_dirty: Option<bool>,
}

impl Env {
    /// 缺了就跑不起构建的东西，每条都带可以直接粘进命令行的修复方式。
    fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.rustc.is_none() || self.cargo.is_none() {
            out.push(
                "找不到 Rust 工具链：winget install --id Rustlang.Rustup -e（项目用 \
                 rust-toolchain.toml 钉版本，rustup 会自动补对应工具链）"
                    .to_string(),
            );
        }
        if self.msvc.is_none() {
            out.push(
                "找不到 MSVC C++ 工具链（link.exe）：winget install --id \
                 Microsoft.VisualStudio.BuildTools -e --override \"--wait --quiet --add \
                 Microsoft.VisualStudio.Workload.VCTools --includeRecommended\""
                    .to_string(),
            );
        }
        if self.sdk_rc.is_none() {
            out.push(
                "找不到 Windows SDK 的 rc.exe（exe 的图标/版本资源要用）：同上装 BuildTools，\
                 --includeRecommended 会带上 Windows SDK"
                    .to_string(),
            );
        }
        if self.libclang.is_none() {
            out.push(
                "找不到 libclang.dll（bindgen 生成 vpx/libyuv 绑定要用）：\
                 winget install --id LLVM.LLVM -e"
                    .to_string(),
            );
        }
        if self.git.is_none() {
            out.push(
                "找不到 git（取子模块、准备 vcpkg 都要用）：winget install --id Git.Git -e"
                    .to_string(),
            );
        }
        if self.baseline.is_none() {
            out.push(
                "读不到 vcpkg.json 的 baseline：它决定静态依赖版本，文件缺失或被改动？"
                    .to_string(),
            );
        }
        out
    }

    pub fn print_report(&self, project_root: &Path, repo_root: Option<&Path>) {
        println!("项目目录    : {}", project_root.display());
        println!(
            "目标        : {VCPKG_TRIPLET}（硬件编码：{}）",
            if self.hwcodec { "开" } else { "关" }
        );
        println!("rustc       : {}", opt(&self.rustc));
        println!("cargo       : {}", opt(&self.cargo));
        println!("MSVC        : {}", describe_path_version(&self.msvc));
        println!(
            "Windows SDK : {}",
            match &self.sdk_rc {
                Some(p) => p.display().to_string(),
                None => "未找到 rc.exe".to_string(),
            }
        );
        println!("libclang    : {}", describe_path_version(&self.libclang));
        println!("git         : {}", opt(&self.git));
        println!("vcpkg 根    : {}", self.vcpkg_root.display());
        println!("vcpkg 提交  : {}", opt(&self.vcpkg_commit));
        println!("vcpkg 版本  : {}", opt(&self.vcpkg_version));
        println!("baseline    : {}", opt(&self.baseline));
        let total = required_libs(self.hwcodec).len();
        let missing = self.missing_libs.len();
        if missing == 0 {
            println!(
                "静态库      : {total}/{total} 就绪（{}）",
                lib_dir(&self.vcpkg_root).display()
            );
        } else {
            println!(
                "静态库      : {}/{total} 就绪，缺 {}",
                total - missing,
                self.missing_libs.join(", ")
            );
        }
        if let Some(repo) = repo_root {
            let ready = repo.join("libs/hbb_common/Cargo.toml").is_file();
            println!("子模块      : {}", if ready { "已初始化" } else { "缺失" });
        }
        // 检出不等于 baseline 时，已装好的静态库来自另一版 port —— 能编，
        // 但和「按本清单从零装一遍」的结果可能不完全一致，值得在报告里说清楚。
        let drift = match (&self.vcpkg_commit, &self.baseline) {
            (Some(head), Some(base)) => head != base,
            _ => false,
        };
        if drift {
            println!("注意        : vcpkg 检出不在 vcpkg.json 的 baseline 上；现有静态库按检出装出。");
            println!("              要和清单对齐：cargo xtask deps --force（会重编不匹配的包）");
        }
    }
}

fn opt(value: &Option<String>) -> String {
    match value {
        Some(v) => v.clone(),
        None => "未找到".to_string(),
    }
}

fn describe_path_version(value: &Option<(PathBuf, Option<String>)>) -> String {
    match value {
        Some((path, Some(version))) => format!("{}（{version}）", path.display()),
        Some((path, None)) => path.display().to_string(),
        None => "未找到".to_string(),
    }
}

/// 决定这次用哪份 vcpkg：显式参数 > VCPKG_ROOT > 工作区内默认位置。
pub fn resolve_vcpkg_root(project_root: &Path, opts: &Options) -> PathBuf {
    if let Some(p) = opts
        .vcpkg_root
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        return PathBuf::from(p);
    }
    if let Some(p) = non_empty_var("VCPKG_ROOT") {
        return PathBuf::from(p);
    }
    project_root.join(LOCAL_VCPKG_DIR)
}

/// 只检查，不下载、不安装、不编译。
pub fn detect(project_root: &Path, opts: &Options) -> Env {
    let vcpkg_root = resolve_vcpkg_root(project_root, opts);
    let hwcodec = !opts
        .cargo_args
        .iter()
        .any(|a| a == "--no-default-features");
    let exe = vcpkg_root.join("vcpkg.exe");
    // 只在 <root> 自己就是仓库时取提交：缓存命中时这里只有 installed/ + downloads/，
    // 没有 .git，`git -C` 会沿目录往上找到外层源码仓库，把那个提交当成 vcpkg 提交。
    let commit = if vcpkg_root.join(".git").is_dir() {
        let toplevel = git_output(&vcpkg_root, &["rev-parse", "--show-toplevel"])
            .ok()
            .map(|s| s.trim().replace('\\', "/").to_lowercase());
        let expected = vcpkg_root.display().to_string().replace('\\', "/").to_lowercase();
        if toplevel.as_deref() == Some(expected.trim_end_matches('/')) {
            git_output(&vcpkg_root, &["rev-parse", "HEAD"])
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        }
    } else {
        None
    };
    let version = if exe.is_file() {
        first_line(&exe, &["version"])
    } else {
        None
    };
    Env {
        rustc: tool_version("rustc"),
        cargo: tool_version("cargo"),
        msvc: find_msvc(),
        sdk_rc: find_sdk_rc(),
        libclang: find_libclang(),
        git: tool_version("git"),
        vcpkg_commit: commit,
        vcpkg_version: version,
        baseline: read_baseline(project_root),
        missing_libs: missing_libs(&vcpkg_root, hwcodec),
        git_sha: project_root
            .parent()
            .and_then(|repo| git_output(repo, &["rev-parse", "HEAD"]).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        git_branch: project_root
            .parent()
            .and_then(|repo| git_output(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        git_dirty: project_root
            .parent()
            .and_then(|repo| git_output(repo, &["status", "--porcelain"]).ok())
            .map(|s| !s.trim().is_empty()),
        vcpkg_root,
        hwcodec,
    }
}

/// cargo xtask doctor：只检查，不下载、不安装、不编译。
pub fn doctor(project_root: &Path, opts: &Options) -> Result<(), String> {
    let env = detect(project_root, opts);
    let repo_root = project_root.parent();

    crate::step("环境自检");
    env.print_report(project_root, repo_root);

    let mut problems = env.problems();
    if let Some(repo) = repo_root {
        if !repo.join("libs/hbb_common/Cargo.toml").is_file() {
            problems
                .push("hbb_common 子模块没初始化：git submodule update --init --recursive".to_string());
        }
    }
    if !env.missing_libs.is_empty() {
        problems.push(format!(
            "vcpkg 静态依赖不完整（缺 {}）：cargo xtask deps",
            env.missing_libs.join(", ")
        ));
    }

    if problems.is_empty() {
        println!();
        println!("环境就绪，可以直接 cargo xtask。");
        return Ok(());
    }

    // 清单本身走 stdout，和上面的报告保持在同一行序里；exit code 与一句摘要走 stderr。
    // 两者混在一起时，先看到表格再看到「未通过」才读得懂。
    println!();
    println!("发现 {} 项问题：", problems.len());
    for problem in &problems {
        println!("  - {problem}");
    }
    Err(format!("环境自检未通过（{} 项，见上面的清单）", problems.len()))
}

/// 确保静态依赖就位；必要时按 baseline 准备 vcpkg 再装。
pub fn ensure(project_root: &Path, opts: &Options) -> Result<Env, String> {
    let env = detect(project_root, opts);

    let problems = env.problems();
    if !problems.is_empty() {
        return Err(format!(
            "构建环境不完整（cargo xtask doctor 会打印同一份清单）：\n  - {}",
            problems.join("\n  - ")
        ));
    }
    // 静态库齐了就够编译，直接过 —— 换机器/CI 时它们通常不齐，会走下面的安装。
    // --force 用于「库里已有一份、但想让它和 vcpkg.json 完全对齐」的场景：
    // vcpkg 自己会判断哪些包该重编，已经一致时它也是空操作。
    if env.missing_libs.is_empty() && !opts.force {
        return Ok(env);
    }

    crate::step("准备 vcpkg 静态依赖");
    println!("vcpkg 根目录：{}", env.vcpkg_root.display());
    println!("缺失：{}", env.missing_libs.join(", "));

    let commit = opts
        .vcpkg_commit
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .or_else(|| env.baseline.clone())
        .ok_or_else(|| {
            "没有可用的 vcpkg 提交：vcpkg.json 里缺少 baseline，且没给 --vcpkg-commit".to_string()
        })?;
    prepare_vcpkg(&env.vcpkg_root, &commit)?;
    install_packages(project_root, &env.vcpkg_root)?;

    let env = detect(project_root, opts);
    if !env.missing_libs.is_empty() {
        return Err(format!(
            "vcpkg 安装结束但静态库仍缺：{}\n目录：{}\n\
             常见原因：安装被中断，或之前用 --no-default-features 只装了软件编码的包。\n\
             重跑 cargo xtask deps 即可补齐；细节看 cargo xtask doctor。",
            env.missing_libs.join(", "),
            lib_dir(&env.vcpkg_root).display()
        ));
    }
    println!("静态依赖就绪：{}", lib_dir(&env.vcpkg_root).display());
    Ok(env)
}

/// 把 vcpkg 检出准备到 baseline 提交并 bootstrap（不存在就克隆）。
fn prepare_vcpkg(root: &Path, commit: &str) -> Result<(), String> {
    let exe = root.join("vcpkg.exe");
    let has_repo = root.join(".git").is_dir();

    // 目录里可能已经有内容：CI 只缓存 installed/ 与 downloads/（几 GB 的东西不值得
    // 每次重编），恢复后这里就是「有已装树、没有 .git」的状态。这种情况直接在原地
    // 初始化仓库即可 —— vcpkg 自己的 .gitignore 就忽略这两个目录，checkout 不会冲突。
    // 只有「看起来不是 vcpkg 目录」时才拒绝，避免把人自己的目录改写掉。
    if root.exists() && !has_repo {
        let looks_like_vcpkg = root.join("installed").is_dir() || root.join("downloads").is_dir();
        if !looks_like_vcpkg {
            let stray = fs::read_dir(root)
                .map(|mut d| {
                    d.next()
                        .and_then(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                })
                .ok()
                .flatten();
            if let Some(name) = stray {
                return Err(format!(
                    "{} 已存在且不是 vcpkg 目录（首个条目：{name}）。\n\
                     换一个目录：--vcpkg-root <PATH>，或删掉它让它重新克隆。",
                    root.display()
                ));
            }
        }
    }

    if !has_repo {
        fs::create_dir_all(root).map_err(|e| format!("创建 {} 失败：{e}", root.display()))?;
        println!("初始化 vcpkg 仓库：{}", root.display());
        git_output(root, &["init", "-q"])?;
    }
    // origin 可能已经存在（同一个目录被复用），也可能因为上次中断而缺失。
    // 只在缺失时补上，重复 add 会直接报错。
    if git_output(root, &["remote", "get-url", "origin"]).is_err() {
        git_output(root, &["remote", "add", "origin", VCPKG_REPO]).map_err(|e| {
            format!("{e}\n（准备 vcpkg 需要 git 与网络；离线请用 --vcpkg-root 指向现成的 vcpkg）")
        })?;
    }

    let head = git_output(root, &["rev-parse", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string());
    if head.as_deref() != Some(commit) {
        println!("拉取 vcpkg 基线提交 {commit}……");
        git_output(root, &["fetch", "--depth", "1", "origin", commit]).map_err(|e| {
            format!(
                "{e}\n离线环境：用 --vcpkg-root 指向一台已经装好静态依赖的 vcpkg，\
                 或 --no-deps 自行管理。"
            )
        })?;
        git_output(root, &["checkout", "--detach", "-f", "FETCH_HEAD"])?;
    }

    if !exe.is_file() {
        // 不调用 bootstrap-vcpkg.bat：它是 scripts/bootstrap.ps1 的包装（等于让构建链
        // 依赖 PowerShell），而且下载**没有重试** —— 实测 GitHub Releases 偶发返回
        // HTTP 618 就直接把整轮构建打挂。这里自己读版本号、自己用 curl 下载并重试。
        download_vcpkg_exe(root)?;
    }
    if !exe.is_file() {
        return Err(format!("bootstrap 之后仍然没有 {}", exe.display()));
    }
    Ok(())
}

/// 按仓库里记录的工具版本下载 `vcpkg.exe`（只依赖 curl.exe，失败会重试）。
///
/// 版本号来自 `scripts/vcpkg-tool-metadata.txt`（vcpkg 自己的 bootstrap 也读同一个文件），
/// 所以「用哪个 vcpkg 工具版本」仍由仓库这次检出的提交决定，不在本文件里另钉一份。
/// 下载后跑一次 `vcpkg version`：既能确认文件完整，也能在日志里留下实际版本。
fn download_vcpkg_exe(root: &Path) -> Result<(), String> {
    let exe = root.join("vcpkg.exe");
    let meta = root.join("scripts").join("vcpkg-tool-metadata.txt");
    let text = fs::read_to_string(&meta).map_err(|e| {
        format!(
            "读不到 {}（vcpkg 检出不完整？）：{e}",
            meta.display()
        )
    })?;
    let tag = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("VCPKG_TOOL_RELEASE_TAG="))
        .map(str::to_string)
        .find(|t| !t.is_empty())
        .ok_or_else(|| format!("{} 里没有 VCPKG_TOOL_RELEASE_TAG", meta.display()))?;

    let url = format!("https://github.com/microsoft/vcpkg-tool/releases/download/{tag}/vcpkg.exe");
    println!("下载 vcpkg.exe（工具版本 {tag}）：{url}");
    crate::http_download(&url, &exe)?;

    match first_line(&exe, &["version"]) {
        Some(version) => {
            println!("{version}");
            Ok(())
        }
        None => Err(format!(
            "下载到的 {} 无法运行（可能是代理返回的错误页，或被杀软隔离）。\n\
             可改用 --vcpkg-root 指向一台已经 bootstrap 好的 vcpkg。",
            exe.display()
        )),
    }
}
/// 在 sos-client 目录跑 manifest 模式的 vcpkg install（幂等）。
///
/// 安装树由 VCPKG_ROOT 决定，与上游 build.py 的 --x-install-root=$VCPKG_ROOT/installed
/// 是同一处；两者都传，避免不同 vcpkg 版本上语义漂移。
fn install_packages(project_root: &Path, vcpkg_root: &Path) -> Result<(), String> {
    let exe = vcpkg_root.join("vcpkg.exe");
    if !project_root.join("vcpkg.json").is_file() {
        return Err(format!(
            "找不到 {}（构建期静态依赖的清单）",
            project_root.join("vcpkg.json").display()
        ));
    }
    if !project_root.join("vcpkg-triplets").join("x64-windows-static.cmake").is_file() {
        return Err(format!(
            "找不到 {}（只编 Release 的三元组覆盖文件）",
            project_root
                .join("vcpkg-triplets")
                .join("x64-windows-static.cmake")
                .display()
        ));
    }
    let install_root = vcpkg_root.join("installed");
    println!("vcpkg install（manifest 模式，triplet={VCPKG_TRIPLET}）");

    // 用本地 overlay 三元组覆盖同名内置三元组：只编 Release。
    // 内置的 x64-windows-static 会把每个包编两遍（Release + Debug），而我们只链接
    // installed/<triplet>/lib 里的 release 库，debug 那套永远用不到 —— 实测 FFmpeg
    // 一家 release 9 分钟 + debug 11.5 分钟。三元组名字必须保持一致，因为
    // hwcodec / scrap 的 build.rs 把 installed/<arch>-windows-static 写死了。
    let triplets = project_root.join("vcpkg-triplets");
    let triplet_arg = format!("--triplet={VCPKG_TRIPLET}");
    let triplets_arg = format!("--overlay-triplets={}", triplets.display());
    let root_arg = format!("--x-install-root={}", install_root.display());
    let status = Command::new(&exe)
        .args(["install", &triplet_arg, &triplets_arg, &root_arg])
        .current_dir(project_root)
        .env("VCPKG_ROOT", vcpkg_root)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("无法启动 vcpkg：{e}"))?;
    if !status.success() {
        return Err(format!(
            "vcpkg 安装静态依赖失败（{status}）。\n构建日志在 {} 的 buildtrees/ 下。",
            vcpkg_root.display()
        ));
    }
    Ok(())
}

/// 本次构建实际用到的依赖版本（写进 BUILD-INFO.txt，便于复现同一份产物）。
///
/// 直接读 `<installed>/vcpkg/status`，不依赖 `vcpkg.exe`：CI 命中缓存时只有已装树、
/// 没有 vcpkg 检出，靠 `vcpkg list` 会得到空结果。这份文件由 vcpkg 自己维护，
/// 每装一个包写一段 `Package/Version/Architecture/Feature/Status`。
pub fn package_list(vcpkg_root: &Path) -> Vec<String> {
    let status = vcpkg_root.join("installed").join("vcpkg").join("status");
    let Ok(text) = fs::read_to_string(&status) else {
        return Vec::new();
    };

    let mut out: Vec<String> = Vec::new();
    let mut package = String::new();
    let mut version = String::new();
    let mut architecture = String::new();
    let mut is_feature = false;
    for line in text.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            // feature 条目也有 Package 行，但它们不是独立安装的包，跳过。
            if !package.is_empty()
                && !is_feature
                && architecture == VCPKG_TRIPLET
                && !version.is_empty()
            {
                out.push(format!("{package} {version}"));
            }
            package.clear();
            version.clear();
            architecture.clear();
            is_feature = false;
            continue;
        }
        if let Some(v) = line.strip_prefix("package: ") {
            package = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Package: ") {
            package = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Version: ") {
            version = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Architecture: ") {
            architecture = v.trim().to_string();
        } else if line.starts_with("Feature: ") {
            is_feature = true;
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_libs_follow_hwcodec_feature() {
        assert_eq!(required_libs(true).len(), HARDWARE_LIBS.len());
        assert!(required_libs(true).contains(&"avcodec"));
        assert!(!required_libs(false).contains(&"avcodec"));
    }

    #[test]
    fn install_dir_is_the_tree_build_scripts_read() {
        let dir = install_dir(Path::new("C:/vcpkg"));
        assert!(dir.ends_with(Path::new("installed").join(VCPKG_TRIPLET)));
        assert!(lib_dir(Path::new("C:/vcpkg")).ends_with("lib"));
    }

    #[test]
    fn missing_libs_lists_every_absent_file() {
        let dir = Path::new("C:/definitely-not-here");
        let hardware = missing_libs(dir, true);
        assert_eq!(hardware.len(), HARDWARE_LIBS.len());
        assert_eq!(hardware[0], "vpx.lib");
        assert_eq!(missing_libs(dir, false).len(), SOFTWARE_LIBS.len());
    }

    #[test]
    fn baseline_is_parsed_from_the_manifest() {
        let tmp = std::env::temp_dir().join("sos-xtask-baseline-test");
        let dir = tmp.join("sos-manifest");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join("vcpkg.json");
        std::fs::write(
            &path,
            "{\n  \"vcpkg-configuration\": {\n    \"default-registry\": {\n      \
             \"kind\": \"builtin\",\n      \"baseline\": \
             \"9e593bb18ea69cc5095e012465dcd675a822ed0d\"\n    }\n  }\n}\n",
        )
        .expect("写 manifest");
        assert_eq!(
            read_baseline(&dir).as_deref(),
            Some("9e593bb18ea69cc5095e012465dcd675a822ed0d")
        );

        std::fs::write(&path, "{\"baseline\": \"not-a-sha\"}").expect("写坏 manifest");
        assert_eq!(read_baseline(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vcpkg_root_prefers_explicit_path() {
        let project = Path::new("C:/repo/sos-client");
        let mut opts = Options::for_test();
        opts.vcpkg_root = Some("D:/custom/vcpkg".to_string());
        assert_eq!(
            resolve_vcpkg_root(project, &opts),
            PathBuf::from("D:/custom/vcpkg")
        );
    }

    #[test]
    fn vcpkg_root_falls_back_to_workspace_cache() {
        let project = Path::new("C:/repo/sos-client");
        let mut opts = Options::for_test();
        opts.vcpkg_root = None;
        if non_empty_var("VCPKG_ROOT").is_none() {
            assert_eq!(
                resolve_vcpkg_root(project, &opts),
                project.join(LOCAL_VCPKG_DIR)
            );
        }
    }
}
