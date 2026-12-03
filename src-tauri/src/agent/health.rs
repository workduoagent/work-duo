//! 活体回路（AgentStudio 升级 T2 · 审计 §2.2 的正面解法）。
//!
//! 一句话：让**工程自己声明"怎么算活着"**（构建 / 测试 / lint 命令），run 收尾时由引擎跑一遍，
//! 不通过就把运行记成"没干成"，并把失败明细（文件 / 行 / 消息）落到 `agent_run_health`。
//!
//! 修的是哪件事：步骤级断言（`file_nonempty` / `text_contains` / `command_succeeded`）只能证明
//! "这一步跑过一条命令且退出 0"，证明不了整个工程还能构建。于是它改坏 20 个文件之后照样
//! 报 `succeeded`——台账在最要命的时刻说了谎。审计原话：**"它不知道自己把项目改坏了"**。
//!
//! 四条口径要记住：
//!  1. **命令不过审批**，但走与 `native__execute_command` **同一条**边界规则
//!     （`ensure_command_in_boundary`）和同一个执行器（`run_host_command`）。
//!     不审批是因为命令是用户在工程设置里显式写下的（等价预授权白名单）；
//!     共用执行器是因为一旦分叉出第二条命令通道，迟早出现"工具拦得住、引擎放行"。
//!  2. **非 0 退出是结论，不是错误**。工具层把非 0 报成 `ExecutionFailed`，
//!     这里把它当成"项目不活"的证据记账——两种语义不能混，所以 `exit_code = NULL`
//!     专门留给"进程根本没跑成"（启动失败 / 等待失败）。
//!  3. **没声明就一条都不跑**，也不报错。未绑工程、没配命令，运行行为与 T2 之前完全一致。
//!  4. 失败明细**尽力解析**：内置几套真实存在的输出格式（cargo / tsc / vitest / eslint / go / pytest），
//!     解析不出来就退回退出码 + 末段输出摘要。**不假装能解析一切**——
//!     一个号称通用的解析器只会让用户以为"没报行号就是没问题"。

use sqlx::{Row, SqlitePool};

use crate::agent::engine::native::exec::{ensure_command_in_boundary, run_host_command};

/// 单条检查的默认超时（秒）。真实构建/测试普遍超 60s，沿用工具层那个硬超时会让所有检查"必然失败"。
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;
/// 上限：再长就该由 CI 干了，不是 run 收尾该等的东西。
pub const MAX_TIMEOUT_SECS: u64 = 1800;
/// 失败明细落库条数上限（超出只在 summary 报数，不静默丢）。
const MAX_FAILURES: usize = 40;
/// 回灌给模型的摘要里最多带几行输出。
const SUMMARY_LINES: usize = 12;

/// 一条活体检查声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub kind: String,
    pub name: String,
    pub command: String,
    pub timeout_secs: u64,
}

/// 解析出的一处失败位置。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Failure {
    pub file: String,
    pub line: u32,
    pub message: String,
}

/// 一次运行的活体结论。
#[derive(Debug, Clone)]
pub struct Report {
    /// 未通过的条数（0 = 全绿）。总数已经写在 `detail` 里，不重复存字段。
    pub failed: usize,
    /// 人读一句，直接进 `agent_run.error`（台账要能回答"哪条检查没过、报了什么"）。
    pub detail: String,
}

impl Report {
    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }
}

/// 解析 `agent_project.health_checks` 的 JSON 文本。
///
/// 容错口径：**坏的一条丢掉，好的一条不留**。整列是用户手填/外部工具写进来的，
/// 一处坏 JSON 不该让其它检查全部不跑；但也不做"猜着补全"——命令猜错就是跑错东西。
/// `kind` 缺省为 `custom`；`name` 缺省为 `"kind #序号"`；`timeout_sec` 越界按上限夹住。
pub fn parse_checks(raw: &str) -> Vec<Check> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let arr = match value.as_array() {
        Some(a) => a.clone(),
        // 兼容"单个对象"写法（外部驱动少写一层数组时不至于整列失效）
        None => match value.is_object() {
            true => vec![value],
            false => return Vec::new(),
        },
    };
    let mut out = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let command = item
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(command) = command else {
            tracing::warn!("[agent] health: 第 {} 条活体检查缺 command，已跳过（不做猜补）", idx + 1);
            continue;
        };
        let kind = item
            .get("kind")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("custom")
            .to_string();
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        let name = if name.is_empty() {
            format!("{kind} #{}", idx + 1)
        } else {
            name
        };
        let timeout = item
            .get("timeout_sec")
            .and_then(|v| v.as_u64())
            .filter(|s| *s > 0)
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .min(MAX_TIMEOUT_SECS);
        out.push(Check { kind, name, command: command.to_string(), timeout_secs: timeout });
    }
    out
}

/// 从命令输出里抽失败位置。覆盖真实存在的那几类格式，其余不猜。
///
/// 返回 `(明细, 被上限挤掉的条数)`——挤掉的要能说出来，静默截断是 §2 #11 那类错误。
pub fn parse_failures(stdout: &str, stderr: &str) -> (Vec<Failure>, usize) {
    // ① `path:line` / `path:line:col`：cargo(-->)、tsc、eslint、vitest、jest、go 的 file_test.go:12:3
    // ② `File "x.py", line 42`：python / pytest / traceback
    // ③ `at ... (src/a.ts:1:2)`：node 栈（与 ① 同一正则覆盖，不另写一条）
    // tsc 的行号在括号里（`runs.tsx(42,7):`），cargo / vitest / eslint 用冒号，
    // 有的输出用空格分隔——分隔符统一放宽到 `: / 空格 / (`，别写死冒号（写死会让 tsc 全军覆没）。
    let re_path_line = regex::Regex::new(
        r"(?m)([\w\-./\\]+\.(?:rs|ts|tsx|mts|cts|js|jsx|mjs|cjs|py|go|java|kt|vue|svelte|sql))[:\s(]+(\d{1,6})",
    );
    let re_pyfile = regex::Regex::new(r#"(?m)File "([^"]+)", line (\d{1,6})"#);
    let blob = format!("{stdout}\n{stderr}");

    let mut seen: std::collections::HashSet<(String, u32)> = Default::default();
    let mut out: Vec<Failure> = Vec::new();
    let mut dropped = 0usize;

    // message 的取法（这是"报得出哪一行"之外的一半——"为什么"）。优先级：
    //  1. 命中位置之后同一行还有内容 → 用它（tsc `src/a.ts(42,7): error TS2304: …`）；
    //     但 `in main` 这种"函数名尾巴"不算信息（python  traceback 每行都以它结尾）；
    //  2. 上一行是错误/警告标题 → 用上一行（cargo：`error[E0308]: mismatched types` 在 `--> file:12:5` 之上）；
    //  3. 否则取下一行非空行（python：`File "x", line 42, in main` 之下就是出错的语句本身）。
    // 早先这里直接把命中片段（=文件路径）当 message 写进台账，等于把
    // "fail.py:4 ｜ fail.py" 这种废话给用户看——位置报了两次，原因一个字没多说。
    let message_for = |at: usize, end: usize| -> String {
        let line_start = blob[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let line_end = blob[end..].find('\n').map(|i| end + i).unwrap_or(blob.len());
        let rest = blob[line_end.min(end)..]
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .trim_start_matches([',', ':', ' ', ')'])
            .trim()
            .to_string();
        let informative = |s: &str| s.chars().count() >= 4 && !s.starts_with("in ");
        if informative(&rest) {
            return rest.chars().take(200).collect();
        }
        let prev = blob[..line_start]
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_string();
        let prev_is_header = prev.contains("error") || prev.contains("warning") || prev.contains("assert");
        let next = blob[line_end..]
            .lines()
            .skip(1)
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_string();
        let pick = if prev_is_header {
            prev
        } else if !next.is_empty() {
            next
        } else {
            prev
        };
        pick.chars().take(200).collect()
    };

    let mut push = |file: &str, line: u32, at: usize, end: usize| {
        let file = file.trim().replace('\\', "/");
        if file.is_empty() {
            return;
        }
        if !seen.insert((file.clone(), line)) {
            return; // 同一处重复出现（cargo 常一条报三遍）不占额度
        }
        if out.len() >= MAX_FAILURES {
            dropped += 1;
            return;
        }
        let message = message_for(at, end);
        out.push(Failure { file, line, message });
    };

    for (re, _) in [(&re_path_line, true), (&re_pyfile, false)] {
        let Ok(re) = re else { continue };
        for cap in re.captures_iter(&blob) {
            let Some(f) = cap.get(1) else { continue };
            let Some(l) = cap.get(2) else { continue };
            let line = l.as_str().parse::<u32>().unwrap_or(0);
            push(f.as_str(), line, f.start(), l.end());
        }
    }
    (out, dropped)
}

/// 末段输出摘要（进 `summary` 与台账 error）：取非空行的最后若干行。
fn tail_summary(stdout: &str, stderr: &str) -> String {
    let blob = format!("{stdout}\n{stderr}");
    let lines: Vec<&str> = blob.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
    let take: Vec<&str> = lines.iter().rev().take(SUMMARY_LINES).cloned().collect();
    let mut take = take;
    take.reverse();
    take.join(" ⏎ ").chars().take(600).collect::<String>()
}

/// 读工程的活体检查声明。未绑工程 / 列缺失 / 坏 JSON → 空表（引擎一条都不跑）。
pub async fn load_checks(pool: &SqlitePool, project_id: Option<&str>) -> Vec<Check> {
    let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let raw: Option<String> = sqlx::query("SELECT health_checks FROM agent_project WHERE id = ?")
        .bind(pid)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .and_then(|r| r.try_get::<Option<String>, _>("health_checks").ok().flatten());
    match raw {
        Some(text) => parse_checks(&text),
        None => Vec::new(),
    }
}

/// run 收尾执行活体检查：逐条跑、逐条落库，返回总结论。
///
/// 返回 `None` 表示"这个工程没声明检查"——调用方据此**什么都不做**（不降级、不写库、不改终态），
/// 保证 T2 对没配置的工程零行为变化。
///
/// 串行而非并行：多个 `cargo test` / `vitest` 并发会把 CPU 抢满，
/// 于是"慢"被误判成"超时失败"——那是自己造出来的假阴性。
pub async fn run_for_run(
    pool: &SqlitePool,
    run_id: &str,
    project_id: Option<&str>,
    workspace: Option<&str>,
) -> Option<Report> {
    let checks = load_checks(pool, project_id).await;
    if checks.is_empty() {
        return None;
    }
    let cwd = workspace.map(str::trim).filter(|s| !s.is_empty()).map(std::path::PathBuf::from);
    let mut failed = 0usize;
    let mut notes: Vec<String> = Vec::new();

    for (idx, c) in checks.iter().enumerate() {
        let seq = (idx + 1) as i64;
        let started = std::time::Instant::now();
        let (exit_code, timed_out, stdout, stderr, note): (
            Option<i32>,
            bool,
            String,
            String,
            Option<String>,
        ) = match ensure_command_in_boundary(&c.command) {
            Err(_) => (
                None,
                false,
                String::new(),
                String::new(),
                Some("命令越出工程边界，引擎拒跑（与 native__execute_command 同一条规则）".to_string()),
            ),
            Ok(()) => match cwd.as_ref() {
                None => (None, false, String::new(), String::new(), Some("未绑定工作区，无处执行".to_string())),
                Some(dir) => {
                    match run_host_command(&c.command, dir, c.timeout_secs).await {
                        Ok(o) => (o.exit_code, false, o.stdout, o.stderr, None),
                        Err(e) => (
                            None,
                            matches!(e, crate::agent::engine::native::exec::CmdRunError::Timeout(_)),
                            String::new(),
                            String::new(),
                            Some(match e {
                                crate::agent::engine::native::exec::CmdRunError::Timeout(s) =>
                                    format!("超时 {s}s，已强制终止"),
                                crate::agent::engine::native::exec::CmdRunError::Spawn(m) =>
                                    format!("进程启动失败：{m}"),
                                crate::agent::engine::native::exec::CmdRunError::Wait(m) =>
                                    format!("进程等待失败：{m}"),
                            }),
                        ),
                    }
                }
            },
        };
        let passed = note.is_none() && !timed_out && exit_code == Some(0);
        let (fails, dropped) = if passed { (Vec::new(), 0usize) } else { parse_failures(&stdout, &stderr) };
        let mut summary = match &note {
            Some(n) => n.clone(),
            None if passed => format!("通过（退出码 0，耗时 {}ms）", started.elapsed().as_millis()),
            None if timed_out => "超时".to_string(),
            None => format!("退出码 {exit_code:?}"),
        };
        if !fails.is_empty() {
            summary.push_str(&format!("，解析出 {} 处失败位置", fails.len()));
        }
        if dropped > 0 {
            summary.push_str(&format!("（另有 {dropped} 处因上限未记）"));
        }
        let failures_json = if fails.is_empty() {
            None
        } else {
            serde_json::to_string(&fails).ok()
        };
        if !passed {
            failed += 1;
            let loc = fails.first().map(|f| format!(" {}:{} ", f.file, f.line)).unwrap_or_default();
            notes.push(format!("「{}」{}未通过{loc}｜{}", c.kind, c.name, tail_summary(&stdout, &stderr)));
        }

        let now = crate::agent::run::now_ms();
        let r = sqlx::query(
            "INSERT OR REPLACE INTO agent_run_health \
             (run_id, seq, kind, name, command, cwd, exit_code, timed_out, duration_ms, passed, failures_json, summary, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id)
        .bind(seq)
        .bind(&c.kind)
        .bind(&c.name)
        .bind(&c.command)
        .bind(workspace)
        .bind(exit_code.map(|v| v as i64))
        .bind(if timed_out { 1i64 } else { 0i64 })
        .bind(started.elapsed().as_millis() as i64)
        .bind(if passed { 1i64 } else { 0i64 })
        .bind(failures_json.as_deref())
        .bind(&summary)
        .bind(now)
        .execute(pool)
        .await;
        if let Err(e) = r {
            tracing::warn!("[agent] health: 结果落库失败（run={run_id} seq={seq}）：{e}");
        }
        tracing::info!(
            "[agent] health: run={run_id} {}「{}」{} exit={:?} 耗时={}ms 明细={}",
            if passed { "通过" } else { "不通过" },
            c.name,
            c.kind,
            exit_code,
            started.elapsed().as_millis(),
            fails.len(),
        );
    }

    let total = checks.len();
    let detail = if failed == 0 {
        format!("活体检查全部通过（{total} 条）")
    } else {
        format!("活体检查 {failed}/{total} 条未通过：{}", notes.join("；"))
    };
    Some(Report { failed, detail })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_declarations_and_drops_only_the_broken_rows() {
        let raw = r#"[
            {"kind":"build","name":"构建","command":"cargo build","timeout_sec":900},
            {"command":"npx vitest run"},
            {"kind":"lint","name":"缺命令的坏行"},
            {"kind":"custom","command":"   "}
        ]"#;
        let cs = parse_checks(raw);
        assert_eq!(cs.len(), 2, "坏的两条丢掉，好的一条不留：{cs:?}");
        assert_eq!(cs[0].timeout_secs, 900);
        assert_eq!(cs[0].name, "构建");
        // 没写 name 就补 "kind #序号"，台账里才不会是一排空名字
        assert_eq!(cs[1].kind, "custom");
        assert_eq!(cs[1].name, "custom #2");
        assert_eq!(cs[1].timeout_secs, DEFAULT_TIMEOUT_SECS);
    }

    #[test]
    fn timeout_is_clamped_and_whole_column_tolerated() {
        let cs = parse_checks(r#"[{"command":"cargo test","timeout_sec":99999}]"#);
        assert_eq!(cs[0].timeout_secs, MAX_TIMEOUT_SECS, "再长的超时该交给 CI，不占 run 收尾");
        assert!(parse_checks("").is_empty());
        assert!(parse_checks("not json").is_empty());
        assert!(parse_checks("[]").is_empty());
        // 单个对象（漏写数组外层）不该让整列失效
        assert_eq!(parse_checks(r#"{"command":"make build"}"#).len(), 1);
    }

    #[test]
    fn extracts_locations_from_real_tool_output_formats() {
        // cargo / tsc / vitest 风格
        let cargo = "error[E0308]: mismatched types\n  --> src/agent/health.rs:120:15\n";
        let (f, dropped) = parse_failures("", cargo);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].file, "src/agent/health.rs");
        assert_eq!(f[0].line, 120);
        assert_eq!(dropped, 0);
        // message 要带"为什么"，不是把文件路径再说一遍（这是修前台账里的实际内容）
        assert!(
            f[0].message.contains("mismatched types"),
            "cargo 的错误标题在 --> 上一行：{}",
            f[0].message
        );
        assert!(!f[0].message.contains("health.rs"), "message 不该重复路径：{}", f[0].message);

        // tsc 的行号在括号里（这条也是修前正则漏掉的格式）
        let tsc = "src/pages/agent-studio/runs.tsx(42,7): error TS2304: Cannot find name 'x'.\n";
        let (f, _) = parse_failures(tsc, "");
        assert_eq!((f[0].file.as_str(), f[0].line), ("src/pages/agent-studio/runs.tsx", 42));
        assert!(f[0].message.contains("TS2304"), "{}", f[0].message);

        // python / pytest：位置行之下才是出错的语句
        let py = "Traceback (most recent call last):\n  File \"scripts/a.py\", line 42, in main\n    raise ValueError('boom')\nValueError: boom\n";
        let (f, _) = parse_failures(py, "");
        let hit = f.iter().find(|x| x.file.ends_with("scripts/a.py") && x.line == 42);
        assert!(hit.is_some(), "{f:?}");
        let m = &hit.unwrap().message;
        assert!(m.contains("raise ValueError") || m.contains("boom"), "python 要给出出错语句：{m}");
        assert!(!m.contains("scripts/a.py"), "message 不该重复路径：{m}");
    }

    #[test]
    fn dedups_repeats_and_reports_what_the_cap_dropped() {
        // 同一处报三遍只占一个额度；超出 40 的要能说出被挤掉几条
        let many = (0..60)
            .map(|i| format!("src/mod{i}.py:{n}: error: boom", n = i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let (f, dropped) = parse_failures(&many, "");
        assert_eq!(f.len(), MAX_FAILURES);
        assert_eq!(dropped, 20, "被上限挤掉的必须报数，不能静默丢");
        let dup = "src/a.rs:1: error\nsrc/a.rs:1: error\nsrc/a.rs:1: error\n";
        let (f2, d2) = parse_failures(dup, "");
        assert_eq!(f2.len(), 1);
        assert_eq!(d2, 0);
    }

    #[test]
    fn tail_summary_keeps_the_last_lines() {
        let text = (0..30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let s = tail_summary(&text, "");
        assert!(s.contains("line 29") && !s.contains("line 5 "), "{s}");
    }
}
