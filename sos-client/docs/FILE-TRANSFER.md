# 文件传输契约对照（上游 RustDesk ↔ SOS）

改 `sos-client/src/net/file_transfer.rs` 之前**先读这张表**。

这份文档存在的理由很具体：SOS 把上游**三层**的文件传输实现压成了**一层**手写实现，
漏一处契约就是一次实机事故，而且症状全都是「连上了、目录能浏览、但传文件卡住」——
日志里看不出错。2026-12-06 一天之内因此踩了两次：

1. 发块前没打开数据流 → `read()` 立刻报 `data stream is None`，任务被静默删除，一块都发不出去；
2. 建下载任务时没发文件清单 → 控制端传输列表是空的，目录下载无从展开。

两次都是「上游有、我们漏了」，靠实机日志倒推出来的。以后按表核对，别再靠猜。

---

## 1. 上游三层结构，对应 SOS 的哪一层

| 上游层 | 位置 | 职责 | SOS 对应 |
| --- | --- | --- | --- |
| 网络层 | `src/server/connection.rs` | 分派消息、驱动任务、把操作转 IPC | `src/net/connection.rs` 的 `handle_incoming_message` |
| 任务泵 | `libs/base/src/fs.rs:1475 handle_read_jobs` | **打开流 → 读一块 → 发块/完成/错误 → 摘任务** | `file_transfer.rs:244 process_send_job` |
| 文件操作 | `src/ui_cm_interface.rs` | 每个 FileAction 的具体实现与回包契约 | `file_transfer.rs:58 handle_action` 及其后的自由函数 |

关键事实：**上游从不手写任务泵**，服务端直接调 `base::fs::handle_read_jobs(&mut jobs, &mut stream)`
（`src/server/connection.rs:1076`）。SOS 没有 CM 进程、又用拆半的 `Conn`（不是裸 `Stream`），
所以只能自己实现 —— 但**必须照抄那个泵的语义**，尤其「先 init 再 read」。

---

## 2. FileAction 契约（11 个 oneof 分支）

| 动作 | 上游处理 | 上游回包 | SOS 实现 | 状态 |
| --- | --- | --- | --- | --- |
| `ReadDir` | `ui_cm_interface.rs:1055→1649`，`fs::read_dir(get_path(dir))`，空路径 → `Config::get_home()` | `FileResponse::Dir`；失败 `new_error(0, err, -1)` | `:324 read_dir` | ✅ 一致（多一层 `/C:` 宽容化） |
| `ReadEmptyDirs` | `ui_cm_interface.rs:1049→1629`，`fs::get_empty_dirs_recursive` | `FileResponse::EmptyDirs`；上游**错误时不回包** | `:285 read_empty_dirs` | ✅ 一致（错误也回包，比上游好） |
| `Send`（下载） | `connection.rs:3763→5750 create_and_start_read_job` | 先 `new_dir(id, path, files)` 清单（`:5669`），随后块 → `done` | `:438 start_send_job` | ✅ 一致（清单+上限见 §7） |
| `Receive`（上传） | `ui_cm_interface.rs:1074 NewWrite`：先写任务、再收块（`:1164`）、`Done` 时 `modify_time`（`:1130`） | 无初始回包；`Done` → `new_done` | `:460 start_receive_job + :139 handle_data + :150 handle_done` | ✅ 一致 |
| `Cancel` | `connection.rs:3892` 取消读写两侧；`ui_cm_interface.rs:1114` 调 `job.remove_download_file()` | 无回包 | `:78 Cancel 分支` | ✅ 一致（清 `.download/.digest`） |
| `RemoveDir` | `ui_cm_interface.rs:1730`：递归 → `fs::remove_all_empty_dir`；否则 `std::fs::remove_dir` | `new_done(id, 0)` | `:401 remove_dir` | ⚠️ **刻意不同**，见 §7.1 |
| `RemoveFile` | `ui_cm_interface.rs:1697` → `fs::remove_file` | `new_done(id, file_num)` | `:410 remove_file` | ✅ 回包一致（用 `std::fs`，校验差异见 §7.2） |
| `Create` | `ui_cm_interface.rs:1708` → `fs::create_dir`（内部 `create_dir_all`） | `new_done(id, 0)` | `:415 create_dir` | ✅ 同上 |
| `Rename` | `ui_cm_interface.rs:1719` → `fs::rename_file` | `new_done(id, 0)` | `:420 rename` | ✅ 一致（用同一个 `fs::rename_file`） |
| `AllFiles` | `ui_cm_interface.rs:1587 read_all_files` → `get_recursive_files` | `new_dir(id, path, files)` | `:427 all_files` | ✅ 一致 |
| `SendConfirm` | `connection.rs:3906` 三路查找后 `job.confirm(&r)` | 无回包 | `:109 SendConfirm 分支` | ✅ 一致 |

**回包类型是最容易错的地方**：一次性操作（删除/新建/重命名）成功必须回 `fs::new_done`，
**不是** `FileResponse::Dir`。回错类型控制端不会刷新列表 —— 文件已经删掉了，界面还显示着它。

---

## 3. FileResponse 契约（对端发来的）

| 消息 | 上游处理 | SOS 实现 | 状态 |
| --- | --- | --- | --- |
| `Block` | `connection.rs:3945` → 写任务 `job.write(block)` | `:139 handle_data` | ✅ |
| `Done` | `connection.rs:3953` → CM `modify_time()` + `new_done` | `:150 handle_done` | ✅ |
| `Digest` | `connection.rs:3959` → `ipc::FS::CheckDigest`，按 `is_write_need_confirmation` 三选一 | `:175 handle_digest` | ✅（**不回包会挂死**） |
| `Error` | `connection.rs:3967` → 摘任务 | `:159 handle_error` | ✅ |
| `Dir` / `EmptyDirs` | 受控端不接收（落 `_ => {}`） | debug 日志 | ✅ |

### Digest 的三选一（`ui_cm_interface.rs:1185-1254`）

| 本地情况 | 回包 | 效果 |
| --- | --- | --- |
| 同名同大小同时间（`IsSame`） | `new_send_confirm(skip=true)` | 跳过这个文件 |
| 同名但内容不同（`NeedConfirm`） | `FileResponse::Digest`（带 `is_upload`） | 控制端弹覆盖确认 |
| 本地没有（`NoSuchFile`） | `new_send_confirm(offset=0)` | 直接开始传 |

---

## 4. 任务生命周期与顺序约束

这四条顺序约束是**硬性的**，违反任何一条都会表现为「静默卡住」：

1. **先 init 再 read**。`TransferJob::read()`（`libs/base/src/fs.rs:1035`）只读**已打开**的流，
   流为 `None` 时返回 `Err("data stream is None")`。打开必须由
   `init_data_stream`（`:999`，直连流）或 `init_data_stream_for_cm`（`:1018`，无流）完成。
   上游在 `handle_read_jobs` 的开头用 `init_jobs`（`:1461`）统一做。
2. **digest 由发起方先发**，对方回 confirm 之后才允许出块：`read()` 开头有
   `if enable_overwrite_detection && !file_confirmed { return Ok(None) }`（`:1036-1039`）。
3. **等待确认期间不能发 done**：`job_completed()`（`:1196`）在 `file_is_waiting` 时为假。
4. **写方向不需要预开流**：`write()`（`:847`）懒建 `.download`，但要求先 `set_files`、
   且 `block.id` / `file_num` 必须匹配（`:851-863`）。

---

## 5. 任务泵与节拍

| 项 | 上游 | SOS |
| --- | --- | --- |
| 驱动方式 | `file_timer` 定时器 | **事件驱动链**：写完一块立刻续读下一块 |
| 有任务时 | 服务端 **1ms**（`connection.rs:5674`）、CM **5ms**（`ui_cm_interface.rs:620`） | 无定时器 |
| 空闲时 | 回落到 **30s**（`connection.rs:1088` / `ui_cm_interface.rs:808`） | 不运行 |
| 每次处理量 | **一个任务的一块**（末尾 `break`，注释 `handle jobs one by one`） | 遍历所有任务各一块 |
| 写方向 | 无泵，每条 `Block` 驱动一次 `write` | 同 |

注：上游 `rustdesk_interval` 有 0.9× 硬下限（`src/common.rs:2484`），所以「1ms」实际最小 0.9ms。

SOS 的链式推进由两个真实事件触发（**不要退回定时器轮询**）：

- `handle_action` 处理完新任务/确认后踢一次（`src/net/connection.rs` 的 file_action 分支）；
- `ft_rx.recv()` 每写出一条响应后踢一次。

---

## 6. 路径与安全性

- `fs::get_path`（`libs/base/src/fs.rs:156`）是**恒等映射**，不做规范化。
- Windows 上 `path == "/"` 由 `fs::read_dir` 内部特殊处理成盘符列表（`:62-79`），
  不走系统调用 —— 所以根目录天然返回 C:/D:/E:。
- `/C:` → `C:\` 的转换在**客户端**（`flutter/lib/models/file_model.dart:528`），受控端不需要做。
  SOS 的 `normalize_path` 只是多一层宽容化，无害。
- 防穿越在**文件名级**： `validate_file_name_no_traversal`（`:504`）、
  `join_validated_path`（`:606`）、`validate_no_symlink_components`（`:560`），
  触发点是 `set_files` 与 `write()` 落盘。
- 一次性操作的 `validate_fs_path_argument`（`:549`）**只查非空 + 无 NUL**，不拒绝 `..`。
  所以「用 `std::fs` 还是 `fs::`」在这几个操作上**不是安全差异**。

---

## 7. SOS 侧的刻意偏差

### 7.1 remove_dir 递归语义（经确认保留现状）

上游 `remove_all_empty_dir`（`:1523`）只递归删**空目录与符号链接**，遇到文件就失败；
目录非空时它会报错而不是删除内容。SOS 用 `std::fs::remove_dir_all`，**会连文件一起删**。

保留理由：SOS 的定位是远程维护，控制端点「删除文件夹」期望的是删掉整棵树；
按上游语义会变成「报错」让用户困惑。代价是一次误操作不可逆 —— 改这里之前先确认产品意图。

### 7.2 其它可选差异（不是缺陷，别顺手「修」）

| 差异 | 上游 | SOS | 说明 |
| --- | --- | --- | --- |
| 文件数上限 | `check_file_count_limit`（`ui_cm_interface.rs:114`），选项未设时**无限制** | 无 | 上游默认也不限，行为已等价 |
| `overwrite_detection` | 按对端版本 `can_enable_overwrite_detection()` 门控 | 恒 `false` | 下载不做覆盖确认/断点续传；上传方向的 digest 流程仍然完整 |
| `FileType::Printer` | 支持远程打印（`MemoryCursor`） | 忽略类型，按普通文件读 | SOS 不支持远程打印 |
| FT 会话消息白名单 | `is_file_transfer_scoped_message` 只放行 FileAction/FileResponse | 未做 | 属于加固，不是功能；需要时再加 |
| `read_dir` 错误 id | `new_error(0, …)` | `new_error(-1, …)` | 无害 |
| 初始目录 | 授权后主动 `read_dir(dir, show_hidden)`（`connection.rs:2283`） | 同（`:310 announce_initial_dir`） | 已对齐 |

---

## 8. 改文件传输时的核对清单

1. **新增/修改一个 FileAction 分支**：先查 §2 表里上游的回包类型，再动 SOS 的 `reply_result` 或手工组包。
2. **涉及发数据块**：确认走的是 `process_send_job`（它已经做了 init），不要把 `job.read()` 挪到别处。
3. **涉及上传**：确认 `handle_data`（每块 write）、`handle_done`（modify_time）、
   `handle_digest`（三选一回包）三条路径都在。
4. **不要给文件传输加定时器**：推进靠 §5 的两个事件。
5. **改动后必须跑** `cargo test --manifest-path d:\code\rustdesk\sos-client\Cargo.toml`，
   并确认三条回归测试仍然通过（见 §9）。
6. **上游若升级**：先看 `libs/base/src/fs.rs`、`libs/base/protos/message.proto`、
   `src/ui_cm_interface.rs` 有没有变；这三处一变，本表就要重新核对。

---

## 9. 回归测试映射

| 测试 | 钉住的行为 | 去掉修复时的症状 |
| --- | --- | --- |
| `send_action_streams_file_blocks`（`file_transfer.rs:491`） | 下载：先发文件清单，再出数据块，最终 done | 去掉 init → `下载没有产出任何文件块`；去掉清单 → `必须先把文件清单发出去: Empty` |
| `read_empty_dirs_returns_empty_dirs_response`（`:545`） | `ReadEmptyDirs` 回 `EmptyDirs`，能识别嵌套空目录链 | 回 `Dir` 时类型断言失败 |

新增回归请照此办理：**做一次「把修复摘掉」的验证**，确认测试真的会失败，否则它钉不住任何东西。
