//! OpenCode ACP 客户端与受控写入/撤销/固定测试。
//!
//! 普通聊天不经过这里；只有“只读分析 / Agent”会话才启动独立 OpenCode CLI 子进程。
//! 所有会话使用隔离 home、专用假/本地凭据与受控项目目录，不读取用户真实 OpenCode 配置。

use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const AGENT_KEY_ENV: &str = "QWEN4CTL_AGENT_KEY";
pub const DEMO_MARKER: &str = "synthetic-readable-test-project\n";

// ---------------------------------------------------------------------------
// 模式与持久化元数据
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentMode {
    Chat,
    ReadOnly,
    Agent,
}

impl Default for AgentMode {
    fn default() -> Self {
        AgentMode::Chat
    }
}

impl AgentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentMode::Chat => "chat",
            AgentMode::ReadOnly => "readonly",
            AgentMode::Agent => "agent",
        }
    }
    pub fn from_str(s: &str) -> Self {
        match s {
            "readonly" => AgentMode::ReadOnly,
            "agent" => AgentMode::Agent,
            _ => AgentMode::Chat,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            AgentMode::Chat => "聊天",
            AgentMode::ReadOnly => "只读分析",
            AgentMode::Agent => "Agent",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMeta {
    pub mode: AgentMode,
    pub session_id: String,
    pub backend: String,
    pub model: String,
    pub permission: String,
    pub last_status: String,
}

impl Default for AgentMeta {
    fn default() -> Self {
        AgentMeta {
            mode: AgentMode::Chat,
            session_id: String::new(),
            backend: String::new(),
            model: String::new(),
            permission: String::from("readonly"),
            last_status: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// SHA-256（用于项目基线、预览、撤销校验；不引入额外依赖）
// ---------------------------------------------------------------------------

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for x in h {
        out.push_str(&format!("{x:08x}"));
    }
    out
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("打开失败 {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
    Ok(sha256_hex(&buf))
}

// ---------------------------------------------------------------------------
// 项目边界、重解析点与敏感文件检查
// ---------------------------------------------------------------------------

fn is_reparse(md: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        md.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        md.file_type().is_symlink()
    }
}

fn is_sensitive_rel(rel: &str) -> bool {
    let lower = rel.replace('\\', "/").to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or("");
    if name == ".env" || name.starts_with(".env.") || name.ends_with(".pem") || name.ends_with(".key")
        || name.starts_with("id_rsa") || name.ends_with(".gguf") || name.ends_with(".safetensors")
        || name.ends_with(".chat") || name == ".git" || lower.contains("/.git/") || lower.starts_with(".git/")
    {
        return true;
    }
    lower.starts_with("logs/") || lower.contains("/logs/") || lower.starts_with("chat-history")
}

/// 检查路径本身（不跟随链接）从 project 到 target 的每一段都没有重解析点。
fn no_reparse_chain(project: &Path, target: &Path) -> Result<(), String> {
    let rel = target.strip_prefix(project).map_err(|_| "路径不在所选项目内".to_string())?;
    let mut cur = project.to_path_buf();
    let md0 = fs::symlink_metadata(&cur).map_err(|e| format!("项目不可访问: {e}"))?;
    if is_reparse(&md0) {
        return Err("项目根目录是重解析点".into());
    }
    for c in rel.components() {
        cur.push(c.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(md) if is_reparse(&md) => {
                return Err(format!("检测到重解析点/符号链接：{}", cur.display()));
            }
            Ok(_) => {}
            Err(_) => break, // 尚不存在的路径由最近存在的父目录保证
        }
    }
    Ok(())
}

pub fn scan_reparse_points(project: &Path) -> Result<(), String> {
    let md = fs::symlink_metadata(project).map_err(|e| format!("项目不可访问: {e}"))?;
    if !md.is_dir() {
        return Err("项目路径不是目录".into());
    }
    if is_reparse(&md) {
        return Err("项目根目录是重解析点".into());
    }
    let mut stack = vec![project.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let rd = fs::read_dir(&dir).map_err(|e| format!("无法扫描项目目录 {}: {e}", dir.display()))?;
        for e in rd.flatten() {
            let p = e.path();
            let sm = fs::symlink_metadata(&p).map_err(|e| format!("无法检查 {}: {e}", p.display()))?;
            if is_reparse(&sm) {
                return Err(format!("检测到重解析点/符号链接：{}", p.display()));
            }
            seen += 1;
            if seen > 20000 {
                return Err("项目文件过多（>20000），不适合本版受控会话".into());
            }
            if sm.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(())
}

/// 拒绝会将未审配置/自动指令带入 CLI 的项目布局，并检查重解析点。
pub fn audit_project(project: &Path) -> Result<PathBuf, String> {
    let raw_display = project.to_string_lossy();
    let p = raw_display.trim();
    if p.is_empty() {
        return Err("尚未选择项目".into());
    }
    let raw = PathBuf::from(p);
    if !raw.exists() || !raw.is_dir() {
        return Err("项目目录不存在，请重新选择".into());
    }
    scan_reparse_points(&raw)?;
    let canon = fs::canonicalize(&raw).map_err(|e| format!("项目路径无法解析: {e}"))?;
    let mut stack = vec![canon.clone()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).map_err(|e| format!("读取项目失败: {e}"))?.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let lname = name.to_lowercase();
            let path = e.path();
            let sm = fs::symlink_metadata(&path).map_err(|e| format!("检查失败: {e}"))?;
            if is_reparse(&sm) {
                return Err(format!("检测到重解析点/符号链接：{}", path.display()));
            }
            if sm.is_dir() {
                if lname == ".opencode" || lname == ".git" {
                    // .git 目录允许存在但模型不可读（由权限规则拒绝）；.opencode 会携带未审项目配置/插件，直接拒绝
                    if lname == ".opencode" {
                        return Err("项目包含 .opencode 配置/插件目录，已拒绝启动".into());
                    }
                } else {
                    stack.push(path);
                }
            } else if lname == "agents.md"
                || lname == "claude.md"
                || lname == "opencode.json"
                || lname == "opencode.jsonc"
            {
                return Err(format!("项目包含未审自动指令/配置（{}），已拒绝启动", name));
            }
        }
    }
    Ok(canon)
}

fn strip_prefix_nocase(path: &Path, base: &Path) -> Option<PathBuf> {
    let pc: Vec<String> = path.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    let bc: Vec<String> = base.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    if pc.len() < bc.len() || pc[..bc.len()] != bc[..] {
        return None;
    }
    let mut out = PathBuf::new();
    for c in path.components().skip(bc.len()) {
        out.push(c.as_os_str());
    }
    Some(out)
}

fn check_chain_reparse(project: &Path, joined: &Path) -> Result<(), String> {
    let rel = joined.strip_prefix(project).map_err(|_| "路径不在所选项目内".to_string())?;
    let mut cur = project.to_path_buf();
    for c in rel.components() {
        cur.push(c.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(md) if is_reparse(&md) => return Err(format!("检测到重解析点/符号链接：{}", cur.display())),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// 将模型给出的相对/绝对路径收敛到项目内，并拒绝父路径、盘符别名、重解析点和敏感文件。
pub fn resolve_project_path(project: &Path, input: &str) -> Result<(PathBuf, String), String> {
    let canon = fs::canonicalize(project).map_err(|e| format!("项目路径无效: {e}"))?;
    let raw = input.trim().trim_matches('"');
    if raw.is_empty() {
        return Err("路径为空".into());
    }
    let candidate = Path::new(raw);
    if candidate.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("拒绝父路径越界".into());
    }
    let is_abs = candidate.components().any(|c| matches!(c, Component::Prefix(_) | Component::RootDir));
    let joined = if is_abs {
        let rel = strip_prefix_nocase(candidate, &canon).ok_or_else(|| "拒绝项目外路径".to_string())?;
        let j = canon.join(rel);
        check_chain_reparse(&canon, &j)?;
        j
    } else {
        let j = canon.join(candidate);
        check_chain_reparse(&canon, &j)?;
        j
    };
    let final_path = if joined.exists() {
        fs::canonicalize(&joined).map_err(|e| format!("路径无法解析: {e}"))?
    } else {
        let parent = joined.parent().ok_or("路径没有父目录")?;
        let pcanon = fs::canonicalize(parent).map_err(|e| format!("父目录无效: {e}"))?;
        pcanon.join(joined.file_name().ok_or("路径缺少文件名")?)
    };
    let cps = canon.to_string_lossy().to_lowercase();
    let fps = final_path.to_string_lossy().to_lowercase();
    let inside = fps == cps || fps.starts_with(&(cps.trim_end_matches('\\').to_string() + "\\"));
    if !inside {
        return Err("拒绝项目外路径".into());
    }
    let rel = final_path
        .strip_prefix(&canon)
        .map_err(|_| "拒绝项目外路径".to_string())?
        .to_string_lossy()
        .replace('\\', "/");
    if rel.is_empty() || rel == "." {
        return Err("不能指向项目根目录".into());
    }
    if is_sensitive_rel(&rel) {
        return Err(format!("拒绝敏感/受限文件：{rel}"));
    }
    Ok((final_path, rel))
}

pub fn snapshot_project(project: &Path) -> Result<BTreeMap<String, String>, String> {
    let canon = audit_project(project)?;
    let mut out = BTreeMap::new();
    let mut stack = vec![canon.clone()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).map_err(|e| format!("扫描失败: {e}"))?.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            let lname = name.to_lowercase();
            let sm = fs::symlink_metadata(&p).map_err(|e| format!("检查失败: {e}"))?;
            if is_reparse(&sm) {
                return Err("检测到重解析点".into());
            }
            if sm.is_dir() {
                if lname == ".git" || lname == "node_modules" || lname == "target" || lname == ".venv" {
                    continue;
                }
                stack.push(p);
            } else if sm.is_file() {
                if sm.len() > 8 * 1024 * 1024 {
                    out.insert(
                        p.strip_prefix(&canon).unwrap_or(&p).to_string_lossy().replace('\\', "/"),
                        format!("large:{}", sm.len()),
                    );
                    continue;
                }
                let rel = p.strip_prefix(&canon).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                out.insert(rel, sha256_file(&p)?);
            }
        }
    }
    Ok(out)
}

pub fn snapshot_diff(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in a {
        match b.get(k) {
            None => out.push(format!("删除 {k}")),
            Some(x) if x != v => out.push(format!("修改 {k}")),
            _ => {}
        }
    }
    for k in b.keys() {
        if !a.contains_key(k) {
            out.push(format!("新增 {k}"));
        }
    }
    out
}

pub fn project_contains_demo_marker(project: &Path) -> bool {
    fs::read_to_string(project.join(".qwen4-demo-project")).map(|s| s == DEMO_MARKER).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 差异预览、写入提案、撤销
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct DiffPreview {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteState {
    Pending,
    Applied,
    Failed,
    Conflict,
    Undone,
    Rejected,
    Unsupported,
}

impl WriteState {
    pub fn label(self) -> &'static str {
        match self {
            WriteState::Pending => "等待授权",
            WriteState::Applied => "已写入",
            WriteState::Failed => "写入失败/未变更",
            WriteState::Conflict => "冲突",
            WriteState::Undone => "已撤销",
            WriteState::Rejected => "已拒绝",
            WriteState::Unsupported => "不支持",
        }
    }
}

#[derive(Clone, Debug)]
pub struct WriteProposal {
    pub project: PathBuf,
    pub rel: String,
    pub abs: PathBuf,
    pub old_bytes: Vec<u8>,
    pub new_bytes: Vec<u8>,
    pub old_hash: String,
    pub new_hash: String,
    pub diff_text: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub intent: String,
    pub state: WriteState,
    pub post_hash: Option<String>,
    pub backup_path: Option<PathBuf>,
    pub backup_hash: Option<String>,
    pub note: String,
    pub conflict_text: String,
}

#[derive(Clone, Debug)]
pub struct TestResult {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub command: String,
    pub cwd: String,
    pub error: String,
}

#[derive(Clone, Debug)]
pub struct TestSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub timeout_secs: u64,
    pub command_label: String,
}

fn eol_of(s: &str) -> &'static str {
    if s.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn to_lf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// 简单行级 LCS 差异（仅用于界面/证据预览，不用于写入决策）。
pub fn unified_diff_text(rel: &str, old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let max_lines = 800usize;
    if a.len() > max_lines || b.len() > max_lines {
        return format!("--- a/{rel}\n+++ b/{rel}\n（文件超过 {max_lines} 行，仅显示变更摘要：{} 行 -> {} 行）\n", a.len(), b.len());
    }
    let (n, m) = (a.len(), b.len());
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] { dp[i + 1][j + 1] + 1 } else { dp[i + 1][j].max(dp[i][j + 1]) };
        }
    }
    let mut out = format!("--- a/{rel}\n+++ b/{rel}\n");
    let (mut i, mut j) = (0usize, 0usize);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if j < m && (i == n || dp[i][j + 1] > dp[i + 1][j]) {
            out.push_str(&format!("+{}\n", b[j]));
            j += 1;
        } else if i < n {
            out.push_str(&format!("-{}\n", a[i]));
            i += 1;
        }
    }
    out
}

/// 依据 ACP 权限请求中的 diff 生成写入提案。此时绝不写项目文件。
pub fn build_write_proposal(
    project: &Path,
    tool_name: &str,
    title: &str,
    diffs: &[DiffPreview],
    tool_call_id: &str,
) -> Result<WriteProposal, String> {
    if diffs.is_empty() {
        return Err("权限请求没有可用差异预览".into());
    }
    if diffs.len() != 1 {
        return Err(format!("本版不支持多文件修改（请求包含 {} 个文件），已拒绝", diffs.len()));
    }
    let d = &diffs[0];
    let (abs, rel) = resolve_project_path(project, &d.path)?;
    if !abs.is_file() {
        return Err("目标不是现有普通文件；本版不支持新建文件".into());
    }
    let old_bytes = fs::read(&abs).map_err(|e| format!("读取目标失败: {e}"))?;
    let has_bom = old_bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let body = if has_bom { &old_bytes[3..] } else { &old_bytes[..] };
    let cur_text = std::str::from_utf8(body).map_err(|_| "目标文件不是 UTF-8 文本，已拒绝".to_string())?;
    let cur_lf = to_lf(cur_text);
    let old_lf = to_lf(&d.old_text);
    let new_lf = to_lf(&d.new_text);
    if old_lf == new_lf {
        return Err("差异为空".into());
    }
    if cur_lf != old_lf {
        return Err("当前文件内容与模型预览基线不一致，已拒绝（请重新读取后再发起）".into());
    }
    if !cur_lf.contains(&old_lf) {
        return Err("差异定位文本不在当前文件中，已拒绝".into());
    }
    let eol = eol_of(cur_text);
    let replaced_lf = cur_lf.replacen(&old_lf, &new_lf, 1);
    let new_body = if eol == "\r\n" { replaced_lf.replace('\n', "\r\n") } else { replaced_lf };
    let mut new_bytes = Vec::new();
    if has_bom {
        new_bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    new_bytes.extend_from_slice(new_body.as_bytes());
    let old_hash = sha256_hex(&old_bytes);
    let new_hash = sha256_hex(&new_bytes);
    let diff_text = unified_diff_text(&rel, &cur_lf, &to_lf(&new_body));
    Ok(WriteProposal {
        project: project.to_path_buf(),
        rel,
        abs,
        old_bytes,
        new_bytes,
        old_hash,
        new_hash,
        diff_text,
        tool_call_id: tool_call_id.to_string(),
        tool_name: tool_name.to_string(),
        intent: if title.trim().is_empty() { "修改文件".into() } else { title.to_string() },
        state: WriteState::Pending,
        post_hash: None,
        backup_path: None,
        backup_hash: None,
        note: String::new(),
        conflict_text: String::new(),
    })
}

fn backup_dir_for(project: &Path, backup_dir: &Path) -> Result<PathBuf, String> {
    let _ = project;
    fs::create_dir_all(backup_dir).map_err(|e| format!("创建备份目录失败: {e}"))?;
    Ok(backup_dir.to_path_buf())
}

/// 写入前把原始字节保存到项目外备份目录。失败则不应批准写入。
pub fn save_backup(txn: &mut WriteProposal, backup_dir: &Path) -> Result<PathBuf, String> {
    let dir = backup_dir_for(&txn.project, backup_dir)?;
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let safe_name = txn.rel.replace(['/', '\\', ':'], "_");
    let path = dir.join(format!("{ts}-{safe_name}.orig"));
    fs::write(&path, &txn.old_bytes).map_err(|e| format!("保存原始备份失败: {e}"))?;
    txn.backup_path = Some(path.clone());
    txn.backup_hash = Some(txn.old_hash.clone());
    Ok(path)
}

/// 确认前复核路径、权限与基线哈希；变化时返回原因（授权失效）。
pub fn verify_proposal_base(txn: &WriteProposal, mode: AgentMode) -> Result<(), String> {
    if mode != AgentMode::Agent {
        return Err("当前模式禁止写入".into());
    }
    let (abs, rel) = resolve_project_path(&txn.project, &txn.rel)?;
    if abs != txn.abs || rel != txn.rel {
        return Err("目标路径在确认前发生变化".into());
    }
    let cur = fs::read(&abs).map_err(|e| format!("读取目标失败: {e}"))?;
    if sha256_hex(&cur) != txn.old_hash {
        return Err("文件在确认前已被修改，旧授权失效".into());
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("目标没有父目录")?;
    let tmp = parent.join(format!(
        ".qwen4ctl-tmp-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    ));
    fs::write(&tmp, bytes).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("写入临时文件失败: {e}")
    })?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let from: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let to: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let ok = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0x1 | 0x8) };
        if ok == 0 {
            let _ = fs::remove_file(&tmp);
            return Err(format!("替换目标文件失败: {}", std::io::Error::last_os_error()));
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("替换目标文件失败: {e}")
        })?;
    }
    Ok(())
}

/// 写入成功后按实际文件哈希记录状态。返回真实状态；绝不凭模型宣称成功。
pub fn settle_write_after_tool(txn: &mut WriteProposal, tool_failed: bool) -> WriteState {
    let cur = fs::read(&txn.abs);
    let cur_hash = cur.as_ref().ok().map(|b| sha256_hex(b));
    match cur_hash {
        Some(h) if h == txn.new_hash => {
            txn.state = WriteState::Applied;
            txn.post_hash = Some(h);
            txn.note = "写入后哈希与预览新内容一致".into();
        }
        Some(h) if h == txn.old_hash => {
            txn.state = WriteState::Failed;
            txn.note = if tool_failed {
                "CLI 工具报告失败，文件未被修改".into()
            } else {
                "工具结束但文件未被修改".into()
            };
        }
        Some(h) => {
            txn.state = WriteState::Conflict;
            txn.post_hash = Some(h.clone());
            txn.note = format!("文件在写入后出现预期外内容（当前哈希 {}…）", &h[..12.min(h.len())]);
            let cur_text = cur.as_ref().ok().and_then(|b| std::str::from_utf8(b).ok()).map(to_lf).unwrap_or_default();
            let expected = std::str::from_utf8(&txn.new_bytes).map(to_lf).unwrap_or_default();
            txn.conflict_text = unified_diff_text(&txn.rel, &expected, &cur_text);
        }
        None => {
            txn.state = WriteState::Conflict;
            txn.note = "目标文件在写入后不可读取".into();
        }
    }
    txn.state
}

/// 撤销本次写入：只允许当前哈希仍等于本次写入后的版本时恢复原始字节。
/// 冲突状态绝不覆盖当前文件，只刷新冲突预览；原备份与当前内容两份都保留。
pub fn undo_write(txn: &mut WriteProposal) -> Result<(), String> {
    if txn.state != WriteState::Applied && txn.state != WriteState::Conflict {
        return Err(format!("当前状态（{}）不可撤销", txn.state.label()));
    }
    let (abs, _rel) = resolve_project_path(&txn.project, &txn.rel)?;
    if abs != txn.abs {
        return Err("目标路径已变化，拒绝撤销".into());
    }
    let cur = fs::read(&abs);
    let cur_hash = cur.as_ref().ok().map(|b| sha256_hex(b));
    let expected_post = txn.post_hash.clone().unwrap_or_default();
    let safe_to_undo = txn.state == WriteState::Applied
        && !expected_post.is_empty()
        && cur_hash.as_deref() == Some(expected_post.as_str())
        && expected_post == txn.new_hash;
    if txn.state == WriteState::Conflict || !safe_to_undo {
        txn.state = WriteState::Conflict;
        let cur_text = cur
            .as_ref()
            .ok()
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(to_lf)
            .unwrap_or_else(|| "（当前文件无法读取或不是 UTF-8）".into());
        let expected = std::str::from_utf8(&txn.new_bytes).map(to_lf).unwrap_or_default();
        txn.conflict_text = unified_diff_text(&txn.rel, &expected, &cur_text);
        if let Some(h) = cur_hash {
            txn.post_hash = Some(h);
        }
        txn.note = "检测到写入后的新改动或已有冲突，拒绝覆盖；原始备份与当前文件均保留".into();
        return Err("检测到写入后的新改动，拒绝覆盖；原始备份已保留，可查看冲突预览".into());
    }
    write_atomic(&abs, &txn.old_bytes)?;
    let back = sha256_file(&abs)?;
    if back != txn.old_hash {
        return Err(format!("撤销后哈希不一致（{}…）", &back[..12.min(back.len())]));
    }
    txn.state = WriteState::Undone;
    txn.note = "已恢复写入前原始字节并核对哈希".into();
    Ok(())
}

// ---------------------------------------------------------------------------
// 固定测试（仅合成演示项目；程序、参数、项目、超时全部预先固定）
// ---------------------------------------------------------------------------

pub const DEMO_TEST_FILE_SHA256: &str = "e0357a11ce45bd8c81b4d9ad16b98ca526ebd3eec6811ea4db48f1cc0cd86ade";
pub const FIXED_TEST_ARGS: [&str; 3] = ["-I", "-B", "tests/test_price.py"];
pub const FIXED_TEST_TIMEOUT_SECS: u64 = 15;

pub fn resolve_test_python() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("QWEN4CTL_TEST_PYTHON") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let out = Command::new("where.exe").arg("python").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let p = PathBuf::from(line.trim());
        if p.is_file() && !p.to_string_lossy().contains("WindowsApps") {
            return Some(p);
        }
    }
    None
}

/// 构建固定测试规格：仅允许带合成标记且 tests/test_price.py 与冻结版本哈希一致的项目。
pub fn build_fixed_test(project: &Path) -> Result<TestSpec, String> {
    let canon = audit_project(project)?;
    if !project_contains_demo_marker(&canon) {
        return Err("仅合成演示项目允许运行固定测试".into());
    }
    let test_file = canon.join("tests").join("test_price.py");
    let (safe_file, _) = resolve_project_path(&canon, "tests/test_price.py")?;
    if safe_file != test_file {
        return Err("测试文件路径异常".into());
    }
    let hash = sha256_file(&test_file).map_err(|_| "缺少固定测试文件 tests/test_price.py".to_string())?;
    if hash != DEMO_TEST_FILE_SHA256 {
        return Err("tests/test_price.py 与已审阅的冻结测试不一致，拒绝运行".into());
    }
    let program = resolve_test_python().ok_or("未找到可用的 Python 解释器，无法运行固定测试")?;
    let args: Vec<String> = FIXED_TEST_ARGS.iter().map(|s| s.to_string()).collect();
    let command_label = format!("{} {}", program.display(), args.iter().map(|a| format!("{a} ")).collect::<String>().trim());
    Ok(TestSpec {
        program,
        args,
        cwd: canon,
        timeout_secs: FIXED_TEST_TIMEOUT_SECS,
        command_label,
    })
}

pub fn run_fixed_test(spec: &TestSpec) -> TestResult {
    let started = Instant::now();
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args).current_dir(&spec.cwd);
    cmd.env_clear();
    if let Ok(sr) = std::env::var("SystemRoot") {
        cmd.env("SystemRoot", sr.clone());
        cmd.env("WINDIR", sr);
    }
    // -B 关闭字节码缓存，固定测试不向项目写入 __pycache__，撤销后项目清单可逐项核对
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return TestResult {
                ok: false,
                exit_code: None,
                timed_out: false,
                duration_ms: started.elapsed().as_millis() as u64,
                stdout: String::new(),
                stderr: String::new(),
                command: spec.command_label.clone(),
                cwd: spec.cwd.display().to_string(),
                error: format!("启动固定测试失败: {e}"),
            };
        }
    };
    let stdout_reader = child.stdout.take().map(|mut s| {
        thread::spawn(move || {
            let mut b = Vec::new();
            let _ = s.read_to_end(&mut b);
            b
        })
    });
    let stderr_reader = child.stderr.take().map(|mut s| {
        thread::spawn(move || {
            let mut b = Vec::new();
            let _ = s.read_to_end(&mut b);
            b
        })
    });
    let deadline = started + Duration::from_secs(spec.timeout_secs.max(1));
    let mut timed_out = false;
    let mut exit_code = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                exit_code = st.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(_) => break,
        }
    }
    let out = stdout_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let err = stderr_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let cap = |s: String| -> String {
        let mut t: String = s.chars().take(12000).collect();
        if s.chars().count() > 12000 {
            t.push_str("\n…（输出过长，已截断）");
        }
        t
    };
    TestResult {
        ok: !timed_out && exit_code == Some(0),
        exit_code,
        timed_out,
        duration_ms: started.elapsed().as_millis() as u64,
        stdout: cap(String::from_utf8_lossy(&out).to_string()),
        stderr: cap(String::from_utf8_lossy(&err).to_string()),
        command: spec.command_label.clone(),
        cwd: spec.cwd.display().to_string(),
        error: if timed_out { format!("测试超时（{}s），已终止", spec.timeout_secs) } else { String::new() },
    }
}

// ---------------------------------------------------------------------------
// CLI 解析与隔离 home/配置
// ---------------------------------------------------------------------------

pub fn resolve_opencode_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("QWEN4CTL_OPENCODE_BIN") {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    let profile = std::env::var("USERPROFILE").ok().map(PathBuf::from)?;
    let candidates = [
        profile.join(".config").join("yuri").join("opencode-cli").join("2.4.3").join("opencode.exe"),
        std::env::var("LOCALAPPDATA")
            .ok()
            .map(|d| PathBuf::from(d).join("Programs").join("ai.opencode.desktop").join("opencode-cli.exe"))
            .unwrap_or_default(),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn permissions_for(mode: AgentMode) -> Value {
    let mut v = vec![
        json!({"action": "*", "resource": "*", "effect": "deny"}),
        json!({"action": "read", "resource": "*", "effect": "allow"}),
        json!({"action": "glob", "resource": "*", "effect": "allow"}),
        json!({"action": "grep", "resource": "*", "effect": "allow"}),
    ];
    if mode == AgentMode::Agent {
        v.push(json!({"action": "edit", "resource": "*", "effect": "ask"}));
        v.push(json!({"action": "write", "resource": "*", "effect": "deny"}));
    }
    // 最后匹配者生效：敏感文件/目录在宽泛 read allow 之后再次明确拒绝
    for pat in [
        "*.env", "*.env.*", "*/.env", "*/.env.*", "*.pem", "*.key", "*id_rsa*", "**/.git/**",
        "*.gguf", "*.safetensors", "*.chat", "**/logs/**", "*chat-history*",
    ] {
        v.push(json!({"action": "read", "resource": pat, "effect": "deny"}));
    }
    Value::Array(v)
}

pub const AGENT_MODEL: &str = "local/Qwen4-35B-A3B";

/// 写入隔离 OpenCode 配置；不含任何真实凭据，密钥通过子进程环境变量传入。
/// `model` 为 provider/model（例如 local/Qwen4-35B-A3B）。
pub fn write_isolated_config(
    home_root: &Path,
    base_url: &str,
    model: &str,
    mode: AgentMode,
) -> Result<(), String> {
    for d in [
        "home/AppData/Roaming",
        "home/AppData/Local",
        "config/opencode",
        "data",
        "cache",
        "state",
        "tmp",
    ] {
        fs::create_dir_all(home_root.join(d)).map_err(|e| format!("创建隔离目录失败: {e}"))?;
    }
    let model_id = model.strip_prefix("local/").unwrap_or(model);
    let cfg = json!({
        "$schema": "https://opencode.ai/config.json",
        "model": model,
        "update": "disable",
        "share": "disabled",
        "automations": false,
        "websearch": false,
        "lsp": false,
        "formatter": false,
        "plugins": [],
        "mcp": {"servers": {}},
        "snapshots": false,
        "agents": {"title": {"disabled": true}},
        "policies": [
            {"action": "provider.use", "resource": "*", "effect": "deny"},
            {"action": "provider.use", "resource": "local", "effect": "allow"}
        ],
        "permissions": permissions_for(mode),
        "providers": {
            "local": {
                "name": "Local Qwen4",
                "env": [AGENT_KEY_ENV],
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": base_url, "apiKey": format!("{{env:{AGENT_KEY_ENV}}}")},
                "models": {model_id: {"name": "Qwen4 Local", "limit": {"context": 32768, "output": 4096}}}
            }
        }
    });
    let text = serde_json::to_string_pretty(&cfg).map_err(|e| format!("配置序列化失败: {e}"))?;
    let path = home_root.join("config").join("opencode").join("opencode.json");
    fs::write(&path, text).map_err(|e| format!("写隔离配置失败: {e}"))
}

fn set_env(cmd: &mut Command, home_root: &Path, extra: &[(String, String)]) {
    let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    cmd.env_clear();
    cmd.env("SystemRoot", &sysroot);
    cmd.env("WINDIR", &sysroot);
    cmd.env("COMSPEC", format!("{sysroot}\\System32\\cmd.exe"));
    cmd.env("PATHEXT", ".COM;.EXE;.BAT;.CMD");
    cmd.env("PATH", format!("{sysroot}\\System32;{sysroot}"));
    cmd.env("HOME", home_root.join("home"));
    cmd.env("USERPROFILE", home_root.join("home"));
    cmd.env("APPDATA", home_root.join("home").join("AppData").join("Roaming"));
    cmd.env("LOCALAPPDATA", home_root.join("home").join("AppData").join("Local"));
    cmd.env("XDG_CONFIG_HOME", home_root.join("config"));
    cmd.env("XDG_DATA_HOME", home_root.join("data"));
    cmd.env("XDG_CACHE_HOME", home_root.join("cache"));
    cmd.env("XDG_STATE_HOME", home_root.join("state"));
    cmd.env("TEMP", home_root.join("tmp"));
    cmd.env("TMP", home_root.join("tmp"));
    for (k, v) in extra {
        if k.starts_with("QWEN4CTL_") && k != AGENT_KEY_ENV {
            cmd.env(k, v);
        }
    }
    if let Some((_, v)) = extra.iter().find(|(k, _)| k == AGENT_KEY_ENV) {
        cmd.env(AGENT_KEY_ENV, v);
    }
}

// ---------------------------------------------------------------------------
// ACP 帧与客户端
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct ToolUpdate {
    pub id: String,
    pub name: Option<String>,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub locations: Option<Vec<String>>,
    pub raw_input: Option<Value>,
    pub content: Option<String>,
    pub error: Option<String>,
    pub diffs: Option<Vec<DiffPreview>>,
}

#[derive(Clone, Debug, Default)]
pub struct ToolView {
    pub id: String,
    pub name: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub locations: Vec<String>,
    pub raw_input: Option<Value>,
    pub content: String,
    pub error: String,
    pub diffs: Vec<DiffPreview>,
    pub started_ms: u64,
    pub updated_ms: u64,
    pub expanded: bool,
}

impl ToolView {
    pub fn merge(&mut self, u: ToolUpdate, now_ms: u64) {
        if self.id.is_empty() {
            self.id = u.id;
            self.started_ms = now_ms;
        }
        if let Some(v) = u.name {
            self.name = v;
        }
        if let Some(v) = u.title {
            self.title = v;
        }
        if let Some(v) = u.kind {
            self.kind = v;
        }
        if let Some(v) = u.status {
            self.status = v;
        }
        if let Some(v) = u.locations {
            self.locations = v;
        }
        if let Some(v) = u.raw_input {
            self.raw_input = Some(v);
        }
        if let Some(v) = u.content {
            self.content = v;
        }
        if let Some(v) = u.error {
            self.error = v;
        }
        if let Some(v) = u.diffs {
            self.diffs = v;
        }
        self.updated_ms = now_ms;
    }

    pub fn summary(&self) -> String {
        let target = self
            .locations
            .first()
            .map(|p| short_path(p))
            .or_else(|| {
                self.raw_input.as_ref().and_then(|v| {
                    v.get("path").and_then(|x| x.as_str()).or_else(|| v.get("command").and_then(|x| x.as_str()))
                }).map(|s| s.to_string())
            })
            .unwrap_or_else(|| self.title.clone());
        let what = match self.kind.as_str() {
            "read" => "读取",
            "edit" => "修改",
            "search" => "检索",
            "execute" => "执行",
            _ => "调用",
        };
        let name = if self.name.is_empty() { &self.title } else { &self.name };
        match self.status.as_str() {
            "failed" => format!("{what} {target} 失败（{}）", self.error.chars().take(60).collect::<String>()),
            "completed" => format!("已{what} {target}"),
            "in_progress" => format!("正在{what} {target}"),
            _ => format!("等待{what} {target}（{name}）"),
        }
    }
}

fn short_path(p: &str) -> String {
    let t = p.replace('\\', "/");
    let parts: Vec<&str> = t.split('/').filter(|x| !x.is_empty()).collect();
    if parts.len() > 4 {
        format!("…/{}", parts[parts.len() - 4..].join("/"))
    } else {
        t
    }
}

fn text_of_content(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(text_of_content).collect::<Vec<_>>().join("\n"),
        Value::Object(o) => {
            if let Some(c) = o.get("content") {
                return text_of_content(c);
            }
            if let Some(t) = o.get("text").and_then(|x| x.as_str()) {
                return t.to_string();
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn parse_diffs(v: &Value) -> Vec<DiffPreview> {
    let mut out = Vec::new();
    if let Some(arr) = v.as_array() {
        for item in arr {
            let ty = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if ty == "diff" {
                let path = item.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let old_text = item.get("oldText").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let new_text = item.get("newText").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if !path.is_empty() {
                    out.push(DiffPreview { path, old_text, new_text });
                }
            }
        }
    }
    out
}

fn parse_tool_update(id: &str, u: &Value, initial: bool) -> ToolUpdate {
    let name = u.get("name").and_then(|x| x.as_str()).map(|s| s.to_string());
    let title = u.get("title").and_then(|x| x.as_str()).map(|s| s.to_string());
    let kind = u.get("kind").and_then(|x| x.as_str()).map(|s| s.to_string());
    let status = u.get("status").and_then(|x| x.as_str()).map(|s| s.to_string());
    let locations = u.get("locations").map(|locs| {
        locs.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| l.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    let raw_input = u.get("rawInput").cloned();
    let content: Option<String> = {
        let t = text_of_content(u.get("content").unwrap_or(&Value::Null));
        if t.trim().is_empty() {
            None
        } else {
            Some(t.chars().take(2000).collect())
        }
    };
    let mut error = u
        .get("rawOutput")
        .and_then(|r| r.get("error"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    if error.is_none() && status.as_deref() == Some("failed") {
        if let Some(c) = &content {
            error = Some(c.lines().next().unwrap_or("工具执行失败").to_string());
        }
    }
    let diffs = parse_diffs(u.get("content").unwrap_or(&Value::Null));
    let _ = initial;
    ToolUpdate {
        id: id.to_string(),
        name,
        title,
        kind,
        status,
        locations,
        raw_input,
        content,
        error,
        diffs: if diffs.is_empty() { None } else { Some(diffs) },
    }
}

#[derive(Clone, Debug)]
pub enum AgentEvent {
    Init {
        session_id: String,
        restored: bool,
        reset_reason: Option<String>,
        agent_version: String,
        backend: String,
        model: String,
    },
    InitError(String),
    TurnStarted { run_id: u64 },
    Delta { run_id: u64, text: String, reasoning: bool },
    Tool { run_id: u64, update: ToolUpdate },
    PermissionRequest {
        run_id: u64,
        request_id: Value,
        tool_call_id: String,
        tool_name: String,
        tool_kind: String,
        title: String,
        locations: Vec<String>,
        raw_input: Option<Value>,
        diffs: Vec<DiffPreview>,
    },
    Usage { run_id: u64, used: u64, size: u64, input: u64, output: u64, total: u64 },
    TurnDone {
        run_id: u64,
        stop_reason: String,
        input_tokens: u64,
        output_tokens: u64,
        total_tokens: u64,
        duration_ms: u64,
        limit_hit: bool,
    },
    TurnError { run_id: u64, message: String },
    Exited { message: String },
    Warning { run_id: u64, message: String },
}

#[derive(Clone, Debug)]
pub struct AgentPendingPerm {
    pub run_id: u64,
    pub request_id: Value,
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_kind: String,
    pub title: String,
    pub locations: Vec<String>,
    pub raw_input: Option<Value>,
    pub proposal: WriteProposal,
    pub received_at: Instant,
}

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub bin: PathBuf,
    pub home_root: PathBuf,
    pub model: String, // provider/model，例如 local/Qwen4-35B-A3B
    pub max_tools: u32,
    pub max_secs: u64,
    pub extra_env: Vec<(String, String)>,
}

enum AgentCmd {
    Prompt { run_id: u64, text: String },
    Permission { request_id: Value, allow: bool },
    Cancel { run_id: u64 },
    Close,
}

enum RawMsg {
    Frame(Value),
    BadLine,
    Stderr(String),
    Eof,
}

enum WorkerIn {
    Raw(RawMsg),
    Cmd(AgentCmd),
}

pub struct AgentHandle {
    tx: Sender<WorkerIn>,
    pub ev_rx: Receiver<AgentEvent>,
    join: Option<JoinHandle<()>>,
    pid: Option<u32>,
}

impl AgentHandle {
    pub fn spawn(cfg: AgentConfig, cwd: PathBuf, restore_session: Option<String>) -> Result<Self, String> {
        let (tx, rx) = channel::<WorkerIn>();
        let (ev_tx, ev_rx) = channel::<AgentEvent>();
        let mut child = Command::new(&cfg.bin);
        child.arg("acp").current_dir(&cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        set_env(&mut child, &cfg.home_root, &cfg.extra_env);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            child.creation_flags(0x08000000);
        }
        let mut child = child.spawn().map_err(|e| format!("启动 OpenCode CLI 失败: {e}"))?;
        let pid = Some(child.id());
        let stdin = child.stdin.take().ok_or("无法获取 CLI stdin")?;
        let stdout = child.stdout.take().ok_or("无法获取 CLI stdout")?;
        let stderr = child.stderr.take().ok_or("无法获取 CLI stderr")?;
        let rtx = tx.clone();
        thread::spawn(move || {
            let mut rd = BufReader::new(stdout);
            let mut buf: Vec<u8> = Vec::new();
            loop {
                buf.clear();
                match rd.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = rtx.send(WorkerIn::Raw(RawMsg::Eof));
                        break;
                    }
                    Ok(_) => {
                        let s = String::from_utf8_lossy(&buf);
                        let t = s.trim();
                        if t.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(t) {
                            Ok(v) => {
                                if rtx.send(WorkerIn::Raw(RawMsg::Frame(v))).is_err() {
                                    break;
                                }
                            }
                            Err(_) => {
                                let _ = rtx.send(WorkerIn::Raw(RawMsg::BadLine));
                            }
                        }
                    }
                }
            }
        });
        let rtx2 = tx.clone();
        thread::spawn(move || {
            let mut rd = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match rd.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let t: String = line.trim().chars().take(300).collect();
                        if !t.is_empty() && rtx2.send(WorkerIn::Raw(RawMsg::Stderr(t))).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let join = thread::spawn(move || {
            let mut w = Worker::new(rx, ev_tx, child, stdin, cfg, cwd, restore_session);
            w.run();
        });
        Ok(AgentHandle { tx, ev_rx, join: Some(join), pid })
    }

    /// 本次会话直接子进程 PID（仅用于归属明确的诊断/终止；不用于扫描或控制其他进程）。
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn prompt(&self, run_id: u64, text: String) {
        let _ = self.tx.send(WorkerIn::Cmd(AgentCmd::Prompt { run_id, text }));
    }
    pub fn permission(&self, request_id: Value, allow: bool) {
        let _ = self.tx.send(WorkerIn::Cmd(AgentCmd::Permission { request_id, allow }));
    }
    pub fn cancel(&self, run_id: u64) {
        let _ = self.tx.send(WorkerIn::Cmd(AgentCmd::Cancel { run_id }));
    }
    pub fn close(&mut self) {
        let _ = self.tx.send(WorkerIn::Cmd(AgentCmd::Close));
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for AgentHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerIn::Cmd(AgentCmd::Close));
    }
}

struct ActiveRun {
    run_id: u64,
    prompt_id: u64,
    started: Instant,
    tool_count: u32,
    cancel_sent: bool,
    limit_hit: bool,
    cancel_deadline: Option<Instant>,
}

struct PendingPerm {
    rpc_id: Value,
    run_id: u64,
    allow_option: Option<String>,
    reject_option: Option<String>,
}

struct Worker {
    rx: Receiver<WorkerIn>,
    ev_tx: Sender<AgentEvent>,
    child: Child,
    stdin: Option<ChildStdin>,
    cfg: AgentConfig,
    cwd: PathBuf,
    restore: Option<String>,
    next_id: u64,
    session_id: String,
    active: Option<ActiveRun>,
    pending_perm: Option<PendingPerm>,
    queued_cmds: VecDeque<AgentCmd>,
    stderr_tail: VecDeque<String>,
    child_gone: bool,
    exited_sent: bool,
}

/// 只终止本会话直接子进程（及其以该进程为根的子树）；不会按名称扫描或触碰其他进程。
fn kill_child_tree(pid: u32, child: &mut Child) {
    #[cfg(windows)]
    {
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let tk = PathBuf::from(&sysroot).join("System32").join("taskkill.exe");
        let _ = Command::new(tk)
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl Worker {
    fn new(
        rx: Receiver<WorkerIn>,
        ev_tx: Sender<AgentEvent>,
        child: Child,
        stdin: ChildStdin,
        cfg: AgentConfig,
        cwd: PathBuf,
        restore: Option<String>,
    ) -> Self {
        Worker {
            rx,
            ev_tx,
            child,
            stdin: Some(stdin),
            cfg,
            cwd,
            restore,
            next_id: 1,
            session_id: String::new(),
            active: None,
            pending_perm: None,
            queued_cmds: VecDeque::new(),
            stderr_tail: VecDeque::new(),
            child_gone: false,
            exited_sent: false,
        }
    }

    fn emit(&self, ev: AgentEvent) {
        let _ = self.ev_tx.send(ev);
    }

    fn send_value(&mut self, v: &Value) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("CLI stdin 已关闭".into());
        };
        let mut line = serde_json::to_string(v).map_err(|e| format!("协议序列化失败: {e}"))?;
        line.push('\n');
        stdin.write_all(line.as_bytes()).map_err(|e| format!("写入 CLI 失败: {e}"))?;
        stdin.flush().map_err(|e| format!("刷新 CLI 失败: {e}"))
    }

    fn note_stderr(&mut self, line: &str) {
        self.stderr_tail.push_back(line.to_string());
        while self.stderr_tail.len() > 8 {
            self.stderr_tail.pop_front();
        }
        // 不把 stderr 原文回传界面，避免泄漏环境/路径；只在启动错误时作概括
    }

    fn stderr_hint(&self) -> String {
        self.stderr_tail
            .back()
            .map(|s| s.chars().take(100).collect::<String>())
            .unwrap_or_default()
    }

    fn reject_server_request(&mut self, id: &Value) {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "client does not support this server request"}
        });
        let _ = self.send_value(&resp);
    }

    /// 初始化阶段等待指定响应；期间缓存用户命令、忽略通知、拒绝未知服务器请求。
    fn wait_init_response(&mut self, id: u64, timeout: Duration) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() >= deadline {
                return Err("等待 CLI 响应超时".into());
            }
            match self.rx.recv_timeout(Duration::from_millis(25)) {
                Ok(WorkerIn::Raw(RawMsg::Frame(v))) => {
                    if let Some(rid) = v.get("id") {
                        if !v.get("method").is_some() && rid.as_u64() == Some(id) {
                            if let Some(err) = v.get("error") {
                                return Err(format!("CLI 错误: {}", err.get("message").and_then(|x| x.as_str()).unwrap_or("未知错误")));
                            }
                            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                        }
                        if v.get("method").is_some() {
                            let rid2 = rid.clone();
                            self.reject_server_request(&rid2);
                        }
                    }
                }
                Ok(WorkerIn::Raw(RawMsg::Stderr(s))) => self.note_stderr(&s),
                Ok(WorkerIn::Raw(RawMsg::BadLine)) => {}
                Ok(WorkerIn::Raw(RawMsg::Eof)) => return Err("CLI 已退出".into()),
                Ok(WorkerIn::Cmd(c)) => self.queued_cmds.push_back(c),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err("CLI 通道已关闭".into()),
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_value(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    fn notify(&mut self, method: &str, params: Value) {
        let _ = self.send_value(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn initialize(&mut self) -> Result<(), String> {
        let init_id = self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                "clientInfo": {"name": "qwen4ctl", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        let init = self.wait_init_response(init_id, Duration::from_secs(30)).map_err(|e| {
            let hint = self.stderr_hint();
            if hint.is_empty() { e } else { format!("{e}（{}）", hint) }
        })?;
        let agent_version = init
            .get("agentInfo")
            .and_then(|a| a.get("version"))
            .and_then(|v| v.as_str())
            .unwrap_or("未知")
            .to_string();
        let load_supported = init
            .get("agentCapabilities")
            .and_then(|c| c.get("loadSession"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let mut reset_reason: Option<String> = None;
        let mut restored = false;
        let mut session_id = String::new();
        if let Some(old) = self.restore.clone().filter(|s| !s.is_empty()) {
            if load_supported {
                match self.request("session/load", json!({"sessionId": old, "cwd": self.cwd.to_string_lossy(), "mcpServers": []})) {
                    Ok(id) => match self.wait_init_response(id, Duration::from_secs(30)) {
                        Ok(_) => {
                            session_id = old;
                            restored = true;
                        }
                        Err(e) => {
                            reset_reason = Some(format!("旧会话无法续接（{e}），已新建会话"));
                        }
                    },
                    Err(e) => reset_reason = Some(format!("旧会话无法续接（{e}），已新建会话")),
                }
            } else {
                reset_reason = Some("当前 CLI 不支持恢复会话，已新建会话".into());
            }
        }
        let mut config_options: Value = Value::Null;
        if session_id.is_empty() {
            let id = self.request("session/new", json!({"cwd": self.cwd.to_string_lossy(), "mcpServers": []}))?;
            let res = self.wait_init_response(id, Duration::from_secs(30))?;
            session_id = res.get("sessionId").and_then(|x| x.as_str()).unwrap_or("").to_string();
            config_options = res.get("configOptions").cloned().unwrap_or(Value::Null);
            if session_id.is_empty() {
                return Err("session/new 未返回会话 ID".into());
            }
        }
        // 明确选择本地模型
        let provider_model = self.cfg.model.clone();
        if !provider_model.is_empty() {
            let model_from_new = config_options
                .as_array()
                .and_then(|a| a.iter().find(|o| o.get("id").and_then(|x| x.as_str()) == Some("model") || o.get("category").and_then(|x| x.as_str()) == Some("model")))
                .map(|o| {
                    let cur = o.get("currentValue").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let offered = o.get("options").and_then(|x| x.as_array()).map(|arr| {
                        arr.iter().any(|v| v.get("value").and_then(|x| x.as_str()) == Some(provider_model.as_str()))
                    }).unwrap_or(false);
                    (cur, offered)
                });
            let need_set = match &model_from_new {
                Some((cur, offered)) => !(*offered && cur == &provider_model) && !(cur == &provider_model && !*offered),
                None => true,
            };
            if need_set || model_from_new.is_none() {
                let sid = session_id.clone();
                match self.request(
                    "session/set_config_option",
                    json!({"sessionId": sid, "configId": "model", "value": provider_model}),
                ) {
                    Ok(id) => {
                        if let Err(e) = self.wait_init_response(id, Duration::from_secs(15)) {
                            return Err(format!("无法选择指定本地模型 {provider_model}：{e}"));
                        }
                    }
                    Err(e) => return Err(format!("无法选择指定本地模型 {provider_model}：{e}")),
                }
            }
        }
        self.session_id = session_id.clone();
        self.emit(AgentEvent::Init {
            session_id,
            restored,
            reset_reason,
            agent_version,
            backend: self.cfg.bin.display().to_string(),
            model: provider_model,
        });
        Ok(())
    }

    fn run(&mut self) {
        if let Err(e) = self.initialize() {
            self.emit(AgentEvent::InitError(e));
            self.shutdown();
            return;
        }
        while let Some(cmd) = self.queued_cmds.pop_front() {
            if self.handle_cmd(cmd) {
                self.shutdown();
                return;
            }
        }
        let mut tick = Instant::now();
        loop {
            if self.child_gone {
                self.shutdown();
                return;
            }
            let wait = if self.active.is_some() { 15 } else { 40 };
            match self.rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(WorkerIn::Raw(raw)) => self.on_raw(raw),
                Ok(WorkerIn::Cmd(cmd)) => {
                    if self.handle_cmd(cmd) {
                        self.shutdown();
                        return;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.shutdown();
                    return;
                }
            }
            while let Ok(more) = self.rx.try_recv() {
                match more {
                    WorkerIn::Raw(raw) => self.on_raw(raw),
                    WorkerIn::Cmd(cmd) => {
                        if self.handle_cmd(cmd) {
                            self.shutdown();
                            return;
                        }
                    }
                }
            }
            if tick.elapsed() >= Duration::from_millis(100) {
                tick = Instant::now();
                self.tick();
            }
        }
    }

    fn shutdown(&mut self) {
        if let Some(p) = self.pending_perm.take() {
            let reject = p.reject_option.clone();
            if let Some(opt) = reject {
                let _ = self.send_value(&json!({
                    "jsonrpc": "2.0", "id": p.rpc_id,
                    "result": {"outcome": {"outcome": "selected", "optionId": opt}}
                }));
            }
        }
        if let Some(a) = &self.active {
            if !a.cancel_sent {
                let sid = self.session_id.clone();
                self.notify("session/cancel", json!({"sessionId": sid}));
            }
        }
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                _ => {
                    kill_child_tree(self.child.id(), &mut self.child);
                    break;
                }
            }
        }
    }

    fn tick(&mut self) {
        if !self.child_gone {
            if let Ok(Some(st)) = self.child.try_wait() {
                self.child_gone = true;
                let msg = format!("CLI 进程已退出（{}）", st.code().map(|c| format!("退出码 {c}")).unwrap_or_else(|| "无退出码".into()));
                self.on_child_exit(msg);
            }
        }
        let now = Instant::now();
        if let Some(a) = self.active.as_mut() {
            if !a.cancel_sent && self.cfg.max_secs > 0 && now.duration_since(a.started) >= Duration::from_secs(self.cfg.max_secs) {
                a.cancel_sent = true;
                a.limit_hit = true;
                a.cancel_deadline = Some(now + Duration::from_secs(5));
                let sid = self.session_id.clone();
                self.notify("session/cancel", json!({"sessionId": sid}));
            } else if a.cancel_sent {
                if let Some(dl) = a.cancel_deadline {
                    if now >= dl {
                        let run_id = a.run_id;
                        self.active = None;
                        self.pending_perm = None;
                        kill_child_tree(self.child.id(), &mut self.child);
                        self.child_gone = true;
                        self.emit(AgentEvent::TurnError {
                            run_id,
                            message: "取消/限时后 CLI 未在 5 秒内结束，已终止本次 CLI 进程；结果未确认".into(),
                        });
                        self.emit_exited("已终止无响应的 CLI 进程".into());
                    }
                }
            }
        }
    }

    fn emit_exited(&mut self, message: String) {
        if !self.exited_sent {
            self.exited_sent = true;
            self.emit(AgentEvent::Exited { message });
        }
    }

    fn on_child_exit(&mut self, message: String) {
        if let Some(a) = self.active.take() {
            self.pending_perm = None;
            self.emit(AgentEvent::TurnError { run_id: a.run_id, message: message.clone() });
        }
        self.emit_exited(message);
    }

    fn on_raw(&mut self, raw: RawMsg) {
        match raw {
            RawMsg::Stderr(s) => self.note_stderr(&s),
            RawMsg::BadLine => {}
            RawMsg::Eof => {
                self.child_gone = true;
                self.on_child_exit("CLI 输出流已结束".into());
            }
            RawMsg::Frame(v) => self.on_frame(v),
        }
    }

    fn on_frame(&mut self, v: Value) {
        if let Some(method) = v.get("method").and_then(|x| x.as_str()) {
            let is_request = v.get("id").is_some();
            match method {
                "session/request_permission" => self.on_permission_request(v),
                "session/update" => {
                    let params = v.get("params").cloned().unwrap_or(Value::Null);
                    self.on_session_update(params);
                }
                _ => {
                    if is_request {
                        if let Some(id) = v.get("id").cloned() {
                            self.reject_server_request(&id);
                        }
                    }
                }
            }
            return;
        }
        let Some(id) = v.get("id") else { return };
        let Some(active) = self.active.as_ref() else { return };
        if id.as_u64() != Some(active.prompt_id) {
            return;
        }
        let run_id = active.run_id;
        if let Some(err) = v.get("error") {
            self.active = None;
            self.pending_perm = None;
            self.emit(AgentEvent::TurnError {
                run_id,
                message: format!("CLI 请求失败: {}", err.get("message").and_then(|x| x.as_str()).unwrap_or("未知错误")),
            });
            return;
        }
        let res = v.get("result").cloned().unwrap_or(Value::Null);
        let stop_reason = res.get("stopReason").and_then(|x| x.as_str()).unwrap_or("unknown").to_string();
        let usage = res.get("usage");
        let input_tokens = usage.and_then(|u| u.get("inputTokens")).and_then(|x| x.as_u64()).unwrap_or(0);
        let output_tokens = usage.and_then(|u| u.get("outputTokens")).and_then(|x| x.as_u64()).unwrap_or(0);
        let total_tokens = usage.and_then(|u| u.get("totalTokens")).and_then(|x| x.as_u64()).unwrap_or(0);
        let a = self.active.take().unwrap();
        self.pending_perm = None;
        let limit_hit = a.limit_hit;
        let stop_reason = if limit_hit { "limit_exceeded".to_string() } else { stop_reason };
        self.emit(AgentEvent::TurnDone {
            run_id,
            stop_reason,
            input_tokens,
            output_tokens,
            total_tokens,
            duration_ms: a.started.elapsed().as_millis() as u64,
            limit_hit,
        });
    }

    fn on_permission_request(&mut self, v: Value) {
        let rpc_id = v.get("id").cloned().unwrap_or(Value::Null);
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        let opts = params.get("options").and_then(|x| x.as_array()).cloned().unwrap_or_default();
        let pick = |want_prefix: &str, want_kind: &str| -> Option<String> {
            opts.iter()
                .find(|o| {
                    let kind = o.get("kind").and_then(|x| x.as_str()).unwrap_or("");
                    let oid = o.get("optionId").and_then(|x| x.as_str()).unwrap_or("");
                    kind == want_kind || kind.starts_with(want_prefix) || oid == want_kind || oid == "once" && want_kind == "allow_once" || oid == "reject" && want_kind == "reject_once"
                })
                .and_then(|o| o.get("optionId").and_then(|x| x.as_str()).map(|s| s.to_string()))
        };
        let allow_option = pick("allow_", "allow_once");
        let reject_option = pick("reject", "reject_once").or_else(|| pick("reject", "reject_always"));
        let Some(active) = self.active.as_ref() else {
            self.reject_server_request(&rpc_id);
            return;
        };
        let cancel_sent = active.cancel_sent;
        let run_id = active.run_id;
        if cancel_sent {
            if let Some(opt) = reject_option {
                let _ = self.send_value(&json!({"jsonrpc":"2.0","id":rpc_id,"result":{"outcome":{"outcome":"selected","optionId":opt}}}));
            } else {
                self.reject_server_request(&rpc_id);
            }
            return;
        }
        if let Some(old) = self.pending_perm.take() {
            if let Some(opt) = old.reject_option {
                let _ = self.send_value(&json!({"jsonrpc":"2.0","id":old.rpc_id,"result":{"outcome":{"outcome":"selected","optionId":opt}}}));
            }
        }
        let tc = params.get("toolCall").cloned().unwrap_or(Value::Null);
        let tool_call_id = tc.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let tool_name = tc.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let tool_kind = tc.get("kind").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let title = tc.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let locations = tc.get("locations").and_then(|x| x.as_array()).map(|a| {
            a.iter().filter_map(|l| l.get("path").and_then(|x| x.as_str()).map(|s| s.to_string())).collect()
        }).unwrap_or_default();
        let raw_input = tc.get("rawInput").cloned();
        let diffs = parse_diffs(tc.get("content").unwrap_or(&Value::Null));
        self.pending_perm = Some(PendingPerm {
            rpc_id: rpc_id.clone(),
            run_id,
            allow_option,
            reject_option,
        });
        self.emit(AgentEvent::PermissionRequest {
            run_id,
            request_id: rpc_id,
            tool_call_id,
            tool_name,
            tool_kind,
            title,
            locations,
            raw_input,
            diffs,
        });
    }

    fn answer_permission(&mut self, request_id: &Value, allow: bool) {
        let Some(p) = self.pending_perm.take() else { return };
        if &p.rpc_id != request_id {
            self.pending_perm = Some(p);
            return;
        }
        let opt = if allow { p.allow_option.clone() } else { p.reject_option.clone() };
        match opt {
            Some(option_id) => {
                let _ = self.send_value(&json!({
                    "jsonrpc": "2.0",
                    "id": p.rpc_id,
                    "result": {"outcome": {"outcome": "selected", "optionId": option_id}}
                }));
            }
            None => {
                let _ = self.send_value(&json!({
                    "jsonrpc": "2.0",
                    "id": p.rpc_id,
                    "error": {"code": -32602, "message": "no matching permission option"}
                }));
            }
        }
    }

    fn on_session_update(&mut self, params: Value) {
        let Some(active) = self.active.as_ref() else { return };
        let run_id = active.run_id;
        let upd = params.get("update").cloned().unwrap_or(Value::Null);
        let su = upd.get("sessionUpdate").and_then(|x| x.as_str()).unwrap_or("");
        match su {
            "agent_message_chunk" => {
                let text = text_of_content(upd.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    self.emit(AgentEvent::Delta { run_id, text, reasoning: false });
                }
            }
            "agent_thought_chunk" => {
                let text = text_of_content(upd.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    self.emit(AgentEvent::Delta { run_id, text, reasoning: true });
                }
            }
            "tool_call" => {
                let call_id = upd.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let count = {
                    let a = self.active.as_mut().unwrap();
                    a.tool_count += 1;
                    a.tool_count
                };
                let update = parse_tool_update(&call_id, &upd, true);
                self.emit(AgentEvent::Tool { run_id, update });
                if self.cfg.max_tools > 0 && count > self.cfg.max_tools {
                    if let Some(a) = self.active.as_mut() {
                        if !a.cancel_sent {
                            a.limit_hit = true;
                            a.cancel_sent = true;
                            a.cancel_deadline = Some(Instant::now() + Duration::from_secs(5));
                            let sid = self.session_id.clone();
                            self.notify("session/cancel", json!({"sessionId": sid}));
                            self.emit(AgentEvent::Warning {
                                run_id,
                                message: format!("工具调用超过步数上限 {}，已取消本轮", self.cfg.max_tools),
                            });
                        }
                    }
                }
            }
            "tool_call_update" => {
                let call_id = upd.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let update = parse_tool_update(&call_id, &upd, false);
                self.emit(AgentEvent::Tool { run_id, update });
            }
            "usage_update" => {
                let used = upd.get("used").and_then(|x| x.as_u64()).unwrap_or(0);
                let size = upd.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
                self.emit(AgentEvent::Usage { run_id, used, size, input: 0, output: 0, total: 0 });
            }
            _ => {}
        }
    }

    fn begin_prompt(&mut self, run_id: u64, text: String) {
        if self.active.is_some() {
            self.emit(AgentEvent::TurnError { run_id, message: "上一轮仍在运行".into() });
            return;
        }
        if self.session_id.is_empty() {
            self.emit(AgentEvent::TurnError { run_id, message: "CLI 会话尚未就绪".into() });
            return;
        }
        let sid = self.session_id.clone();
        match self.request(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
        ) {
            Ok(id) => {
                self.active = Some(ActiveRun {
                    run_id,
                    prompt_id: id,
                    started: Instant::now(),
                    tool_count: 0,
                    cancel_sent: false,
                    limit_hit: false,
                    cancel_deadline: None,
                });
                self.emit(AgentEvent::TurnStarted { run_id });
            }
            Err(e) => self.emit(AgentEvent::TurnError { run_id, message: e }),
        }
    }

    fn handle_cmd(&mut self, cmd: AgentCmd) -> bool {
        match cmd {
            AgentCmd::Prompt { run_id, text } => self.begin_prompt(run_id, text),
            AgentCmd::Permission { request_id, allow } => {
                if let Some(a) = self.active.as_ref() {
                    let run_id = a.run_id;
                    if !allow && self.pending_perm.as_ref().map(|p| p.rpc_id == request_id).unwrap_or(false) {
                        let _ = run_id;
                    }
                }
                self.answer_permission(&request_id, allow);
            }
            AgentCmd::Cancel { run_id } => {
                let (matches, already) = match self.active.as_ref() {
                    Some(a) if a.run_id == run_id => (true, a.cancel_sent),
                    _ => (false, false),
                };
                if !matches {
                    return false;
                }
                if !already {
                    let pending = self.pending_perm.take().and_then(|p| p.reject_option.map(|o| (p.rpc_id, o)));
                    if let Some((rpc_id, opt)) = pending {
                        let _ = self.send_value(&json!({"jsonrpc":"2.0","id":rpc_id,"result":{"outcome":{"outcome":"selected","optionId":opt}}}));
                    }
                    if let Some(a) = self.active.as_mut() {
                        a.cancel_sent = true;
                        a.cancel_deadline = Some(Instant::now() + Duration::from_secs(5));
                    }
                    let sid = self.session_id.clone();
                    self.notify("session/cancel", json!({"sessionId": sid}));
                }
            }
            AgentCmd::Close => return true,
        }
        false
    }
}
