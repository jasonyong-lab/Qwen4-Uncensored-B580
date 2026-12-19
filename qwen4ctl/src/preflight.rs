//! 服务控制的前置检查与统一执行流程。GUI、CLI、网页接口、后台恢复在启停模型服务之前都经过这里。
//!
//! 这里只做判断：输入是 `Facts`（监听、进程表、pid 文件、启动脚本、入口代码、健康状态），
//! 不在这里做 IO。真实事实由 main.rs 的 `collect_facts` 收集；单元测试用假的进程表、
//! 配置副本和假启动器验证调用顺序与调用次数，并证明任何失败时原状态可追溯。
//!
//! 规则（与验收文档 3.1 一致）：
//! - 支持的模式、上下文档位以启动脚本的 param() 为准，现阶段路由模式只允许 exact；
//! - 传给脚本的参数只从一个函数生成，预检核对的就是真正会传的那一份；
//! - 归属不能只凭进程名、pid 文件或 HTTP 200：监听进程必须沿父进程链追到本控制台的启动脚本；
//! - 只结束已核实归属的进程树，永不按镜像名批量结束；pid 文件被复用时忽略它；
//! - 运行中的入口（回退加载器）与标准入口代码不一致时，阻止静默切换并列出差异；
//! - 保存并重启：先列变化、校验失败不写配置也不停旧服务、先留回退备份，最多回滚一次。

use std::path::{Path, PathBuf};

/// 现阶段允许的路由模式（启动脚本只接受 exact）。界面选项、命令行与预检都从这里取。
pub const KNOWN_MODES: [&str; 1] = ["exact"];
/// 启动脚本读不到时使用的上下文档位
pub const KNOWN_CONTEXTS: [&str; 8] = ["4k", "64k", "128k", "200k", "256k", "300k", "512k", "1m"];
pub const LOOPBACK: &str = "127.0.0.1";
/// pid 文件指向的进程必须不早于 pid 文件修改时间这么多秒之前创建，否则视为 PID 被复用
const PID_FILE_SKEW_S: u64 = 5;
/// 沿父进程向上找启动脚本的最大层数
const MAX_CHAIN: usize = 6;

// ---------------------------------------------------------------------------
// 事实
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub parent: u32,
    /// 可执行文件完整路径（小写；读不到时为空）
    pub image: String,
    /// 命令行原文（只在内存里用于匹配与提取入口文件；不写进日志）
    pub cmdline: String,
    pub created_unix: u64,
}

impl ProcInfo {
    pub fn cmd_lc(&self) -> String {
        self.cmdline.to_lowercase()
    }

    fn image_name(&self) -> String {
        self.image.rsplit(|c| c == '\\' || c == '/').next().unwrap_or("").to_string()
    }

    fn has_token(&self, token: &str, value: &str) -> bool {
        let t = self.cmd_lc();
        let mut it = t.split_whitespace().peekable();
        while let Some(w) = it.next() {
            if w == token {
                return it.peek().map(|n| *n == value).unwrap_or(false);
            }
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub label: String,
    pub path: PathBuf,
    pub bytes: usize,
    /// FNV-1a 64 位指纹：只用来列差异，不是安全哈希
    pub fingerprint: u64,
    pub modified_unix: u64,
}

impl FileIdentity {
    pub fn describe(&self) -> String {
        format!("{} {}（{} 字节，指纹 {:016x}）", self.label, self.path.display(), self.bytes, self.fingerprint)
    }
}

/// FNV-1a 64 位
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 读一个文件的身份；读不到返回 None
pub fn file_identity(label: &str, path: &Path) -> Option<FileIdentity> {
    let bytes = std::fs::read(path).ok()?;
    let modified_unix = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some(FileIdentity { label: label.to_string(), path: path.to_path_buf(), bytes: bytes.len(), fingerprint: fnv1a(&bytes), modified_unix })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptFact {
    pub exists: bool,
    pub fingerprint: Option<u64>,
    /// param() 里每个参数（小写）与它的 ValidateSet 取值
    pub params: Vec<(String, Vec<String>)>,
}

impl ScriptFact {
    /// 这个参数名脚本是否声明过
    pub fn has_param(&self, name: &str) -> bool {
        self.params.iter().any(|(n, _)| n == name)
    }

    fn allowed(&self, name: &str, fallback: &[&str]) -> Vec<String> {
        let declared: Vec<String> = self
            .params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| fallback.iter().map(|s| s.to_string()).collect());
        if declared.is_empty() {
            return fallback.iter().map(|s| s.to_string()).collect();
        }
        declared
    }

    /// 路由模式：脚本的 ValidateSet ∩ 现阶段允许的值（顺序按 KNOWN_MODES）
    pub fn modes(&self) -> Vec<String> {
        let declared = self.allowed("mode", &KNOWN_MODES);
        KNOWN_MODES.iter().filter(|m| declared.iter().any(|d| d == *m)).map(|m| m.to_string()).collect()
    }

    /// 上下文档位：脚本的 ValidateSet
    pub fn contexts(&self) -> Vec<String> {
        self.allowed("context", &KNOWN_CONTEXTS)
    }
}

/// 解析 PowerShell param() 块：返回 (参数名小写, ValidateSet 取值)。解析不了返回空表。
pub fn parse_params(text: &str) -> Vec<(String, Vec<String>)> {
    let start = match text.find("param(") {
        Some(i) => i + 6,
        None => return Vec::new(),
    };
    let rest = &text[start..];
    let (mut depth, mut in_str, mut end) = (1usize, false, rest.len());
    for (i, c) in rest.char_indices() {
        match c {
            '"' => in_str = !in_str,
            '(' if !in_str => depth += 1,
            ')' if !in_str => {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    let block = &rest[..end];
    let low = block.to_ascii_lowercase();
    let b = low.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut attrs_start = 0;
    while i + 1 < b.len() {
        if b[i] == b']' && b[i + 1] == b'$' {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let name = low[i + 2..j].to_string();
            let values = validate_set(&low[attrs_start..i]);
            if !name.is_empty() {
                out.push((name, values));
            }
            // 跳过默认值，停在顶层逗号
            let (mut k, mut d, mut q) = (j, 0usize, false);
            while k < b.len() {
                match b[k] {
                    b'"' => q = !q,
                    b'(' if !q => d += 1,
                    b')' if !q => d = d.saturating_sub(1),
                    b',' if !q && d == 0 => break,
                    _ => {}
                }
                k += 1;
            }
            i = k;
            attrs_start = k;
        }
        i += 1;
    }
    out
}

fn validate_set(attrs: &str) -> Vec<String> {
    let Some(p) = attrs.find("validateset(") else { return Vec::new() };
    let Some(q) = attrs[p..].find(')') else { return Vec::new() };
    attrs[p + 12..p + q]
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 读启动脚本：是否存在、指纹、param() 表
pub fn script_fact(path: &Path) -> ScriptFact {
    let mut f = ScriptFact { exists: false, fingerprint: None, params: Vec::new() };
    let Ok(text) = std::fs::read_to_string(path) else { return f };
    f.exists = true;
    f.fingerprint = Some(fnv1a(text.as_bytes()));
    f.params = parse_params(&text);
    f
}

/// 从启动脚本推出标准入口会执行的代码文件：`-m <模块>` 在 `$termDir` 下运行，模块路径即文件路径。
/// 返回 (工作目录, 模块名, 代码文件)。
pub fn module_target(script_text: &str, script_path: &Path) -> Option<(PathBuf, String, PathBuf)> {
    let low = script_text.to_lowercase();
    let root = script_path.parent()?.parent()?;
    // $termDir = Join-Path $Root "<相对路径>"
    let td = low.find("$termdir = join-path")?;
    let q1 = low[td..].find('"')? + td;
    let q2 = low[q1 + 1..].find('"')? + q1 + 1;
    let rel = &script_text[q1 + 1..q2];
    let module = script_module(script_text)?;
    let file = PathBuf::from(module.replace('.', "/")).with_extension("py");
    Some((root.join(rel), module, root.join(rel).join(file)))
}

/// 启动脚本里 `& $py -m <模块>` 的模块名
pub fn script_module(script_text: &str) -> Option<String> {
    let low = script_text.to_lowercase();
    let mut from = 0;
    while let Some(p) = low[from..].find(" -m ") {
        let s = from + p + 4;
        let e = low[s..].find(|c: char| c.is_whitespace()).map(|e| s + e).unwrap_or(low.len());
        let tok = &script_text[s..e];
        if !tok.is_empty() && tok.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_') {
            return Some(tok.to_string());
        }
        from = s;
    }
    None
}

/// 回退加载器实际执行的代码文件：加载器源码里引用的、与它同目录的另一个 .py
pub fn loader_target(loader: &Path, loader_text: &str) -> Option<PathBuf> {
    let own = loader.file_name()?.to_string_lossy().to_lowercase();
    let dir = loader.parent()?;
    let mut from = 0;
    while let Some(q1) = loader_text[from..].find('"') {
        let s = from + q1 + 1;
        let Some(q2) = loader_text[s..].find('"') else { break };
        let tok = &loader_text[s..s + q2];
        from = s + q2;
        let name = tok.rsplit(|c| c == '\\' || c == '/').next().unwrap_or("").to_lowercase();
        if !name.is_empty() && name != own && dir.join(&name).is_file() {
            return Some(dir.join(name));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EntryKind {
    #[default]
    Unknown,
    /// 标准入口：`python -m <模块>`，运行的是 module_target 推出的文件
    Module,
    /// 历史回退加载器：`python <logs 下的 loader>.py`，运行的是它引用的另一份代码
    Loader,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntryFact {
    /// 启动脚本实际执行的模块（如 serve.server）；脚本解析不了时为 None
    pub module: Option<String>,
    /// 标准入口会执行的代码文件
    pub target: Option<FileIdentity>,
    /// 监听进程实际运行的入口种类与代码文件
    pub running_kind: EntryKind,
    pub running: Option<FileIdentity>,
    /// 回退加载器本身的路径
    pub running_loader: Option<PathBuf>,
    /// 运行中那个 python 进程的创建时间（判断代码是否在启动后被改过）
    pub running_created_unix: Option<u64>,
}

/// 由启动脚本和监听进程链推出入口事实。`read_file` 与 `loader_target` 由调用方提供（测试里可替换）。
pub fn entry_fact(
    script_text: Option<&str>,
    script_path: &Path,
    chain: &[ProcInfo],
    read_file: impl Fn(&str, &Path) -> Option<FileIdentity>,
    loader_target_of: impl Fn(&Path, &str) -> Option<PathBuf>,
) -> EntryFact {
    let mut e = EntryFact::default();
    let (module, file) = match script_text {
        Some(t) => module_target(t, script_path).map(|(_w, m, f)| (Some(m), Some(f))).unwrap_or((None, None)),
        None => (None, None),
    };
    e.module = module;
    e.target = file.as_ref().and_then(|f| read_file("标准入口", f));
    let Some(listener) = chain.first() else { return e };
    let lc = listener.cmd_lc();
    let is_python = listener.image_name().starts_with("python") || listener.image_name() == "py.exe";
    if let Some(m) = &e.module {
        // 链上任意一层以 `-m <模块>` 启动（venv 的 python.exe 会再拉起真正的解释器）
        if let Some(p) = chain.iter().find(|p| p.cmd_lc().contains(&format!(" -m {m}"))) {
            e.running_kind = EntryKind::Module;
            e.running = e.target.clone();
            e.running_created_unix = Some(p.created_unix);
            return e;
        }
    }
    if is_python {
        // `python <某个 .py>`：取命令行里以 .py 结尾的那个文件当加载器
        let tok = lc
            .split_whitespace()
            .map(|w| w.trim_matches('"'))
            .find(|w| w.ends_with(".py"))
            .map(|w| PathBuf::from(w));
        let root = script_path
            .parent()
            .and_then(Path::parent)
            .map(|r| r.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let inside = |p: &Path| !root.is_empty() && p.to_string_lossy().to_lowercase().starts_with(&root);
        if let Some(lp) = tok.filter(|p| inside(p)) {
            let text = std::fs::read_to_string(&lp).ok();
            let target = text.as_deref().and_then(|t| loader_target_of(&lp, t));
            e.running_kind = EntryKind::Loader;
            e.running_loader = Some(lp.clone());
            e.running = target.as_deref().and_then(|t| read_file("回退加载器代码", t));
            e.running_created_unix = Some(listener.created_unix);
            return e;
        }
    }
    e
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub port: u16,
    pub listeners: Vec<u32>,
    pub procs: Vec<ProcInfo>,
    /// (pid 文件内容, pid 文件修改时间)
    pub pid_file: Option<(u32, u64)>,
    pub http_up: bool,
    pub script: ScriptFact,
    pub entry: EntryFact,
    /// 配置目录可写（能留下回退备份）
    pub conf_backup_writable: bool,
}

// ---------------------------------------------------------------------------
// 意图、拒绝、计划
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Start,
    Stop,
    Restart,
    SaveAndRestart,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Start => "启动",
            Action::Stop => "停止",
            Action::Restart => "重启",
            Action::SaveAndRestart => "保存并重启",
        }
    }

    fn launches(self) -> bool {
        matches!(self, Action::Start | Action::Restart | Action::SaveAndRestart)
    }

    fn stops(self) -> bool {
        matches!(self, Action::Stop | Action::Restart | Action::SaveAndRestart)
    }
}

/// 一次操作想要生效的值（也就是真正会传给启动脚本的值）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub action: Action,
    pub host: String,
    pub port: u16,
    pub context: String,
    pub mode: String,
    pub idle_unload_s: u32,
    pub vram_reserve_mib: u32,
    pub auto_vram: bool,
    pub expert_cache: u32,
}

/// 显示用的值（不含密钥）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Values {
    pub context: String,
    pub mode: String,
    pub idle_unload_s: u32,
}

impl Values {
    pub fn of(i: &Intent) -> Values {
        Values { context: i.context.clone(), mode: i.mode.clone(), idle_unload_s: i.idle_unload_s }
    }

    pub fn show(&self) -> String {
        format!("Context={} Mode={} IdleUnloadSec={}", self.context, self.mode, self.idle_unload_s)
    }

    /// 与另一组值的差别（名称、旧值、新值）
    pub fn changes_vs(&self, old: &Values) -> Vec<(&'static str, String, String)> {
        let mut c = Vec::new();
        if old.context != self.context {
            c.push(("上下文档位", old.context.clone(), self.context.clone()));
        }
        if old.mode != self.mode {
            c.push(("路由模式", old.mode.clone(), self.mode.clone()));
        }
        if old.idle_unload_s != self.idle_unload_s {
            c.push(("空闲卸载", format!("{}s", old.idle_unload_s), format!("{}s", self.idle_unload_s)));
        }
        c
    }
}

/// 真正传给 powershell 的参数。预检核对的就是这一份，执行时也用这一份。
pub fn launcher_args(i: &Intent, script: &Path) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-NoProfile".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-File".into(),
        script.to_string_lossy().to_string(),
        "-Context".into(),
        i.context.clone(),
        "-Mode".into(),
        i.mode.clone(),
        "-Port".into(),
        i.port.to_string(),
        "-ListenHost".into(),
        i.host.clone(),
        "-IdleUnloadSec".into(),
        i.idle_unload_s.to_string(),
        "-VramReserve".into(),
        i.vram_reserve_mib.to_string(),
        "-AutoVram".into(),
        if i.auto_vram { "1".into() } else { "0".into() },
    ];
    if i.expert_cache > 0 {
        a.push("-ExpertCache".into());
        a.push(i.expert_cache.to_string());
    }
    a
}

/// 我们会传给脚本、脚本必须声明的参数：(参数名, 这次是否传)
pub fn passed_params(i: &Intent) -> Vec<(&'static str, bool)> {
    vec![
        ("context", true),
        ("mode", true),
        ("port", true),
        ("listenhost", true),
        ("idleunloadsec", true),
        ("vramreserve", true),
        ("autovram", true),
        ("expertcache", i.expert_cache > 0),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    Ours,
    Foreign,
    Unknown,
}

impl Ownership {
    fn label(self) -> &'static str {
        match self {
            Ownership::Ours => "本服务",
            Ownership::Foreign => "其他程序",
            Ownership::Unknown => "无法判断",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    ScriptMissing(String),
    UnsupportedMode { requested: String, supported: Vec<String> },
    UnsupportedContext { requested: String, supported: Vec<String> },
    ParamNotAccepted { param: String },
    PortInvalid(u16),
    HostNotLoopback(String),
    /// 端口上有监听，但它不是（或无法确认是）本控制台启动的服务
    NotOurs { pid: u32, image: String, ownership: Ownership, why: Vec<String> },
    /// 运行中的入口与标准入口代码不一致
    EntryChanged { running: String, target: String },
    EntryUnknown(String),
    EntryCodeChangedAfterStart { path: PathBuf },
    NoRollbackMaterial(String),
}

impl Refusal {
    pub fn explain(&self) -> String {
        match self {
            Refusal::ScriptMissing(p) => format!("找不到启动脚本：{p}"),
            Refusal::UnsupportedMode { requested, supported } => {
                format!("路由模式 {requested} 不受支持：启动脚本现阶段只接受 {}（已拒绝，未写入配置、未停止服务）", supported.join("、"))
            }
            Refusal::UnsupportedContext { requested, supported } => {
                format!("上下文档位 {requested} 不受支持：启动脚本只接受 {}（已拒绝，未写入配置、未停止服务）", supported.join("、"))
            }
            Refusal::ParamNotAccepted { param } => {
                format!("启动脚本没有声明参数 -{param}，拒绝用不被识别的参数启动（未写入配置、未停止服务）")
            }
            Refusal::PortInvalid(p) => format!("端口 {p} 无效"),
            Refusal::HostNotLoopback(h) => format!("监听地址 {h} 不是回环地址，拒绝启动"),
            Refusal::NotOurs { pid, image, ownership, why } => format!(
                "端口上的进程 PID {pid}（{}）归属为「{}」，不会结束也不会在它之上启动第二个实例：{}",
                if image.is_empty() { "镜像未知" } else { image },
                ownership.label(),
                why.join("；")
            ),
            Refusal::EntryChanged { running, target } => format!(
                "运行中的服务与标准入口代码不一致，已阻止静默切换。运行中：{running}；标准入口：{target}。请人工确认要使用哪一份"
            ),
            Refusal::EntryUnknown(why) => format!("无法确认运行中服务的入口（{why}），已阻止变更"),
            Refusal::EntryCodeChangedAfterStart { path } => format!(
                "入口代码 {} 在服务启动后被修改过，运行中的不是磁盘上的这一份；已阻止静默切换",
                path.display()
            ),
            Refusal::NoRollbackMaterial(why) => format!("无法留下回退备份（{why}），未写入配置、未停止服务"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub action: Action,
    pub host: String,
    pub port: u16,
    pub args: Vec<String>,
    /// 要结束的进程树根：(pid, 创建时间)。执行前会再核对创建时间，PID 被复用就不动它。
    pub kill: Vec<(u32, u64)>,
    pub notes: Vec<String>,
    /// 保存并重启时会改变的服务设置
    pub changes: Vec<(&'static str, String, String)>,
    /// 服务已在运行：启动是空操作
    pub already_running: bool,
}

/// pid 及其祖先链（最多 MAX_CHAIN 层）。父进程必须比子进程先创建，否则视为 PID 被复用而截断。
pub fn chain<'a>(facts: &'a Facts, pid: u32) -> Vec<&'a ProcInfo> {
    let mut out: Vec<&'a ProcInfo> = Vec::new();
    let mut cur = pid;
    for _ in 0..MAX_CHAIN {
        let Some(p) = facts.procs.iter().find(|p| p.pid == cur) else { break };
        if out.iter().any(|q| q.pid == p.pid) {
            break;
        }
        if let Some(child) = out.last() {
            if p.created_unix > child.created_unix + 2 {
                break;
            }
        }
        out.push(p);
        cur = p.parent;
        if cur == 0 {
            break;
        }
    }
    out
}

/// 链上由本控制台的启动脚本拉起的那一层：命令行里有 -file 和脚本完整路径
fn anchor<'a>(facts: &Facts, script: &Path, chain: &[&'a ProcInfo]) -> Option<&'a ProcInfo> {
    let full = script.to_string_lossy().to_lowercase();
    let name = script.file_name()?.to_string_lossy().to_lowercase();
    chain.iter().find(|p| {
        let c = p.cmd_lc();
        let img = p.image_name();
        c.contains("-file") && c.contains(&name) && c.contains(&full) && (img.starts_with("powershell") || img == "pwsh.exe")
    })
    .copied()
}

/// 判定监听在端口上的 pid 归谁。HTTP 200 不参与判定。
pub fn classify(facts: &Facts, pid: u32, script: &Path) -> (Ownership, Vec<String>) {
    let ch = chain(facts, pid);
    let Some(p) = ch.first() else {
        return (Ownership::Unknown, vec![format!("进程表里找不到 PID {pid}")]);
    };
    if p.cmdline.trim().is_empty() {
        return (Ownership::Unknown, vec![format!("读不到 PID {pid} 的命令行")]);
    }
    // 历史回退加载器启动的服务：加载器在本部署目录内时算本服务。能否换成标准入口由 entry_check 决定。
    if facts.entry.running_kind == EntryKind::Loader {
        if let Some(l) = &facts.entry.running_loader {
            let root = script
                .parent()
                .and_then(Path::parent)
                .map(|r| r.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let ll = l.to_string_lossy().to_lowercase();
            if !root.is_empty() && ll.starts_with(&root) {
                return (Ownership::Ours, vec![format!("PID {pid} 由历史回退加载器 {} 启动（在本部署目录内）", l.display())]);
            }
            return (Ownership::Unknown, vec![format!("PID {pid} 由部署目录之外的加载器 {} 启动", l.display())]);
        }
    }
    let Some(m) = &facts.entry.module else {
        return (Ownership::Unknown, vec![format!("无法从启动脚本确定入口模块，不能确认 PID {pid} 是本服务")]);
    };
    let shape = p.cmd_lc().contains(&format!(" -m {m}")) && p.has_token("--port", &facts.port.to_string());
    if !shape {
        return (
            Ownership::Foreign,
            vec![format!("PID {pid}（{}）的命令行里没有本服务的模块 {m} 与端口 {}", p.image_name(), facts.port)],
        );
    }
    match anchor(facts, script, &ch) {
        Some(a) => (
            Ownership::Ours,
            vec![format!(
                "PID {pid}（{}）由启动脚本的进程 PID {}（{}）一路拉起",
                p.image_name(),
                a.pid,
                a.image_name()
            )],
        ),
        None => (
            Ownership::Unknown,
            vec![format!(
                "PID {pid} 的命令行像本服务，但沿父进程向上 {} 层找不到由 {} 拉起的证据",
                ch.len(),
                script.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
            )],
        ),
    }
}

/// 入口核对：有服务在运行、且这次操作会换掉它时使用。返回要给用户看的说明，或拒绝原因。
pub fn entry_check(facts: &Facts) -> Result<Vec<String>, Refusal> {
    let mut notes = Vec::new();
    match facts.entry.running_kind {
        EntryKind::Unknown => {
            return Err(Refusal::EntryUnknown("监听进程既不是标准模块入口，也找不到回退加载器".into()));
        }
        EntryKind::Module => {
            if let (Some(t), Some(c)) = (&facts.entry.target, facts.entry.running_created_unix) {
                if t.modified_unix > c + 2 {
                    return Err(Refusal::EntryCodeChangedAfterStart { path: t.path.clone() });
                }
            }
        }
        EntryKind::Loader => match (&facts.entry.running, &facts.entry.target) {
            (Some(r), Some(t)) if r.fingerprint == t.fingerprint && r.bytes == t.bytes => {
                notes.push(format!("运行中的服务来自回退加载器，代码与标准入口相同：{}", r.path.display()));
            }
            (r, t) => {
                return Err(Refusal::EntryChanged {
                    running: r.as_ref().map(|r| r.describe()).unwrap_or_else(|| "回退加载器（代码文件未知）".into()),
                    target: t.as_ref().map(|t| t.describe()).unwrap_or_else(|| "无法从启动脚本推出".into()),
                });
            }
        },
    }
    Ok(notes)
}

/// 值本身的校验（不涉及进程）：隔离候选只写自己的配置时也用它
pub fn value_errors(script: &ScriptFact, context: &str, mode: &str) -> Vec<Refusal> {
    let mut errs = Vec::new();
    let modes = script.modes();
    if !modes.iter().any(|m| m == mode) {
        errs.push(Refusal::UnsupportedMode { requested: mode.to_string(), supported: modes });
    }
    let ctxs = script.contexts();
    if !ctxs.iter().any(|c| c == context) {
        errs.push(Refusal::UnsupportedContext { requested: context.to_string(), supported: ctxs });
    }
    errs
}

/// 前置检查。`current` 是现在生效的值（保存并重启时用来列变化）。通过返回执行计划。
pub fn preflight(facts: &Facts, want: &Intent, current: &Values, script: &Path) -> Result<Plan, Vec<Refusal>> {
    let mut errs = Vec::new();
    let mut notes = Vec::new();
    let mut kill: Vec<(u32, u64)> = Vec::new();

    if want.port == 0 {
        errs.push(Refusal::PortInvalid(want.port));
    }
    if want.host != LOOPBACK {
        errs.push(Refusal::HostNotLoopback(want.host.clone()));
    }
    if want.action.launches() {
        if !facts.script.exists {
            errs.push(Refusal::ScriptMissing(script.display().to_string()));
        } else {
            errs.extend(value_errors(&facts.script, &want.context, &want.mode));
            for (param, used) in passed_params(want) {
                if used && !facts.script.has_param(param) {
                    errs.push(Refusal::ParamNotAccepted { param: param.to_string() });
                }
            }
        }
    }
    if want.action == Action::SaveAndRestart && !facts.conf_backup_writable {
        errs.push(Refusal::NoRollbackMaterial("配置目录不可写".into()));
    }

    // 监听与归属
    let mut owned: Vec<Vec<u32>> = Vec::new();
    for pid in &facts.listeners {
        let (own, why) = classify(facts, *pid, script);
        match own {
            Ownership::Ours => {
                let ch = chain(facts, *pid);
                owned.push(ch.iter().map(|p| p.pid).collect());
                let root = anchor(facts, script, &ch).or_else(|| ch.first().copied());
                if let Some(r) = root {
                    if !kill.iter().any(|(k, _)| *k == r.pid) {
                        kill.push((r.pid, r.created_unix));
                    }
                }
            }
            _ => {
                let image = facts.procs.iter().find(|p| p.pid == *pid).map(|p| p.image_name()).unwrap_or_default();
                errs.push(Refusal::NotOurs { pid: *pid, image, ownership: own, why });
            }
        }
    }
    let already_running = !facts.listeners.is_empty();
    if already_running && want.action == Action::Start && errs.is_empty() {
        notes.push("服务已在运行，不重复启动".to_string());
    }
    if want.action.stops() && facts.listeners.is_empty() {
        notes.push("端口上没有监听，没有需要停止的服务".to_string());
    }

    // pid 文件只是线索：指向别的进程（被复用）或不在已核实的链上时，不结束它
    if let Some((ppid, mtime)) = facts.pid_file {
        let in_chain = owned.iter().flatten().any(|p| *p == ppid);
        match facts.procs.iter().find(|p| p.pid == ppid) {
            Some(p) if p.created_unix + PID_FILE_SKEW_S < mtime => {
                notes.push(format!("pid 文件指向 PID {ppid}，但它现在是 {}（创建于 pid 文件之前），已按 PID 被复用处理，不会结束它", p.image_name()));
            }
            Some(_) if !in_chain => {
                notes.push(format!("pid 文件指向 PID {ppid}，它不在已核实的进程链上，不会结束它"));
            }
            Some(_) => {}
            None => notes.push(format!("pid 文件指向 PID {ppid}，该进程已不存在")),
        }
    }

    // 入口：有服务在运行、这次会停掉再启动（或换一份代码）时核对
    if already_running && matches!(want.action, Action::Restart | Action::SaveAndRestart) {
        match entry_check(facts) {
            Ok(n) => notes.extend(n),
            Err(r) => errs.push(r),
        }
    } else if already_running && want.action == Action::Stop {
        // 单纯停止不是切换：不拦，但把差异告诉用户
        if let Err(r) = entry_check(facts) {
            notes.push(format!("提示：{}", r.explain()));
        }
    }

    let changes = if want.action == Action::SaveAndRestart { Values::of(want).changes_vs(current) } else { Vec::new() };
    if !errs.is_empty() {
        return Err(errs);
    }
    let args = if want.action.launches() { launcher_args(want, script) } else { Vec::new() };
    Ok(Plan {
        action: want.action,
        host: want.host.clone(),
        port: want.port,
        args,
        kill,
        notes,
        changes,
        already_running: already_running && want.action == Action::Start,
    })
}

// ---------------------------------------------------------------------------
// 统一执行流程（IO 全部注入）
// ---------------------------------------------------------------------------

pub struct ServiceIo<'a> {
    pub facts: Box<dyn FnMut() -> Facts + 'a>,
    pub write_backup: Box<dyn FnMut() -> bool + 'a>,
    pub save_conf: Box<dyn FnMut(&Intent) -> bool + 'a>,
    /// 只结束给出的进程树（执行前再核对创建时间）
    pub stop_trees: Box<dyn FnMut(&[(u32, u64)]) -> bool + 'a>,
    pub launch: Box<dyn FnMut(&Plan) -> bool + 'a>,
    pub verify: Box<dyn FnMut() -> bool + 'a>,
    /// 磁盘上配置文件现在的值（结束后如实报告用）
    pub disk_values: Box<dyn FnMut() -> Values + 'a>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub name: &'static str,
    pub detail: String,
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub action: Action,
    pub ok: bool,
    /// 操作开始时的原值，任何失败后都可查
    pub original: Values,
    /// 预检拒绝的原因（空 = 预检通过）
    pub refusals: Vec<String>,
    pub plan: Option<Plan>,
    pub steps: Vec<Step>,
    /// 结束时磁盘上的值与服务是否在运行
    pub final_values: Option<Values>,
    pub final_running: Option<bool>,
}

impl Report {
    /// 实际状态：配置文件里现在是哪一组值、服务是否在运行
    pub fn actual_state(&self) -> String {
        let mut s = String::new();
        match &self.final_values {
            Some(v) => s.push_str(&format!("配置文件当前：{}。", v.show())),
            None => s.push_str("配置文件当前值未读取。"),
        }
        match self.final_running {
            Some(true) => s.push_str("服务：运行中。"),
            Some(false) => s.push_str("服务：未运行。"),
            None => s.push_str("服务状态未确认。"),
        }
        s
    }

    pub fn summary(&self) -> String {
        if self.ok {
            format!("{}完成。{}", self.action.label(), self.actual_state())
        } else {
            let mut parts = self.refusals.clone();
            if parts.is_empty() {
                parts = self.steps.iter().filter(|s| !s.ok).map(|s| format!("{}：{}", s.name, s.detail)).collect();
            }
            format!("{}未完成。{} {}", self.action.label(), parts.join("；"), self.actual_state())
        }
    }
}

fn finish(want: &Intent, current: &Values, io: &mut ServiceIo<'_>, refusals: Vec<String>, plan: Option<Plan>, steps: Vec<Step>) -> Report {
    let final_values = (io.disk_values)();
    let running = (io.facts)();
    Report {
        action: want.action,
        ok: refusals.is_empty() && steps.iter().all(|s| s.ok),
        original: current.clone(),
        refusals,
        plan,
        steps,
        final_values: Some(final_values),
        final_running: Some(!running.listeners.is_empty()),
    }
}

/// 所有入口共用的执行流程：预检 → 按计划执行 → 每一步留痕 → 如实报告实际状态。
pub fn run(want: &Intent, current: &Values, script: &Path, io: &mut ServiceIo<'_>) -> Report {
    let facts = (io.facts)();
    let plan = match preflight(&facts, want, current, script) {
        Ok(p) => p,
        Err(errs) => {
            let detail = errs.iter().map(|e| e.explain()).collect::<Vec<_>>().join("；");
            return finish(
                want,
                current,
                io,
                errs.iter().map(|e| e.explain()).collect(),
                None,
                vec![Step { name: "前置检查", detail, ok: false }],
            );
        }
    };
    let mut steps: Vec<Step> = Vec::new();
    if !plan.notes.is_empty() {
        steps.push(Step { name: "前置检查", detail: plan.notes.join("；"), ok: true });
    } else {
        steps.push(Step { name: "前置检查", detail: format!("{}:{}", plan.host, plan.port), ok: true });
    }
    let refusals: Vec<String> = Vec::new();
    let needs_stop = plan.action.stops() && !plan.kill.is_empty();

    if plan.action == Action::SaveAndRestart {
        steps.push(Step { name: "变化", detail: show_changes(&plan.changes), ok: true });
        let backed = (io.write_backup)();
        steps.push(Step { name: "回退备份", detail: if backed { "已保存原配置".into() } else { "写入失败".into() }, ok: backed });
        if !backed {
            return finish(want, current, io, vec![Refusal::NoRollbackMaterial("备份写入失败".into()).explain()], Some(plan), steps);
        }
        let saved = (io.save_conf)(want);
        steps.push(Step { name: "写入配置", detail: if saved { Values::of(want).show() } else { "配置文件写入失败，旧服务未停止".into() }, ok: saved });
        if !saved {
            return finish(want, current, io, vec!["配置文件写入失败，旧服务未停止".into()], Some(plan), steps);
        }
    }

    if needs_stop {
        let stopped = (io.stop_trees)(&plan.kill);
        steps.push(Step { name: "停止旧服务", detail: if stopped { format!("已结束进程树 {:?}", plan.kill.iter().map(|(p, _)| p).collect::<Vec<_>>()) } else { "端口上仍有监听，未启动新实例".into() }, ok: stopped });
        if !stopped {
            let mut why = vec!["旧服务未停止，已拒绝启动第二个实例".to_string()];
            if plan.action == Action::SaveAndRestart {
                let restored = (io.save_conf)(&Intent { action: want.action, host: want.host.clone(), port: want.port, context: current.context.clone(), mode: current.mode.clone(), idle_unload_s: current.idle_unload_s, vram_reserve_mib: want.vram_reserve_mib, auto_vram: want.auto_vram, expert_cache: want.expert_cache });
                steps.push(Step { name: "恢复原配置", detail: if restored { current.show() } else { "恢复失败：磁盘上仍是新值".into() }, ok: restored });
                if !restored {
                    why.push("原配置恢复失败".into());
                }
            }
            return finish(want, current, io, why, Some(plan), steps);
        }
    }

    if plan.action.launches() && !plan.already_running {
        let launched = (io.launch)(&plan);
        steps.push(Step { name: "启动", detail: if launched { format!("端口 {} 就绪", plan.port) } else { "启动失败或 60 秒内未就绪".to_string() }, ok: launched });
        if launched {
            let verified = (io.verify)();
            steps.push(Step { name: "健康检查", detail: if verified { "/v1/models 可用".into() } else { "进程已启动但健康检查未通过".into() }, ok: verified });
        }
        let up = launched && steps.last().map(|s| s.ok).unwrap_or(false);
        if !up && plan.action == Action::SaveAndRestart {
            // 最多回滚一次：写回原值，再尝试用原值启动一次
            let old = Intent { action: Action::Start, host: want.host.clone(), port: want.port, context: current.context.clone(), mode: current.mode.clone(), idle_unload_s: current.idle_unload_s, vram_reserve_mib: want.vram_reserve_mib, auto_vram: want.auto_vram, expert_cache: want.expert_cache };
            let stopped_new = (io.stop_trees)(&plan.kill);
            let restored = (io.save_conf)(&old);
            let rollback_ok = stopped_new && restored && (io.launch)(&Plan { args: launcher_args(&old, script), ..plan.clone() });
            steps.push(Step {
                name: "回滚（仅一次）",
                detail: if rollback_ok { format!("已用原值重新启动：{}", current.show()) } else { format!("回滚未完成（停新实例 {stopped_new}，恢复原配置 {restored}）") },
                ok: rollback_ok,
            });
            let why = if rollback_ok { vec!["新配置启动失败，已回滚到原值".to_string()] } else { vec!["新配置启动失败，回滚也未完成，请人工检查".to_string()] };
            return finish(want, current, io, why, Some(plan), steps);
        }
        if !up {
            return finish(want, current, io, vec!["启动失败或健康检查未通过".into()], Some(plan), steps);
        }
    }
    finish(want, current, io, refusals, Some(plan), steps)
}

fn show_changes(c: &[(&'static str, String, String)]) -> String {
    if c.is_empty() {
        return "没有变化".to_string()
    }
    c.iter().map(|(n, o, v)| format!("{n} {o} → {v}")).collect::<Vec<_>>().join("，")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// 与正式启动脚本相同的 param() 块和入口行（合成内容）
    const SCRIPT: &str = r#"param(
    [ValidateSet("4k", "64k", "128k", "200k", "256k", "300k", "512k", "1m")]
    [string]$Context = "256k",
    [ValidateSet("exact")]
    [string]$Mode = "exact",
    [double]$RoutePrior = -1,
    [int]$ExpertCache = -1,
    [int]$VramReserve = -1,
    [int]$Port = 18080,
    [string]$ListenHost = "127.0.0.1",
    [int]$IdleUnloadSec = 300,
    [int]$AutoVram = 1,
    [switch]$AlwaysResident
)
$Root    = Split-Path -Parent $PSScriptRoot
$termDir = Join-Path $Root "terminal"
& $py -m serve.server --engine strata --config $runCfg --host $ListenHost --port $Port
"#;
    const ENTRY_CODE: &str = "# synthetic entry code v1\n";
    const PORT: u16 = 18080;
    const PY: u32 = 3001;
    const PS: u32 = 2002;

    fn now() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }

    fn cur() -> Values {
        Values { context: "256k".into(), mode: "exact".into(), idle_unload_s: 300 }
    }

    fn intent(action: Action, context: &str, mode: &str) -> Intent {
        Intent {
            action,
            host: LOOPBACK.into(),
            port: PORT,
            context: context.into(),
            mode: mode.into(),
            idle_unload_s: if action == Action::SaveAndRestart { 600 } else { 300 },
            vram_reserve_mib: 768,
            auto_vram: true,
            expert_cache: 0,
        }
    }

    /// 假的世界：进程表、pid 文件、磁盘上的配置和每一步的成败都可编排
    struct World {
        dir: PathBuf,
        script: PathBuf,
        running: bool,
        launcher: bool,
        listener_cmd: String,
        /// 监听进程创建时间相对「现在」的偏移（秒）
        created_delta: i64,
        /// 启动脚本进程创建时间相对「现在」的偏移（秒）
        launcher_delta: i64,
        pid_file: Option<(u32, u64)>,
        extra: Vec<ProcInfo>,
        disk: Values,
        backup_ok: bool,
        save_ok: bool,
        stop_ok: bool,
        launch_ok: bool,
        verify_ok: bool,
        log: Vec<String>,
    }

    impl World {
        fn new(name: &str) -> World {
            let dir = std::env::temp_dir().join(format!("qwen4ctl-preflight-{}-{name}", std::process::id()));
            let _ = std::fs::create_dir_all(dir.join("svc").join("strata"));
            let _ = std::fs::create_dir_all(dir.join("svc").join("terminal").join("serve"));
            let script = dir.join("svc").join("strata").join("start.ps1");
            std::fs::write(&script, SCRIPT).unwrap();
            std::fs::write(dir.join("svc").join("terminal").join("serve").join("server.py"), ENTRY_CODE).unwrap();
            World {
                dir,
                script,
                running: true,
                launcher: true,
                listener_cmd: format!(r#""c:\venv\python.exe" -m serve.server --engine strata --config run.json --host 127.0.0.1 --port {PORT}"#),
                created_delta: 2,
                launcher_delta: -5,
                pid_file: Some((PS, now() - 4)),
                extra: Vec::new(),
                disk: cur(),
                backup_ok: true,
                save_ok: true,
                stop_ok: true,
                launch_ok: true,
                verify_ok: true,
                log: Vec::new(),
            }
        }

        fn facts(&self) -> Facts {
            let t = now();
            let mut procs = Vec::new();
            let mut listeners = Vec::new();
            if self.running {
                listeners.push(PY);
                procs.push(ProcInfo {
                    pid: PY,
                    parent: PS,
                    image: r"c:\venv\python.exe".into(),
                    cmdline: self.listener_cmd.clone(),
                    created_unix: (t as i64 + self.created_delta) as u64,
                });
                if self.launcher {
                    procs.push(ProcInfo {
                        pid: PS,
                        parent: 1,
                        image: r"c:\windows\system32\windowspowershell\v1.0\powershell.exe".into(),
                        cmdline: format!("powershell -NoProfile -ExecutionPolicy Bypass -File {}", self.script.display()),
                        created_unix: (t as i64 + self.launcher_delta) as u64,
                    });
                }
            }
            procs.extend(self.extra.iter().cloned());
            let base = Facts {
                port: PORT,
                listeners: listeners.clone(),
                procs: procs.clone(),
                pid_file: self.pid_file,
                http_up: self.running,
                script: script_fact(&self.script),
                entry: EntryFact::default(),
                conf_backup_writable: true,
            };
            let ch: Vec<ProcInfo> = if self.running { chain(&base, PY).into_iter().cloned().collect() } else { Vec::new() };
            let text = std::fs::read_to_string(&self.script).ok();
            let entry = entry_fact(text.as_deref(), &self.script, &ch, |l, p| file_identity(l, p), |l, t| loader_target(l, t));
            Facts { entry, ..base }
        }

        fn make_loader(&self, dir: &str, code: &str) -> PathBuf {
            let d = self.dir.join("svc").join("logs").join(dir);
            std::fs::create_dir_all(&d).unwrap();
            let loader = d.join("trusted_baseline_loader.py");
            std::fs::write(&loader, "import runpy\nrunpy.run_path(r\"server.py.before\")\n").unwrap();
            std::fs::write(d.join("server.py.before"), code).unwrap();
            loader
        }
    }

    fn io(w: Rc<RefCell<World>>) -> ServiceIo<'static> {
        ServiceIo {
            facts: {
                let w = w.clone();
                Box::new(move || w.borrow().facts())
            },
            write_backup: {
                let w = w.clone();
                Box::new(move || {
                    let mut w = w.borrow_mut();
                    w.log.push("backup".into());
                    w.backup_ok
                })
            },
            save_conf: {
                let w = w.clone();
                Box::new(move |i: &Intent| {
                    let mut w = w.borrow_mut();
                    w.log.push(format!("save:{}/{}", i.context, i.mode));
                    if w.save_ok {
                        w.disk = Values::of(i);
                        true
                    } else {
                        false
                    }
                })
            },
            stop_trees: {
                let w = w.clone();
                Box::new(move |pids: &[(u32, u64)]| {
                    let mut w = w.borrow_mut();
                    w.log.push(format!("stop:{}", pids.iter().map(|(p, _)| p.to_string()).collect::<Vec<_>>().join("/")));
                    if w.stop_ok {
                        w.running = false;
                        true
                    } else {
                        false
                    }
                })
            },
            launch: {
                let w = w.clone();
                Box::new(move |p: &Plan| {
                    let mut w = w.borrow_mut();
                    w.log.push(format!("launch:{}", p.args.join(" ")));
                    if w.launch_ok {
                        w.running = true;
                        w.launcher = true;
                        true
                    } else {
                        false
                    }
                })
            },
            verify: {
                let w = w.clone();
                Box::new(move || {
                    let mut w = w.borrow_mut();
                    w.log.push("verify".into());
                    w.verify_ok
                })
            },
            disk_values: {
                let w = w.clone();
                Box::new(move || w.borrow().disk.clone())
            },
        }
    }

    fn run_in(w: &Rc<RefCell<World>>, want: Intent) -> Report {
        let (script, current) = {
            let w = w.borrow();
            (w.script.clone(), w.disk.clone())
        };
        run(&want, &current, &script, &mut io(w.clone()))
    }

    fn stops_and_launches(w: &Rc<RefCell<World>>) -> usize {
        w.borrow().log.iter().filter(|l| l.starts_with("stop:") || l.starts_with("launch:")).count()
    }

    // ---- P1-01 模式错配 ---------------------------------------------------------------
    #[test]
    fn p1_01_unsupported_mode_is_refused_with_zero_writes_and_zero_stops() {
        for mode in ["balanced", "max"] {
            let w = Rc::new(RefCell::new(World::new(&format!("mode-{mode}"))));
            let r = run_in(&w, intent(Action::SaveAndRestart, "256k", mode));
            assert!(!r.ok);
            assert_eq!(r.refusals.len(), 1, "{mode}: {:?}", r.refusals);
            assert!(r.refusals[0].contains(mode) && r.refusals[0].contains("exact"), "{}", r.refusals[0]);
            assert!(w.borrow().log.is_empty(), "{mode}: {:?}", w.borrow().log);
            assert_eq!(w.borrow().disk, cur());
            assert!(w.borrow().running);
            assert_eq!(r.original, cur());
            assert!(r.actual_state().contains("运行中"), "{}", r.actual_state());
        }
    }

    #[test]
    fn p1_01_unsupported_context_is_refused_too() {
        let w = Rc::new(RefCell::new(World::new("ctx")));
        let r = run_in(&w, intent(Action::SaveAndRestart, "999k", "exact"));
        assert!(!r.ok && r.refusals[0].contains("999k") && r.refusals[0].contains("不受支持"));
        assert!(w.borrow().log.is_empty());
    }

    #[test]
    fn p1_01_supported_values_come_from_the_script_and_only_exact() {
        let w = Rc::new(RefCell::new(World::new("modes")));
        let more = SCRIPT.replace("[ValidateSet(\"exact\")]", "[ValidateSet(\"exact\", \"balanced\", \"max\")]");
        std::fs::write(&w.borrow().script, more).unwrap();
        let f = w.borrow().facts();
        assert_eq!(f.script.modes(), vec!["exact".to_string()], "脚本声明更多，现阶段仍只允许 exact");
        assert_eq!(f.script.contexts(), vec!["4k", "64k", "128k", "200k", "256k", "300k", "512k", "1m"]);
        for p in ["context", "mode", "port", "listenhost", "idleunloadsec", "vramreserve", "autovram", "expertcache"] {
            assert!(f.script.has_param(p), "{p}");
        }
        // 脚本读不到时退回同一处约束，而不是放开
        assert_eq!(ScriptFact::default().modes(), vec!["exact".to_string()]);
    }

    #[test]
    fn parse_params_reads_validate_set_and_names() {
        let p = parse_params(SCRIPT);
        assert_eq!(p.len(), 10);
        let ctxs: Vec<String> = ["4k", "64k", "128k", "200k", "256k", "300k", "512k", "1m"].iter().map(|s| s.to_string()).collect();
        assert_eq!(p[0], ("context".to_string(), ctxs));
        assert_eq!(p[1], ("mode".to_string(), vec!["exact".to_string()]));
        assert_eq!(p[8], ("autovram".to_string(), Vec::new()));
        assert!(parse_params("no param block here").is_empty());
    }

    // ---- P1-02 入口变化 ---------------------------------------------------------------
    fn loader_world(name: &str, code: &str) -> (Rc<RefCell<World>>, PathBuf) {
        let w = Rc::new(RefCell::new(World::new(name)));
        let loader = w.borrow().make_loader("recovery", code);
        {
            let mut w = w.borrow_mut();
            w.launcher = false;
            w.listener_cmd = format!(r#""c:\venv\python.exe" "{}" --port {PORT}"#, loader.display());
        }
        (w, loader)
    }

    #[test]
    fn p1_02_loader_with_different_code_blocks_the_switch_and_lists_the_difference() {
        let (w, _loader) = loader_world("loader-diff", "# OLD code, not the same\n");
        for a in [Action::Restart, Action::SaveAndRestart] {
            let r = run_in(&w, intent(a, "256k", "exact"));
            assert!(!r.ok, "{a:?}");
            let msg = r.refusals.join("；");
            assert!(msg.contains("server.py.before") && msg.contains("server.py") && msg.contains("指纹") && msg.contains("阻止静默切换"), "{msg}");
        }
        assert_eq!(stops_and_launches(&w), 0, "{:?}", w.borrow().log);
        assert!(w.borrow().running);
        // 单纯停止不是切换：允许，但把差异告诉用户
        let r = run_in(&w, intent(Action::Stop, "256k", "exact"));
        assert!(r.ok, "{:?}", r.steps);
        assert!(r.steps[0].detail.contains("回退加载器"), "{:?}", r.steps[0]);
    }

    #[test]
    fn p1_02_loader_with_identical_code_allows_restart_with_a_note() {
        let (w, _loader) = loader_world("loader-same", ENTRY_CODE);
        let r = run_in(&w, intent(Action::Restart, "256k", "exact"));
        assert!(r.ok, "{:?}", r.steps);
        assert!(r.plan.as_ref().unwrap().notes.iter().any(|n| n.contains("代码与标准入口相同")), "{:?}", r.plan);
    }

    #[test]
    fn p1_02_code_changed_after_start_blocks_the_switch() {
        let w = Rc::new(RefCell::new(World::new("changed-after-start")));
        {
            let mut w = w.borrow_mut();
            w.created_delta = -600;
            w.launcher_delta = -700;
        }
        let r = run_in(&w, intent(Action::Restart, "256k", "exact"));
        assert!(!r.ok);
        assert!(r.refusals[0].contains("启动后被修改"), "{}", r.refusals[0]);
        assert_eq!(stops_and_launches(&w), 0);
    }

    // ---- P1-03 进程归属 ---------------------------------------------------------------
    #[test]
    fn p1_03_foreign_listener_refuses_start_stop_and_restart() {
        let w = Rc::new(RefCell::new(World::new("foreign")));
        {
            let mut w = w.borrow_mut();
            w.launcher = false;
            w.listener_cmd = r#""c:\py\python.exe" -I fake_model.py --port 18080"#.into();
        }
        for a in [Action::Start, Action::Stop, Action::Restart] {
            let r = run_in(&w, intent(a, "256k", "exact"));
            assert!(!r.ok, "{a:?}");
            assert!(r.refusals[0].contains("其他程序") && r.refusals[0].contains("不会结束"), "{}", r.refusals[0]);
        }
        assert_eq!(stops_and_launches(&w), 0);
    }

    #[test]
    fn p1_03_unreadable_command_line_is_unknown_and_refused() {
        let w = Rc::new(RefCell::new(World::new("unknown")));
        w.borrow_mut().listener_cmd = String::new();
        let r = run_in(&w, intent(Action::Stop, "256k", "exact"));
        assert!(!r.ok);
        assert!(r.refusals[0].contains("无法判断") && r.refusals[0].contains("读不到"), "{}", r.refusals[0]);
        assert_eq!(stops_and_launches(&w), 0);
    }

    #[test]
    fn p1_03_module_shape_without_the_script_in_its_ancestry_is_unknown() {
        let w = Rc::new(RefCell::new(World::new("no-anchor")));
        w.borrow_mut().launcher = false;
        let r = run_in(&w, intent(Action::Stop, "256k", "exact"));
        assert!(!r.ok);
        assert!(r.refusals[0].contains("找不到由"), "{}", r.refusals[0]);
        assert_eq!(stops_and_launches(&w), 0);
    }

    #[test]
    fn p1_03_reused_parent_pid_cannot_vouch_for_the_listener() {
        // pid 文件/父 PID 指向的进程比监听进程还新：那是复用了旧 PID 的别的进程，不能当证据
        let w = Rc::new(RefCell::new(World::new("reused-parent")));
        w.borrow_mut().launcher_delta = 600;
        let r = run_in(&w, intent(Action::Stop, "256k", "exact"));
        assert!(!r.ok);
        assert_eq!(stops_and_launches(&w), 0);
    }

    #[test]
    fn p1_03_stale_pid_file_is_ignored_and_never_killed() {
        let w = Rc::new(RefCell::new(World::new("stale-pid")));
        {
            let mut w = w.borrow_mut();
            w.pid_file = Some((7777, now() - 4));
            w.extra.push(ProcInfo { pid: 7777, parent: 1, image: r"c:\windows\explorer.exe".into(), cmdline: "C:\\Windows\\Explorer.exe".into(), created_unix: now() - 100_000 });
        }
        let r = run_in(&w, intent(Action::Stop, "256k", "exact"));
        assert!(r.ok, "{:?}", r.steps);
        let plan = r.plan.unwrap();
        assert_eq!(plan.kill.iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![PS]);
        assert!(plan.notes.iter().any(|n| n.contains("7777") && n.contains("复用")), "{:?}", plan.notes);
        assert_eq!(w.borrow().log, vec!["stop:2002".to_string()]);
    }

    #[test]
    fn p1_03_same_name_and_neighbour_processes_are_not_killed() {
        let w = Rc::new(RefCell::new(World::new("neighbours")));
        {
            let mut w = w.borrow_mut();
            w.extra.push(ProcInfo {
                pid: 4004,
                parent: 0,
                image: r"c:\venv\python.exe".into(),
                cmdline: r#""c:\venv\python.exe" -m serve.server --engine strata --host 127.0.0.1 --port 18081"#.into(),
                created_unix: now() - 50,
            });
            w.extra.push(ProcInfo { pid: 5005, parent: 4004, image: r"d:\engine\strata.exe".into(), cmdline: "strata.exe --worker".into(), created_unix: now() - 40 });
        }
        for a in [Action::Stop, Action::Restart] {
            w.borrow_mut().running = true;
            let before = w.borrow().log.len();
            let r = run_in(&w, intent(a, "256k", "exact"));
            assert!(r.ok, "{a:?}: {:?}", r.steps);
            let log: Vec<String> = w.borrow().log[before..].to_vec();
            let stops: Vec<String> = log.iter().filter(|l| l.starts_with("stop:")).cloned().collect();
            assert_eq!(stops, vec!["stop:2002".to_string()], "{a:?}: {log:?}");
        }
    }

    #[test]
    fn stop_when_nothing_listens_is_a_no_op() {
        let w = Rc::new(RefCell::new(World::new("nothing")));
        w.borrow_mut().running = false;
        let r = run_in(&w, intent(Action::Stop, "256k", "exact"));
        assert!(r.ok && r.plan.as_ref().unwrap().kill.is_empty());
        assert!(w.borrow().log.is_empty());
    }

    // ---- P1-04 恢复异常 ---------------------------------------------------------------
    #[test]
    fn p1_04_save_and_restart_call_order_and_counts() {
        let w = Rc::new(RefCell::new(World::new("order")));
        let r = run_in(&w, intent(Action::SaveAndRestart, "300k", "exact"));
        assert!(r.ok, "{:?}", r.steps);
        let plan = r.plan.clone().unwrap();
        assert_eq!(plan.changes, vec![("上下文档位", "256k".to_string(), "300k".to_string()), ("空闲卸载", "300s".to_string(), "600s".to_string())]);
        let log = w.borrow().log.clone();
        assert_eq!(log.len(), 5, "{log:?}");
        assert!(log[0] == "backup" && log[1] == "save:300k/exact" && log[2] == "stop:2002" && log[4] == "verify", "{log:?}");
        assert!(log[3] == format!("launch:{}", plan.args.join(" ")), "{log:?}");
        assert_eq!(w.borrow().disk, Values { context: "300k".into(), mode: "exact".into(), idle_unload_s: 600 });
    }

    #[test]
    fn p1_04_changes_are_listed_before_any_write() {
        let w = Rc::new(RefCell::new(World::new("changes-first")));
        let r = run_in(&w, intent(Action::SaveAndRestart, "300k", "exact"));
        let names: Vec<&str> = r.steps.iter().map(|s| s.name).collect();
        let at = |n: &str| names.iter().position(|x| *x == n).unwrap();
        assert!(at("变化") < at("回退备份") && at("回退备份") < at("写入配置") && at("写入配置") < at("停止旧服务"), "{names:?}");
        assert!(r.steps[at("变化")].detail.contains("上下文档位 256k → 300k"));
        assert_eq!(r.original, cur());
    }

    #[test]
    fn p1_04_backup_failure_writes_nothing_stops_nothing() {
        let w = Rc::new(RefCell::new(World::new("backup-fail")));
        w.borrow_mut().backup_ok = false;
        let r = run_in(&w, intent(Action::SaveAndRestart, "300k", "exact"));
        assert!(!r.ok);
        assert_eq!(w.borrow().log, vec!["backup".to_string()]);
        assert_eq!(w.borrow().disk, cur());
        assert!(w.borrow().running);
        assert!(r.summary().contains("回退备份") && r.summary().contains("运行中"), "{}", r.summary());
    }

    #[test]
    fn p1_04_save_failure_keeps_the_old_service_and_the_original_values() {
        let w = Rc::new(RefCell::new(World::new("save-fail")));
        w.borrow_mut().save_ok = false;
        let r = run_in(&w, intent(Action::SaveAndRestart, "300k", "exact"));
        assert!(!r.ok);
        assert_eq!(w.borrow().log, vec!["backup".to_string(), "save:300k/exact".to_string()]);
        assert_eq!(w.borrow().disk, cur());
        assert!(w.borrow().running);
        assert_eq!(r.original, cur());
        assert!(r.actual_state().contains("Context=256k") && r.actual_state().contains("运行中"), "{}", r.actual_state());
    }

    #[test]
    fn p1_04_stop_failure_restores_the_config_and_never_launches() {
        let w = Rc::new(RefCell::new(World::new("stop-fail")));
        w.borrow_mut().stop_ok = false;
        let r = run_in(&w, intent(Action::SaveAndRestart, "300k", "exact"));
        assert!(!r.ok);
        let log = w.borrow().log.clone();
        assert!(log.iter().any(|l| l == "save:300k/exact") && log.iter().any(|l| l == "save:256k/exact"), "{log:?}");
        assert!(!log.iter().any(|l| l.starts_with("launch:")), "{log:?}");
        assert_eq!(w.borrow().disk, cur());
        assert!(w.borrow().running);
    }

    #[test]
    fn p1_04_launch_failure_rolls_back_exactly_once_and_reports_the_real_state() {
        let w = Rc::new(RefCell::new(World::new("launch-fail")));
        w.borrow_mut().launch_ok = false;
        let r = run_in(&w, intent(Action::SaveAndRestart, "300k", "exact"));
        assert!(!r.ok);
        let log = w.borrow().log.clone();
        assert_eq!(log.iter().filter(|l| l.starts_with("launch:")).count(), 2, "新值一次、回滚一次，不再多：{log:?}");
        assert_eq!(log.iter().filter(|l| *l == "backup").count(), 1);
        assert_eq!(w.borrow().disk, cur(), "磁盘上已写回原值");
        assert!(!w.borrow().running);
        assert!(r.summary().contains("回滚也未完成") && r.summary().contains("Context=256k") && r.summary().contains("未运行"), "{}", r.summary());
    }

    #[test]
    fn p1_04_rollback_that_succeeds_reports_rolled_back() {
        let w = Rc::new(RefCell::new(World::new("rollback-ok")));
        {
            let mut w = w.borrow_mut();
            w.launch_ok = false;
            w.verify_ok = true;
        }
        // 第一次启动失败，回滚那一次成功
        let (script, current) = {
            let w = w.borrow();
            (w.script.clone(), w.disk.clone())
        };
        let mut calls = 0;
        let mut fake = io(w.clone());
        fake.launch = {
            let w = w.clone();
            Box::new(move |p: &Plan| {
                let mut w = w.borrow_mut();
                calls += 1;
                w.log.push(format!("launch:{}", p.args.join(" ")));
                if calls >= 2 {
                    w.running = true;
                    true
                } else {
                    false
                }
            })
        };
        let r = run(&intent(Action::SaveAndRestart, "300k", "exact"), &current, &script, &mut fake);
        assert!(!r.ok);
        assert!(r.summary().contains("已回滚到原值"), "{}", r.summary());
        assert_eq!(w.borrow().disk, cur());
        assert!(w.borrow().running);
    }

    #[test]
    fn p1_04_start_whose_health_check_fails_reports_it() {
        let w = Rc::new(RefCell::new(World::new("verify-fail")));
        {
            let mut w = w.borrow_mut();
            w.running = false;
            w.verify_ok = false;
        }
        let r = run_in(&w, intent(Action::Start, "256k", "exact"));
        assert!(!r.ok);
        assert_eq!(r.steps.last().unwrap().name, "健康检查");
        assert!(r.summary().contains("健康检查未通过") && r.summary().contains("运行中"), "{}", r.summary());
    }

    #[test]
    fn p1_04_recovery_is_gated_by_the_same_preflight() {
        let (w, _l) = loader_world("recovery-gate", "# old\n");
        let facts = w.borrow().facts();
        let r = preflight(&facts, &intent(Action::SaveAndRestart, "128k", "exact"), &cur(), &w.borrow().script);
        assert!(r.is_err());
        assert!(r.unwrap_err().iter().any(|e| matches!(e, Refusal::EntryChanged { .. })));
    }

    // ---- P1-05 全部入口 ---------------------------------------------------------------
    #[test]
    fn p1_05_launch_args_are_the_plan_args_with_port_and_loopback() {
        let w = Rc::new(RefCell::new(World::new("args")));
        w.borrow_mut().running = false;
        let r = run_in(&w, intent(Action::Start, "256k", "exact"));
        assert!(r.ok, "{:?}", r.steps);
        let plan = r.plan.unwrap();
        let has = |k: &str, v: &str| plan.args.windows(2).any(|w| w[0] == k && w[1] == v);
        assert!(has("-Port", "18080") && has("-ListenHost", "127.0.0.1") && has("-Mode", "exact") && has("-Context", "256k") && has("-IdleUnloadSec", "300") && has("-AutoVram", "1"));
        assert!(!plan.args.iter().any(|a| a == "-ExpertCache"), "0 表示不传");
        assert_eq!(plan.host, "127.0.0.1");
        assert_eq!(plan.port, PORT);
        assert_eq!(w.borrow().log, vec![format!("launch:{}", plan.args.join(" ")), "verify".to_string()], "启动时用的就是计划里的参数");
    }

    #[test]
    fn p1_05_param_the_script_lacks_is_refused() {
        let w = Rc::new(RefCell::new(World::new("no-port-param")));
        w.borrow_mut().running = false;
        std::fs::write(&w.borrow().script, SCRIPT.replace("    [int]$Port = 18080,\n", "")).unwrap();
        let r = run_in(&w, intent(Action::Start, "256k", "exact"));
        assert!(!r.ok);
        assert!(r.refusals[0].contains("-port"), "{}", r.refusals[0]);
        assert_eq!(stops_and_launches(&w), 0);
    }

    #[test]
    fn p1_05_non_loopback_host_is_refused() {
        let w = Rc::new(RefCell::new(World::new("host")));
        w.borrow_mut().running = false;
        let mut i = intent(Action::Start, "256k", "exact");
        i.host = "0.0.0.0".into();
        let r = run_in(&w, i);
        assert!(!r.ok && r.refusals[0].contains("回环地址"));
        assert_eq!(stops_and_launches(&w), 0);
    }

    #[test]
    fn p1_05_no_action_escapes_the_preflight() {
        // 四种动作遇到「脚本不支持的模式」或「端口上是别的程序」时，都不会停止或启动任何东西
        for a in [Action::Start, Action::Restart, Action::SaveAndRestart] {
            let w = Rc::new(RefCell::new(World::new(&format!("gate-{a:?}"))));
            w.borrow_mut().running = false;
            let r = run_in(&w, intent(a, "256k", "balanced"));
            assert!(!r.ok, "{a:?}");
            assert_eq!(stops_and_launches(&w), 0, "{a:?}: {:?}", w.borrow().log);
        }
        for a in [Action::Start, Action::Stop, Action::Restart, Action::SaveAndRestart] {
            let w = Rc::new(RefCell::new(World::new(&format!("gate2-{a:?}"))));
            {
                let mut w = w.borrow_mut();
                w.launcher = false;
                w.listener_cmd = r#""c:\py\python.exe" -I other.py"#.into();
            }
            let r = run_in(&w, intent(a, "256k", "exact"));
            assert!(!r.ok, "{a:?}");
            assert_eq!(stops_and_launches(&w), 0, "{a:?}: {:?}", w.borrow().log);
        }
    }

    #[test]
    fn p1_05_start_while_already_running_does_not_launch_again() {
        let w = Rc::new(RefCell::new(World::new("already")));
        let r = run_in(&w, intent(Action::Start, "256k", "exact"));
        assert!(r.ok && r.plan.as_ref().unwrap().already_running);
        assert!(w.borrow().log.is_empty());
    }
}
