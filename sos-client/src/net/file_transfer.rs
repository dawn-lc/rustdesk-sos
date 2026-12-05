//! SOS 文件传输模块
//!
//! 完全遵循上游 `ui_cm_interface::handle_fs` 的逻辑，不做任何额外路径变换。
//! 读取目录用 `base::fs::read_dir`，路径为客户端传来的原始路径。
//! 空路径用 `Config::get_home()`，与上游 CM 一致。

use base::fs::{self, DataSource, JobType, TransferJob};
use base::message_proto::{
    file_action, FileAction, FileResponse, FileTransferBlock, FileTransferReceiveRequest,
    FileTransferSendRequest,
};
use base::message_proto::Message;
use hbb_common::ResultType;
use std::collections::HashMap;
use std::path::Path;
use tokio::sync::mpsc;

pub struct FileTransferHandler {
    send_jobs: HashMap<i32, TransferJob>,
    recv_jobs: HashMap<i32, TransferJob>,
    response_tx: mpsc::UnboundedSender<Message>,
}

/// 标准化 Windows 路径：将 /X:... 转换为 X:\...
#[cfg(windows)]
fn normalize_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('/') {
        if rest.len() >= 2 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':'
        {
            let drive_letter = rest.as_bytes()[0] as char;
            let sub = &rest[2..];
            if sub.is_empty() || sub == "/" {
                return format!("{}:\\", drive_letter);
            } else {
                let sub = sub.trim_start_matches('/');
                return format!("{}:\\{}", drive_letter, sub);
            }
        }
    }
    path.to_string()
}

#[cfg(not(windows))]
fn normalize_path(path: &str) -> String {
    path.to_string()
}

impl FileTransferHandler {
    pub fn new(tx: mpsc::UnboundedSender<Message>) -> Self {
        Self {
            send_jobs: HashMap::new(),
            recv_jobs: HashMap::new(),
            response_tx: tx,
        }
    }


    pub async fn handle_action(&mut self, action: &FileAction) {
        use file_action::Union::*;
        if let Some(ref union) = action.union {
            match union {
                ReadDir(rd) => Self::read_dir(&rd.path, rd.include_hidden, &self.response_tx),
                ReadEmptyDirs(rd) => {
                    Self::read_empty_dirs(&rd.path, rd.include_hidden, &self.response_tx)
                }
                Send(s) => {
                    let mut s2 = s.clone();
                    s2.path = normalize_path(&s2.path);
                    if let Err(e) = self.start_send_job(&s2) {
                        let _ = self.response_tx.send(fs::new_error(s2.id, e, s2.file_num));
                    }
                }
                Receive(r) => {
                    let mut r2 = r.clone();
                    r2.path = normalize_path(&r2.path);
                    if let Err(e) = self.start_receive_job(&r2) {
                        let _ = self.response_tx.send(fs::new_error(r2.id, e, r2.file_num));
                    }
                }
                Cancel(c) => {
                    self.send_jobs.remove(&c.id);
                    // 上传任务取消时必须清掉 `.download` / `.digest` 半成品：
                    // 上游 `ipc::FS::CancelWrite` 就是这么做的（`ui_cm_interface.rs:1122`），
                    // 不清理会在目标目录留下没人管的临时文件。
                    if let Some(job) = self.recv_jobs.remove(&c.id) {
                        job.remove_download_file();
                    }
                    log::info!("[FT] cancel id={} (both directions)", c.id);
                }
                RemoveDir(d) => Self::remove_dir(
                    &normalize_path(&d.path),
                    d.id,
                    d.recursive,
                    &self.response_tx,
                ),
                RemoveFile(f) => Self::remove_file(
                    &normalize_path(&f.path),
                    f.id,
                    f.file_num,
                    &self.response_tx,
                ),
                Create(c) => Self::create_dir(&normalize_path(&c.path), c.id, &self.response_tx),
                Rename(r) => Self::rename(
                    r.id,
                    &normalize_path(&r.path),
                    &r.new_name,
                    &self.response_tx,
                ),
                AllFiles(f) => Self::all_files(
                    &normalize_path(&f.path),
                    f.id,
                    f.include_hidden,
                    &self.response_tx,
                ),
                // 控制端对我们上一条 `NeedConfirm` digest 的答复：覆盖 / 跳过 / 从某个偏移续传。
                // 丢掉它会让上传在「目标已存在」时永久卡住（控制端等我们开始写块）。
                SendConfirm(r) => {
                    // 上传走 recv_jobs、下载续传走 send_jobs，与上游 `get_job` 的查找顺序一致。
                    let confirmed = match self.recv_jobs.get_mut(&r.id) {
                        Some(job) => job.confirm(r).await,
                        None => match self.send_jobs.get_mut(&r.id) {
                            Some(job) => job.confirm(r).await,
                            None => {
                                log::warn!("[FT] send_confirm for unknown id={}", r.id);
                                false
                            }
                        },
                    };
                    if !confirmed {
                        log::debug!("[FT] send_confirm id={} not applied", r.id);
                    }
                }
                // 协议新增变体时不 panic，但留一条日志便于发现「静默不支持」。
                other => log::warn!("[FT] unsupported file action: {other:?}"),
            }
        }
    }

    pub async fn handle_data(&mut self, block: &FileTransferBlock) {
        let id = block.id;
        if let Some(job) = self.recv_jobs.get_mut(&id) {
            if let Err(e) = job.write(block.clone()).await {
                let _ = self.response_tx.send(fs::new_error(id, e, block.file_num));
                self.recv_jobs.remove(&id);
            }
        }
    }

    /// 客户端通知传输完成：调用 modify_time() 将 .download 重命名为最终文件名
    pub fn handle_done(&mut self, id: i32, file_num: i32) {
        if let Some(job) = self.recv_jobs.remove(&id) {
            job.modify_time();
            log::info!("[FT] Receive job {} finalized (.download renamed)", id);
            let _ = self.response_tx.send(fs::new_done(id, file_num));
        }
    }

    /// 客户端通知传输错误：清理临时文件
    pub fn handle_error(&mut self, id: i32) {
        if let Some(job) = self.recv_jobs.remove(&id) {
            job.remove_download_file();
            log::info!("[FT] Receive job {} error, cleaned up temp files", id);
        }
    }

    /// 处理客户端发送的文件摘要（用于覆盖检测）
    /// 上传方向（控制端 → 本机）的 digest 校验。
    ///
    /// 控制端在发文件块**之前**先发一条 `FileResponse::Digest`，然后**等本端的回复**：
    /// 跳过 / 需要覆盖确认 / 可写。不回包的话它会一直等到超时再关流 —— 现场表现就是
    /// 「文件传输连上了、目录也能浏览，但一发文件就卡住随后断开」（实机 2026-12-06）。
    ///
    /// 三个分支与上游 `ipc::FS::CheckDigest` 一致：同名同大小 → 跳过；本地已有但不同 →
    /// 回一条 digest 让控制端弹覆盖确认；本地没有 → 直接放行。
    pub fn handle_digest(&mut self, digest: &base::message_proto::FileTransferDigest) {
        let id = digest.id;
        let file_num = digest.file_num;
        let Some(job) = self.recv_jobs.get_mut(&id) else {
            log::warn!("[FT] digest for unknown job id={id}, ignored");
            return;
        };
        // 本地目标路径 = 接收任务的根目录 + 该文件在批次里的相对名。
        let Some(file) = job.files().get(file_num as usize) else {
            log::warn!("[FT] digest file_num={file_num} out of range for id={id}");
            return;
        };
        let name = file.name.clone();
        let fs::DataSource::FilePath(root) = &job.data_source else {
            return;
        };
        let path = fs::TransferJob::join(root, &name);
        let path = path.to_string_lossy().to_string();

        let mut req = base::message_proto::FileTransferSendConfirmRequest {
            id,
            file_num,
            union: Some(
                base::message_proto::file_transfer_send_confirm_request::Union::OffsetBlk(0),
            ),
            ..Default::default()
        };

        match fs::is_write_need_confirmation(digest.is_resume, &path, digest) {
            Ok(result) => {
                job.set_digest(digest.file_size, digest.last_modified);
                match result {
                    fs::DigestCheckResult::IsSame => {
                        // 本地内容一模一样：告诉控制端这个文件不用传了。
                        req.set_skip(true);
                        let _ = self.response_tx.send(fs::new_send_confirm(req));
                        log::info!("[FT] digest id={id} file_num={file_num}: same, skip");
                    }
                    fs::DigestCheckResult::NeedConfirm(mut local) => {
                        // 本地已有同名但内容不同：回 digest，让控制端决定是否覆盖。
                        local.is_upload = digest.is_upload;
                        let mut msg = Message::new();
                        let mut fr = FileResponse::new();
                        fr.set_digest(local);
                        msg.set_file_response(fr);
                        let _ = self.response_tx.send(msg);
                        log::info!("[FT] digest id={id} file_num={file_num}: exists, asking to confirm");
                    }
                    fs::DigestCheckResult::NoSuchFile => {
                        let _ = self.response_tx.send(fs::new_send_confirm(req));
                        log::info!("[FT] digest id={id} file_num={file_num}: new file, proceed");
                    }
                }
            }
            Err(e) => {
                log::warn!("[FT] digest check failed for id={id} file_num={file_num}: {}", e);
                let _ = self
                    .response_tx
                    .send(fs::new_error(id, e.to_string(), file_num));
            }
        }
    }

    pub async fn poll_send_jobs(&mut self) {
        for id in self.send_jobs.keys().copied().collect::<Vec<_>>() {
            self.process_send_job(id).await;
        }
    }

    async fn process_send_job(&mut self, id: i32) {
        let job = match self.send_jobs.get_mut(&id) {
            Some(j) => j,
            None => return,
        };
        // **必须先打开数据流再读**。`TransferJob::read()` 只读取已打开的流，
        // 流为 None 时直接返回 `data stream is None` 的错误；上游 CM 侧的
        // `handle_read_jobs_tick` 也是先 `init_read_job_for_cm` 再 `job.read()`。
        // 漏掉这一步的后果是：任务建好了（`new read` 有日志），但一块都发不出去，
        // 控制端等到超时关流 —— 实机 2026-12-06 下载文件就是这么失败的。
        if let Err(e) = job.init_data_stream_for_cm().await {
            log::warn!("[FT] cannot open the file to send (id={}): {}", id, e);
            let _ = self.response_tx.send(fs::new_error(id, e, -1));
            self.send_jobs.remove(&id);
            return;
        }
        match job.read().await {
            Err(e) => {
                log::warn!("[FT] send job id={} read failed: {}", id, e);
                let _ = self.response_tx.send(fs::new_error(id, e, -1));
                self.send_jobs.remove(&id);
            }
            Ok(Some(blk)) => {
                let _ = self.response_tx.send(fs::new_block(blk));
            }
            Ok(None) if job.job_completed() => {
                log::info!("[FT] send job id={} done", id);
                let _ = self.response_tx.send(fs::new_done(id, -1));
                self.send_jobs.remove(&id);
            }
            Ok(None) => {}
        }
    }

    // ── 严格遵循上游 CM handle_fs 各分支，不做路径变换 ──

    /// 递归收集空目录（`FileAction::ReadEmptyDirs`）。
    ///
    /// 回包类型是 `FileResponse::EmptyDirs`，**不是** `Dir`：上游 CM 侧
    /// （`ui_cm_interface.rs:1629`）走的就是这条，把两者混用会让控制端拿到一份
    /// 目录列表当空目录集合解析。
    fn read_empty_dirs(dir: &str, include_hidden: bool, tx: &mpsc::UnboundedSender<Message>) {
        let path = normalize_path(dir);
        match fs::get_empty_dirs_recursive(&path, include_hidden) {
            Ok(dirs) => {
                let mut msg = Message::new();
                let mut fr = FileResponse::new();
                let mut resp = base::message_proto::ReadEmptyDirsResponse::new();
                resp.path = dir.to_owned();
                resp.empty_dirs = dirs.into();
                fr.set_empty_dirs(resp);
                msg.set_file_response(fr);
                let _ = tx.send(msg);
            }
            Err(e) => {
                log::warn!("[FT] read_empty_dirs failed for '{}': {}", dir, e);
                let _ = tx.send(fs::new_error(-1, e, -1));
            }
        }
    }

    /// 登录成功后主动下发一次初始目录列表（`LoginRequest::FileTransfer.dir`）。
    ///
    /// 上游在授权完成后立刻做这件事（`server/connection.rs:2283`），目的就是让控制端
    /// 「在某个文件夹上右键 → 传输文件」时直接落在那层目录。目录不可用时退化为家目录，
    /// 与上游的 `is_dir()` 判定一致（`:2265-2281`）。
    pub fn announce_initial_dir(&self, dir: &str, show_hidden: bool) {
        let mut target = dir.to_owned();
        let normalized = normalize_path(&target);
        if !normalized.is_empty() && !Path::new(&normalized).is_dir() {
            log::warn!(
                "[FT] initial dir '{}' from login request is not a directory, using home",
                dir
            );
            target.clear();
        }
        log::info!("[FT] initial listing: '{}' (show_hidden={})", target, show_hidden);
        Self::read_dir(&target, show_hidden, &self.response_tx);
    }

    fn read_dir(original_dir: &str, include_hidden: bool, tx: &mpsc::UnboundedSender<Message>) {
        // 标准化路径用于文件系统读取
        let normalized = normalize_path(original_dir);
        let path = if normalized.is_empty() {
            hbb_common::config::Config::get_home()
        } else {
            Path::new(&normalized).to_path_buf()
        };
        log::info!(
            "[FT] read_dir: original='{}' normalized='{}' path='{:?}'",
            original_dir,
            normalized,
            path
        );
        match fs::read_dir(&path, include_hidden) {
            Ok(mut fd) => {
                // 空路径 = 虚拟根目录 "/"，客户端基于此构造导航路径
                fd.path = if original_dir.is_empty() {
                    "/".to_string()
                } else {
                    original_dir.to_string()
                };
                log::info!(
                    "[FT] read_dir OK: {} entries, response_path='{}'",
                    fd.entries.len(),
                    fd.path
                );
                // 调试：记录前5个条目的名称和类型
                for (i, e) in fd.entries.iter().take(5).enumerate() {
                    log::info!(
                        "[FT] entry[{}]: name='{}' type={:?} is_hidden={} size={}",
                        i,
                        e.name,
                        e.entry_type.enum_value_or_default(),
                        e.is_hidden,
                        e.size
                    );
                }
                let mut msg = Message::new();
                let mut fr = FileResponse::new();
                fr.set_dir(fd);
                msg.set_file_response(fr);
                let _ = tx.send(msg);
            }
            Err(e) => {
                log::info!("[FT] read_dir FAIL: error={}", e);
                // 发送错误响应，否则客户端会一直重试
                let _ = tx.send(fs::new_error(-1, e, -1));
            }
        }
    }

    /// 删除 / 新建 / 重命名这类「一次性操作」的回包。
    ///
    /// 成功必须回 `FileTransferDone`（`fs::new_done`），**不能**回 `FileResponse::Dir`：
    /// 上游 `ui_cm_interface::handle_result` 的契约就是成功 → `new_done`。回 Dir 会让
    /// 控制端把「操作完成」当成一次目录列表去解析，界面于是不刷新（实机 2026-12-06：
    /// 文件确实删掉了，但控制端列表还显示着它）。
    fn reply_result<E: std::fmt::Display>(
        r: Result<(), E>,
        id: i32,
        file_num: i32,
        op: &str,
        tx: &mpsc::UnboundedSender<Message>,
    ) {
        match r {
            Ok(_) => {
                log::info!("[FT] {} ok (id={} file_num={})", op, id, file_num);
                let _ = tx.send(fs::new_done(id, file_num));
            }
            Err(e) => {
                log::warn!("[FT] {} failed (id={} file_num={}): {}", op, id, file_num, e);
                let _ = tx.send(fs::new_error(id, e, file_num));
            }
        }
    }

    fn remove_dir(path: &str, id: i32, recursive: bool, tx: &mpsc::UnboundedSender<Message>) {
        let r = if recursive {
            std::fs::remove_dir_all(Path::new(path))
        } else {
            std::fs::remove_dir(Path::new(path))
        };
        Self::reply_result(r, id, 0, "remove_dir", tx);
    }

    fn remove_file(path: &str, id: i32, file_num: i32, tx: &mpsc::UnboundedSender<Message>) {
        let r = std::fs::remove_file(Path::new(path));
        Self::reply_result(r, id, file_num, "remove_file", tx);
    }

    fn create_dir(path: &str, id: i32, tx: &mpsc::UnboundedSender<Message>) {
        let r = std::fs::create_dir_all(Path::new(path));
        Self::reply_result(r, id, 0, "create_dir", tx);
    }

    fn rename(id: i32, path: &str, new_name: &str, tx: &mpsc::UnboundedSender<Message>) {
        // 用 `base::fs::rename_file`：它内部处理了 Android 文档树等平台差异，自己拼
        // 「父目录 + 新名」会绕开那些判定。
        let r = fs::rename_file(path, new_name);
        Self::reply_result(r, id, 0, "rename", tx);
    }

    fn all_files(path: &str, id: i32, include_hidden: bool, tx: &mpsc::UnboundedSender<Message>) {
        match fs::get_recursive_files(path, include_hidden) {
            Ok(files) => {
                let _ = tx.send(fs::new_dir(id, path.to_owned(), files));
            }
            Err(e) => {
                let _ = tx.send(fs::new_error(id, e, -1));
            }
        }
    }

    fn start_send_job(&mut self, send: &FileTransferSendRequest) -> ResultType<()> {
        let job = TransferJob::new_read(
            send.id,
            JobType::Generic,
            String::new(),
            DataSource::FilePath(Path::new(&send.path).to_path_buf()),
            send.file_num,
            send.include_hidden,
            true,
            false,
        )?;
        // 上游在建读任务时**立刻**把文件清单发给对端（`process_new_read_job`，
        // `server/connection.rs:5669`）：控制端的传输列表靠这条 `new_dir` 才知道这一批
        // 要传哪些文件（目录下载尤其依赖它展开）。只发数据块、不发清单，控制端列表是空的。
        let files = job.files().to_owned();
        self.send_jobs.insert(send.id, job);
        let _ = self
            .response_tx
            .send(fs::new_dir(send.id, send.path.clone(), files));
        Ok(())
    }

    fn start_receive_job(&mut self, recv: &FileTransferReceiveRequest) -> ResultType<()> {
        let mut job = TransferJob::new_write(
            recv.id,
            JobType::Generic,
            String::new(),
            DataSource::FilePath(Path::new(&recv.path).to_path_buf()),
            recv.file_num,
            false,
            false,
            false,
        );
        job.set_files(recv.files.clone())?;
        // 协议带了总大小，不设置会让控制端的进度百分比算不出来（上游 `NewWrite`
        // 分支同样赋值：`ui_cm_interface.rs:1110`）。
        job.total_size = recv.total_size;
        self.recv_jobs.insert(recv.id, job);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{file_response, FileAction, FileTransferSendRequest};

    /// 下载方向回归：收到 `FileAction::Send` 之后必须真的读出文件块，并最终给出 done。
    ///
    /// 缺陷形态：`process_send_job` 直接调 `TransferJob::read()` 而没先打开数据流，
    /// `read()` 立刻返回 `data stream is None`，任务被静默删掉 —— 控制端一块都收不到，
    /// 只能等到超时关流。
    #[tokio::test]
    async fn send_action_streams_file_blocks() {
        let dir = std::env::temp_dir().join(format!("sos-ft-send-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("payload.bin");
        std::fs::write(&path, vec![7u8; 200 * 1024]).expect("write payload");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = FileTransferHandler::new(tx);

        let mut action = FileAction::new();
        let mut send = FileTransferSendRequest::new();
        send.id = 1;
        send.path = path.to_string_lossy().into_owned();
        action.set_send(send);
        handler.handle_action(&action).await;

        // 上游建读任务时会先发一条 `new_dir` 文件清单（服务器 `process_new_read_job`），
        // 控制端的传输列表靠它显示这一批文件。
        let first = rx.try_recv().expect("必须先把文件清单发出去");
        match first.file_response().union {
            Some(file_response::Union::Dir(ref d)) => {
                assert_eq!(d.id, 1);
                assert!(!d.entries.is_empty(), "文件清单不能是空的");
            }
            ref other => panic!("首条响应应是文件清单，实际 {other:?}"),
        }

        // 正常链路由「发完一块立刻续读下一块」驱动，这里手工推到结束。
        let mut bytes = 0usize;
        let mut done = false;
        for _ in 0..64 {
            handler.poll_send_jobs().await;
            while let Ok(msg) = rx.try_recv() {
                match msg.file_response().union {
                    Some(file_response::Union::Block(ref b)) => bytes += b.data.len(),
                    Some(file_response::Union::Done(_)) => done = true,
                    _ => {}
                }
            }
            if done {
                break;
            }
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert!(bytes > 0, "下载没有产出任何文件块");
        assert!(done, "下载始终没有结束（done）");
    }

    /// `FileAction::ReadEmptyDirs` 必须回 `FileResponse::EmptyDirs`。
    ///
    /// 混成 `Dir`（目录列表）会让控制端把列表当空目录集合解析；上游 CM 侧走的是
    /// `get_empty_dirs_recursive` + `set_empty_dirs`（`ui_cm_interface.rs:1629`）。
    #[tokio::test]
    async fn read_empty_dirs_returns_empty_dirs_response() {
        let root = std::env::temp_dir().join(format!("sos-ft-ed-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a").join("b")).expect("create nested");
        std::fs::write(root.join("payload.txt"), b"x").expect("write file");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = FileTransferHandler::new(tx);

        let mut action = FileAction::new();
        let mut rd = base::message_proto::ReadEmptyDirs::new();
        rd.path = root.to_string_lossy().into_owned();
        action.set_read_empty_dirs(rd);
        handler.handle_action(&action).await;

        let msg = rx.try_recv().expect("必须有回包");
        let _ = std::fs::remove_dir_all(&root);
        match msg.file_response().union {
            Some(file_response::Union::EmptyDirs(ref r)) => {
                assert!(!r.empty_dirs.is_empty(), "应至少识别出 a/b 这条空目录链");
            }
            ref other => panic!("应是 EmptyDirs 回包，实际 {other:?}"),
        }
    }
}
