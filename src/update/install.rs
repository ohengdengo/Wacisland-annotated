//! 更新安装器：把下载好的新版本落盘、替换正在运行的程序并保证失败可回滚。
//!
//! 职责：本模块负责自动更新的「最后一步」，包含两个角色：
//! 1. 主进程侧（[`prepare`]）——把下载数据写进临时目录、备份当前 exe、拉起一个同版本的
//!    helper 进程（复制成 `apply.exe` 并带 `--apply-update` 参数启动），然后阻塞等待
//!    helper 发出「已就绪（armed）」信号，收到后返回 [`Prepared`]，由调用方决定何时 [`Prepared::commit`]。
//! 2. helper 侧（[`apply`]）——随新进程以 `--apply-update` 启动后，等待主进程提交信号，
//!    等主进程退出，用 `MoveFileExW` 覆盖安装目录里的 exe，再启动新版并确认其存活，
//!    失败则用备份恢复旧版并重新拉起旧进程。
//!
//! 在整体架构中的位置：被 `update` 模块的下载流程调用，依赖同级的 `http`（下载）、
//! `dialog`（失败提示）与 `config`（主题，用于错误弹窗样式）。
//!
//! 关键设计与坑：
//! - Windows 不允许覆盖正在运行的 exe，所以必须「另起一个 helper 进程 + 等主进程退出」，
//!   这也是为什么会有 `apply.exe` 这份自复制。
//! - 三个命名内核对象（armed / commit / ready）是父子进程间唯一的同步手段，
//!   名字里带一个随机 token（GUID 十六进制串），避免多实例互相踩踏；同时用
//!   全局互斥量 `GUARD` 保证同一时刻只有一个安装过程。
//! - 所有内核对象都放在 `Local\` 命名空间（仅当前会话可见），不需要跨会话权限。
//! - 覆盖操作必须重试：杀毒软件/索引服务常短暂占用 exe，表现为 ERROR_ACCESS_DENIED(5)、
//!   ERROR_SHARING_VIOLATION(32)、ERROR_LOCK_VIOLATION(33)，等待后重试通常能成功。
//! - 失败路径绝不能留下「既没有新版也没有旧版」的状态，所以每次替换前都先复制一份
//!   `previous.exe` 作为备份，并在新版启动失败时立刻回滚。

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::config::ThemeMode;
use windows::core::{w, HSTRING, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::System::Com::CoCreateGuid;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, OpenMutexW, OpenProcess, QueryFullProcessImageNameW,
    SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, SYNCHRONIZATION_SYNCHRONIZE,
};

use super::{check_cancel, Error, Result};

/// 全局安装互斥量名，用于保证同一时刻只有一个更新安装在执行。
///
/// 命名带版本后缀 `_v1`，将来语义变化时换新名字即可避免与旧版本互锁。
const GUARD: windows::core::PCWSTR = w!("Local\\Wacisland_Updating_v1");
/// 临时工作目录名前缀；完整形式为 `.wacisland-update-<32位十六进制token>`。
/// 以 `.` 开头可以让资源管理器默认隐藏，同时便于人工识别与清理。
const STAGE_PREFIX: &str = ".wacisland-update-";
/// helper 可执行文件名（自身副本），承担真正替换文件的动作。
const APPLIER: &str = "apply.exe";
/// 新版本安装包在临时目录中的文件名，下载完成后写入。
const DOWNLOAD: &str = "download.exe";
/// 旧版本备份文件名，用于替换失败时回滚。
const BACKUP: &str = "previous.exe";
/// 文件操作失败时的重试间隔；配合重试次数可覆盖杀软扫描窗口。
const IO_RETRY: Duration = Duration::from_millis(100);

/// 内核 HANDLE 的 RAII 包装，`Drop` 时自动 `CloseHandle`。
///
/// 用于事件对象、互斥量、进程句柄等所有需要显式关闭的内核对象。
struct Handle(HANDLE);

// Kernel event handles may be used and closed on any thread in this process.
// 中文注释：内核事件句柄本身是跨线程安全的，我们不会在 Rust 层面共享它，
// 但 Drop 可能发生在任意线程，因此手动实现 Send 以符合编译器约束。
unsafe impl Send for Handle {}

impl Handle {
    /// 创建（或打开）一个命名事件，并置为手动复位、初始未触发状态。
    ///
    /// 参数：`token` 是本次更新会话的随机标识，`name` 是事件角色名（armed/commit/ready）。
    /// 返回：成功时的事件句柄；若事件已存在（说明同名会话正在运行）则返回错误，
    /// 防止两个更新流程共用同一组信号。
    ///
    /// 注意：`CreateEventW` 即使对象已存在也会返回有效句柄，必须用 `GetLastError()`
    /// 区分「新建」与「已存在」，这是 Win32 的经典陷阱。
    fn event(token: &str, name: &str) -> Result<Self> {
        let name = event_name(token, name);
        unsafe {
            let handle = Self(CreateEventW(None, true, false, &name)?);
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Err(Error::Message("无法创建更新会话。"));
            }
            Ok(handle)
        }
    }

    /// 打开一个已存在的命名事件（helper 侧使用，事件由主进程创建）。
    ///
    /// 返回：需要 `SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE` 权限，
    /// 前者用于 `WaitForSingleObject`，后者用于 `SetEvent`。
    fn open_event(token: &str, name: &str) -> Result<Self> {
        let name = event_name(token, name);
        unsafe {
            Ok(Self(OpenEventW(
                SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE,
                false,
                &name,
            )?))
        }
    }

    /// 把事件置为已触发状态，用于通知对端「我这边某一步完成了」。
    fn signal(&self) -> Result<()> {
        unsafe {
            SetEvent(self.0)?;
        }
        Ok(())
    }

    /// 最多等待 `millis` 毫秒，超时返回 `false`。
    ///
    /// 只把 `WAIT_OBJECT_0` 视为成功；`WAIT_TIMEOUT`、`WAIT_ABANDONED` 等都按未就绪处理。
    fn wait(&self, millis: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, millis) == WAIT_OBJECT_0 }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// 拼出带会话 token 的命名事件全名。
///
/// 形如 `Local\Wacisland_Update_<token>_<name>`。放在 `Local\` 命名空间下，
/// 这样跨用户会话不可见，也无需额外权限。
fn event_name(token: &str, name: &str) -> HSTRING {
    HSTRING::from(format!("Local\\Wacisland_Update_{token}_{name}"))
}

/// 校验 token 是否为合法的会话标识：恰好 32 个 ASCII 十六进制字符。
///
/// 由于 token 会被拼进事件名与目录名，必须强制校验，防止外部传入 `..`、`\`
/// 等字符造成路径穿越或命名注入。
fn valid_token(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit())
}

/// `prepare` 的返回值：已就绪的一次更新会话。
///
/// 持有临时目录路径、helper 子进程句柄与 commit 事件。
/// 调用方在合适时机调用 [`Prepared::commit`]；若直接 drop（即用户取消或流程中断），
/// [`Drop`] 实现会杀掉 helper、删除临时文件，保证不残留垃圾。
pub(super) struct Prepared {
    /// 本次更新的临时工作目录。
    directory: PathBuf,
    /// helper 子进程；`--apply-update` 启动后在此等待 commit 信号。
    helper: Option<Child>,
    /// 提交事件句柄；signal 之后 helper 才会开始替换文件。
    commit: Handle,
    /// 是否已提交。未提交时 Drop 需要负责清理。
    committed: bool,
}

impl Prepared {
    /// 提交本次更新：通知 helper 可以继续（随后它会等主进程退出并替换 exe）。
    ///
    /// 注意：这里只是发信号，不等待替换完成——因为替换必须等本进程退出后才能进行。
    pub fn commit(mut self) -> Result<()> {
        self.commit.signal()?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if !self.committed {
            // 未提交说明流程被放弃：先杀掉 helper，避免它还在等待或已开始动作。
            if let Some(helper) = &mut self.helper {
                let _ = helper.kill();
                let _ = helper.wait();
            }
            // 再清理临时文件。顺序无所谓，但目录必须在文件删完之后才能删。
            let _ = fs::remove_file(self.directory.join(DOWNLOAD));
            let _ = fs::remove_file(self.directory.join(BACKUP));
            let _ = fs::remove_file(self.directory.join(APPLIER));
            let _ = fs::remove_dir(&self.directory);
        }
    }
}

/// 准备一次更新：落盘数据、备份旧版、启动 helper 并等待其就绪。
///
/// 参数：
/// - `data`：已下载的新版本 exe 完整字节；
/// - `version`：新版本号字符串，只用于透传给 helper 再传给新进程（`--update-ready`）；
/// - `cancel`：取消标志，在写文件与等待 helper 的循环中反复检查。
///
/// 返回：就绪的 [`Prepared`]；若 helper 在 8 秒内没有发出 armed 信号，或提前退出，
/// 则返回错误，调用方应提示「当前版本可继续使用」。
///
/// 注意：写入时按 128 KiB 分块并逐块检查取消，避免大文件一次性写入导致取消失效。
pub(super) fn prepare(data: &[u8], version: &str, cancel: &AtomicBool) -> Result<Prepared> {
    check_cancel(cancel)?;
    let installed = std::env::current_exe()?;
    // 用 GUID 生成 32 位十六进制 token：既保证唯一性，又天然满足 valid_token 的字符集要求。
    let token = format!("{:032x}", unsafe { CoCreateGuid()? }.to_u128());
    let armed = Handle::event(&token, "armed")?;
    let commit = Handle::event(&token, "commit")?;
    // 临时目录放在 exe 同目录下：同一卷内才能真正用 MoveFileExW 原子替换，
    // 跨卷会被系统降级为「复制+删除」，破坏原子性。
    let directory = installed.with_file_name(format!("{STAGE_PREFIX}{token}"));
    fs::create_dir(&directory)?;
    let mut prepared = Prepared {
        directory,
        helper: None,
        commit,
        committed: false,
    };
    let mut staged = File::create(prepared.directory.join(DOWNLOAD))?;
    for block in data.chunks(128 * 1024) {
        check_cancel(cancel)?;
        staged.write_all(block)?;
    }
    // 必须先 sync_all 再 drop：确保数据真正落盘，否则后面替换后崩溃可能得到半截 exe。
    staged.sync_all()?;
    drop(staged);
    fs::copy(&installed, prepared.directory.join(BACKUP))?;
    // 对备份也做一次 sync_all，否则断电后备份可能不完整，回滚会失败。
    File::options()
        .write(true)
        .open(prepared.directory.join(BACKUP))?
        .sync_all()?;
    // helper 是当前 exe 的副本：这样即使安装目录后续被替换，helper 自身已加载到内存，
    // 不会被自己正在执行的替换动作影响。
    let helper = prepared.directory.join(APPLIER);
    fs::copy(&installed, &helper)?;
    check_cancel(cancel)?;
    prepared.helper = Some(
        Command::new(helper)
            .arg("--apply-update")
            .arg(std::process::id().to_string())
            .arg(version)
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        check_cancel(cancel)?;
        if armed.wait(50) {
            return Ok(prepared);
        }
        // helper 提前退出（例如被杀软拦截）或超时，都视为启动失败。
        if prepared.helper.as_mut().unwrap().try_wait()?.is_some() || Instant::now() >= deadline {
            return Err(Error::Message("无法启动更新程序，当前版本可继续使用。"));
        }
    }
}

/// 查询是否已有另一个更新安装正在进行。
///
/// 实现方式是尝试以 `SYNCHRONIZATION_SYNCHRONIZE` 打开全局互斥量：
/// 能打开即说明互斥量存在（有人持有），返回 `true`。
/// 注意：这里拿到的句柄立即被 `Handle` 包装后在表达式结束时关闭，只做存在性探测。
pub(super) fn busy() -> bool {
    unsafe {
        OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, GUARD)
            .map(Handle)
            .is_ok()
    }
}

/// 新版进程启动后回执「我已经跑起来了」。
///
/// 由新版本自身在启动早期调用，通过 token 打开 `ready` 事件并置位，
/// helper 侧据此判定替换成功。token 非法或事件打不开时静默忽略，
/// 因为此时任何报错都没有可用的 UI 通道（新进程可能刚刚启动）。
pub(super) fn acknowledge_start(token: &str) {
    if valid_token(token) {
        if let Ok(event) = Handle::open_event(token, "ready") {
            let _ = event.signal();
        }
    }
}

/// 在后台线程里延迟清理上一次更新留下的临时目录。
///
/// 使用场景：新版启动成功后，`previous.exe` 仍被 helper 占着（helper 尚未退出），
/// 不能立刻删除，所以交给一个独立线程轮询等待。
///
/// 实现要点：最多重试 100 次（每次 100ms，约 10 秒），期间只要备份文件还在就继续等；
/// 备份消失后再删 download/apply，最后在 `apply.exe` 已不存在时删掉目录本身。
/// 注意：线程名固定为 `update-cleanup` 便于调试时识别；创建失败（极端资源紧张）时直接放弃清理。
pub(super) fn cleanup_later(token: &str) {
    if !valid_token(token) {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let stage = exe.with_file_name(format!("{STAGE_PREFIX}{token}"));
        let _ = std::thread::Builder::new()
            .name("update-cleanup".into())
            .spawn(move || {
                for _ in 0..100 {
                    // previous.exe 存在说明 helper 还持有旧文件句柄，继续等它释放。
                    if stage.join(BACKUP).exists() {
                        std::thread::sleep(IO_RETRY);
                        continue;
                    }
                    let _ = fs::remove_file(stage.join(DOWNLOAD));
                    let _ = fs::remove_file(stage.join(APPLIER));
                    // 只有 helper 自己也消失后目录才能删成功，否则说明它仍在运行。
                    if !stage.join(APPLIER).exists() {
                        let _ = fs::remove_dir(&stage);
                        break;
                    }
                    std::thread::sleep(IO_RETRY);
                }
            });
    }
}

/// 查询指定进程的完整映像路径（exe 绝对路径）。
///
/// 缓冲区固定 32768 个 UTF-16 单元（即 64 KiB），远超 Windows 路径上限，
/// 因此不需要处理「缓冲区不足」的分支。
/// 返回：路径 [`PathBuf`]；调用失败时上抛 Win32 错误。
fn process_image(process: &Handle) -> Result<PathBuf> {
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    unsafe {
        // 注意：`len` 既是入参（缓冲区容量）也是出参（实际字符数），调用后需按新值截断。
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )?;
    }
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

/// helper 主流程：等待提交信号 → 等主进程退出 → 替换 exe → 启动新版并确认。
///
/// 参数：
/// - `parent_pid`：主进程 PID，由启动方通过命令行传入，用于等待其退出；
/// - `version`：新版本号，透传给新进程的 `--update-ready`。
///
/// 返回：成功替换并确认新版存活时 `Ok(())`；失败时已尽力回滚并重新拉起旧版，
/// 只在无法回滚等极端情况下返回 `Err`。
///
/// 安全校验（缺一不可）：
/// 1. 自身必须位于 `<STAGE_PREFIX><token>` 目录下，且文件名必须是 `apply.exe`；
/// 2. 该临时目录的父目录必须与主进程 exe 所在目录（规范化后）一致，
///    防止有人在别的目录伪造一次更新来替换任意文件。
pub(super) fn apply(parent_pid: u32, version: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    let stage = exe.parent().ok_or(Error::Message("更新工作目录无效。"))?;
    let token = stage
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(STAGE_PREFIX))
        .filter(|token| valid_token(token))
        .filter(|_| exe.file_name().is_some_and(|name| name == APPLIER))
        .ok_or(Error::Message("更新会话无效。"))?;
    // 只申请最小权限：等待退出需要 SYNCHRONIZE，取映像路径需要 LIMITED_INFORMATION。
    let parent = Handle(unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            parent_pid,
        )?
    });
    let installed = process_image(&parent)?;
    // 关键安全校验：临时目录与主进程 exe 必须在同一目录，避免 helper 被诱导替换其他路径。
    if stage.parent().map(fs::canonicalize).transpose()?
        != installed.parent().map(fs::canonicalize).transpose()?
    {
        return Err(Error::Message("更新目标路径无效。"));
    }

    let armed = Handle::open_event(token, "armed")?;
    let commit = Handle::open_event(token, "commit")?;
    let ready = Handle::event(token, "ready")?;
    let guard = Handle(unsafe { CreateMutexW(None, false, GUARD)? });
    // CreateMutexW 同样存在「已存在也返回句柄」的陷阱，靠 GetLastError 判断是否已有安装在进行。
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err(Error::Message("另一项更新正在安装。"));
    }
    // 先告诉父进程「我准备好了」，父进程收到后才会走 commit。
    armed.signal()?;
    // 等待父进程提交，最多 20 秒；超时视为用户取消。
    if !commit.wait(20_000) {
        return Err(Error::Cancelled);
    }
    // 必须等主进程真正退出才能覆盖 exe；30 秒仍未退出则放弃并清理临时文件。
    if !parent.wait(30_000) {
        let _ = fs::remove_file(stage.join(DOWNLOAD));
        let _ = fs::remove_file(stage.join(BACKUP));
        drop(guard);
        show_failure("Wacisland 未能及时退出，更新已取消。");
        return Ok(());
    }

    let backup = stage.join(BACKUP);
    let download = stage.join(DOWNLOAD);
    // 先替换，再启动新版确认；任一步失败都尝试用备份恢复。
    let result = match replace(&download, &installed) {
        Ok(()) => match start_and_confirm(&installed, token, version, &ready) {
            Ok(()) => {
                // 新版确认存活后备份已无用途，直接删除。
                let _ = fs::remove_file(&backup);
                return Ok(());
            }
            Err(error) => {
                // 新版起不来：立即回滚。若连回滚都失败，必须把备份路径告诉用户，
                // 否则用户既没有可用程序也不知道旧版在哪。
                if let Err(restore) = replace(&backup, &installed) {
                    drop(guard);
                    show_failure(&format!(
                        "新版启动失败，Windows 暂时无法恢复旧版。\n{restore}\n旧版备份位于 {}",
                        backup.display(),
                    ));
                    return Ok(());
                }
                error
            }
        },
        Err(error) => {
            // 替换本身失败：旧版仍是原文件，备份可以直接删掉。
            let _ = fs::remove_file(&backup);
            error.into()
        }
    };
    // 到这里说明已回滚成功，需要把旧版重新拉起来，并通过参数把失败原因带给它显示。
    let old = Command::new(&installed)
        .arg("--update-rollback")
        .arg(token)
        .arg(format!("更新失败，已恢复原版本。\n{result}"))
        .spawn();
    // 先释放互斥量再处理启动失败，避免弹窗阻塞期间一直占着「正在安装」状态。
    drop(guard);
    if let Err(restart) = old {
        show_failure(&format!(
            "更新失败，旧版已保留。请手动打开 Wacisland。\n{result}\n{restart}"
        ));
    }
    Ok(())
}

/// 用 `MoveFileExW` 覆盖替换文件，并针对文件被占用做重试。
///
/// 参数：`from` 源文件，`to` 目标文件（已存在则被替换）。
/// 返回：成功 `Ok(())`；重试耗尽或遇到不可重试的错误时返回 [`io::Error`]。
///
/// 重试策略：最多 30 次、每次间隔 [`IO_RETRY`]，只对以下三种错误码重试：
/// - 0x80070005 `ERROR_ACCESS_DENIED`（杀软/系统正在持有）
/// - 0x80070020 `ERROR_SHARING_VIOLATION`（文件被其他进程打开）
/// - 0x80070021 `ERROR_LOCK_VIOLATION`（区域被锁定）
///
/// 注意：`MOVEFILE_WRITE_THROUGH` 保证移动操作在返回前已刷到磁盘，避免断电后目标文件损坏；
/// `MOVEFILE_REPLACE_EXISTING` 才是允许覆盖已存在文件的关键标志。
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    let from = HSTRING::from(from.as_os_str());
    let to = HSTRING::from(to.as_os_str());
    for attempt in 0..30 {
        let result = unsafe {
            MoveFileExW(
                &from,
                &to,
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        match result {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(error.code().0 as u32, 0x80070005 | 0x80070020 | 0x80070021)
                    && attempt < 29 =>
            {
                std::thread::sleep(IO_RETRY);
            }
            Err(error) => {
                // HRESULT 的低 16 位就是 Win32 错误码，还原成 io::Error 以便上层展示系统文案。
                return Err(io::Error::from_raw_os_error(
                    (error.code().0 & 0xffff) as i32,
                ))
            }
        }
    }
    unreachable!()
}

/// 启动新版进程，并等待它通过 `ready` 事件确认「已成功启动」。
///
/// 判定逻辑：
/// - 进程提前退出 → 启动失败；
/// - `ready` 事件被置位后还要持续 750ms 确认（期间只要进程没退出就认为稳定），
///   这样可以挡住「启动后立刻崩溃」的情况；
/// - 整体超过 20 秒仍未确认 → 超时失败。
///
/// 失败时负责杀掉并回收该子进程，避免留下僵尸进程占用 exe 导致回滚也失败。
fn start_and_confirm(installed: &Path, token: &str, version: &str, ready: &Handle) -> Result<()> {
    let mut candidate = Command::new(installed)
        .arg("--update-ready")
        .arg(token)
        .arg(version)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ready_since = None::<Instant>;
    let result = loop {
        // 用 try_wait 非阻塞探测：只要进程已退出就是失败，不关心退出码。
        match candidate.try_wait() {
            Ok(Some(_)) => break Err(Error::Message("新版未能正常启动。")),
            Err(error) => break Err(error.into()),
            Ok(None) => {}
        }
        if ready.wait(100) {
            // 记录首次观察到 ready 的时刻，之后持续观察 750ms 稳定期。
            let since = ready_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(750) {
                return Ok(());
            }
            std::thread::sleep(IO_RETRY);
        }
        if Instant::now() >= deadline {
            break Err(Error::Message("新版启动超时。"));
        }
    };
    // 走到这里说明确认失败，必须清理子进程，否则它会一直锁着 exe。
    let _ = candidate.kill();
    let _ = candidate.wait();
    result
}

/// 弹出更新失败的提示框，主题跟随系统（Auto）。
///
/// 这里刻意用独立的短函数包一层，是为了让 [`apply`] 里的失败路径保持可读，
/// 同时把 UI 细节集中在 `dialog` 模块。
fn show_failure(text: &str) {
    super::dialog::show_failure(text, ThemeMode::Auto);
}
