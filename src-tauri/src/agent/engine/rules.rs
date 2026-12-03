//! 三层指令装载（AgentStudio 升级 M2 · 支柱三「项目与规则」）。
//!
//! 方案里的那三档：
//!  - **全局层**：用户级规矩，跨所有工程都遵守。落点 `~/.workduo/rules.md`
//!    （方案 §M2 输入 待确认 #1 的默认值）。
//!  - **仓库层**：`<root>/.wd_mem/knowledge/MEMORY.md`——**已存在**，由 `config_loader.rs:664` 注入，
//!    本模块**不重复注入**（重复一遍就是双份 token，还会出现同一件事的两种说法）；
//!    但它的**台账记录由本模块产出**（`repo_hit`）——这一层最容易被模型自己写坏，不钉就等于污染查不到源头。
//!  - **子目录层**：本轮新增。monorepo 里 `backend/` 与 `web/` 规范不同时用，
//!    文件名沿用 `MEMORY.md`（方案 §M2 输入 待确认 #2：与仓库层同一心智，不另造格式）。
//!
//! 冲突裁决：**最具体的赢**（子目录 > 仓库 > 全局）。这里做的是**追加 + 声明优先级**，
//! 不是后者覆盖前者的文本替换——真替换会把全局规矩从提示里抹掉，用户看不见自己哪条规矩没生效，
//! 而那正是"审批摩擦过大反向诱导绕道"那条历史教训的提示版。
//!
//! 一条纪律：本模块只在**起播时装一次**（由 `load_config` 调用），结果进 `AgentRuntimeConfig`，
//! 组上下文时只做拼接。若每次请求都重扫，运行中途的文件改动会悄悄改写系统提示，
//! 那一轮的行为就没法用台账里的定义解释了（与 M0 的"装配噪声不得进版本判据"同源）。
//!
//! 扫描是**有界**的：深度、份数、单文件与总量字符数都有上限，且跳过 `.wd_mem`（仓库层自身在
//! 那儿）。被上限挤掉的不静默丢——注入块末尾会写"另有 N 份未注入"。§2 #11 那道"上限 3"最坏的
//! 地方就是静默截断，不犯第二次。

use std::fs;
use std::path::{Path, PathBuf};

use crate::agent::run::digest_of;

/// 层名（进运行台账 `kind='rule'` 的 ref_name，也进注入块的小标题）。
pub const LAYER_GLOBAL: &str = "全局";
pub const LAYER_SUBDIR: &str = "子目录";
/// 仓库层名。**注入不走这里**（见 `repo_hit` 的说明），这个常量只用于台账标注。
pub const LAYER_REPO: &str = "仓库";

/// 子目录层用的文件名：与仓库层同名，用户只需记一个约定。
pub const RULE_FILE: &str = "MEMORY.md";
/// 全局层文件名（放在用户 home 下的 `.workduo/` 里）。
pub const GLOBAL_RULE_FILE: &str = "rules.md";
const GLOBAL_DIR: &str = ".workduo";

const MAX_DEPTH: usize = 3;
const MAX_SUBDIR_FILES: usize = 8;
const MAX_CHARS_PER_FILE: usize = 4_000;
const MAX_TOTAL_CHARS: usize = 12_000;

/// 一律不进入扫描的目录名：构建产物 / 依赖 / 版本库 / 本 App 自己的记忆区。
const SKIP_DIRS: &[&str] = &[
    // 仓库层 MEMORY.md 住在这下面，不跳就会把同一份读两遍
    ".wd_mem", ".git", ".svn", ".hg", "node_modules", "target", "dist", "build", "out", ".next",
    ".nuxt", ".venv", "venv", "__pycache__", ".cache", ".idea", ".vscode", "coverage",
];

/// 一份被采纳的规矩文件。
pub struct RuleHit {
    pub layer: &'static str,
    /// 展示用路径：子目录层给相对根的斜杠路径（绝对路径太长且无信息增量），全局层给绝对路径。
    pub path: String,
    /// 正文物质的摘要（与资产钉同口径）。运行台账据此回答"那次吃的是哪一版规矩"。
    pub digest: String,
}

struct Pending {
    hit: RuleHit,
    text: String,
}

/// 装配结果：注入文本 + 被采纳的清单 + 因上限没吃进去的份数。
pub struct Loaded {
    /// 直接拼进系统提示的一段（自带前导换行）；没有任何可用层时为空串。
    pub block: String,
    pub hits: Vec<RuleHit>,
    pub skipped: usize,
}

impl Loaded {
    pub fn is_empty(&self) -> bool {
        self.block.is_empty()
    }
}

/// 起播时装载全局层与子目录层（仓库层走既有通道）。
///
/// `home` / `workspace` 任一为空就少一层，不算错——没绑工作目录的日常会话本来就没有工程规矩。
pub fn load(home: Option<&Path>, workspace: Option<&str>) -> Loaded {
    let mut pending: Vec<Pending> = Vec::new();

    if let Some(home) = home {
        let path = home.join(GLOBAL_DIR).join(GLOBAL_RULE_FILE);
        if let Some(p) = read_rule(LAYER_GLOBAL, path.clone(), &path.display().to_string()) {
            pending.push(p);
        }
    }

    // 被条数上限挤掉的份数（扫描阶段就会截住，不进 pending），与总量上限挤掉的合并报告。
    let mut overflow = 0usize;
    if let Some(root) = workspace.map(str::trim).filter(|s| !s.is_empty()) {
        let root_path = PathBuf::from(root);
        // 根目录自己那份 MEMORY.md 属仓库层（或旧版遗留的同名文件），已由既有通道负责，排除。
        let root_file = root_path.join(RULE_FILE);
        for found in walk(&root_path, &mut overflow) {
            if found == root_file {
                continue;
            }
            let shown = relative_to(&found, &root_path);
            if let Some(p) = read_rule(LAYER_SUBDIR, found, &shown) {
                pending.push(p);
            }
        }
    }

    // 全局在前，子目录按路径由浅到深（同级字典序）——同一棵目录树两次装配出同一份提示。
    pending.sort_by(|a, b| {
        (if a.hit.layer == LAYER_GLOBAL { 0 } else { 1 }, a.hit.path.clone())
            .cmp(&(if b.hit.layer == LAYER_GLOBAL { 0 } else { 1 }, b.hit.path.clone()))
    });

    let mut block = String::new();
    let mut hits: Vec<RuleHit> = Vec::new();
    let mut used = 0usize;
    let mut skipped = overflow;
    for p in pending {
        if used >= MAX_TOTAL_CHARS {
            skipped += 1;
            continue;
        }
        let clipped = clip(&p.text, MAX_CHARS_PER_FILE);
        let truncated = clipped.chars().count() < p.text.chars().count();
        block.push_str(&format!("\n\n### {}层规矩 · {}\n", p.hit.layer, p.hit.path));
        block.push_str(&clipped);
        if truncated {
            block.push_str("\n（该文件超出注入上限，已截断，原文见上面的路径）");
        }
        used += clipped.chars().count();
        hits.push(p.hit);
    }

    if hits.is_empty() {
        return Loaded { block: String::new(), hits, skipped };
    }

    if skipped > 0 {
        block.push_str(&format!("\n\n> 另有 {skipped} 份规矩文件因超出注入上限未纳入本次运行。"));
    }
    // 优先级声明放最后：读到这儿时全部层都在上下文里，"以范围更小者为准"才可执行。
    block.push_str(
        "\n> 分工说明：**子目录 > 仓库 > 全局**——仓库层（`.wd_mem/knowledge/MEMORY.md`，\
         标题为「项目长期记忆」）已在前面给出，本块补的是全局层与子目录层。\
         各处冲突时以作用范围更小的那一条为准；没有任何一层提到该动作时按通用工程惯例做，\
         不要自行发明规矩。",
    );

    Loaded { block, hits, skipped }
}

/// 仓库层的**台账记录**（不注入，只出摘要）。
///
/// 正文仍由 `config_loader.rs:664` 那条既有通道拼进系统提示——本函数一个字都不参与拼装，
/// 它只回答两件事：这一轮读的到底是哪个文件（规范位还是旧部署回退位），以及那份正文是哪一版。
///
/// 为什么补它（M2 收尾项，执行链审计 §8.5 实测挂出）：仓库层是**最容易被模型自己写坏的一层**——
/// 投毒一条假规矩后，下一轮全新会话直接照办；用户当面声明作废，模型口头认错但文件一字未改。
/// M2 首批只钉了全局层与子目录层，恰好把这层漏在台账外，等于"污染发生了但追不到源头"。
pub fn repo_hit(project_root: &str) -> Option<RuleHit> {
    let (path, text) = crate::agent::knowledge::wd_mem::read_project_memory_with_path(project_root)?;
    Some(RuleHit {
        layer: LAYER_REPO,
        path: relative_to(&path, &PathBuf::from(project_root)),
        digest: digest_of(&text),
    })
}

/// 深度优先扫描，同层按字典序展开；只收 `MEMORY.md`，条数封顶。
/// `overflow` 累计"因条数上限没进来的份数"——不报这个数，`skipped` 就只会说总量而漏说被挤掉几份。
fn walk(root: &Path, overflow: &mut usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut frontier: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 1)];
    while let Some((dir, depth)) = frontier.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for e in entries.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    subdirs.push(p);
                }
                continue;
            }
            if name == RULE_FILE {
                if out.len() >= MAX_SUBDIR_FILES {
                    *overflow += 1;
                } else {
                    out.push(p);
                }
            }
        }
        // 逆序压栈：弹出时同层即为字典序（栈是 LIFO，深的一支会先走完再回到浅的兄弟目录）。
        for d in subdirs.into_iter().rev() {
            frontier.push((d, depth + 1));
        }
    }
    out
}

/// 读一份规矩文件；不存在 / 全空白 / 读失败都返回 None。
fn read_rule(layer: &'static str, path: PathBuf, shown: &str) -> Option<Pending> {
    let text = fs::read_to_string(&path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(Pending { hit: RuleHit { layer, path: shown.to_string(), digest: digest_of(&text) }, text })
}

fn relative_to(path: &Path, root: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) => rel.display().to_string().replace('\\', "/"),
        Err(_) => path.display().to_string(),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.trim_end().to_string();
    }
    text.chars().take(max).collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// 在系统临时目录建一棵一次性树（不进仓库、不进 target/，跑完自己删）。
    fn temp_tree(rel: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("workduo-rules-{}-{n}-{rel}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn loads_global_layer_from_home_and_skips_nothing_when_absent() {
        let home = temp_tree("home");
        // 没有 ~/.workduo/rules.md ⇒ 一层都没有，且不报错（日常机器就该是这样）
        let empty = load(Some(&home), None);
        assert!(empty.is_empty(), "home 下没放规矩文件时不得凭空造内容");

        write(&home.join(GLOBAL_DIR).join(GLOBAL_RULE_FILE), "所有工程都用简体中文回复。");
        let got = load(Some(&home), None);
        assert!(!got.is_empty());
        assert!(got.block.contains("全局层规矩"));
        assert!(got.block.contains("所有工程都用简体中文回复。"));
        assert_eq!(got.hits.len(), 1);
        assert_eq!(got.hits[0].layer, LAYER_GLOBAL);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn collects_nested_files_but_never_the_repo_layer_itself() {
        let root = temp_tree("ws");
        // 仓库层（既有通道负责）与旧版遗留的根 MEMORY.md —— 都不得被本模块重复注入
        write(&root.join(".wd_mem/knowledge/MEMORY.md"), "仓库层内容，别重注");
        write(&root.join("MEMORY.md"), "根级遗留，别重注");
        // 真正的子目录层
        write(&root.join("backend/MEMORY.md"), "后端：Controller 不得直连 Mapper。");
        write(&root.join("web/MEMORY.md"), "前端：禁用 antd 之外的组件库。");
        // 依赖目录里的同名文件不算规矩（构建产物噪声）
        write(&root.join("node_modules/pkg/MEMORY.md"), "第三方包自己的说明");

        let got = load(None, Some(&root.display().to_string()));
        let paths: Vec<&str> = got.hits.iter().map(|h| h.path.as_str()).collect();
        assert!(paths.contains(&"backend/MEMORY.md"), "子目录层没扫到：{paths:?}");
        assert!(paths.contains(&"web/MEMORY.md"), "并列子目录漏了一个：{paths:?}");
        assert_eq!(got.hits.len(), 2, "只该收到两个子目录文件：{paths:?}");
        assert!(!got.block.contains("仓库层内容"), "仓库层被重复注入会白烧 token");
        assert!(!got.block.contains("根级遗留"));
        assert!(!got.block.contains("第三方包"));
        fs::remove_dir_all(root).unwrap();
    }

    /// 顺序是这套设计能不能被模型读懂的关键：全局在前、子目录按路径排，
    /// 且末尾必须带"范围更小者优先"的裁决声明。
    #[test]
    fn orders_global_first_then_subdirs_and_declares_precedence() {
        let home = temp_tree("home2");
        let root = temp_tree("ws2");
        write(&home.join(GLOBAL_DIR).join(GLOBAL_RULE_FILE), "全局：提交前跑门禁。");
        write(&root.join("web/MEMORY.md"), "子目录 web 的规矩");
        write(&root.join("backend/MEMORY.md"), "子目录 backend 的规矩");

        let got = load(Some(&home), Some(&root.display().to_string()));
        let layers: Vec<&str> = got.hits.iter().map(|h| h.layer).collect();
        assert_eq!(layers, vec![LAYER_GLOBAL, LAYER_SUBDIR, LAYER_SUBDIR], "{layers:?}");
        let paths: Vec<&str> = got.hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(&paths[1..], ["backend/MEMORY.md", "web/MEMORY.md"].as_slice(), "子目录未按字典序");
        assert!(got.block.contains("子目录 > 仓库 > 全局"), "缺裁决声明：{}", got.block);
        // 全局那条必须出现在两条子目录之前
        let g = got.block.find("全局：提交前跑门禁").unwrap();
        let b = got.block.find("子目录 backend 的规矩").unwrap();
        assert!(g < b, "顺序颠倒会让「越靠后越具体」变成假话");
        fs::remove_dir_all(home).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn digest_tracks_content_so_the_ledger_can_answer_which_version() {
        let root = temp_tree("ws3");
        let f = root.join("svc/MEMORY.md");
        write(&f, "第一版规矩");
        let a = load(None, Some(&root.display().to_string())).hits.remove(0).digest;
        write(&f, "第二版规矩");
        let b = load(None, Some(&root.display().to_string())).hits.remove(0).digest;
        assert_eq!(a.chars().count(), 16, "摘要与资产钉同口径（16 位十六进制）");
        assert_ne!(a, b, "改了内容还报同一个摘要，台账就是废的");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn blank_files_are_not_reported_as_dropped() {
        let root = temp_tree("ws4");
        write(&root.join("a/MEMORY.md"), "   \n  ");
        let got = load(None, Some(&root.display().to_string()));
        assert!(got.is_empty(), "全空白的文件不该产生注入块");
        assert_eq!(got.skipped, 0, "空文件不是「被上限挤掉」，不该计入 skipped");
        fs::remove_dir_all(root).unwrap();
    }

    /// M2 收尾项：仓库层不进注入块，但**必须进台账**。
    /// 判据取自真机实验的形状——假规矩写进 MEMORY.md 后，下一轮新会话照办，
    /// 若这层没有钉，"那次运行吃过哪版项目记忆"就物理上查不出来。
    #[test]
    fn repo_layer_is_pinned_with_its_own_path_and_digest() {
        let root = temp_tree("repo1");
        // 还没建 .wd_mem ⇒ 没有仓库层（不是错误，是"这一轮确实没读到"）
        assert!(repo_hit(&root.display().to_string()).is_none());

        let mem = root.join(".wd_mem/knowledge/MEMORY.md");
        let text = "本项目约定：新增 Python 脚本一律放 legacy/。";
        write(&mem, text);
        let hit = repo_hit(&root.display().to_string()).expect("规范位应命中");
        assert_eq!(hit.layer, LAYER_REPO);
        assert_eq!(hit.path, ".wd_mem/knowledge/MEMORY.md", "钉的路径要能指出读的是规范位");
        assert_eq!(hit.digest, digest_of(text), "摘要必须算注入的那份正文本体");

        // 内容被改写（=投毒/修正）→ 摘要必须变，否则台账分不出两版
        write(&mem, "本项目约定：新增 Python 脚本放 src/。");
        assert_ne!(repo_hit(&root.display().to_string()).unwrap().digest, hit.digest);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repo_hit_follows_the_same_legacy_fallback_as_injection() {
        // 旧部署只有 .wd_mem/MEMORY.md（没有 knowledge/ 子目录）→ 回退命中，且路径如实记回退位。
        // 判定必须与 wd_mem::read_project_memory 同源，否则台账记的与提示拼的会是两个文件。
        let root = temp_tree("repo2");
        let legacy = root.join(".wd_mem/MEMORY.md");
        write(&legacy, "旧部署位置的项目记忆");
        let hit = repo_hit(&root.display().to_string()).expect("回退位应命中");
        assert_eq!(hit.path, ".wd_mem/MEMORY.md");
        assert_eq!(hit.digest, digest_of("旧部署位置的项目记忆"));
        fs::remove_dir_all(root).unwrap();
    }
}
