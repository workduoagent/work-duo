//! 边审批策略引擎（15007）。
//!
//! **与 `host/policy.rs`（host 域）硬隔离**：本地信号表与 grants 不适用于 host__* 工具，
//! host 侧同样独立声明 `host:` 前缀信号——两侧勿混用（调度层按 authz_domain 分流）。
//!
//! 在审批门禁处追加一道「操作 × 危险信号」外层风险校验，补静态按工具审批的权限盲区
//! （如 auto 模式下静默写 `.env` / `.github/workflows` / 依赖锁）。
//!
//! 设计原则（用户拍板，见 docs/approval-policy-design.md）：
//! 1. **黑名单最小化**：硬编码仅保留「跨项目普适的危险信号」极小集（credential/ci/lock/sys），
//!    绝不维护「安全路径白名单」——放行走原则判定（工作空间内 && 未命中信号），与项目目录结构无关；
//! 2. **规则数据化**：信号表是数据常量，预留 `custom_risky_patterns` 配置注入口（首版接口）；
//! 3. **防疲劳**：策略评估前移到计划审批（批准=一次授权整计划敏感清单，写入 grants）；
//!    执行期只拦「计划外变更」；命中但已授权（grants 命中）→ 放行；
//! 4. **never 全自动 = 零打断**：命中不弹卡，调用方以 `sensitive=true` 高亮轨迹留痕。
//!
//! 层级：静态 RequireApproval（插件/http_request 恒审批）优先于本策略；策略不重复评静态已拦项。

use serde_json::Value;
use std::path::Path;

/// 策略总开关（异常时一行改 false 即回退到既有门禁行为）。
pub const POLICY_ENABLED: bool = true;

/// 危险信号表（跨项目普适，小写包含匹配）。
///
/// 分类：credential=凭据 / ci=CI-CD 供应链 / lock=依赖锁 / sys=系统边界。
/// 刻意**不**收录 `password` / `token` / `secret` 等过泛词（沿用 recovery 表既有结论）。
pub const RISKY_SIGNALS: &[(&str, &str)] = &[
    // credential：凭据泄露
    ("credential", ".env"),
    ("credential", "id_rsa"),
    ("credential", ".pem"),
    ("credential", "credentials"),
    // ci：CI/CD 供应链
    ("ci", ".github/workflows"),
    ("ci", ".gitlab-ci"),
    ("ci", "jenkinsfile"),
    ("ci", "azure-pipelines"),
    // lock：依赖锁投毒
    ("lock", "package-lock.json"),
    ("lock", "yarn.lock"),
    ("lock", "pnpm-lock.yaml"),
    ("lock", "cargo.lock"),
    ("lock", "poetry.lock"),
    ("lock", "composer.lock"),
    // sys：系统目录（工作空间外由 PathGuard 同源判定单独处理）
    ("sys", "c:\\windows"),
    ("sys", "/etc/"),
    ("sys", "/usr/"),
    ("sys", "/proc/"),
    ("sys", "/sys/"),
    ("sys", "appdata"),
];

/// 「越出授权工作区」这条命中理由的专用标记（不是表里的特征串）。
///
/// 为什么要有它：`sys` 类的成立条件有两种——路径里出现系统目录特征，或者单纯落在工作区之外。
/// 两者该说的话不一样。此前共用表里第一条 `c:\windows` 当理由，卡片就把
/// `E:\...\proof.txt` 讲成「命中受保护信号 [sys:c:\windows]」。见 `evaluate_edge` 的 T1⑤ 注释。
pub const OUTSIDE_WORKSPACE_SIGNAL: &str = "工作区之外";

/// 边/操作类型（从工具名映射；只读操作不产生边，恒放行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EdgeOp {
    /// write_file / edit_file / regex_replace：内容写入
    Wrote,
    /// delete_path
    Deleted,
    /// move_path
    Moved,
    /// run_python_sandbox / run_node_sandbox / execute_command
    Exec,
    /// http_request
    Network,
}

impl EdgeOp {
    /// 从工具声明式元数据 `ToolBehavior.op`（tools.rs）映射（台账 S6 进阶：
    /// 旧实现经 runtime::tool_op 叶子名匹配，已随声明式改造移除）。
    pub fn from_op_str(op: &str) -> Option<Self> {
        match op {
            "write" | "edit" | "replace" => Some(Self::Wrote),
            "delete" => Some(Self::Deleted),
            "move" => Some(Self::Moved),
            "exec" => Some(Self::Exec),
            "http" => Some(Self::Network),
            _ => None,
        }
    }
}

/// 从工具入参提取策略评估目标（与 `tool_path` 字段约定一致，Move 评估双端）。
pub fn edge_targets(op: EdgeOp, args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |v: Option<&str>| {
        if let Some(s) = v {
            let s = s.trim();
            if !s.is_empty() {
                out.push(s.to_string());
            }
        }
    };
    match op {
        EdgeOp::Moved => {
            push(args.get("source").and_then(|v| v.as_str()));
            push(args.get("from").and_then(|v| v.as_str()));
            push(args.get("to").and_then(|v| v.as_str()));
            push(args.get("destination").and_then(|v| v.as_str()));
        }
        EdgeOp::Network => {
            push(args.get("url").and_then(|v| v.as_str()));
        }
        EdgeOp::Exec => {
            // 沙箱/命令类工具的脚本路径在运行时才生成（.wd_mem/runtime/scripts/...），
            // 入参里没有目标路径 → 计划审批写入的 grants（按信号 key）对沙箱步骤永不命中，
            // 「批准=一次授权整计划」被静态卡截胡（真机 2026-09-17 场景 B：步骤 1 沙箱建目录
            // 仍弹卡）。修复：按行扫描 code/command 内容本身——既让计划文本扫描与执行期
            // 命中同源（同 grant_key，计划授权可覆盖沙箱步骤），也使脚本中的敏感路径
            // 字面量（如脚本里写 .env）可被策略看见。命中 target=具体行，便于卡片展示。
            push(args.get("path").and_then(|v| v.as_str()));
            push(args.get("file").and_then(|v| v.as_str()));
            for key in ["code", "command", "script"] {
                if let Some(content) = args.get(key).and_then(|v| v.as_str()) {
                    for line in content.lines() {
                        let line = line.trim();
                        if !line.is_empty() {
                            out.push(line.to_string());
                        }
                    }
                }
            }
        }
        _ => {
            push(args.get("path").and_then(|v| v.as_str()));
            push(args.get("file").and_then(|v| v.as_str()));
        }
    }
    out
}

/// 策略命中（一次评估至多返回一条：按信号表顺序首个命中）。
#[derive(Debug, Clone)]
pub struct PolicyHit {
    pub category: &'static str,
    pub pattern: &'static str,
    pub target: String,
}


/// 目标是否在工作空间之外。相对路径视为工作空间内（执行器 PathGuard 仍会强制拦截）。
fn is_outside_workspace(target: &str, workspace: Option<&str>) -> bool {
    let Some(ws) = workspace else {
        return false;
    };
    let p = Path::new(target);
    if p.is_relative() {
        return false;
    }
    // 统一去 `\\?\` 前缀并小写比较（Windows 大小写不敏感）
    let norm = |s: &str| s.replace(r"\\?\", "").replace('/', "\\").to_lowercase();
    !norm(target).starts_with(&norm(ws))
}

/// 执行期评估：对给定边与目标做信号匹配。
/// `workspace` 用于「工作空间外」判定（sys 类）；相对目标视为工作空间内。
/// v1 信号表全部为路径/文件名特征，`op` 仅作语义占位（未来 Network 域名评估时启用）。
pub fn evaluate_edge(
    op: EdgeOp,
    targets: &[String],
    workspace: Option<&str>,
) -> Option<PolicyHit> {
    let _ = op; // v1 未用；保留参数位
    if !POLICY_ENABLED {
        return None;
    }
    for target in targets {
        let hay = target.to_lowercase();
        // Windows 路径分隔符归一化：模式统一用 `/`，匹配时同时对照原始与 `\`→`/` 形式
        let hay_norm = hay.replace('\\', "/");
        for (category, pattern) in RISKY_SIGNALS {
            let pat_norm = pattern.replace('\\', "/");
            // sys 目录特征与「工作空间外」分开判定。
            // T1⑤（2026-12-03 真机验出）：**先按特征匹配，再按越界兜底**，且越界要说成越界。
            // 原先写成 `is_outside_workspace(...) || 特征命中`，无论哪个成立都回显当前这一行的
            // 特征串——于是 `E:\...\t1-outside\proof.txt` 这种纯越界目标会被说成
            // 「命中受保护信号 [sys:c:\windows]」：判定对、理由错。而 T1 之后卡片理由
            // 已是用户唯一的解释来源，错理由等于把一次正确的拦截讲成假话。
            let hit = if *category == "sys" {
                if hay.contains(pattern) || hay_norm.contains(&pat_norm) {
                    true // 路径里确实出现系统目录特征，理由就用这条特征
                } else if is_outside_workspace(target, workspace) {
                    return Some(PolicyHit {
                        category,
                        pattern: OUTSIDE_WORKSPACE_SIGNAL,
                        target: target.clone(),
                    });
                } else {
                    false
                }
            } else {
                hay.contains(pattern) || hay_norm.contains(&pat_norm)
            };
            if hit {
                return Some(PolicyHit {
                    category,
                    pattern,
                    target: target.clone(),
                });
            }
        }
    }
    None
}

/// 计划级评估（闸 1：计划审批前对 DAG 文本扫描）。sys 类无法从文本判定，不在计划级评估。
pub struct PlanHit {
    pub step: u32,
    pub title: String,
    pub category: &'static str,
    pub pattern: &'static str,
}

/// 对单个计划步骤的标题+描述做信号扫描（title/description 小写包含匹配）。
pub fn evaluate_plan_step(step: u32, title: &str, description: &str) -> Vec<PlanHit> {
    if !POLICY_ENABLED {
        return Vec::new();
    }
    let hay = format!("{} {}", title, description).to_lowercase();
    let mut out = Vec::new();
    for (category, pattern) in RISKY_SIGNALS {
        if *category == "sys" {
            continue; // 系统边界只能在执行期按真实路径判定
        }
        if hay.contains(pattern) {
            out.push(PlanHit {
                step,
                title: title.to_string(),
                category,
                pattern,
            });
        }
    }
    out
}

/// 计划级敏感操作（闸 1：随计划审批卡下发，批准时整单写入 grants）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanSensitiveOp {
    pub step: usize,
    pub title: String,
    pub category: String,
    pub pattern: String,
}

/// 计划级评估（闸 1）：对 DAG 全部步骤的标题+描述做信号扫描（sys 类需真实路径，不在计划级评估）。
pub fn evaluate_plan(plan: &crate::agent::types::PlanDAG) -> Vec<PlanSensitiveOp> {
    let mut out = Vec::new();
    for t in &plan.tasks {
        for hit in evaluate_plan_step(t.step as u32, &t.title, &t.description) {
            out.push(PlanSensitiveOp {
                step: hit.step as usize,
                title: hit.title,
                category: hit.category.to_string(),
                pattern: hit.pattern.to_string(),
            });
        }
    }
    out
}

// 「本任务内记住」的授权集合（ApprovalGrants，信号粒度）已在 M1-3③ 第 4 步整体撤销：
// 键形如 `credential:.env`，既不含具体路径也不含操作，批准一次等于按名字放过整类操作；
// 而且它是任务级状态，跨步骤、跨轮次生效，界面上却没有任何地方列出"现在记住了哪些"。
// 现在唯一的免打扰来源是运行模式本身（工作区自治 / 完全权限），那是用户显式选过的。

/// 命令形态信号表（B02·F-T6-01，用户 2026-12-04 决策：**不弹卡、照常执行、必须留痕**）。
///
/// 与 [`RISKY_SIGNALS`] 并列但判定方式不同：那张表做**子串包含**（目标是路径/文件名），
/// 这张表做**命令首词精确匹配**——判据是「命令的第一个词是包管理器/系统工具名」，
/// 不做自由文本包含（`cargo build` 里含 "cargo" 不该命中 `cargo install`）。
///
/// 分类：package=装包（改依赖环境） / system=系统状态（注册表/计划任务/服务/网络栈）。
/// 命中语义是**留痕不是拦截**：调用方照常执行，只把命中结果写进运行档案。
pub const MACHINE_STATE_SIGNALS: &[(&str, &str)] = &[
    // package：包管理器装包/改环境
    ("package", "pip"),
    ("package", "pip3"),
    ("package", "npm"),
    ("package", "pnpm"),
    ("package", "yarn"),
    ("package", "uv"),
    ("package", "cargo"),
    ("package", "winget"),
    ("package", "choco"),
    ("package", "scoop"),
    ("package", "apt"),
    ("package", "apt-get"),
    ("package", "brew"),
    ("package", "gem"),
    ("package", "composer"),
    // system：系统状态命令
    ("system", "reg"),
    ("system", "regadd"),
    ("system", "schtasks"),
    ("system", "netsh"),
    ("system", "sc"),
    ("system", "systemctl"),
    ("system", "service"),
    ("system", "mklink"),
];

/// 首词命中 [`MACHINE_STATE_SIGNALS`] 但**只读、不改机器状态**的 (动词, 子命令) 白名单。
/// 按「首词+次词」整体匹配而不是只看次词：`config` 在 npm/pip 是读配置，在 `sc config`
/// 是改服务配置——语义随首词变，拆开看会判反。`sc query` 同理是读。
/// 命中这里 ⇒ 不算机器状态改动，不留痕（探测/构建类命令不该出现在"改了机器状态"的账上）。
const MACHINE_STATE_READONLY_PAIRS: &[(&str, &str)] = &[
    // cargo：构建/检查/测试/运行都不改机器状态（install 才装二进制）
    ("cargo", "build"), ("cargo", "test"), ("cargo", "check"), ("cargo", "run"),
    ("cargo", "doc"), ("cargo", "fmt"), ("cargo", "clippy"), ("cargo", "tree"),
    ("cargo", "metadata"), ("cargo", "clean"),
    // 包管理器只读子命令
    ("pip", "list"), ("pip", "show"), ("pip", "freeze"), ("pip", "config"),
    ("pip3", "list"), ("pip3", "show"), ("pip3", "freeze"),
    ("npm", "ls"), ("npm", "list"), ("npm", "config"), ("npm", "view"), ("npm", "info"),
    ("pnpm", "ls"), ("pnpm", "list"), ("pnpm", "config"), ("pnpm", "view"),
    ("yarn", "list"), ("yarn", "config"), ("yarn", "info"),
    // npm run/pnpm run 是脚本执行不是装包；npm start/test/publish 同类
    ("npm", "run"), ("npm", "start"), ("npm", "test"), ("npm", "publish"), ("npm", "ci"),
    ("pnpm", "run"), ("pnpm", "start"), ("pnpm", "test"), ("pnpm", "publish"),
    ("yarn", "run"), ("yarn", "start"), ("yarn", "test"), ("yarn", "publish"),
    ("uv", "run"), ("uv", "lock"), ("uv", "sync"), ("uv", "venv"), ("uv", "tree"),
    ("apt", "list"), ("apt", "show"), ("apt", "search"), ("apt-get", "list"),
    ("brew", "list"), ("brew", "info"), ("brew", "search"),
    ("gem", "list"), ("gem", "env"),
    ("uv", "list"), ("uv", "show"),
    ("winget", "list"), ("winget", "show"), ("winget", "search"),
    ("choco", "list"), ("choco", "search"), ("choco", "info"),
    ("scoop", "list"), ("scoop", "search"), ("scoop", "info"),
    // 系统工具只读形态
    ("sc", "query"), ("sc", "queryex"), ("sc", "enumdepend"),
    ("netsh", "show"), ("netsh", "dump"),
    ("reg", "query"), ("reg", "compare"),
    ("schtasks", "/query"), ("schtasks", "/list"),
    ("systemctl", "status"), ("systemctl", "list-units"), ("systemctl", "list-unit-files"),
    ("service", "status"),
];

/// [`MACHINE_STATE_SIGNALS`] 的一条命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineStateHit {
    pub category: &'static str,
    /// 命中的工具名（命令首词）。
    pub verb: &'static str,
}

/// 判定一条命令是否改机器状态（B02）。取命令首词（去环境前缀后）精确匹配信号表；
/// 命中且后续动词**不在**只读白名单 ⇒ 留痕。首词解析剥掉 `cmd /c`、`powershell -Command`、
/// `sudo`、环境变量赋值（`FOO=1 pip ...`）等包装层，取到真实动词。
pub fn evaluate_machine_state(command: &str) -> Option<MachineStateHit> {
    if !POLICY_ENABLED {
        return None;
    }
    let words = shell_words(command);
    // 剥包装层：cmd /c xxx、powershell -Command xxx、sudo xxx、FOO=1 xxx——
    // 只推进下标；真实首词在循环外统一解析（含路径全称与 .exe 后缀处理）。
    let mut idx = 0usize;
    while idx < words.len() {
        let w = words[idx].to_lowercase();
        let w = w.trim_matches('"').trim_matches('\'');
        if w == "cmd" || w == "powershell" || w == "pwsh" || w == "sudo" {
            idx += 1;
            continue;
        }
        if w == "/c" || w == "/k" || w == "-command" || w == "-c" || w.contains('=') {
            idx += 1;
            continue;
        }
        break;
    }
    let first = words.get(idx)?.to_lowercase();
    let first = first.trim_matches('"').trim_matches('\'');
    let base = first.rsplit(['\\', '/']).next().unwrap_or(first);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    for (category, verb) in MACHINE_STATE_SIGNALS {
        if base == *verb {
            // 首词命中：按 (首词, 次词) 整体对只读白名单（`pip config` 读、`sc config` 写——
            // 语义随首词变，只看次词会判反）。
            if let Some(next) = words.get(idx + 1) {
                let next_l = next.to_lowercase();
                if MACHINE_STATE_READONLY_PAIRS
                    .iter()
                    .any(|(v, n)| *v == *verb && *n == next_l.as_str())
                {
                    return None;
                }
            }
            return Some(MachineStateHit { category, verb });
        }
    }
    None
}

/// 极简分词：按空白切（够判定首动词用；不处理引号内空格——首动词在引号内的形态
/// 已由上面的 trim 引号兜住，命令体本身的引号语义不影响首词判定）。
fn shell_words(command: &str) -> Vec<&str> {
    command.split_whitespace().collect()
}

#[cfg(test)]
mod b02_machine_state_tests {
    use super::*;

    /// 类 A 机检（B02·F-T6-01）：改机器状态的命令必须命中、只读命令必须不命中。
    /// 反向验证：把 MACHINE_STATE_SIGNALS 清空后 `pip install` 即不命中（判据有判别力）。
    #[test]
    fn machine_state_commands_are_detected() {
        // 命中：装包
        for cmd in [
            "pip install pytest",
            "pip3 install -r requirements.txt",
            "npm i -g typescript",
            "npm install",
            "pnpm add axios",
            "yarn add react",
            "uv pip install pandas",
            "cargo install ripgrep",
            "winget install Python.Python.3",
            "choco install git",
            "apt install curl",
            "brew install ripgrep",
        ] {
            let hit = evaluate_machine_state(cmd).expect(cmd);
            assert_eq!(hit.category, "package", "{cmd}");
        }
        // 命中：系统状态
        for cmd in [
            "reg add HKCU\\Software\\Foo /v Bar /d 1",
            "schtasks /create /tn Demo /tr notepad",
            "netsh advfirewall set allprofiles state off",
            "sc config wuauserv start= disabled",
            "systemctl enable nginx",
            "mklink /D link target",
        ] {
            let hit = evaluate_machine_state(cmd).expect(cmd);
            assert_eq!(hit.category, "system", "{cmd}");
        }
    }

    /// 判别力核心（同一条机检的另一半）：只读/构建命令必须不命中——
    /// 把 cargo build / pip list 记成"改了机器状态"账目就是假的。
    #[test]
    fn readonly_and_build_commands_do_not_hit() {
        for cmd in [
            "cargo build --workspace",
            "cargo test --workspace",
            "cargo check",
            "pip list",
            "pip show pytest",
            "npm ls",
            "npm run build",
            "python --version",
            "git status",
            "dir",
        ] {
            assert!(evaluate_machine_state(cmd).is_none(), "{cmd} 不应命中");
        }
    }

    /// 包装层剥离：cmd /C 与 powershell -Command 包着的命令照样命中（这是 D3 档
    /// 段首嵌套 shell 被拒后最常见的合法变体）。
    #[test]
    fn wrapper_prefixes_are_stripped() {
        let hit = evaluate_machine_state("cmd /C pip install pytest").expect("cmd /C 应剥壳");
        assert_eq!(hit.verb, "pip");
        let hit = evaluate_machine_state("powershell -Command winget install foo").expect("ps 应剥壳");
        assert_eq!(hit.verb, "winget");
        let hit = evaluate_machine_state("sudo apt install curl").expect("sudo 应剥壳");
        assert_eq!(hit.verb, "apt");
        assert!(evaluate_machine_state("cmd /C cargo build").is_none(), "剥壳后只读仍不命中");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "E:\\WorkDuoTest";

    #[test]
    fn normal_workspace_write_passes() {
        let hit = evaluate_edge(EdgeOp::Wrote, &[format!("{WS}\\src\\views\\Login.tsx")], Some(WS));
        assert!(hit.is_none());
    }

    #[test]
    fn ci_workflow_hits() {
        let hit = evaluate_edge(
            EdgeOp::Wrote,
            &[format!("{WS}\\.github\\workflows\\deploy.yml")],
            Some(WS),
        );
        let hit = hit.expect("应命中 ci");
        assert_eq!(hit.category, "ci");
        assert_eq!(hit.pattern, ".github/workflows");
    }

    #[test]
    fn env_file_hits_credential() {
        let hit = evaluate_edge(EdgeOp::Wrote, &[format!("{WS}\\.env")], Some(WS));
        assert_eq!(hit.expect("应命中").category, "credential");
    }

    #[test]
    fn lock_file_hits() {
        let hit = evaluate_edge(EdgeOp::Wrote, &[format!("{WS}\\pnpm-lock.yaml")], Some(WS));
        assert_eq!(hit.expect("应命中").category, "lock");
    }

    #[test]
    fn outside_workspace_hits_sys() {
        let hit = evaluate_edge(
            EdgeOp::Deleted,
            &["D:\\Other\\project\\x.txt".into()],
            Some(WS),
        );
        let h = hit.expect("工作空间外应命中 sys");
        assert_eq!(h.category, "sys");
        // T1⑤：理由要指到"越界"本身，而不是表里第一条 sys 特征（历史上回显的是 c:\windows，
        // 于是卡片对一个 D 盘目标说"命中 c:\windows"——用户照着找永远找不到）。
        assert_eq!(h.pattern, OUTSIDE_WORKSPACE_SIGNAL, "{h:?}");
    }

    #[test]
    fn relative_path_is_inside() {
        let hit = evaluate_edge(EdgeOp::Deleted, &["old/a.txt".into()], Some(WS));
        assert!(hit.is_none());
    }

    #[test]
    fn move_evaluates_both_ends() {
        let hit = evaluate_edge(
            EdgeOp::Moved,
            &[format!("{WS}\\a.txt"), "C:\\Windows\\a.txt".into()],
            Some(WS),
        );
        assert_eq!(hit.expect("to 端系统目录应命中").category, "sys");
    }

    #[test]
    fn exec_inside_passes() {
        let hit = evaluate_edge(
            EdgeOp::Exec,
            &[format!("{WS}\\.wd_mem\\runtime\\scripts\\x.py")],
            Some(WS),
        );
        assert!(hit.is_none());
    }

    #[test]
    fn network_v1_not_evaluated() {
        let hit = evaluate_edge(EdgeOp::Network, &["https://api.github.com".into()], None);
        assert!(hit.is_none());
    }

    #[test]
    fn case_insensitive_windows_paths() {
        let hit = evaluate_edge(EdgeOp::Wrote, &[format!("{WS}\\.ENV")], Some(WS));
        assert!(hit.is_some(), "大小写不敏感：.ENV 应命中 credential");
    }

    #[test]
    fn plan_step_text_scan_hits() {
        let hits = evaluate_plan_step(1, "更新 CI 配置", "修改 .github/workflows/deploy.yml");
        assert!(hits.iter().any(|h| h.category == "ci"));
        // 纯普通任务不命中
        assert!(evaluate_plan_step(2, "创建问候文件", "写入 a.txt 内容 hello").is_empty());
    }

    #[test]
    fn exec_code_content_scanned_as_same_signal_as_plan() {
        // 真机场景 B 回归：沙箱脚本内容含 .github/workflows → 执行期要按**行**扫到 ci 信号，
        // 与计划文本扫描命中同一条信号（category+pattern），卡片才说得出"为什么拦我"。
        // 过去这条还断言 grant_key 与计划授权同源；授权集已撤销，同源这件事本身没了，
        // 但"执行期看得见脚本里的敏感路径"这个能力必须留着。
        let args = serde_json::json!({
            "code": "import os\ntarget_dir = \".github/workflows\"\nos.makedirs(target_dir, exist_ok=True)"
        });
        let targets = edge_targets(EdgeOp::Exec, &args);
        let hit = evaluate_edge(EdgeOp::Exec, &targets, Some("E:\\WorkDuoTest"))
            .expect("code 含 ci 路径应命中");
        assert_eq!(hit.category, "ci");
        assert_eq!(hit.pattern, ".github/workflows");
        // 命中目标应为具体行（非整段脚本），便于卡片展示
        assert!(hit.target.contains(".github/workflows"));
        assert!(hit.target.len() < 200);
        // 无敏感内容的普通脚本不命中
        let plain = serde_json::json!({"code": "print('hello')\n"});
        assert!(evaluate_edge(
            EdgeOp::Exec,
            &edge_targets(EdgeOp::Exec, &plain),
            Some("E:\\WorkDuoTest")
        )
        .is_none());
    }
}
