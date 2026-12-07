//! CLI 子进程与 stdio 管道（《CLI智能体接入方案》§4.2 · 批次 B17 / 阶段 S1）。
//!
//! **这一层只解决"进程 + 三条管道 + 杀树 + 有界诊断缓冲"**，不认识 ACP 报文——报文在 `acp.rs`。
//! 拆两层的理由与 §3.2 一致：进程生命周期是可单测的机械活，报文协议是有版本分支的语义活，
//! 混在一起时 `fake_acp_agent.mjs` 的每个用例都要先起一次进程。
//!
//! 四条来自实测的硬约束（不是风格选择，动之前请先读出处）：
//!
//! 1. **必须用 `tokio::process::Command`，禁用 `tauri_plugin_shell` 的 sidecar 通道**
//!    （方案 §1.2「sidecar stdin 不可靠」行）：现证 `plugin_runner.rs` 的注释——
//!    `CommandChild::write()` 注入的 stdin 送达不可靠，零依赖脚本会永久阻塞到硬超时。
//! 2. **`kill_on_drop(true)`**：ACP 会话是长连接，持有者可能因 panic / 早返回丢管道，
//!    drop 时不杀就是孤儿 node 进程。
//! 3. **Windows 加 `CREATE_NO_WINDOW`**：桌面应用后台拉 CLI 不许弹控制台窗（与
//!    `script_cancel::kill_process_tree` 里 taskkill 的用法一致）。
//! 4. **stdin 管道必须全运行期持有，只在会话收尾时关**（方案 §6 S1 第 4 条 / 附录 A）：
//!    Qoder CLI CN 的实测语义是 **stdin EOF 即 ThreadManager 关停**，后续请求一律报
//!    `500 "ThreadManager is shut down"`。所以 `ChildStdin` 存在结构体里而不是写完就丢，
//!    关管道是显式动作（`close_stdin`）；`stdin_pipe_held_open_after_roundtrip` 用例钉住它。
//!
//! `program` 与 `args` 分离是方案 §4.1 的结论（ACP 入口有子命令 / flag / 宿主包脚本三种形态，
//! `node <bundle>/qoderclicn.js --acp` 的"可执行文件"是宿主 `node`）。参数直接进
//! `Command::args`，**全程不经 shell**——"禁 shell 展开"由类型保证，不靠事后正则。
//! （命令串合法性校验含 shell 元字符拒绝属条目解析层 §4.1，在 B19 的 `registry.rs`。）

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Mutex as TokioMutex;
use tokio::task::JoinHandle;

use crate::script_cancel::kill_process_tree;

/// stderr 环形缓冲容量（方案 §4.2 明写 256KB）。
///
/// 为什么是环形而不是"全收下"：CLI 的 debug 日志能写到几十 MB（`--verbose` 尤甚），
/// 全收会无界吃内存；全丢则崩了没法定位。留尾 256KB 是"崩溃原因几乎总在最后几行"
/// 与"内存有界"的折中，超限丢最旧并计数（`dropped_bytes`）。
pub const STDERR_RING_CAPACITY: usize = 256 * 1024;

/// 托管终端输出的缺省容量（量级出处见 `acp.rs` 的 `terminal/outputByteLimit` 处理）。
pub const TERMINAL_OUTPUT_CAPACITY: usize = 4 * 1024 * 1024;

/* ============================ 有界字节环 ============================ */

/// 只追加、只丢最旧的字节环（stderr 诊断与托管终端输出共用一套实现）。
///
/// 用 `VecDeque<u8>` 而不是 `Vec<u8>` + `drain(..)`：前者丢头部是 O(丢弃字节数) 的
/// pop_front，后者每次丢都要搬一遍全缓冲，256KB × 每行的量级下差异明显。
#[derive(Debug, Clone)]
pub struct ByteRing {
    inner: Arc<StdMutex<RingState>>,
    capacity: usize,
}

#[derive(Debug)]
struct RingState {
    buf: VecDeque<u8>,
    dropped_bytes: u64,
    chunks_pushed: u64,
}

impl ByteRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(RingState {
                buf: VecDeque::new(),
                dropped_bytes: 0,
                chunks_pushed: 0,
            })),
            capacity: capacity.max(1),
        }
    }

    /// 追加字节；超容量就从头部丢并累计丢弃量。
    pub fn push(&self, bytes: &[u8]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &b in bytes {
            if g.buf.len() >= self.capacity {
                g.buf.pop_front();
                g.dropped_bytes += 1;
            }
            g.buf.push_back(b);
        }
        g.chunks_pushed += 1;
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buf
            .len()
    }

    /// `len() == 0` 的语义化别名（同时压住 `len_without_is_empty`）。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 因超限被丢掉的最旧字节数——诊断文案要说"中间省略了 N 字节"才不算骗人。
    pub fn dropped_bytes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dropped_bytes
    }

    /// 追加次数（`read()` 每次拿到多少算一次，不等于行数）。
    pub fn chunks_pushed(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chunks_pushed
    }

    /// 尾部快照（UTF-8 有损解码，非法字节替换为 U+FFFD，绝不 panic）。
    pub fn snapshot(&self) -> String {
        let bytes: Vec<u8> = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.buf.iter().copied().collect()
        };
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// 尾部 `max_chars` 个字符（杀进程前留最后一条诊断用，§7.2「Work outliving a turn」条）。
    pub fn tail(&self, max_chars: usize) -> String {
        let text = self.snapshot();
        let total = text.chars().count();
        if total <= max_chars {
            return text;
        }
        text.chars().skip(total - max_chars).collect()
    }
}

impl Default for ByteRing {
    fn default() -> Self {
        Self::new(STDERR_RING_CAPACITY)
    }
}

/* ============================ 拉起规格 ============================ */

/// 拉起一个 CLI 子进程所需的最小规格。
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// 用户自填的额外环境变量（方案 §3.3 `cli_config.env`）。
    /// 本层**不预置任何厂商变量**（v3 拍板 B），继承父进程环境即可。
    pub env: Vec<(String, String)>,
}

impl SpawnSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env: Vec::new(),
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Windows 建进程不弹窗（`CREATE_NO_WINDOW`）。
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
}

/// 把 spec 翻成 `tokio::process::Command`（两条 spawn 路径共用同一套 flags，
/// 免得 ACP 管道和托管终端在 kill_on_drop / creation_flags 上跑偏）。
fn build_command(spec: &SpawnSpec, stdin: std::process::Stdio) -> Result<tokio::process::Command, String> {
    if spec.program.trim().is_empty() {
        return Err("CLI 可执行文件为空：请在条目里填写 command".into());
    }
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args)
        .kill_on_drop(true)
        .stdin(stdin)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = &spec.cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        // tokio::process::Command 在 Windows 上有自带的 creation_flags 固有方法，
        // 不需要 std::os::windows::process::CommandExt（std 的那个只对 std::process::Command 生效）。
        cmd.creation_flags(SpawnSpec::CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

/* ============================ ACP 进程（三条管道） ============================ */

/// 一个已拉起的 CLI 子进程：三条管道 + 可克隆的终止把手。
pub struct AgentProcess {
    pid: u32,
    /// stdin 存在字段里而不是 spawn 完就丢——见模块头第 4 条（EOF = 对端关停）。
    ///
    /// 用 `Option` 是因为 Windows 上让对端看到 EOF 的**唯一可靠动作是关掉写句柄**：
    /// `AsyncWrite::shutdown` 在 tokio 的 pipe 实现上不保证断开，实测里 fixture 收不到
    /// stdin end 事件。`Some` = 管道开着，`None` = 宿主已主动关停，写侧据此报错而不是
    /// 静默把报文写进一个已经没人读的地方。
    stdin: Arc<TokioMutex<Option<tokio::process::ChildStdin>>>,
    /// 逐行 stdout（`BufReader::lines()` 的产物）。`Option` 因为只能被取走一次。
    stdout_rx: Option<UnboundedReceiver<String>>,
    stderr: ByteRing,
    child: Arc<TokioMutex<Option<Child>>>,
    /// stdout 读到 EOF（对端关闭管道 / 进程退出）——崩溃检测的现成信号。
    stdout_eof: Arc<AtomicBool>,
    lines_read: Arc<AtomicU64>,
}

/// 可克隆的进程把手：读任务、会话循环、取消路径共用。
#[derive(Clone)]
pub struct ProcessHandle {
    pid: u32,
    child: Arc<TokioMutex<Option<Child>>>,
}

impl ProcessHandle {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 杀**整棵树**（复用 `script_cancel::kill_process_tree`，Windows 走 `taskkill /T /F`）。
    ///
    /// 为什么不能只 `Child::kill`：CLI 会 spawn 孙进程（npm 包装脚本 → bundle node → 工具子进程），
    /// 只杀父进程留孤儿——F049 在沙箱侧栽过的同一个坑（`script_cancel.rs:140-152` 注释）。
    ///
    /// 本方法刻意**不去抢 `child` 锁**：`wait_timeout` 会长时间持锁等退出，抢锁的 kill 会一起
    /// 挂住，"点停止"就退化成"等它自己退"。`taskkill` 按 pid 杀，不需要句柄；`start_kill()`
    /// 只在锁空闲时顺手做（双保险，非必需路径）。
    pub async fn kill_tree(&self) {
        kill_process_tree(self.pid);
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
    }

    /// 等进程退出，最多 `dur`。`None` = 超时仍活着；`Some(None)` = 退出码拿不到（被信号杀）。
    pub async fn wait_timeout(&self, dur: Duration) -> Option<Option<i32>> {
        let fut = async {
            let mut guard = self.child.lock().await;
            match guard.as_mut() {
                Some(child) => child.wait().await.ok().and_then(|status| status.code()),
                None => None,
            }
        };
        match tokio::time::timeout(dur, fut).await {
            Ok(code) => Some(code),
            Err(_elapsed) => None,
        }
    }

    /// 进程是否已退出（`try_wait` 不阻塞；锁被 `wait` 占着时保守返回 false）。
    pub fn try_has_exited(&self) -> bool {
        let mut guard = match self.child.try_lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(Some(_))),
            None => true,
        }
    }
}

impl AgentProcess {
    /// 拉起子进程并立刻开始排空 stdout / stderr。
    ///
    /// 必须在 tokio 运行时上下文里调（要 `tokio::spawn` 两个读任务）——S1 的调用点是
    /// `#[tokio::test]`，S2 是 `session_runner::run` 这个 async fn。
    pub fn spawn(spec: &SpawnSpec) -> Result<Self, String> {
        let mut cmd = build_command(spec, std::process::Stdio::piped())?;
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{e}", spec.program))?;
        let pid = child.id().unwrap_or(0);

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "子进程 stdin 管道未建立".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "子进程 stdout 管道未建立".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "子进程 stderr 管道未建立".to_string())?;

        let stderr_ring = ByteRing::new(STDERR_RING_CAPACITY);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let stdout_eof = Arc::new(AtomicBool::new(false));
        let lines_read = Arc::new(AtomicU64::new(0));

        // ---- stdout：BufReader::lines() 逐行交给报文层（§4.2 明写用 lines）----
        {
            let stderr_ring = stderr_ring.clone();
            let stdout_eof = stdout_eof.clone();
            let lines_read = lines_read.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stdout).lines();
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            lines_read.fetch_add(1, Ordering::Relaxed);
                            if tx.send(line).is_err() {
                                break; // 读侧已下线
                            }
                        }
                        Ok(None) => break, // EOF：对端关了 stdout
                        Err(e) => {
                            // 单行读错记进 stderr 环——这是崩溃归因唯一的落点。
                            stderr_ring.push(format!("\n[host] stdout 读取失败：{e}\n").as_bytes());
                            break;
                        }
                    }
                }
                stdout_eof.store(true, Ordering::Relaxed);
                // tx 在此 drop → recv() 返回 None → 报文层据此判定"对端已断"。
            });
        }

        // ---- stderr：独立任务排空进环（不排空会把子进程写阻塞）----
        {
            let ring = stderr_ring.clone();
            tokio::spawn(async move {
                let mut reader = stderr;
                let mut chunk = vec![0u8; 16 * 1024];
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(n) => ring.push(&chunk[..n]),
                        Err(_) => break,
                    }
                }
            });
        }

        Ok(Self {
            pid,
            stdin: Arc::new(TokioMutex::new(Some(stdin))),
            stdout_rx: Some(rx),
            stderr: stderr_ring,
            child: Arc::new(TokioMutex::new(Some(child))),
            stdout_eof,
            lines_read,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn stderr_ring(&self) -> ByteRing {
        self.stderr.clone()
    }

    /// stdout 已 EOF（对端关闭 / 进程退出）。崩溃检测看这个，别去轮询 pid。
    pub fn stdout_eof(&self) -> bool {
        self.stdout_eof.load(Ordering::Relaxed)
    }

    pub fn lines_read(&self) -> u64 {
        self.lines_read.load(Ordering::Relaxed)
    }

    pub fn handle(&self) -> ProcessHandle {
        ProcessHandle {
            pid: self.pid,
            child: self.child.clone(),
        }
    }

    /// stdin 句柄的共享引用，交给 `acp::AcpClient` 做写出。
    pub fn writer(&self) -> Arc<TokioMutex<Option<tokio::process::ChildStdin>>> {
        self.stdin.clone()
    }

    /// 取走 stdout 行流（只能取一次；第二次 `None` = 用法错，调用方须报错而非静默给空流）。
    pub fn take_stdout(&mut self) -> Option<UnboundedReceiver<String>> {
        self.stdout_rx.take()
    }

    /// 写出路径说明：本层**不提供** `write_line`。ACP 的唯一写入口是
    /// `acp::AcpClient::write_frame`（它负责补 `\n`、flush、以及在写失败时报"对端可能已退出"）。
    /// 这里再开一条只会让"管道什么时候被关"出现两种答案，正是 §6 S1 第 4 条要避免的。

    /// 显式关 stdin —— **只在会话收尾时调**（模块头第 4 条）。
    ///
    /// 实现是 flush 后**丢弃句柄**（不是 shutdown）：关掉写句柄才是对端能看见的 EOF。
    pub async fn close_stdin(&self) {
        let taken = { self.stdin.lock().await.take() };
        if let Some(mut handle) = taken {
            let _ = handle.flush().await;
            drop(handle);
        }
    }

    /// stdin 是否还开着（用例与诊断用：关了就是会话收尾，不该再有请求出去）。
    pub fn stdin_open(&self) -> bool {
        self.stdin
            .try_lock()
            .map(|g| g.is_some())
            .unwrap_or(true)
    }

    /// 终止：杀树 + 兜底 `start_kill`（§4.2「终止」条）。
    pub async fn kill(&self) {
        self.handle().kill_tree().await;
    }

    pub async fn wait_timeout(&self, dur: Duration) -> Option<Option<i32>> {
        self.handle().wait_timeout(dur).await
    }
}

/* ============================ 托管终端（terminal 系列的执行体） ============================ */

/// 一个被宿主托管的终端进程：stdout+stderr 合并进有界环，可等退出 / 可杀。
///
/// §4.3 明确"砍掉 terminal = 这类 agent 的工具卡只有'启动了'没有结果"，所以 S1 就把
/// 执行体做出来（配合 `acp.rs` 的闸门：有额度才让 create）。
pub struct TerminalProcess {
    pid: u32,
    output: ByteRing,
    handle: ProcessHandle,
    /// 两个排空任务（stdout / stderr）的句柄。
    ///
    /// 为什么留着句柄而不是 fire-and-forget：wait_for_exit 只等到进程退出，而管道里
    /// 的字节还在路上——先回退出码再去读 terminal/output 就会偶发拿到空输出。
    /// wait_exit 里 join 这两个句柄，输出环才是退出即完整。
    readers: Arc<TokioMutex<Vec<JoinHandle<()>>>>,
}

impl TerminalProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn output_ring(&self) -> ByteRing {
        self.output.clone()
    }

    /// 取一个可跨锁使用的把手（`terminal/wait_for_exit` 要等，不能握着注册表的锁等）。
    pub fn handle(&self) -> TerminalHandle {
        TerminalHandle {
            child: self.handle.clone(),
            readers: self.readers.clone(),
        }
    }

    /// 按 ACP `TerminalOutputResponse` 的字段拼应答（`output` / `truncated` / `exitStatus`）。
    pub fn output_envelope(&self) -> Value {
        let dropped = self.output.dropped_bytes() > 0;
        json!({
            "output": self.output.snapshot(),
            "truncated": dropped,
            "exitStatus": Value::Null,
        })
    }

    pub async fn kill(&self) {
        self.handle.kill_tree().await;
    }
}

/// 终端把手（克隆后可在注册表锁外等待 / 终止）。
#[derive(Clone)]
pub struct TerminalHandle {
    child: ProcessHandle,
    readers: Arc<TokioMutex<Vec<JoinHandle<()>>>>,
}

impl TerminalHandle {
    pub fn pid(&self) -> u32 {
        self.child.pid()
    }

    /// 等退出码；超时或没有退出码（被信号杀）返回 null，与 `WaitForTerminalExitResponse` 对齐。
    pub async fn wait_exit(&self, dur: Duration) -> Value {
        let code = self.child.wait_timeout(dur).await;
        if code.is_some() {
            // 进程已退：等两个排空任务读到 EOF，输出环此后不再变。
            self.drain_readers().await;
        }
        match code {
            Some(Some(c)) => json!(c),
            _ => Value::Null,
        }
    }

    /// join 排空任务（每个 2s 上限：管道挂着时不该把应答永久拖住）。
    async fn drain_readers(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut g = self.readers.lock().await;
            std::mem::take(&mut *g)
        };
        for h in handles {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }

    pub async fn kill(&self) {
        self.child.kill_tree().await;
    }
}

/// 拉起一个托管终端：stdin 走 null（终端命令不读 stdin），stdout+stderr 合并进同一个环。
pub fn spawn_terminal(spec: &SpawnSpec, output_capacity: usize) -> Result<TerminalProcess, String> {
    let mut cmd = build_command(spec, std::process::Stdio::null())?;
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("terminal/create 启动 {} 失败：{e}", spec.program))?;
    let pid = child.id().unwrap_or(0);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "terminal stdout 管道未建立".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "terminal stderr 管道未建立".to_string())?;

    let output = ByteRing::new(output_capacity.max(1));
    let mut readers: Vec<JoinHandle<()>> = Vec::new();
    // stdout 与 stderr 合并进同一个环：终端语义就是"混在一起的回显"，
    // T3 clientTerminals 也是单流。两个类型不同，只能各起一个排空任务。
    {
        let ring = output.clone();
        readers.push(tokio::spawn(async move {
            let mut reader = stdout;
            let mut chunk = vec![0u8; 16 * 1024];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => ring.push(&chunk[..n]),
                    Err(_) => break,
                }
            }
        }));
    }
    {
        let ring = output.clone();
        readers.push(tokio::spawn(async move {
            let mut reader = stderr;
            let mut chunk = vec![0u8; 16 * 1024];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => ring.push(&chunk[..n]),
                    Err(_) => break,
                }
            }
        }));
    }

    Ok(TerminalProcess {
        pid,
        output,
        handle: ProcessHandle {
            pid,
            child: Arc::new(TokioMutex::new(Some(child))),
        },
        readers: Arc::new(TokioMutex::new(readers)),
    })
}

/* ============================ 单元测试 ============================ */

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// fixture 的绝对路径。它是**数据文件**（§6 S1 开工前置实测 ②：不新建 integration
    /// test target，`.mjs` 只放 `tests/fixtures/` 当素材）。
    pub(crate) fn fake_agent_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("fake_acp_agent.mjs")
    }

    #[test]
    fn ring_keeps_tail_and_counts_dropped() {
        let ring = ByteRing::new(8);
        ring.push(b"abcdefghij"); // 10 字节进 8 字节的环
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.snapshot(), "cdefghij");
        assert_eq!(ring.dropped_bytes(), 2);
        assert!(!ring.is_empty());
    }

    #[test]
    fn ring_across_many_pushes_drops_oldest_first() {
        // 反例判别：若实现改成"超容量就整体清空"，期望值会是 ""，本用例立刻红。
        let ring = ByteRing::new(10);
        for _ in 0..50 {
            ring.push(b"xy");
        }
        assert_eq!(ring.len(), 10);
        assert_eq!(ring.snapshot(), "xyxyxyxyxy");
        assert_eq!(ring.dropped_bytes(), 90);
        assert_eq!(ring.chunks_pushed(), 50);
    }

    #[test]
    fn ring_tail_and_invalid_utf8_are_safe() {
        let ring = ByteRing::new(16);
        ring.push(&[0xff, 0xfe, b'o', b'k']);
        assert!(ring.snapshot().contains("ok"));
        ring.push(b"ABCDE");
        assert_eq!(ring.tail(2), "DE");
        assert_eq!(ring.tail(999).chars().count(), ring.len());
    }

    #[tokio::test]
    async fn spawn_rejects_blank_program() {
        let err = AgentProcess::spawn(&SpawnSpec::new("  ", vec![]))
            .err()
            .expect("空白 program 不该起得来");
        assert!(err.contains("command") || err.contains("为空"), "err={err}");
    }

    #[tokio::test]
    async fn spawn_roundtrips_lines_and_collects_stderr() {
        // 最小现证：三条管道都通、行序不乱、stderr 进环。
        let spec = SpawnSpec::new(
            "node",
            vec![
                "-e".into(),
                "console.error('to-stderr');console.log('L1');console.log('L2');process.exit(0);"
                    .into(),
            ],
        );
        let mut proc = AgentProcess::spawn(&spec).expect("spawn node");
        let mut stdout = proc.take_stdout().expect("first take");
        assert_eq!(stdout.recv().await, Some("L1".into()));
        assert_eq!(stdout.recv().await, Some("L2".into()));
        assert!(proc.take_stdout().is_none(), "stdout 只能取走一次");
        let _ = proc.wait_timeout(Duration::from_secs(10)).await;
        // stderr 排空任务与 stdout 之间没有 happens-before，给它轮询窗口而不是死等。
        let mut seen = String::new();
        for _ in 0..50 {
            seen = proc.stderr_ring().snapshot();
            if seen.contains("to-stderr") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen.contains("to-stderr"), "stderr ring = {seen:?}");
        assert!(proc.stdout_eof());
        assert_eq!(proc.lines_read(), 2);
    }

    #[tokio::test]
    async fn fake_agent_fixture_exists() {
        // fixture 没落盘时这条先红——比让 acp 层报"spawn 失败"更好归因。
        assert!(
            fake_agent_path().exists(),
            "缺 fixture：{}",
            fake_agent_path().display()
        );
    }

    #[tokio::test]
    async fn kill_terminates_whole_process_tree() {
        // §7.4「停止后无残留进程（孙进程重点）」的进程层地基。
        // 判别性：把 kill_tree 里的 `kill_process_tree(pid)` 去掉、只留 `start_kill()`
        // （只杀父），孙进程会继续活着 → 本用例红。变异自证见 handoff_1207_B17.md 第 5 节。
        if !cfg!(windows) {
            // kill_process_tree 在非 Windows 是空实现（script_cancel.rs:176-181 明写
            // "不引入未验证的进程组语义"），所以这条判据只在 Windows 成立。本机即 Windows。
            eprintln!("skip: 非 Windows，杀树语义由调用方 kill() 兜底，不在此断言");
            return;
        }
        let script = r#"
const { spawn } = require('child_process');
const kid = spawn(process.execPath, ['-e', 'setInterval(function(){},1000)'], { stdio: 'ignore' });
process.stdout.write('GPID=' + kid.pid + '\n');
setTimeout(function(){}, 120000);
"#;
        let spec = SpawnSpec::new("node", vec!["-e".into(), script.into()]);
        let mut proc = AgentProcess::spawn(&spec).expect("spawn parent");
        let mut stdout = proc.take_stdout().expect("first take");
        let line = tokio::time::timeout(Duration::from_secs(30), stdout.recv())
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let gpid: u32 = line
            .strip_prefix("GPID=")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or_else(|| panic!("拿不到孙进程 pid，首行={line:?}"));
        assert!(win_pid_alive(gpid), "孙进程本应先活着再被杀");

        proc.kill().await;
        // taskkill /T /F 是异步生效的，轮询到"没了"为止（上限 5s）。
        let mut gone = false;
        for _ in 0..50 {
            if !win_pid_alive(gpid) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(gone, "孙进程 pid={gpid} 在杀树 5s 后仍存活 ⇒ 只杀了父进程");
    }

    #[tokio::test]
    async fn terminal_output_ring_captures_stdout_and_exit_code() {
        let spec = SpawnSpec::new(
            "node",
            vec!["-e".into(), "console.log('hello-term');process.exit(3);".into()],
        );
        let term = spawn_terminal(&spec, 4096).expect("spawn terminal");
        let handle = term.handle();
        let code = handle.wait_exit(Duration::from_secs(30)).await;
        assert_eq!(code, json!(3), "退出码应原样给出");
        // 输出环的排空与退出之间同样无 happens-before，轮询。
        let mut text = String::new();
        for _ in 0..50 {
            text = term.output_ring().snapshot();
            if text.contains("hello-term") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(text.contains("hello-term"), "terminal output = {text:?}");
        assert!(term.output_envelope()["output"].is_string());
    }

    #[cfg(windows)]
    fn win_pid_alive(pid: u32) -> bool {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .creation_flags(0x0800_0000)
            .output();
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout).to_lowercase();
                text.contains(&pid.to_string())
            }
            // 查不了就保守判"还活着"，让上面的轮询继续，别把工具失败当成进程已死。
            Err(_) => true,
        }
    }

    #[cfg(not(windows))]
    fn win_pid_alive(_pid: u32) -> bool {
        false
    }
}
