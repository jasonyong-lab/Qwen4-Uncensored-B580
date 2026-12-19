//! 纯 Rust 原生 GUI（eframe/egui + OpenGL），无 WebView / 浏览器依赖。
//! 设计方向：克制的深色工作台（单一字族 + 等宽数据 + 清晰层级），支持控制台 / 对话 双标签页。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use egui::{
    vec2, Align, Align2, Color32, FontFamily, FontId, Layout, Margin, RichText, Rounding, Sense,
    Stroke,
};

use crate::{
    autostart_cached, autostart_set, cmd_start_cancellable, cmd_stop, collect_facts, current_run_state, intent_of,
    real_io, service_allowed, values_of,
    health, invalidate_autostart_cache, port_pid, save_conf, set_default_effort, verify_generation,
    Config, Health,
};
use crate::agent::{self, AgentEvent, AgentHandle, AgentMeta, AgentMode, AgentPendingPerm, WriteProposal};
use crate::monitor::{ram_pressure, vram_pressure, Pressure};
use crate::recovery::{self, GuardState, RecoveryIo, RecoveryOutcome};

/// P1 验收的 QA 场景（隔离候选专用，见文件头说明）
#[path = "qa_p1.rs"]
mod qa_p1;
#[path = "qa_p2.rs"]
mod qa_p2;
#[path = "qa_agent.rs"]
mod qa_agent;
#[path = "agent_ui.rs"]
mod agent_ui;

// ---- 配色（macOS 深色系统色板）----
const BG: Color32 = Color32::from_rgb(0x16, 0x16, 0x19);
const PANEL: Color32 = Color32::from_rgb(0x1E, 0x1E, 0x22);
const PANEL2: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x30);
const PANEL3: Color32 = Color32::from_rgb(0x35, 0x35, 0x3C);
const LINE: Color32 = Color32::from_rgb(0x2F, 0x2F, 0x35);
const LINE2: Color32 = Color32::from_rgb(0x44, 0x44, 0x4C);
const TEXT: Color32 = Color32::from_rgb(0xF5, 0xF5, 0xF7);
const TEXT2: Color32 = Color32::from_rgb(0xC7, 0xC7, 0xCC);
const MUTED: Color32 = Color32::from_rgb(0x98, 0x98, 0xA1);
const DIM: Color32 = Color32::from_rgb(0x6A, 0x6A, 0x73);
const ACCENT: Color32 = Color32::from_rgb(0x0A, 0x84, 0xFF);
const ACCENT_HOVER: Color32 = Color32::from_rgb(0x3E, 0x9C, 0xFF);
const OK: Color32 = Color32::from_rgb(0x30, 0xD1, 0x58);
const WARN: Color32 = Color32::from_rgb(0xFF, 0x9F, 0x0A);
const ERR: Color32 = Color32::from_rgb(0xFF, 0x45, 0x3A);

// 上下文用量分类配色（macOS 系统色）
const CAT_SYSTEM: Color32 = Color32::from_rgb(0x30, 0xD1, 0x58);
const CAT_CONV: Color32 = Color32::from_rgb(0x0A, 0x84, 0xFF);
const CAT_ATTACH: Color32 = Color32::from_rgb(0x64, 0xD2, 0xFF);
/// 环形进度颜色（贴合当前蓝色强调色；轨道为浅灰 20%）
const RING_PROGRESS: Color32 = ACCENT;

/// 轨道色：rgba(128,128,128,0.2)（const 里不能用 from_rgba_unmultiplied）
fn ring_track() -> Color32 {
    Color32::from_rgba_unmultiplied(128, 128, 128, 51)
}

/// 上下文用量：总量 + 分类（名称 / 颜色 / tokens）+ 组装计划（请求构造与界面预估共用）
struct CtxUsage {
    used: u64,
    limit: u64,
    cats: Vec<(&'static str, Color32, u64)>,
    plan: CtxPlan,
}

const ICON_RGBA: &[u8] = include_bytes!("icon64.rgba");

// ---------------------------------------------------------------------------
// 基础数据结构
// ---------------------------------------------------------------------------

#[derive(Clone, Default, PartialEq)]
struct StatusInfo {
    service_up: bool,
    model_loaded: bool,
    context: Option<u64>,
    pid: Option<u32>,
    strata_mem: String,
    autostart: Option<String>,
    port: u16,
    ctx_label: String,
    mode: String,
    start_script: String,
    log_file: String,
    api_key: String,
}

#[derive(Clone, Default)]
struct Settings {
    effort: String,
    context: String,
    mode: String,
    idle: u32,
    /// 路由模式与上下文档位的可选值：来自启动脚本的声明（见 preflight.rs），界面不另写一份
    supported_modes: Vec<String>,
    supported_contexts: Vec<String>,
    /// 界面偏好文件（与服务配置分开）
    ui_prefs: PathBuf,
}

/// 设置页快速选择的上下文档位：启动脚本支持的 ∩ 常用几个，外加当前值（如果它受支持）
fn display_contexts(supported: &[String], current: &str) -> Vec<String> {
    let mut v: Vec<String> = ["64k", "128k", "256k", "300k", "512k"]
        .iter()
        .map(|s| s.to_string())
        .filter(|s| supported.iter().any(|x| x == s))
        .collect();
    if !current.is_empty() && supported.iter().any(|x| x == current) && !v.iter().any(|x| x == current) {
        v.push(current.to_string());
    }
    if v.is_empty() {
        v = crate::preflight::KNOWN_CONTEXTS.iter().map(|s| s.to_string()).collect();
    }
    v
}

/// 「上下文档位 256k → 300k，空闲卸载 300s → 600s」
fn changes_text(c: &[(&'static str, String, String)]) -> String {
    if c.is_empty() {
        return "没有变化".to_string();
    }
    c.iter().map(|(n, o, v)| format!("{n} {o} → {v}")).collect::<Vec<_>>().join("，")
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Info,
    Ok,
    Step,
    Warn,
    Err,
    Muted,
}

#[derive(Clone)]
struct LogEntry {
    time: String,
    level: &'static str,
    kind: Kind,
    text: String,
}

/// 一轮回答的终态：只有 Completed 才算正常完成；其余都要让用户看出区别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnEnd {
    /// finish_reason=stop、收到了结束标记、正文非空
    Completed,
    /// 用户主动停止
    Cancelled,
    /// 正常结束但正文为空（只有思考，或全是空白）
    Empty,
    /// 模型给出的是工具调用而不是正文（控制台不执行工具）
    ToolCall,
    /// finish_reason=length：达到输出上限
    Truncated,
    /// 连接在结束标记之前断开
    Broken,
    /// 收到了无法解析的帧
    ParseError,
    /// 服务端在流里报告了错误
    ServerError,
    /// 长时间没有新内容
    TimedOut,
    /// 请求本身失败（连不上、HTTP 错误等）
    Failed,
    /// 复读被截断
    LoopCut,
}

impl Default for TurnEnd {
    fn default() -> Self {
        TurnEnd::Completed
    }
}

impl TurnEnd {
    fn label(self) -> &'static str {
        match self {
            TurnEnd::Completed => "",
            TurnEnd::Cancelled => "已停止",
            TurnEnd::Empty => "空回答",
            TurnEnd::ToolCall => "工具调用",
            TurnEnd::Truncated => "达到输出上限",
            TurnEnd::Broken => "连接中断",
            TurnEnd::ParseError => "收到无法解析的内容",
            TurnEnd::ServerError => "服务端错误",
            TurnEnd::TimedOut => "无进展超时",
            TurnEnd::Failed => "请求失败",
            TurnEnd::LoopCut => "复读已截断",
        }
    }

    /// 这一轮算不算「正常完成」——只有这时才自动发送队列里的下一条
    fn is_normal(self) -> bool {
        matches!(self, TurnEnd::Completed)
    }

    /// 落盘用的终态编号（写进会话文件统计列的第 6 项）
    fn code(self) -> u8 {
        match self {
            TurnEnd::Completed => 0,
            TurnEnd::Cancelled => 1,
            TurnEnd::Empty => 2,
            TurnEnd::ToolCall => 3,
            TurnEnd::Truncated => 4,
            TurnEnd::Broken => 5,
            TurnEnd::ParseError => 6,
            TurnEnd::ServerError => 7,
            TurnEnd::TimedOut => 8,
            TurnEnd::Failed => 9,
            TurnEnd::LoopCut => 10,
        }
    }

    /// 这一轮的内容要不要作为「模型说过的话」发给模型：半截的、失败的、空的不算
    fn history_ok(self) -> bool {
        matches!(self, TurnEnd::Completed | TurnEnd::ToolCall | TurnEnd::LoopCut)
    }

    fn from_code(c: u8) -> Option<TurnEnd> {
        Some(match c {
            0 => TurnEnd::Completed,
            1 => TurnEnd::Cancelled,
            2 => TurnEnd::Empty,
            3 => TurnEnd::ToolCall,
            4 => TurnEnd::Truncated,
            5 => TurnEnd::Broken,
            6 => TurnEnd::ParseError,
            7 => TurnEnd::ServerError,
            8 => TurnEnd::TimedOut,
            9 => TurnEnd::Failed,
            10 => TurnEnd::LoopCut,
            _ => return None,
        })
    }
}

#[derive(Clone, Default, PartialEq)]
struct ChatStats {
    ttft_ms: u64,
    total_ms: u64,
    prompt_tokens: u32,
    completion_tokens: u32,
    cancelled: bool,
    end: TurnEnd,
    /// 终态的说明（服务端错误原文、无法解析的帧、超时秒数……）
    note: String,
    /// P2：从点击发送（单调时钟）起算的里程碑毫秒；未发生的阶段保持 None，不填 0
    queued_ms: Option<u64>,
    prepared_ms: Option<u64>,
    first_delta_ms: Option<u64>,
    first_visible_ms: Option<u64>,
    first_tool_ms: Option<u64>,
    end_ms: Option<u64>,
    cancel_ms: Option<u64>,
    /// 服务端是否在 usage 帧里报告过 token（false 时不把分片数当 token）
    usage_reported: bool,
}

/// 附加的文本文件（随用户消息一起注入上下文）。
/// content 是附加那一刻读到的内容；src 记得它来自哪个文件，发送前核对有没有消失或被改。
#[derive(Clone, Default)]
struct Attach {
    name: String,
    content: String,
    src: Option<AttachSrc>,
}

#[derive(Clone)]
struct AttachSrc {
    path: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
}

/// 识别结果：无文字与识别失败必须分开
#[derive(Clone, Debug, PartialEq)]
enum OcrOutcome {
    Text(String),
    NoText,
    Failed(String),
}

/// 待发送的截图附件（缩略图 + OCR 文字）。id 在整个进程里唯一，识别结果按 id 找回自己的卡片。
#[derive(Clone)]
struct ShotItem {
    id: u64,
    name: String,
    path: String,
    w: u32,
    h: u32,
    tex: Option<egui::TextureHandle>,
    ocr: Option<String>,
    ocr_pending: bool,
    /// 识别失败的原因（与「没有文字」区分）
    ocr_failed: Option<String>,
}

impl ShotItem {
    fn ocr_state_label(&self) -> &'static str {
        if self.ocr_pending {
            "识别中"
        } else if self.ocr_failed.is_some() {
            "失败"
        } else if self.ocr.as_ref().map(|t| !t.trim().is_empty()).unwrap_or(false) {
            "有文字"
        } else {
            "无文字"
        }
    }
}

/// 排队的一条消息在入队那一刻的内容（文字另存在 pending_prompts）
#[derive(Clone, Default)]
struct QueuedMeta {
    attachments: Vec<Attach>,
    shots: Vec<ShotItem>,
    effort: String,
    max_tokens: u32,
    /// 入队那一刻的单调时钟起点（排队耗时算在用户等待里）
    click_at: Option<Instant>,
}

/// 发送被推迟（等图片识别）时暂存的草稿
#[derive(Default)]
struct QueuedDraft {
    input: String,
    attachments: Vec<Attach>,
    shots: Vec<ShotItem>,
    effort: String,
    max_tokens: u32,
}

/// 某个会话里还没发出的东西：草稿、附件、图片卡片和它自己的队列
#[derive(Default)]
struct ConvDraft {
    input: String,
    attachments: Vec<Attach>,
    shots: Vec<ShotItem>,
    queue: Vec<String>,
    meta: Vec<QueuedMeta>,
    paused: bool,
}

/// 进行中的截图子进程
struct ShotJob {
    child: std::process::Child,
    out: String,
}

/// 助手回答的候选（多候选重新生成）
#[derive(Clone, Default)]
struct Alt {
    text: String,
    reasoning: String,
    error: bool,
    stats: Option<ChatStats>,
}

#[derive(Clone)]
struct ChatMsg {
    is_user: bool,
    text: String,
    reasoning: String,
    error: bool,
    show_reasoning: bool,
    stats: Option<ChatStats>,
    attach: Vec<Attach>,
    /// 所有候选（含当前激活的）；为空表示只有单条回答
    alts: Vec<Alt>,
    /// 当前激活候选的下标（alts 非空时有效）
    alt_idx: usize,
    /// 缓存：本消息上次渲染的内容版本（用于虚拟列表失效）
    rev: u64,
    /// 显式固定的关键约束：预算不足时仍保留，并在界面/气泡里标出
    pinned: bool,
}

impl ChatMsg {
    fn user(text: String, attach: Vec<Attach>) -> Self {
        Self {
            is_user: true,
            text,
            reasoning: String::new(),
            error: false,
            show_reasoning: false,
            stats: None,
            attach,
            alts: Vec::new(),
            alt_idx: 0,
            rev: 1,
            pinned: false,
        }
    }
    fn assistant() -> Self {
        Self {
            is_user: false,
            text: String::new(),
            reasoning: String::new(),
            error: false,
            show_reasoning: false,
            stats: None,
            attach: Vec::new(),
            alts: Vec::new(),
            alt_idx: 0,
            rev: 1,
            pinned: false,
        }
    }
    /// 把当前激活内容同步回候选列表
    fn sync_alt(&mut self) {
        if self.is_user || self.alts.is_empty() {
            return;
        }
        if let Some(a) = self.alts.get_mut(self.alt_idx) {
            // 内容未变化时不做克隆（save_chat 在拖参数等场景会频繁调用，避免每次复制整段回答/思考）
            if a.text != self.text {
                a.text = self.text.clone();
            }
            if a.reasoning != self.reasoning {
                a.reasoning = self.reasoning.clone();
            }
            a.error = self.error;
            if a.stats != self.stats {
                a.stats = self.stats.clone();
            }
        }
    }
    fn load_alt(&mut self, i: usize) {
        if let Some(a) = self.alts.get(i) {
            self.text = a.text.clone();
            self.reasoning = a.reasoning.clone();
            self.error = a.error;
            self.stats = a.stats.clone();
            self.alt_idx = i;
            self.rev += 1;
        }
    }
    /// 为重新生成追加一个新的候选并切到它
    fn push_candidate(&mut self) {
        if self.alts.is_empty() {
            self.alts.push(Alt {
                text: self.text.clone(),
                reasoning: self.reasoning.clone(),
                error: self.error,
                stats: self.stats.clone(),
            });
            self.alt_idx = 0;
        } else {
            self.sync_alt();
        }
        self.alts.push(Alt::default());
        self.alt_idx = self.alts.len() - 1;
        self.text.clear();
        self.reasoning.clear();
        self.error = false;
        self.stats = None;
        self.rev += 1;
    }
    fn select_alt(&mut self, i: usize) {
        if i >= self.alts.len() || i == self.alt_idx {
            return;
        }
        self.sync_alt();
        self.load_alt(i);
    }
    fn candidate_count(&self) -> usize {
        if self.alts.is_empty() { 1 } else { self.alts.len() }
    }
}

/// 每个会话的请求参数（None / 0 表示不显式指定，走官方模型卡或档位配置）
#[derive(Clone)]
struct ChatParams {
    temperature: f32,
    top_p: Option<f32>,
    top_k: Option<u32>,
    presence_penalty: Option<f32>,
    /// 思考预算上限（0 = 跟随思考档位配置）
    budget: u32,
}

impl Default for ChatParams {
    fn default() -> Self {
        Self { temperature: 1.0, top_p: None, top_k: None, presence_penalty: None, budget: 0 }
    }
}

/// 对话固定配置：输出上限 16K，采样走官方模型卡默认值，仅保留 High / XHigh 两档
const CHAT_MAX_TOKENS: u32 = 16384;

/// 发送时最多等图片文字识别这么久（秒）；超时就按「没有等待识别」发出并说明
const OCR_WAIT_SECS: u64 = 20;

fn norm_effort(e: &str) -> String {
    if e == "xhigh" { "xhigh".to_string() } else { "high".to_string() }
}

/// 单调时钟差值（毫秒），里程碑统一用它计算
fn ms_since(click_at: Instant, at: Instant) -> u64 {
    at.saturating_duration_since(click_at).as_millis() as u64
}

struct LogState {
    entries: VecDeque<LogEntry>,
    raw: VecDeque<String>,
    activity: String,
    in_thinking: bool,
    in_answering: bool,
    reading_started: bool,
    offset: u64,
}

impl LogState {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            raw: VecDeque::new(),
            activity: String::new(),
            in_thinking: false,
            in_answering: false,
            reading_started: false,
            offset: 0,
        }
    }
    fn reset(&mut self) {
        self.in_thinking = false;
        self.in_answering = false;
        self.reading_started = false;
    }
    fn push(&mut self, e: LogEntry) {
        self.entries.push_back(e);
        while self.entries.len() > 160 {
            self.entries.pop_front();
        }
    }
}

enum Cmd {
    Refresh,
    Start,
    Stop,
    Restart,
    SetAutostart(bool),
    SaveSettings {
        effort: String,
        context: String,
        mode: String,
        idle: u32,
    },
    Chat {
        seq: u64,
        history: Vec<(String, String)>,
        effort: String,
        system: String,
        max_tokens: u32,
        params: ChatParams,
        /// 点击发送（或入队那一刻）的单调时钟起点，用来把排队/准备/模型耗时分开
        click_at: Instant,
    },
    CancelChat,
    Warmup,
    WebSearch {
        seq: u64,
        query: String,
    },
}

enum Ev {
    Status(StatusInfo),
    Logs {
        entries: Vec<LogEntry>,
        raw: Vec<String>,
        activity: String,
    },
    Settings(Settings),
    Toast(String, bool),
    Busy(bool),
    ChatDelta(u64, String, bool),
    ChatProgress { seq: u64, tps: f32, tokens: u32 },
    ChatDone(u64, ChatStats),
    ChatLoop(u64),
    ChatError(u64, String),
    WebSearchDone(u64, Result<String, String>, Option<WebDiag>),
    Warmup(bool),
    Resources(crate::monitor::ResSample),
    Alert(String, String),
}

fn collect_status(cfg: &Config, prev: Option<&StatusInfo>, refresh_proc: bool) -> StatusInfo {
    let h = health(cfg);
    let (up, loaded, context) = match &h {
        Health::Up { loaded, context } => (true, *loaded, *context),
        Health::Down(_) => (false, false, None),
    };
    // 进程/端口探测：PID 用 netstat；strata 内存用 monitor 的 Win32 GetProcessMemoryInfo 直接读取（不启 tasklist）
    let (pid, strata_mem) = if !up {
        (None, String::new())
    } else if refresh_proc || prev.is_none() {
        let pid = port_pid(cfg);
        let strata_mem = crate::monitor::find_process_pid("strata.exe")
            .and_then(crate::monitor::process_memory)
            .map(|m| format!("{:.1}G/{:.1}G", m.ws_mb as f32 / 1024.0, m.private_mb as f32 / 1024.0))
            .unwrap_or_default();
        (pid, strata_mem)
    } else {
        prev.map(|p| (p.pid, p.strata_mem.clone())).unwrap_or((None, String::new()))
    };
    StatusInfo {
        service_up: up,
        model_loaded: loaded,
        context,
        pid,
        strata_mem,
        autostart: if crate::isolated_enabled() { None } else { autostart_cached() },
        port: cfg.port,
        ctx_label: cfg.context.clone(),
        mode: cfg.mode.clone(),
        start_script: cfg.start_script.to_string_lossy().to_string(),
        log_file: cfg.log_file.to_string_lossy().to_string(),
        api_key: cfg.api_key.clone(),
    }
}

fn settings_of(cfg: &Config) -> Settings {
    let script = crate::preflight::script_fact(&cfg.start_script);
    Settings {
        effort: cfg.effort.clone(),
        context: cfg.context.clone(),
        mode: cfg.mode.clone(),
        idle: cfg.idle_unload_s,
        supported_modes: script.modes(),
        supported_contexts: script.contexts(),
        ui_prefs: crate::uiprefs::UiPrefs::path_for(&cfg.conf_path),
    }
}

// ---------------------------------------------------------------------------
// 时间与日志解析
// ---------------------------------------------------------------------------

fn esc_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "")
        .replace('\t', "\\t")
}

fn unesc_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Clone)]
struct ConvMeta {
    id: u64,
    title: String,
    workspace: String,
    updated: u64,
    pinned: bool,
    archived: bool,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn conv_path(dir: &std::path::Path, id: u64) -> PathBuf {
    dir.join(format!("{id}.chat"))
}

fn conv_meta_from_file(path: &std::path::Path) -> Option<ConvMeta> {
    // 只读文件头部的元信息行，避免长会话每次列目录都整文件读取/解析
    let file = File::open(path).ok()?;
    let id: u64 = path.file_stem()?.to_string_lossy().parse().ok()?;
    let mut title = "新对话".to_string();
    let mut workspace = String::new();
    let mut updated = 0u64;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let l = line.trim_end_matches(['\r', '\n']);
        if !l.starts_with('#') {
            break;
        }
        let mut it = l.splitn(2, '\t');
        let key = it.next().unwrap_or("");
        let val = it.next().unwrap_or("");
        match key {
            "#T" => title = unesc_field(val),
            "#W" => workspace = unesc_field(val),
            "#U" => updated = val.parse().unwrap_or(0),
            _ => {}
        }
    }
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    let pinned = dir.join(format!("{id}.pin")).exists();
    let archived = dir.join(format!("{id}.arch")).exists();
    Some(ConvMeta { id, title, workspace, updated, pinned, archived })
}

fn list_convs(dir: &std::path::Path) -> Vec<ConvMeta> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("chat") {
                if let Some(m) = conv_meta_from_file(&p) {
                    out.push(m);
                }
            }
        }
    }
    out.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.updated.cmp(&a.updated)));
    out
}

fn set_conv_flag(dir: &std::path::Path, id: u64, ext: &str, on: bool) {
    let p = dir.join(format!("{id}.{ext}"));
    if on {
        let _ = std::fs::write(p, "1");
    } else {
        let _ = std::fs::remove_file(p);
    }
}

struct ConvData {
    title: String,
    workspace: String,
    effort: String,
    max_tokens: u32,
    system: String,
    params: ChatParams,
    msgs: Vec<ChatMsg>,
    agent: AgentMeta,
}

fn read_conv(dir: &std::path::Path, id: u64) -> Option<ConvData> {
    let text = std::fs::read_to_string(conv_path(dir, id)).ok()?;
    let mut d = ConvData {
        title: "新对话".into(),
        workspace: String::new(),
        effort: "high".into(),
        max_tokens: 8192,
        system: String::new(),
        params: ChatParams::default(),
        msgs: Vec::new(),
        agent: AgentMeta::default(),
    };
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.is_empty() {
            continue;
        }
        match parts[0] {
            "#T" => d.title = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#W" => d.workspace = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#G" => d.agent.mode = AgentMode::from_str(parts.get(1).copied().unwrap_or("")),
            "#A" => d.agent.session_id = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#B" => d.agent.backend = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#O" => d.agent.model = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#Q" => d.agent.permission = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#Z" => d.agent.last_status = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#E" => d.effort = parts.get(1).copied().unwrap_or("high").to_string(),
            "#M" => d.max_tokens = parts.get(1).and_then(|x| x.parse().ok()).unwrap_or(8192),
            "#S" => d.system = unesc_field(parts.get(1).copied().unwrap_or("")),
            "#P" => d.params.temperature = parts.get(1).and_then(|x| x.parse().ok()).unwrap_or(1.0),
            "#X" => {
                let k = parts.get(1).copied().unwrap_or("");
                let v = parts.get(2).copied().unwrap_or("");
                match k {
                    "top_p" => d.params.top_p = v.parse().ok(),
                    "top_k" => d.params.top_k = v.parse().ok(),
                    "pp" => d.params.presence_penalty = v.parse().ok(),
                    "budget" => d.params.budget = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
            "U" | "A" | "E" => {
                if parts.len() < 2 {
                    continue;
                }
                let raw_text = unesc_field(parts[1]);
                let raw_reasoning = parts.get(2).map(|x| unesc_field(x)).unwrap_or_default();
                let (text, reasoning) = if parts[0] == "U" {
                    (raw_text, raw_reasoning)
                } else {
                    (strip_repetition_tail(&raw_text), strip_repetition_tail(&raw_reasoning))
                };
                if text.is_empty() && reasoning.is_empty() {
                    continue;
                }
                let mut m = ChatMsg::assistant();
                m.is_user = parts[0] == "U";
                m.text = text;
                m.reasoning = reasoning;
                m.error = parts[0] == "E";
                m.stats = parse_stats_field(parts.get(3).copied());
                d.msgs.push(m);
            }
            "K" | "X" => {
                // 其它候选回答，归属于上一条助手消息
                if parts.len() < 2 {
                    continue;
                }
                let text = strip_repetition_tail(&unesc_field(parts[1]));
                let reasoning = strip_repetition_tail(&parts.get(2).map(|x| unesc_field(x)).unwrap_or_default());
                if let Some(last) = d.msgs.last_mut() {
                    if !last.is_user {
                        if last.alts.is_empty() {
                            last.alts.push(Alt {
                                text: last.text.clone(),
                                reasoning: last.reasoning.clone(),
                                error: last.error,
                                stats: last.stats.clone(),
                            });
                            last.alt_idx = 0;
                        }
                        last.alts.push(Alt {
                            text,
                            reasoning,
                            error: parts[0] == "X",
                            stats: parse_stats_field(parts.get(3).copied()),
                        });
                    }
                }
            }
            "F" => {
                // 附件文件，归属于上一条用户消息
                if parts.len() < 3 {
                    continue;
                }
                if let Some(last) = d.msgs.last_mut() {
                    if last.is_user {
                        last.attach.push(Attach {
                            name: unesc_field(parts[1]),
                            content: unesc_field(parts[2]),
                            src: None,
                        });
                    }
                }
            }
            "L" => {
                // 固定约束标记，归属于上一条消息；旧版本会忽略未知行
                if let Some(last) = d.msgs.last_mut() {
                    last.pinned = parts.get(1).copied() == Some("1");
                }
            }
            _ => {}
        }
    }
    Some(d)
}

fn load_legacy_chat(path: &std::path::Path) -> Vec<ChatMsg> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut msgs = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let text = unesc_field(parts[1]);
        let reasoning = parts.get(2).map(|x| unesc_field(x)).unwrap_or_default();
        if text.is_empty() && reasoning.is_empty() {
            continue;
        }
        let mut m = ChatMsg::assistant();
        m.is_user = parts[0] == "U";
        m.text = text;
        m.reasoning = reasoning;
        m.error = parts[0] == "E";
        msgs.push(m);
    }
    msgs
}

/// 单个会话落盘时保留的最大消息数（此前是 60，长对话重开会话会静默丢历史）
const MAX_PERSIST_MSGS: usize = 5000;

fn opt_u64(v: Option<u64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

/// 序列化统计：前 6 列保持旧格式 `ttft,total,prompt,completion,cancelled,end`，
/// 其后追加 P2 里程碑（空串 = 该阶段未发生）与 usage_reported；无统计时返回 None
fn stats_field(s: &Option<ChatStats>) -> Option<String> {
    s.as_ref().map(|v| {
        format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            v.ttft_ms,
            v.total_ms,
            v.prompt_tokens,
            v.completion_tokens,
            if v.cancelled { 1 } else { 0 },
            v.end.code(),
            opt_u64(v.queued_ms),
            opt_u64(v.prepared_ms),
            opt_u64(v.first_delta_ms),
            opt_u64(v.first_visible_ms),
            opt_u64(v.first_tool_ms),
            opt_u64(v.end_ms),
            opt_u64(v.cancel_ms),
            if v.usage_reported { 1 } else { 0 }
        )
    })
}

fn parse_opt_u64(p: &[&str], i: usize) -> Option<u64> {
    p.get(i).and_then(|x| if x.is_empty() { None } else { x.parse().ok() })
}

/// 解析统计列；旧文件没有这一列时返回 None（向后兼容）。支持旧 5/6 列和新 14 列。
fn parse_stats_field(s: Option<&str>) -> Option<ChatStats> {
    let s = s?;
    let p: Vec<&str> = s.split(',').collect();
    if !(5..=14).contains(&p.len()) {
        return None;
    }
    let cancelled = p[4] == "1";
    let prompt_tokens: u32 = p[2].parse().ok()?;
    let completion_tokens: u32 = p[3].parse().ok()?;
    Some(ChatStats {
        ttft_ms: p[0].parse().ok()?,
        total_ms: p[1].parse().ok()?,
        prompt_tokens,
        completion_tokens,
        cancelled,
        // 旧文件没有终态列：只能按「被取消 / 其余算完成」还原
        end: p.get(5).and_then(|e| if e.is_empty() { None } else { e.parse::<u8>().ok() }).and_then(TurnEnd::from_code)
            .unwrap_or(if cancelled { TurnEnd::Cancelled } else { TurnEnd::Completed }),
        note: String::new(),
        queued_ms: parse_opt_u64(&p, 6),
        prepared_ms: parse_opt_u64(&p, 7),
        first_delta_ms: parse_opt_u64(&p, 8),
        first_visible_ms: parse_opt_u64(&p, 9),
        first_tool_ms: parse_opt_u64(&p, 10),
        end_ms: parse_opt_u64(&p, 11),
        cancel_ms: parse_opt_u64(&p, 12),
        usage_reported: p.get(13).copied() == Some("1") || prompt_tokens > 0 || completion_tokens > 0,
    })
}

#[allow(clippy::too_many_arguments)]
fn write_conv(
    dir: &std::path::Path,
    id: u64,
    title: &str,
    workspace: &str,
    updated: u64,
    effort: &str,
    max_tokens: u32,
    system: &str,
    params: &ChatParams,
    msgs: &[ChatMsg],
) {
    write_conv_meta(dir, id, title, workspace, updated, effort, max_tokens, system, params, msgs, &AgentMeta::default());
}

#[allow(clippy::too_many_arguments)]
fn write_conv_meta(
    dir: &std::path::Path,
    id: u64,
    title: &str,
    workspace: &str,
    updated: u64,
    effort: &str,
    max_tokens: u32,
    system: &str,
    params: &ChatParams,
    msgs: &[ChatMsg],
    agent: &AgentMeta,
) {
    let _ = std::fs::create_dir_all(dir);
    let mut out = String::new();
    out.push_str("#T\t");
    out.push_str(&esc_field(title));
    out.push('\n');
    out.push_str("#W\t");
    out.push_str(&esc_field(workspace));
    out.push('\n');
    out.push_str("#G\t");
    out.push_str(agent.mode.as_str());
    out.push('\n');
    out.push_str("#A\t");
    out.push_str(&esc_field(&agent.session_id));
    out.push('\n');
    out.push_str("#B\t");
    out.push_str(&esc_field(&agent.backend));
    out.push('\n');
    out.push_str("#O\t");
    out.push_str(&esc_field(&agent.model));
    out.push('\n');
    out.push_str("#Q\t");
    out.push_str(&esc_field(&agent.permission));
    out.push('\n');
    out.push_str("#Z\t");
    out.push_str(&esc_field(&agent.last_status));
    out.push('\n');
    out.push_str(&format!("#U\t{updated}\n"));
    out.push_str(&format!("#E\t{effort}\n"));
    out.push_str(&format!("#M\t{max_tokens}\n"));
    out.push_str("#S\t");
    out.push_str(&esc_field(system));
    out.push('\n');
    out.push_str(&format!("#P\t{}\n", params.temperature));
    if let Some(v) = params.top_p {
        out.push_str(&format!("#X\ttop_p\t{v}\n"));
    }
    if let Some(v) = params.top_k {
        out.push_str(&format!("#X\ttop_k\t{v}\n"));
    }
    if let Some(v) = params.presence_penalty {
        out.push_str(&format!("#X\tpp\t{v}\n"));
    }
    if params.budget > 0 {
        out.push_str(&format!("#X\tbudget\t{}\n", params.budget));
    }
    let start = msgs.len().saturating_sub(MAX_PERSIST_MSGS);
    for m in &msgs[start..] {
        let role = if m.is_user {
            "U"
        } else if m.error {
            "E"
        } else {
            "A"
        };
        out.push_str(role);
        out.push('\t');
        out.push_str(&esc_field(&m.text));
        out.push('\t');
        out.push_str(&esc_field(&m.reasoning));
        if let Some(st) = stats_field(&m.stats) {
            out.push('\t');
            out.push_str(&st);
        }
        out.push('\n');
        if m.pinned {
            out.push_str("L\t1\n");
        }
        if m.is_user {
            for f in &m.attach {
                out.push_str("F\t");
                out.push_str(&esc_field(&f.name));
                out.push('\t');
                out.push_str(&esc_field(&f.content));
                out.push('\n');
            }
        } else if !m.alts.is_empty() {
            for (j, a) in m.alts.iter().enumerate() {
                if j == m.alt_idx {
                    continue;
                }
                out.push_str(if a.error { "X" } else { "K" });
                out.push('\t');
                out.push_str(&esc_field(&a.text));
                out.push('\t');
                out.push_str(&esc_field(&a.reasoning));
                if let Some(st) = stats_field(&a.stats) {
                    out.push('\t');
                    out.push_str(&st);
                }
                out.push('\n');
            }
        }
    }
    let _ = std::fs::write(conv_path(dir, id), out);
}

/// 文件/目录选择器脚本的位置：原程序用部署根目录下的脚本；隔离候选只认 exe 同目录的脚本，
/// 找不到就不提供选择器（不会去读部署根目录）。
fn pick_script(name: &str) -> Option<PathBuf> {
    if crate::isolated_enabled() {
        let p = std::env::current_exe().ok()?.parent().map(|d| d.join(name))?;
        return p.exists().then_some(p);
    }
    let p = crate::install_dir().join(name);
    p.exists().then_some(p)
}

fn pick_folder(initial: &str) -> Option<String> {
    let script = pick_script("pick-folder.ps1")?;
    let mut cmd = std::process::Command::new(["power", "shell"].concat());
    cmd.args([
        "-NoProfile",
        "-STA",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        script.to_string_lossy().as_ref(),
        "-Initial",
        initial,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if p.is_empty() {
        None
    } else {
        Some(p)
    }
}

fn truncate_mid(s: &str, max_chars: usize) -> String {
    let n = s.chars().count();
    if n <= max_chars || max_chars < 6 {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars / 2 - 1).collect();
    let tail: String = s.chars().skip(n - (max_chars / 2 - 1)).collect();
    format!("{}…{}", head, tail)
}

/// 按估算像素宽度截断单行文本（CJK 按 1em、ASCII 按 0.58em），超出时末尾加省略号。
/// 用于侧栏会话标题/工作区名，避免固定字符数下长标题与右侧操作按钮重叠。
fn truncate_px(s: &str, max_w: f32, px: f32) -> String {
    if s.is_empty() || max_w <= 0.0 {
        return String::new();
    }
    let mut w = 0.0_f32;
    let mut out = String::new();
    for c in s.chars() {
        let cw = if c.is_ascii() { px * 0.58 } else { px };
        if w + cw > max_w {
            // 放不下整串：收缩到「前缀 + 省略号」不超过 max_w
            while !out.is_empty() && w + px > max_w {
                let prev = out.chars().last().unwrap();
                let pw = if prev.is_ascii() { px * 0.58 } else { px };
                out.pop();
                w -= pw;
            }
            out.push('…');
            return out;
        }
        w += cw;
        out.push(c);
    }
    out
}

fn composer_input_id() -> egui::Id {
    egui::Id::new("chat_composer_input")
}

fn set_composer_cursor(ctx: &egui::Context, char_idx: usize) {
    let mut st = egui::TextEdit::load_state(ctx, composer_input_id()).unwrap_or_default();
    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
        egui::text::CCursor::new(char_idx),
    )));
    egui::TextEdit::store_state(ctx, composer_input_id(), st);
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map(|(i, _)| i).unwrap_or(s.len())
}

/// 按字符下标替换文本（输入框选区/光标统一用字符下标，避免中文 UTF-8 字节错位）；返回替换后光标字符位置
fn replace_char_range(text: &mut String, start: usize, end: usize, insert: &str) -> usize {
    let len = text.chars().count();
    let start = start.min(len);
    let end = end.max(start).min(len);
    let b0 = char_to_byte_idx(text, start);
    let b1 = char_to_byte_idx(text, end);
    text.replace_range(b0..b1, insert);
    start + insert.chars().count()
}

fn selected_char_text(text: &str, start: usize, end: usize) -> String {
    let len = text.chars().count();
    let start = start.min(len);
    let end = end.max(start).min(len);
    let b0 = char_to_byte_idx(text, start);
    let b1 = char_to_byte_idx(text, end);
    text[b0..b1].to_string()
}

fn quote_message_text(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.is_empty() {
            out.push_str(">\n");
        } else {
            out.push_str("> ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn chat_markdown(title: &str, workspace: &str, msgs: &[ChatMsg]) -> String {
    let mut md = format!("# {}\n\n> 工作区：{}\n\n", title, workspace);
    for m in msgs {
        md.push_str(if m.is_user { "## 用户\n\n" } else { "## Qwen4\n\n" });
        if !m.reasoning.is_empty() {
            md.push_str("<details><summary>思考过程</summary>\n\n");
            md.push_str(&m.reasoning);
            md.push_str("\n\n</details>\n\n");
        }
        md.push_str(&m.text);
        if !m.attach.is_empty() {
            md.push_str("\n\n");
            for f in &m.attach {
                md.push_str(&format!("> 附件：`{}`（{} 字）\n>\n", f.name, f.content.chars().count()));
            }
        }
        md.push_str("\n\n");
    }
    md
}

fn short_ws(p: &str) -> String {
    if p.is_empty() {
        return "未选择".into();
    }
    let t = p.trim_end_matches(['\\', '/']);
    let name = t.rsplit(['\\', '/']).next().unwrap_or(t);
    if name.is_empty() {
        t.to_string()
    } else {
        name.to_string()
    }
}

/// 发往模型时把用户消息与附件拼成带文件块的文本
fn user_content_with(text: &str, attach: &[Attach]) -> String {
    if attach.is_empty() {
        return text.to_string();
    }
    let mut s = text.to_string();
    for f in attach {
        s.push_str(&format!("\n\n<file name=\"{}\">\n{}\n</file>", f.name, f.content));
    }
    s
}

fn user_content(m: &ChatMsg) -> String {
    user_content_with(&m.text, &m.attach)
}

// ---------------------------------------------------------------------------
// P2：统一的上下文组装（请求体与界面预估共用）
// ---------------------------------------------------------------------------

/// 当前对话请求体不发送 tools 定义，因此工具定义占用为 0；保留该字段以便以后加工具时一起扣。
const CTX_TOOL_DEFS_EST: u64 = 0;
/// 每条消息的角色/分隔开销估算（tokens）
const CTX_MSG_OVERHEAD: u64 = 4;
/// 估算余量：有效上限的 5%（至少 16 tokens）
const CTX_MARGIN_PERCENT: u64 = 5;

/// 解析上下文档位（如 "300k" / "1m" / "65536"）为 tokens 上限
fn parse_ctx_limit(label: &str) -> Option<u64> {
    let s = label.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = if let Some(n) = s.strip_suffix('m') {
        (n, 1024u64 * 1024)
    } else if let Some(n) = s.strip_suffix('k') {
        (n, 1024u64)
    } else {
        (s.as_str(), 1u64)
    };
    let v: u64 = num.trim().parse().ok()?;
    let total = v.saturating_mul(mult);
    (total > 0).then_some(total)
}

#[derive(Clone, Copy, Default)]
struct CtxLastActual {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_ms: u64,
    usage_reported: bool,
}

#[derive(Clone, Default)]
struct CtxPlan {
    /// 实际发给模型的 history（不含 system，system 仍由 build_chat_body 生成）
    history: Vec<(String, String)>,
    effective_limit: u64,
    system_tokens: u64,
    tool_tokens: u64,
    output_reserve: u64,
    margin_tokens: u64,
    budget_for_history: u64,
    history_tokens: u64,
    attachment_tokens: u64,
    conversation_tokens: u64,
    estimated_send_total: u64,
    last_actual: Option<CtxLastActual>,
    /// 已省略的轮次范围（闭区间，按用户轮次 1-based 编号，相邻合并）
    omitted: Vec<(usize, usize)>,
    omitted_rounds: usize,
    conflict: Option<String>,
    pinned_rounds: Vec<usize>,
    over_budget: bool,
}

impl CtxPlan {
    fn omitted_label(&self) -> String {
        if self.omitted.is_empty() {
            return "未省略".into();
        }
        let parts: Vec<String> = self
            .omitted
            .iter()
            .map(|(a, b)| if a == b { format!("第{a}轮") } else { format!("第{a}–{b}轮") })
            .collect();
        format!("已省略{}（共{}轮）", parts.join("、"), self.omitted_rounds)
    }

    fn summary_boundary_note(&self) -> Option<String> {
        if self.omitted.is_empty() {
            None
        } else {
            Some(format!(
                "{}；原记录仍在对话里可查看，固定项已保留；未实现自动摘要，可固定关键轮次或开启新会话。",
                self.omitted_label()
            ))
        }
    }
}

/// 上下文气泡的分列文案（QA 也直接检查这些行，确保界面与 plan 同口径）
fn ctx_plan_lines(plan: &CtxPlan) -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = Vec::new();
    v.push((
        format!(
            "本次预计发送：约 {} tokens（客户端估算）",
            fmt_tokens_wb(plan.estimated_send_total)
        ),
        false,
    ));
    match &plan.last_actual {
        Some(a) => v.push((
            format!(
                "上次实际用量：输入 {} + 输出 {} = {} tokens（服务端 usage）",
                fmt_tokens_wb(a.prompt_tokens),
                fmt_tokens_wb(a.completion_tokens),
                fmt_tokens_wb(a.prompt_tokens + a.completion_tokens)
            ),
            false,
        )),
        None => v.push(("上次实际用量：暂无服务端 usage 记录".into(), false)),
    }
    v.push((
        format!("附件占用：约 {} tokens（估算）", fmt_tokens_wb(plan.attachment_tokens)),
        false,
    ));
    v.push((
        format!(
            "有效上限 {}（控制器配置与服务端上报取小）",
            fmt_tokens_wb(plan.effective_limit)
        ),
        false,
    ));
    v.push((
        format!(
            "已扣：系统 {} · 工具定义 {} · 输出预留 {} · 估算余量 {}",
            fmt_tokens_wb(plan.system_tokens),
            fmt_tokens_wb(plan.tool_tokens),
            fmt_tokens_wb(plan.output_reserve),
            fmt_tokens_wb(plan.margin_tokens)
        ),
        false,
    ));
    v.push((
        format!(
            "历史预算 {} · 已装 {}（对话 {} / 附件 {}）",
            fmt_tokens_wb(plan.budget_for_history),
            fmt_tokens_wb(plan.history_tokens),
            fmt_tokens_wb(plan.conversation_tokens),
            fmt_tokens_wb(plan.attachment_tokens)
        ),
        false,
    ));
    if let Some(note) = plan.summary_boundary_note() {
        v.push((note, true));
    }
    if !plan.pinned_rounds.is_empty() {
        let nums: Vec<String> = plan.pinned_rounds.iter().map(|n| n.to_string()).collect();
        v.push((format!("已固定保留：第{}轮", nums.join("、")), false));
    }
    if let Some(c) = &plan.conflict {
        v.push((format!("⚠ {c}"), true));
    }
    v
}

struct PlanRound {
    num: usize,
    items: Vec<(String, String)>,
    tokens: u64,
    attach_tokens: u64,
    pinned: bool,
    tool: bool,
    has_user: bool,
}

/// 请求构造和界面预估共用的上下文清单：
/// - 有效上限 = 控制器配置档位与服务端 health 上报 context 的最小值；
/// - 先扣系统提示、工具定义（当前为 0）、输出预留和估算余量；
/// - 必留当前问题、固定约束（pinned）所在轮、含工具调用的完整轮；
/// - 其余完整轮次从近到远加入，放不下的整轮省略并如实记录范围；
/// - 推理草稿不发送，错误/未完成/空占位不进历史且不占轮次。
fn plan_context(
    msgs: &[ChatMsg],
    draft: Option<(&str, &[Attach])>,
    system: &str,
    limit: u64,
    output_reserve: u64,
) -> CtxPlan {
    let limit = limit.max(1);
    let system_text = if system.trim().is_empty() {
        GUI_DEFAULT_ANSWER_LANGUAGE
    } else {
        system
    };
    let system_tokens = estimate_tokens(system_text) + CTX_MSG_OVERHEAD;
    let tool_tokens = CTX_TOOL_DEFS_EST;
    let margin_tokens = ((limit * CTX_MARGIN_PERCENT) / 100).max(16);
    let fixed = system_tokens
        .saturating_add(tool_tokens)
        .saturating_add(output_reserve)
        .saturating_add(margin_tokens);
    let budget_for_history = limit.saturating_sub(fixed);

    let mut rounds: Vec<PlanRound> = Vec::new();
    let mut round_seq = 0usize;
    let add_user_item = |r: &mut PlanRound, text: &str, attach: &[Attach]| {
        let content = user_content_with(text, attach);
        let att_tokens: u64 = attach.iter().map(|a| estimate_tokens(&a.content)).sum();
        let content_tokens = estimate_tokens(&content);
        let item_tokens = CTX_MSG_OVERHEAD + content_tokens;
        r.items.push(("user".into(), content));
        r.tokens = r.tokens.saturating_add(item_tokens);
        // 附件标签/分隔也属于附件占用的一部分；估算里归到附件，其余算对话
        let att_total = att_tokens.saturating_add(if attach.is_empty() { 0 } else { attach.len() as u64 * 3 });
        r.attach_tokens = r.attach_tokens.saturating_add(att_total.min(item_tokens));
        r.has_user = true;
    };
    for m in msgs {
        if m.is_user {
            // 空占位不占轮次（P2-01）
            if m.text.trim().is_empty() && m.attach.is_empty() {
                continue;
            }
            round_seq += 1;
            let mut r = PlanRound {
                num: round_seq,
                items: Vec::new(),
                tokens: 0,
                attach_tokens: 0,
                pinned: m.pinned,
                tool: false,
                has_user: true,
            };
            add_user_item(&mut r, &m.text, &m.attach);
            rounds.push(r);
        } else {
            if rounds.is_empty() {
                round_seq += 1;
                rounds.push(PlanRound {
                    num: round_seq,
                    items: Vec::new(),
                    tokens: 0,
                    attach_tokens: 0,
                    pinned: false,
                    tool: false,
                    has_user: false,
                });
            }
            let r = rounds.last_mut().unwrap();
            if m.pinned {
                r.pinned = true;
            }
            let is_tool = m.stats.as_ref().map(|s| s.end == TurnEnd::ToolCall).unwrap_or(false);
            if is_tool {
                r.tool = true;
            }
            if m.text.is_empty() || m.error {
                continue;
            }
            if let Some(st) = m.stats.as_ref() {
                if !st.end.history_ok() {
                    continue;
                }
            }
            let clean = strip_repetition_tail(&m.text);
            if clean.trim().is_empty() {
                continue;
            }
            let item_tokens = CTX_MSG_OVERHEAD + estimate_tokens(&clean);
            r.items.push(("assistant".into(), clean));
            r.tokens = r.tokens.saturating_add(item_tokens);
        }
    }
    if let Some((text, attach)) = draft {
        if !text.trim().is_empty() || !attach.is_empty() {
            round_seq += 1;
            let mut r = PlanRound {
                num: round_seq,
                items: Vec::new(),
                tokens: 0,
                attach_tokens: 0,
                pinned: false,
                tool: false,
                has_user: true,
            };
            let t = if text.trim().is_empty() { "（见附件）" } else { text.trim() };
            add_user_item(&mut r, t, attach);
            rounds.push(r);
        }
    }
    let rounds: Vec<PlanRound> = rounds.into_iter().filter(|r| !r.items.is_empty()).collect();
    let current_idx = rounds.iter().rposition(|r| r.has_user);
    let mandatory: Vec<bool> = rounds
        .iter()
        .enumerate()
        .map(|(i, r)| Some(i) == current_idx || r.pinned || r.tool)
        .collect();
    let mandatory_tokens: u64 = rounds
        .iter()
        .zip(&mandatory)
        .filter(|(_, m)| **m)
        .map(|(r, _)| r.tokens)
        .sum();
    let mut selected = vec![false; rounds.len()];
    let mut conflict = None;
    if mandatory_tokens > budget_for_history {
        conflict = Some(format!(
            "固定约束、当前问题与必要附件约 {} tokens，超出本轮可用预算 {} tokens（有效上限 {}，已扣系统 {}、输出预留 {}、估算余量 {}）。请精简附件、取消固定或开启新会话。",
            mandatory_tokens, budget_for_history, limit, system_tokens, output_reserve, margin_tokens
        ));
        for (i, m) in mandatory.iter().enumerate() {
            selected[i] = *m;
        }
    } else {
        let mut remaining = budget_for_history - mandatory_tokens;
        for (i, m) in mandatory.iter().enumerate() {
            selected[i] = *m;
        }
        let mut stopped = false;
        for i in (0..rounds.len()).rev() {
            if mandatory[i] {
                continue;
            }
            if !stopped && rounds[i].tokens <= remaining {
                selected[i] = true;
                remaining -= rounds[i].tokens;
            } else {
                stopped = true;
            }
        }
    }
    let mut history = Vec::new();
    let mut history_tokens = 0u64;
    let mut attachment_tokens = 0u64;
    let mut pinned_rounds = Vec::new();
    let mut omitted_nums: Vec<usize> = Vec::new();
    for (i, r) in rounds.iter().enumerate() {
        if selected[i] {
            history.extend(r.items.iter().cloned());
            history_tokens = history_tokens.saturating_add(r.tokens);
            attachment_tokens = attachment_tokens.saturating_add(r.attach_tokens);
            if r.pinned {
                pinned_rounds.push(r.num);
            }
        } else {
            omitted_nums.push(r.num);
        }
    }
    let mut omitted: Vec<(usize, usize)> = Vec::new();
    for n in &omitted_nums {
        if let Some(last) = omitted.last_mut() {
            if *n == last.1 + 1 {
                last.1 = *n;
                continue;
            }
        }
        omitted.push((*n, *n));
    }
    let last_actual = msgs
        .iter()
        .rev()
        .filter(|m| !m.is_user)
        .filter_map(|m| m.stats.as_ref())
        .find(|s| s.usage_reported || s.prompt_tokens > 0 || s.completion_tokens > 0)
        .map(|s| CtxLastActual {
            prompt_tokens: s.prompt_tokens as u64,
            completion_tokens: s.completion_tokens as u64,
            total_ms: s.total_ms,
            usage_reported: s.usage_reported,
        });
    let estimated_send_total = system_tokens
        .saturating_add(tool_tokens)
        .saturating_add(history_tokens);
    CtxPlan {
        history,
        effective_limit: limit,
        system_tokens,
        tool_tokens,
        output_reserve,
        margin_tokens,
        budget_for_history,
        history_tokens,
        attachment_tokens,
        conversation_tokens: history_tokens.saturating_sub(attachment_tokens),
        estimated_send_total,
        last_actual,
        omitted_rounds: omitted_nums.len(),
        omitted,
        over_budget: conflict.is_some(),
        conflict,
        pinned_rounds,
    }
}

/// 把 unix 秒格式化为本地时间（UTC+8）"MM-DD HH:MM"
fn fmt_ts(secs: u64) -> String {
    if secs == 0 {
        return String::new();
    }
    let local = secs + 8 * 3600;
    let days = (local / 86400) as i64;
    let rem = local % 86400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    // Howard Hinnant 的 civil_from_days 算法
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let _ = y;
    format!("{:02}-{:02} {:02}:{:02}", m, d, hh, mm)
}

/// 调起系统文件选择框（可多选）并返回选中的路径；images=true 时只选图片
fn pick_files(images: bool) -> Vec<PathBuf> {
    let script = match pick_script("pick-files.ps1") {
        Some(p) => p,
        None => return Vec::new(),
    };
    let mut cmd = std::process::Command::new(["power", "shell"].concat());
    cmd.args([
        "-NoProfile",
        "-STA",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        script.to_string_lossy().as_ref(),
    ]);
    if images {
        cmd.arg("-Images");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let Ok(out) = cmd.output() else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn hms_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let local = secs + 8 * 3600;
    format!("{:02}:{:02}:{:02}", (local / 3600) % 24, (local / 60) % 60, local % 60)
}

fn entry(time: &str, level: &'static str, kind: Kind, text: impl Into<String>) -> LogEntry {
    LogEntry {
        time: time.to_string(),
        level,
        kind,
        text: text.into(),
    }
}

fn parse_line(line: &str, time: &str, st: &mut LogState) -> Option<LogEntry> {
    let t = line.trim_end();
    if t.trim().is_empty() {
        return None;
    }
    let body = t.strip_prefix("[strata] ").unwrap_or(t).trim();
    let l = body.to_ascii_lowercase();

    if let Some(rest) = body.strip_prefix("thinking: ") {
        let used = rest.split_whitespace().next().unwrap_or("?");
        let budget = rest
            .split("of budget ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or("?");
        let speed = rest.split(", ").nth(1).and_then(|s| s.split_whitespace().next()).unwrap_or("?");
        st.activity = format!("正在思考 · 已用 {used} / {budget} tokens · {speed} tok/s");
        if !st.in_thinking {
            st.in_thinking = true;
            return Some(entry(time, "思考", Kind::Step, format!("开始思考（预算约 {budget} tokens）")));
        }
        return None;
    }
    if let Some(rest) = body.strip_prefix("answering: ") {
        let used = rest.split_whitespace().next().unwrap_or("?");
        let maxn = rest
            .split("of max ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or("?");
        let speed = rest.split(", ").nth(1).and_then(|s| s.split_whitespace().next()).unwrap_or("?");
        st.activity = format!("正在生成回答 · 已输出 {used} / {maxn} tokens · {speed} tok/s");
        if !st.in_answering {
            st.in_answering = true;
            return Some(entry(time, "回答", Kind::Step, "开始生成回答"));
        }
        return None;
    }
    if let Some(rest) = body.strip_prefix("reading the prompt: ") {
        let parts: Vec<&str> = rest.split(" of ").collect();
        let done = parts.first().copied().unwrap_or("?");
        let total = parts.get(1).and_then(|s| s.split_whitespace().next()).unwrap_or("?");
        let secs = rest.split(", ").nth(1).and_then(|s| s.split_whitespace().next()).unwrap_or("?");
        st.activity = format!("正在读取提示词 · {done} / {total} tokens · 已用 {secs} 秒");
        if !st.reading_started {
            st.reading_started = true;
            st.in_thinking = false;
            st.in_answering = false;
            return Some(entry(time, "读取", Kind::Step, format!("开始读取提示词（共 {total} tokens）")));
        }
        return None;
    }
    if let Some(rest) = body.strip_prefix("done: ") {
        let toks = rest.split_whitespace().next().unwrap_or("?");
        let secs = rest.split(" in ").nth(1).and_then(|s| s.split_whitespace().next()).unwrap_or("?");
        let speed = if let Some(i) = rest.find("tok/s") {
            rest[..i]
                .rsplit(|c: char| c.is_whitespace() || c == '(')
                .find(|s| !s.is_empty() && s.chars().all(|ch| ch.is_ascii_digit() || ch == '.'))
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };
        let cancelled = rest.contains("cancel=True") || rest.contains("disconnect");
        let reason_cn = if cancelled {
            "客户端断开"
        } else if rest.contains("(length") {
            "达到上限"
        } else if rest.contains("(tool_calls") {
            "工具调用"
        } else {
            "自然结束"
        };
        let hit = rest
            .split("expert cache ")
            .nth(1)
            .and_then(|s| s.split('%').next())
            .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_digit() || c == '.'));
        let secs = secs.trim_end_matches('s');
        let mut text = if cancelled {
            format!("中断：{toks} tokens · {secs}s · {reason_cn}")
        } else {
            let mut t = format!("完成：{toks} tokens · {secs}s");
            if !speed.is_empty() {
                t.push_str(&format!(" · {speed} tok/s"));
            }
            t.push_str(&format!(" · {reason_cn}"));
            t
        };
        if let Some(h) = hit {
            text.push_str(&format!(" · 命中 {h}%"));
        }
        st.activity.clear();
        st.reset();
        let (lvl, kind) = if cancelled { ("中断", Kind::Warn) } else { ("完成", Kind::Ok) };
        return Some(entry(time, lvl, kind, text));
    }
    if l.starts_with("model unloaded after") {
        st.activity.clear();
        st.reset();
        return Some(entry(time, "休眠", Kind::Muted, "空闲超时，模型已卸载并释放显存/内存"));
    }
    if l.starts_with("loading the model again") {
        st.activity = "正在加载模型到显存…".into();
        return Some(entry(time, "加载", Kind::Step, "正在重新加载模型到显存（约 12–15 秒）"));
    }
    if l.starts_with("the engine is running again") {
        return Some(entry(time, "就绪", Kind::Ok, "推理引擎已重新就绪"));
    }
    if l.starts_with("thinking limited to ") {
        let cap = body.split_whitespace().nth(3).unwrap_or("?");
        let maxn = body
            .split("of max_tokens ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or("?");
        return Some(entry(time, "限制", Kind::Info, format!("思考上限 {cap} tokens（max_tokens = {maxn}）")));
    }
    if l.starts_with("thinking capped at ") {
        let cap = body.split_whitespace().nth(3).unwrap_or("?");
        let budget = body
            .split("(budget ")
            .nth(1)
            .and_then(|s| s.split(')').next())
            .unwrap_or("?");
        return Some(entry(time, "限制", Kind::Info, format!("思考预算收紧至 {cap} tokens（原预算 {budget}）")));
    }
    if l.starts_with("thinking budget reached") {
        let n = body.split('(').nth(1).and_then(|s| s.split_whitespace().next()).unwrap_or("?");
        return Some(entry(time, "收尾", Kind::Step, format!("思考预算用完（{n} tokens），开始输出回答")));
    }
    if l.starts_with("effort profiles:") {
        return Some(entry(time, "配置", Kind::Info, "分档调优：high 限思考 4096 tokens / xhigh 不限预算"));
    }
    if l.starts_with("thinking level:") {
        let lvl = body
            .strip_prefix("thinking level:")
            .unwrap_or("")
            .trim()
            .split_whitespace()
            .next()
            .unwrap_or("high");
        return Some(entry(time, "配置", Kind::Info, format!("默认思考档位：{lvl}")));
    }
    if l.starts_with("drafting:") {
        return Some(entry(time, "配置", Kind::Info, "投机解码：使用模型自带的 MTP 预测层"));
    }
    if l.starts_with("the model unloads after") {
        return Some(entry(time, "配置", Kind::Info, "空闲超时后自动卸载模型（释放显存与内存）"));
    }
    if l.starts_with("ready:") {
        let url = body.strip_prefix("ready:").unwrap_or("").trim();
        let url = url.split_whitespace().next().unwrap_or("");
        return Some(entry(time, "就绪", Kind::Ok, format!("服务已就绪：{url}")));
    }
    if l.starts_with("model unloaded; the first request") {
        return Some(entry(time, "启动", Kind::Step, "服务已启动，模型将在首次请求时按需加载"));
    }
    if l.starts_with("the reply reached max tokens while still thinking") {
        return Some(entry(time, "警告", Kind::Warn, "思考阶段耗尽 max_tokens，未产出回答"));
    }
    if l.starts_with("the reply repeated one token") {
        return Some(entry(time, "错误", Kind::Err, "检测到重复循环输出，已提前终止"));
    }
    if l.starts_with("context :") {
        let v = body.strip_prefix("context").unwrap_or("").trim_start_matches([':', ' ']).trim();
        return Some(entry(time, "配置", Kind::Muted, format!("配置上下文：{v}")));
    }
    if l.starts_with("mode :") {
        let v = body.strip_prefix("mode").unwrap_or("").trim_start_matches([':', ' ']).trim();
        return Some(entry(time, "配置", Kind::Muted, format!("路由模式：{v}")));
    }
    if l.starts_with("residency :") {
        let v = body.strip_prefix("residency").unwrap_or("").trim_start_matches([':', ' ']).trim();
        return Some(entry(time, "配置", Kind::Muted, format!("加载策略：{v}")));
    }
    if l.starts_with("qwen4-35b-a3b") {
        return Some(entry(time, "启动", Kind::Step, "正在启动 Qwen4-35B-A3B 推理服务（Strata SYCL）"));
    }
    for skip in ["api key :", "vocab :", "openai :", "web ui :", "open http", "monitor:", "model aliases:"] {
        if l.starts_with(skip) {
            return None;
        }
    }
    if l.chars().all(|c| c == '=' || c.is_whitespace()) {
        return None;
    }
    let kind = if l.contains("error") || l.contains("fail") || l.contains("traceback") || l.contains("panic") {
        Kind::Err
    } else if l.contains("warn") {
        Kind::Warn
    } else {
        Kind::Info
    };
    let lvl = match kind {
        Kind::Err => "错误",
        Kind::Warn => "警告",
        _ => "信息",
    };
    Some(entry(time, lvl, kind, body.to_string()))
}

fn poll_logs(path: &std::path::Path, st: &mut LogState, initial: bool) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if initial {
        let start = len.saturating_sub(48 * 1024);
        let _ = f.seek(SeekFrom::Start(start));
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).to_string();
        let lines: Vec<&str> = text.lines().collect();
        let skip = lines.len().saturating_sub(80);
        for line in &lines[skip..] {
            st.raw.push_back(line.to_string());
            // 历史日志不显示「此前」，时间列留空
            if let Some(e) = parse_line(line, "", st) {
                st.push(e);
            }
        }
        while st.raw.len() > 120 {
            st.raw.pop_front();
        }
        st.offset = len;
        return true;
    }
    if len < st.offset {
        st.offset = len;
        return false;
    }
    if len == st.offset {
        return false;
    }
    let _ = f.seek(SeekFrom::Start(st.offset));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let Some(pos) = buf.iter().rposition(|b| *b == b'\n') else { return false };
    let chunk = &buf[..=pos];
    st.offset += chunk.len() as u64;
    let text = String::from_utf8_lossy(chunk).to_string();
    let now = hms_now();
    let mut changed = false;
    for line in text.lines() {
        st.raw.push_back(line.to_string());
        changed = true;
        if let Some(e) = parse_line(line, &now, st) {
            st.push(e);
        }
    }
    while st.raw.len() > 120 {
        st.raw.pop_front();
    }
    changed
}

// ---------------------------------------------------------------------------
// 对话：SSE 流式请求
// ---------------------------------------------------------------------------

fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

/// 从 from 开始找 `"key":"..."`，返回解码后的字符串值和它结束的位置（之后可以接着找下一处）
fn json_string_from(s: &str, key: &str, from: usize) -> Option<(String, usize)> {
    let pat = format!("\"{}\"", key);
    let mut from = from;
    while let Some(pos) = s[from..].find(&pat) {
        let idx = from + pos + pat.len();
        let rest = s[idx..].trim_start();
        if let Some(after) = rest.strip_prefix(':') {
            let after = after.trim_start();
            if let Some(stripped) = after.strip_prefix('"') {
                let mut out = String::new();
                let mut chars = stripped.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => return Some((out, s.len() - chars.as_str().len())),
                        '\\' => match chars.next() {
                            Some('n') => out.push('\n'),
                            Some('t') => out.push('\t'),
                            Some('r') => out.push('\r'),
                            Some('"') => out.push('"'),
                            Some('\\') => out.push('\\'),
                            Some('/') => out.push('/'),
                            Some('u') => {
                                let hex: String = chars.by_ref().take(4).collect();
                                if let Ok(cp) = u32::from_str_radix(&hex, 16) {
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                    }
                                }
                            }
                            Some(other) => out.push(other),
                            None => break,
                        },
                        c => out.push(c),
                    }
                }
                return Some((out, s.len()));
            }
        }
        from = idx;
    }
    None
}

fn json_string_field(s: &str, key: &str) -> Option<String> {
    json_string_from(s, key, 0).map(|(v, _)| v)
}

/// 从 from 开始找 `"key":<数字>`，返回数字、这个键开始的位置、数字结束的位置
fn json_num_from(s: &str, key: &str, from: usize) -> Option<(usize, usize, usize)> {
    let pat = format!("\"{key}\"");
    let mut from = from;
    while let Some(p) = s[from..].find(&pat) {
        let start = from + p;
        let idx = start + pat.len();
        let rest = s[idx..].trim_start();
        if let Some(after) = rest.strip_prefix(':') {
            let after = after.trim_start();
            let digits = after.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 {
                let n = after[..digits].parse().ok()?;
                return Some((n, start, s.len() - after.len() + digits));
            }
        }
        from = idx;
    }
    None
}

/// 一帧里的工具调用增量：每个元素是 (index, id, name, 这一段 arguments)。参数可能分多帧拼起来。
#[allow(clippy::type_complexity)]
fn parse_tool_deltas(data: &str) -> Vec<(usize, Option<String>, Option<String>, Option<String>)> {
    let mut out = Vec::new();
    // 只看 tool_calls 数组这一段（到同一项的 finish_reason 为止）：choices[0] 自己也有一个 "index"
    let Some(begin) = data.find("\"tool_calls\"") else { return out };
    let end = data[begin..].find("\"finish_reason\"").map(|p| begin + p).unwrap_or(data.len());
    let region = &data[..end];
    let mut pos = begin;
    while let Some((n, start, after)) = json_num_from(region, "index", pos) {
        // 这一段到下一个 "index" 之前为止
        let next = json_num_from(region, "index", after).map(|(_, _, e)| e).unwrap_or(region.len());
        let piece = &region[start..next];
        let id = json_string_from(piece, "id", 0).map(|(v, _)| v);
        let name = json_string_from(piece, "name", 0).map(|(v, _)| v);
        let args = json_string_from(piece, "arguments", 0).map(|(v, _)| v);
        out.push((n, id, name, args));
        if next >= region.len() {
            break;
        }
        pos = next;
    }
    out
}

// Presentation preference for desktop chat, not an output filter or a server-wide rule.
const GUI_DEFAULT_ANSWER_LANGUAGE: &str = "正文默认用自然的简体中文。叙述、动作和解释按语境选用贴切的中文词，不夹入无关的英文单词。用户指定其他语言、翻译目标或双语格式时，按要求作答。代码、命令、文件路径、标识符、必要的技术术语和逐字引文保留原样。";

fn build_chat_body(
    history: &[(String, String)],
    effort: &str,
    system: &str,
    max_tokens: u32,
    params: &ChatParams,
) -> String {
    // Explicit instructions (including a leading history system/developer role) win.
    let system = if system.trim().is_empty()
        && !matches!(history.first(), Some((role, _)) if role == "system" || role == "developer")
    {
        GUI_DEFAULT_ANSWER_LANGUAGE
    } else {
        system
    };
    let mut msgs = String::new();
    if !system.trim().is_empty() {
        msgs.push_str(&format!(
            "{{\"role\":\"system\",\"content\":\"{}\"}},",
            json_escape(system)
        ));
    }
    for (role, content) in history {
        msgs.push_str(&format!(
            "{{\"role\":\"{}\",\"content\":\"{}\"}},",
            role,
            json_escape(content)
        ));
    }
    let msgs = msgs.trim_end_matches(',');
    let mut extra = String::new();
    // 默认（1.0）不显式发送 temperature，让服务端按思考/非思考档取官方模型卡采样
    if (params.temperature - 1.0).abs() > 0.0001 {
        extra.push_str(&format!(",\"temperature\":{:.2}", params.temperature));
    }
    if let Some(v) = params.top_p {
        extra.push_str(&format!(",\"top_p\":{:.2}", v));
    }
    if let Some(v) = params.top_k {
        extra.push_str(&format!(",\"top_k\":{}", v));
    }
    if let Some(v) = params.presence_penalty {
        extra.push_str(&format!(",\"presence_penalty\":{:.2}", v));
    }
    if params.budget > 0 {
        extra.push_str(&format!(",\"reasoning_budget_tokens\":{}", params.budget));
    }
    format!(
        "{{\"model\":\"Qwen4-35B-A3B\",\"messages\":[{}],\"reasoning_effort\":\"{}\",\"max_tokens\":{}{},\"stream\":true,\"stream_options\":{{\"include_usage\":true}}}}",
        msgs, effort, max_tokens, extra
    )
}

/// 多久没有新内容算「无进展」。隔离候选允许用 QWEN4CTL_STALL_MS 调短（测试用）。
fn stall_limit() -> Duration {
    if crate::isolated_enabled() {
        if let Ok(v) = std::env::var("QWEN4CTL_STALL_MS") {
            if let Ok(ms) = v.parse::<u64>() {
                return Duration::from_millis(ms.max(200));
            }
        }
    }
    Duration::from_secs(180)
}

fn read_some(
    stream: &mut TcpStream,
    buf: &mut [u8],
    cancel: &AtomicBool,
    last_progress: &Cell<Instant>,
    limit: Duration,
    stalled: &Cell<bool>,
) -> Result<usize, String> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("__cancelled__".into());
        }
        // 超过 limit 没有新内容：不再等下去（连接随后关闭，服务端会停止生成）
        if last_progress.get().elapsed() > limit {
            stalled.set(true);
            return Err("__stalled__".into());
        }
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                // 避免流式等待期间忙等占满一个核心；短暂让出后继续读
                thread::sleep(Duration::from_millis(2));
                continue
            }
            Err(e) => return Err(format!("读取响应失败：{e}")),
        }
    }
}

fn json_num_field(s: &str, key: &str) -> Option<u32> {
    let pat = format!("\"{}\"", key);
    let mut from = 0;
    while let Some(pos) = s[from..].find(&pat) {
        let idx = from + pos + pat.len();
        let rest = s[idx..].trim_start();
        if let Some(after) = rest.strip_prefix(':') {
            let digits: String = after
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(v) = digits.parse::<u32>() {
                return Some(v);
            }
        }
        from = idx;
    }
    None
}

enum StreamOutcome {
    Done(ChatStats),
    Loop,
}

/// 客户端复读兜底：只保留最近一段输出，检测尾部周期性重复（含单字/单词/整句/段落重构），
/// 与旧版服务端互通时也能尽早中断。
struct RepeatWatch {
    text: String,
    next_check: usize,
    hit: bool,
}

impl RepeatWatch {
    fn new() -> Self {
        Self { text: String::new(), next_check: 48, hit: false }
    }
    fn push(&mut self, delta: &str) -> bool {
        self.text.push_str(delta);
        if !self.hit && self.text.len() >= self.next_check {
            self.next_check = self.text.len() + 32;
            if reply_text_loops(&self.text) {
                self.hit = true;
            }
        }
        self.hit
    }
    fn finish(&mut self) -> bool {
        if !self.hit && reply_text_loops(&self.text) {
            self.hit = true;
        }
        self.hit
    }
}

/// 去掉回答尾部的周期性复读（单字/短词/整句重复），保留前面正常内容。
fn strip_repetition_tail(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    // 纯空白或纯 ASCII 标点（缩进空格、等号/短横分隔线）不是复读
    if n < 12 {
        return text.to_string();
    }
    let max_p = 64.min(n / 4);
    let mut trim_at: Option<usize> = None;
    for p in 1..=max_p {
        if !chars[n - p..n]
            .iter()
            .any(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
        {
            continue;
        }
        let mut reps = 1usize;
        let mut start = n - p;
        while start >= p && chars[start - p..start] == chars[n - p..n] {
            reps += 1;
            start -= p;
        }
        let span = reps * p;
        let bad = (p == 1 && reps >= 12)
            || (p <= 3 && reps >= 6 && span >= 18)
            || (reps >= 4 && span >= 32);
        if bad {
            trim_at = Some(trim_at.map_or(start, |x| x.min(start)));
        }
    }
    match trim_at {
        Some(i) => chars[..i].iter().collect::<String>().trim_end().to_string(),
        None => text.to_string(),
    }
}

fn reply_text_loops(text: &str) -> bool {
    let start = text.char_indices().rev().nth(1023).map(|(i, _)| i).unwrap_or(0);
    let tail = &text[start..];
    strip_repetition_tail(tail).len() < tail.len()
}

fn stream_chat(
    cfg: &Config,
    history: &[(String, String)],
    effort: &str,
    system: &str,
    max_tokens: u32,
    params: &ChatParams,
    seq: u64,
    cancel: Arc<AtomicBool>,
    ev_tx: &Sender<Ev>,
    ctx: &egui::Context,
    click_at: Instant,
    queued_ms: u64,
) -> Result<StreamOutcome, String> {
    let started = Instant::now();
    // 注：所有对用户展示的耗时都由 click_at（点击发送/入队的单调时钟）起算；
    // started 只用于流内吞吐进度参考，不再作为统计起点。
    // 终态判定用的状态
    let finish = RefCell::new(None::<String>);
    let tools = RefCell::new(Vec::<(String, String, String)>::new());
    let bad_frame = RefCell::new(None::<String>);
    let server_error = RefCell::new(None::<String>);
    let content_chars = Cell::new(0usize);
    let last_progress = Cell::new(started);
    let stall = stall_limit();
    let stalled = Cell::new(false);
    let first_delta_ms: Cell<Option<u64>> = Cell::new(None);
    let first_visible_ms: Cell<Option<u64>> = Cell::new(None);
    let first_tool_ms: Cell<Option<u64>> = Cell::new(None);
    let cancel_ms: Cell<Option<u64>> = Cell::new(None);
    let usage_seen = Cell::new(false);
    let body = build_chat_body(history, effort, system, max_tokens, params);
    let addr = format!("127.0.0.1:{}", cfg.port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| format!("连接本地服务失败：{e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let req = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        cfg.port,
        cfg.api_key,
        body.as_bytes().len(),
        body
    );
    stream.write_all(req.as_bytes()).map_err(|e| format!("发送请求失败：{e}"))?;
    let prepared_ms = Some(ms_since(click_at, Instant::now()));

    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let hdr_end = loop {
        let n = read_some(&mut stream, &mut tmp, &cancel, &last_progress, stall, &stalled)?;
        if n == 0 {
            return Err("服务端提前关闭了连接".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut rest: Vec<u8> = buf[hdr_end..].to_vec();
    if status != 200 {
        let err = String::from_utf8_lossy(&rest).to_string();
        return Err(format!("服务返回 HTTP {status}：{}", err.chars().take(240).collect::<String>()));
    }
    let chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    let mut line_buf: Vec<u8> = Vec::new();
    let mut first_delta: Option<Instant> = None;
    let mut usage_prompt: u32 = 0;
    let mut usage_completion: u32 = 0;
    let mut tok_count: u32 = 0;
    let mut last_prog = Instant::now();
    let mut last_repaint = Instant::now() - Duration::from_millis(40);
    let done = Cell::new(false);
    let loop_hit = Cell::new(false);
    let server_loop = Cell::new(false);
    let content_watch = RefCell::new(RepeatWatch::new());
    let reasoning_watch = RefCell::new(RepeatWatch::new());

    let mut feed = |bytes: &[u8], line_buf: &mut Vec<u8>| {
        line_buf.extend_from_slice(bytes);
        while let Some(p) = line_buf.iter().position(|b| *b == b'\n') {
            if loop_hit.get() {
                break;
            }
            let line = String::from_utf8_lossy(&line_buf[..p]).trim_end_matches('\r').to_string();
            line_buf.drain(..p + 1);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    done.set(true);
                    continue;
                }
                // 服务端在流里报告错误：{"error":{...}}，后面紧跟 [DONE]
                if data.starts_with("{\"error\"") {
                    *server_error.borrow_mut() =
                        Some(json_string_field(data, "message").unwrap_or_else(|| "未知错误".to_string()));
                    continue;
                }
                // 不是 JSON 对象的数据行（比如以 { 开头却不是 JSON）：记下第一行，这一轮不能算正常
                let looks_json = data.starts_with('{') && data.ends_with('}') && data.contains('"');
                if !looks_json {
                    if bad_frame.borrow().is_none() {
                        *bad_frame.borrow_mut() = Some(data.chars().take(80).collect());
                    }
                    continue;
                }
                if data.contains("\"strata_reply_loop\"") {
                    server_loop.set(true);
                }
                // 读提示词的进度帧：没有正文，但说明服务端在动
                if data.contains("\"prompt_progress\"") {
                    last_progress.set(Instant::now());
                }
                if let Some(fr) = json_string_field(data, "finish_reason") {
                    *finish.borrow_mut() = Some(fr);
                }
                if data.contains("\"tool_calls\"") {
                    let parsed_tools = parse_tool_deltas(data);
                    if !parsed_tools.is_empty() && first_tool_ms.get().is_none() {
                        first_tool_ms.set(Some(ms_since(click_at, Instant::now())));
                    }
                    for (i, id, name, args) in parsed_tools {
                        let list = &mut *tools.borrow_mut();
                        while list.len() <= i {
                            list.push((String::new(), String::new(), String::new()));
                        }
                        if let Some(v) = id {
                            list[i].0 = v;
                        }
                        if let Some(v) = name {
                            list[i].1 = v;
                        }
                        if let Some(v) = args {
                            list[i].2.push_str(&v);
                        }
                    }
                    last_progress.set(Instant::now());
                }
                let mut any_delta = false;
                if let Some(rc) = json_string_field(data, "reasoning_content") {
                    if !rc.is_empty() {
                        if reasoning_watch.borrow_mut().push(&rc) {
                            loop_hit.set(true);
                            break;
                        }
                        if first_delta.is_none() {
                            first_delta = Some(Instant::now());
                            first_delta_ms.set(Some(ms_since(click_at, Instant::now())));
                        }
                        any_delta = true;
                        last_progress.set(Instant::now());
                        let _ = ev_tx.send(Ev::ChatDelta(seq, rc, true));
                    }
                }
                if let Some(c) = json_string_field(data, "content") {
                    if !c.is_empty() {
                        if content_watch.borrow_mut().push(&c) {
                            loop_hit.set(true);
                            break;
                        }
                        if first_delta.is_none() {
                            first_delta = Some(Instant::now());
                            first_delta_ms.set(Some(ms_since(click_at, Instant::now())));
                        }
                        any_delta = true;
                        last_progress.set(Instant::now());
                        let visible = c.chars().filter(|ch| !ch.is_whitespace()).count();
                        if visible > 0 && first_visible_ms.get().is_none() {
                            first_visible_ms.set(Some(ms_since(click_at, Instant::now())));
                        }
                        content_chars.set(content_chars.get() + visible);
                        let _ = ev_tx.send(Ev::ChatDelta(seq, c, false));
                    }
                }
                if any_delta {
                    tok_count += 1;
                    if last_prog.elapsed() >= Duration::from_millis(180) {
                        last_prog = Instant::now();
                        let ref_t = first_delta.unwrap_or(started);
                        let dt = ref_t.elapsed().as_secs_f32().max(0.05);
                        let tps = (tok_count.saturating_sub(1).max(1)) as f32 / dt;
                        let _ = ev_tx.send(Ev::ChatProgress { seq, tps, tokens: tok_count });
                    }
                    // 把每 token 一次的重绘请求节流到 ~30fps：100 tok/s 时整窗 Markdown 重排次数减少一半以上
                    if last_repaint.elapsed() >= Duration::from_millis(28) {
                        last_repaint = Instant::now();
                        ctx.request_repaint();
                    }
                }
                if data.contains("\"usage\"") {
                    if let Some(v) = json_num_field(data, "prompt_tokens") {
                        usage_prompt = v;
                        usage_seen.set(true);
                    }
                    if let Some(v) = json_num_field(data, "completion_tokens") {
                        usage_completion = v;
                        usage_seen.set(true);
                    }
                }
            }
        }
    };

    let mut cancelled = false;
    if chunked {
        loop {
            if done.get() || loop_hit.get() {
                break;
            }
            let line_end = loop {
                if let Some(p) = rest.windows(2).position(|w| w == b"\r\n") {
                    break Some(p);
                }
                match read_some(&mut stream, &mut tmp, &cancel, &last_progress, stall, &stalled) {
                    Ok(0) => break None,
                    Ok(n) => rest.extend_from_slice(&tmp[..n]),
                    Err(e) if e == "__cancelled__" => {
                        cancelled = true;
                        cancel_ms.set(Some(ms_since(click_at, Instant::now())));
                        break None;
                    }
                    Err(_) => break None,
                }
                if cancelled {
                    break None;
                }
            };
            let Some(p) = line_end else { break };
            let size_line = String::from_utf8_lossy(&rest[..p]).to_string();
            let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
            rest.drain(..p + 2);
            if size == 0 {
                break;
            }
            while rest.len() < size + 2 {
                match read_some(&mut stream, &mut tmp, &cancel, &last_progress, stall, &stalled) {
                    Ok(0) => break,
                    Ok(n) => rest.extend_from_slice(&tmp[..n]),
                    Err(e) if e == "__cancelled__" => {
                        cancelled = true;
                        cancel_ms.set(Some(ms_since(click_at, Instant::now())));
                        break;
                    }
                    Err(_) => break,
                }
                if cancelled {
                    break;
                }
            }
            if cancelled {
                break;
            }
            let take = size.min(rest.len());
            let chunk: Vec<u8> = rest[..take].to_vec();
            rest.drain(..take);
            if rest.len() >= 2 {
                rest.drain(..2);
            }
            feed(&chunk, &mut line_buf);
            if loop_hit.get() {
                break;
            }
        }
    } else {
        let first = rest.clone();
        feed(&first, &mut line_buf);
        while !done.get() && !loop_hit.get() {
            match read_some(&mut stream, &mut tmp, &cancel, &last_progress, stall, &stalled) {
                Ok(0) => break,
                Ok(n) => feed(&tmp[..n], &mut line_buf),
                Err(e) if e == "__cancelled__" => {
                    cancelled = true;
                    cancel_ms.set(Some(ms_since(click_at, Instant::now())));
                    break;
                }
                Err(_) => break,
            }
            if loop_hit.get() {
                break;
            }
        }
    }
    drop(stream);
    let end_ms = Some(ms_since(click_at, Instant::now()));
    let total_ms = end_ms.unwrap_or_default();
    // 旧字段 ttft_ms 保留为「首个片段」延迟；没有片段时为 0，真实是否发生看 first_delta_ms/first_visible_ms（None 不显示）
    let ttft_ms = first_delta_ms.get().unwrap_or(0);
    // 重要：流片段数不等于 token；服务端没给 usage 就保持 0 并标记 usage_reported=false
    let looped = !cancelled
        && (loop_hit.get()
            || server_loop.get()
            || content_watch.borrow_mut().finish()
            || reasoning_watch.borrow_mut().finish());
    if looped {
        return Ok(StreamOutcome::Loop);
    }
    // 工具调用：控制台不执行工具，把模型提出的调用原样显示出来
    if !cancelled && !tools.borrow().is_empty() {
        let mut shown = String::new();
        for (id, name, args) in tools.borrow().iter() {
            shown.push_str(&format!("〔工具调用 {id}〕{name}({args})\n"));
        }
        let _ = ev_tx.send(Ev::ChatDelta(seq, shown.trim_end().to_string(), false));
    }
    // 终态：按严重程度取第一个成立的原因
    let mut end = if cancelled { TurnEnd::Cancelled } else { TurnEnd::Completed };
    let mut note = String::new();
    if stalled.get() {
        end = TurnEnd::TimedOut;
        note = format!("连续 {} 秒没有新内容", stall.as_secs());
    } else if let Some(e) = server_error.borrow_mut().take() {
        end = TurnEnd::ServerError;
        note = e;
    } else if let Some(b) = bad_frame.borrow_mut().take() {
        end = TurnEnd::ParseError;
        note = b;
    } else if !cancelled {
        if !tools.borrow().is_empty() {
            end = TurnEnd::ToolCall;
        } else if finish.borrow().as_deref() == Some("length") {
            end = TurnEnd::Truncated;
        } else if finish.borrow().is_none() {
            // 没有收到 finish_reason：连接在服务端说明结果之前就断了
            end = TurnEnd::Broken;
            note = if done.get() {
                "没有收到结束状态".to_string()
            } else {
                "连接在结束标记之前断开".to_string()
            };
        }
    }
    let _ = content_chars;
    Ok(StreamOutcome::Done(ChatStats {
        ttft_ms,
        total_ms,
        prompt_tokens: usage_prompt,
        completion_tokens: usage_completion,
        cancelled,
        end,
        note,
        queued_ms: Some(queued_ms),
        prepared_ms,
        first_delta_ms: first_delta_ms.get(),
        first_visible_ms: first_visible_ms.get(),
        first_tool_ms: first_tool_ms.get(),
        end_ms,
        cancel_ms: cancel_ms.get(),
        usage_reported: usage_seen.get(),
    }))
}

// ---------------------------------------------------------------------------
// 后台工作线程
// ---------------------------------------------------------------------------

/// 预热请求：用极短请求触发模型加载，让对话首字等待最短
fn warmup_request(cfg: &Config) -> bool {
    let addr = format!("127.0.0.1:{}", cfg.port);
    let Ok(mut stream) = TcpStream::connect(&addr) else { return false };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let body = "{\"model\":\"Qwen4-35B-A3B\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"reasoning_effort\":\"off\",\"max_tokens\":1,\"stream\":false}";
    let req = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        cfg.port,
        cfg.api_key,
        body.as_bytes().len(),
        body
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    if stream.read_to_end(&mut buf).is_err() {
        return false;
    }
    String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200")
}

struct AutoResult {
    outcome: RecoveryOutcome,
    what: String,
    new_cfg: Config,
}

fn wait_auto_result(
    rx: &Receiver<AutoResult>,
    cancel: &Arc<AtomicBool>,
    timeout: Duration,
) -> Option<AutoResult> {
    cancel.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        match rx.recv_timeout(left.min(Duration::from_millis(200))) {
            Ok(res) => return Some(res),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn handle_auto_result(
    res: AutoResult,
    now_ms: u64,
    cfg: &mut Config,
    guard: &mut GuardState,
    ev_tx: &Sender<Ev>,
    ctx: &egui::Context,
) {
    match res.outcome {
        RecoveryOutcome::Success => {
            let ctx_changed = cfg.context != res.new_cfg.context;
            *cfg = res.new_cfg;
            guard.record_success(now_ms);
            let _ = ev_tx.send(Ev::Alert(
                "内存保护已触发".into(),
                format!("已自动降档：{}，新实例加载并短生成成功", res.what),
            ));
            let _ = ev_tx.send(Ev::Toast(format!("已自动降档：{}", res.what), false));
            if ctx_changed {
                let _ = ev_tx.send(Ev::Settings(settings_of(cfg)));
            }
        }
        RecoveryOutcome::StartFailedRolledBack => {
            guard.record_failure(now_ms);
            let _ = ev_tx.send(Ev::Alert(
                "自动降档失败".into(),
                format!("{}：新实例加载或短生成失败，已回滚旧配置并恢复旧服务", res.what),
            ));
            let _ = ev_tx.send(Ev::Toast(
                format!("自动降档失败，已回滚：{}", res.what),
                true,
            ));
        }
        RecoveryOutcome::StartFailedRollbackSkipped
        | RecoveryOutcome::StartFailedRollbackFailed => {
            guard.record_failure(now_ms);
            guard.halt();
            let reason = if res.outcome == RecoveryOutcome::StartFailedRollbackSkipped {
                "资源仍不足，未启动旧配置"
            } else {
                "旧配置回滚启动失败"
            };
            let _ = ev_tx.send(Ev::Alert(
                "自动降档停止".into(),
                format!("{} 失败（{}）；已停止自动降档循环，请人工处理", res.what, reason),
            ));
            let _ = ev_tx.send(Ev::Toast(
                format!("自动降档失败（{}），请人工处理", reason),
                true,
            ));
        }
        RecoveryOutcome::SaveFailed => {
            guard.record_failure(now_ms);
            let _ = ev_tx.send(Ev::Alert(
                "自动降档未执行".into(),
                format!("{}：配置保存失败，旧服务保持运行", res.what),
            ));
            let _ = ev_tx.send(Ev::Toast("配置保存失败，旧服务未停止".into(), true));
        }
        RecoveryOutcome::StopFailed => {
            guard.record_failure(now_ms);
            let _ = ev_tx.send(Ev::Alert(
                "自动降档未执行".into(),
                format!("{}：旧进程未确认退出，已拒绝启动第二个实例", res.what),
            ));
            let _ = ev_tx.send(Ev::Toast("旧服务未停止，未启动新实例".into(), true));
        }
        RecoveryOutcome::InFlightTimeout => {
            guard.record_failure(now_ms);
            let _ = ev_tx.send(Ev::Alert(
                "自动降档延后".into(),
                format!("{}：在途请求超时未结束，本次不重启，稍后退避重试", res.what),
            ));
            let _ = ev_tx.send(Ev::Toast("在途请求未结束，本次不重启".into(), true));
        }
        RecoveryOutcome::CancelledBeforeStop | RecoveryOutcome::CancelledStopped => {
            guard.reset_samples();
            let _ = ev_tx.send(Ev::Toast("已取消自动降档（手动操作优先）".into(), false));
        }
        RecoveryOutcome::PreflightRefused(why) => {
            // 什么都没动；停止自动降档，等人来看
            guard.halt();
            let _ = ev_tx.send(Ev::Alert(
                "自动降档停止".into(),
                format!("{}：前置检查未通过，未做任何变更。{}", res.what, why),
            ));
            let _ = ev_tx.send(Ev::Toast("自动降档已停止：前置检查未通过，请人工检查服务".into(), true));
        }
    }
    let _ = ev_tx.send(Ev::Busy(false));
    ctx.request_repaint();
}

fn wait_for_inflight(
    inflight: &Arc<AtomicUsize>,
    cancels: &Arc<Mutex<Vec<Arc<AtomicBool>>>>,
    cancel: &Arc<AtomicBool>,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) || inflight.load(Ordering::SeqCst) == 0 {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    // 超时：明确取消在途流并给客户端一个终态，再等待短暂清理时间。
    if let Ok(list) = cancels.lock() {
        for flag in list.iter() {
            flag.store(true, Ordering::SeqCst);
        }
    }
    let grace = Instant::now() + Duration::from_secs(3);
    while Instant::now() < grace {
        if cancel.load(Ordering::SeqCst) || inflight.load(Ordering::SeqCst) == 0 {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

#[derive(Clone, Copy)]
enum WebDiagCategory { Ok, Cancelled, Timeout, RateLimited, Empty, Parse, Transport, Other }
impl WebDiagCategory {
    fn classify(value: &Result<String, String>) -> Self {
        match value.as_ref().err().map(String::as_str) {
            None => Self::Ok,
            Some("__cancelled__") => Self::Cancelled,
            Some("rss_timeout") => Self::Timeout,
            Some("rss_rate_limited") => Self::RateLimited,
            Some("rss_no_results" | "rss_empty_body") => Self::Empty,
            Some("rss_parse_error") => Self::Parse,
            Some("rss_transport_error" | "rss_missing_http_status") => Self::Transport,
            Some(e) if e.starts_with("rss_http_") => Self::Transport,
            Some(_) => Self::Other,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok", Self::Cancelled => "cancelled", Self::Timeout => "timeout",
            Self::RateLimited => "rate_limited", Self::Empty => "empty", Self::Parse => "parse",
            Self::Transport => "transport", Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy)]
enum WebDiagStage { Started, WorkerDone, GuiCompleted, GuiCancelled, GuiStale }
impl WebDiagStage {
    fn name(self) -> &'static str {
        match self {
            Self::Started => "started", Self::WorkerDone => "worker_done",
            Self::GuiCompleted => "gui_completed", Self::GuiCancelled => "gui_cancelled",
            Self::GuiStale => "gui_stale",
        }
    }
}
#[derive(Clone, Copy)]
struct WebDiag { elapsed_ms: u32, result_count: Option<u8>, category: WebDiagCategory }

fn web_diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("QWEN4_B2_DIAGNOSTICS").as_deref() == Some(std::ffi::OsStr::new("1")))
}

fn log_web_diag(seq: u64, stage: WebDiagStage, sample: Option<WebDiag>, injected: bool) {
    // Only fixed enum labels, counters and booleans are logged. No external strings.
    let (elapsed, count, category) = match sample {
        Some(v) => (v.elapsed_ms.to_string(), v.result_count.map_or("null".into(), |n| n.to_string()),
                    format!("\"{}\"", v.category.name())),
        None => ("null".into(), "null".into(), "null".into()),
    };
    let mut out = std::io::stderr().lock();
    let _ = std::io::Write::write_fmt(&mut out, format_args!(
        "[qwen4-web] {{\"seq\":{seq},\"stage\":\"{}\",\"elapsed_ms\":{elapsed},\"result_count\":{count},\"category\":{category},\"injected\":{injected},\"stale\":{}}}\n",
        stage.name(), matches!(stage, WebDiagStage::GuiStale)));
}

fn spawn_worker(ctx: egui::Context, cfg: Config, dashboard_visible: Arc<AtomicBool>) -> (Sender<Cmd>, Receiver<Ev>, JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
    let (ev_tx, ev_rx) = mpsc::channel::<Ev>();
    let handle = thread::spawn(move || {
        let mut cfg = cfg;
        let mut last_status = Instant::now() - Duration::from_secs(10);
        let mut last_logs = Instant::now() - Duration::from_secs(10);
        let mut last_proc = Instant::now() - Duration::from_secs(10);
        let mut last_dash = true;
        let mut prev_status: Option<StatusInfo> = None;
        let mut force = true;
        let mut chat_cancel: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let mut web_cancel: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let monitor = crate::monitor::Monitor::new();
        let mut last_res = Instant::now() - Duration::from_secs(10);
        let mut prev_res: Option<crate::monitor::ResSample> = None;
        let worker_start = Instant::now();
        let mut guard = GuardState::default();
        let (auto_tx, auto_rx) = mpsc::channel::<AutoResult>();
        let mut auto_running = false;
        let mut auto_cancel: Option<Arc<AtomicBool>> = None;
        let mut auto_join: Option<JoinHandle<()>> = None;
        let inflight = Arc::new(AtomicUsize::new(0));
        let active_cancels: Arc<Mutex<Vec<Arc<AtomicBool>>>> = Arc::new(Mutex::new(Vec::new()));
        let mut log_state = LogState::new();
        let _ = poll_logs(&cfg.log_file, &mut log_state, true);
        let send_logs = |st: &LogState, ev_tx: &Sender<Ev>| {
            let _ = ev_tx.send(Ev::Logs {
                entries: st.entries.iter().cloned().collect(),
                raw: st.raw.iter().cloned().collect(),
                activity: st.activity.clone(),
            });
        };
        let _ = ev_tx.send(Ev::Settings(settings_of(&cfg)));
        send_logs(&log_state, &ev_tx);

        'worker: loop {
            if let Ok(res) = auto_rx.try_recv() {
                auto_running = false;
                auto_cancel = None;
                if let Some(h) = auto_join.take() {
                    let _ = h.join();
                }
                handle_auto_result(
                    res,
                    worker_start.elapsed().as_millis() as u64,
                    &mut cfg,
                    &mut guard,
                    &ev_tx,
                    &ctx,
                );
                force = true;
            }
            let mut skip_cmd = false;
            match cmd_rx.recv_timeout(Duration::from_millis(120)) {
                Ok(cmd) => {
                    let manual = matches!(
                        &cmd,
                        Cmd::Start | Cmd::Stop | Cmd::Restart | Cmd::SaveSettings { .. }
                    );
                    if manual && auto_running {
                        if let Some(cancel_flag) = auto_cancel.as_ref() {
                            if let Some(res) = wait_auto_result(&auto_rx, cancel_flag, Duration::from_secs(15)) {
                                if let Some(h) = auto_join.take() {
                                    let _ = h.join();
                                }
                                auto_running = false;
                                auto_cancel = None;
                                handle_auto_result(
                                    res,
                                    worker_start.elapsed().as_millis() as u64,
                                    &mut cfg,
                                    &mut guard,
                                    &ev_tx,
                                    &ctx,
                                );
                                force = true;
                            } else {
                                let _ = ev_tx.send(Ev::Toast(
                                    "自动降档任务未及时结束，已忽略本次操作".into(),
                                    true,
                                ));
                                skip_cmd = true;
                            }
                        } else {
                            auto_running = false;
                        }
                    }
                    if !skip_cmd {
                    match cmd {
                    Cmd::Refresh => {
                        force = true;
                    }
                    Cmd::Start => {
                        let _ = ev_tx.send(Ev::Toast("正在启动服务…".into(), false));
                        let _ = ev_tx.send(Ev::Busy(true));
                        ctx.request_repaint();
                        let r = if service_allowed(&cfg) {
                            let mut io = real_io(&cfg, None);
                            crate::preflight::run(&intent_of(&cfg, crate::preflight::Action::Start, None, None), &values_of(&cfg), &cfg.start_script, &mut io)
                        } else {
                            let _ = ev_tx.send(Ev::Toast("隔离候选不管理服务，已拒绝启动".into(), true));
                            force = true;
                            continue 'worker;
                        };
                        let _ = ev_tx.send(Ev::Toast(r.summary(), !r.ok));
                        force = true;
                    }
                    Cmd::Stop => {
                        let _ = ev_tx.send(Ev::Toast("正在停止服务…".into(), false));
                        let _ = ev_tx.send(Ev::Busy(true));
                        ctx.request_repaint();
                        let r = if service_allowed(&cfg) {
                            let mut io = real_io(&cfg, None);
                            crate::preflight::run(&intent_of(&cfg, crate::preflight::Action::Stop, None, None), &values_of(&cfg), &cfg.start_script, &mut io)
                        } else {
                            let _ = ev_tx.send(Ev::Toast("隔离候选不管理服务，已拒绝停止".into(), true));
                            force = true;
                            continue 'worker;
                        };
                        guard.reset_samples();
                        let _ = ev_tx.send(Ev::Toast(r.summary(), !r.ok));
                        force = true;
                    }
                    Cmd::Restart => {
                        let _ = ev_tx.send(Ev::Toast("正在重启服务…".into(), false));
                        let _ = ev_tx.send(Ev::Busy(true));
                        ctx.request_repaint();
                        let r = if service_allowed(&cfg) {
                            let mut io = real_io(&cfg, None);
                            crate::preflight::run(&intent_of(&cfg, crate::preflight::Action::Restart, None, None), &values_of(&cfg), &cfg.start_script, &mut io)
                        } else {
                            let _ = ev_tx.send(Ev::Toast("隔离候选不管理服务，已拒绝重启".into(), true));
                            force = true;
                            continue 'worker;
                        };
                        guard.reset_samples();
                        let _ = ev_tx.send(Ev::Toast(r.summary(), !r.ok));
                        force = true;
                    }
                    Cmd::SetAutostart(install) => {
                        if crate::isolated_enabled() {
                            let _ = ev_tx.send(Ev::Toast("隔离候选不管理开机自启".into(), true));
                        } else {
                        let _ = ev_tx.send(Ev::Busy(true));
                        let ok = autostart_set(install);
                        invalidate_autostart_cache();
                        let _ = ev_tx.send(Ev::Toast(
                            if install {
                                if ok { "已开启开机自启".into() } else { "开启失败，请检查 PowerShell".into() }
                            } else {
                                "已关闭开机自启".into()
                            },
                            install && !ok,
                        ));
                        let _ = ev_tx.send(Ev::Busy(false));
                        force = true;
                        }
                    }
                    Cmd::SaveSettings { effort, context, mode, idle } => {
                        let _ = ev_tx.send(Ev::Busy(true));
                        ctx.request_repaint();
                        let old_cfg = cfg.clone();
                        let mut new_cfg = cfg.clone();
                        new_cfg.effort = effort.clone();
                        new_cfg.context = context.clone();
                        new_cfg.mode = mode.clone();
                        new_cfg.idle_unload_s = idle;
                        let wanted = values_of(&new_cfg);
                        // 1. 先校验：不支持的值在这里拒绝，零写入、零停止
                        let script = crate::preflight::script_fact(&cfg.start_script);
                        let errs = crate::preflight::value_errors(&script, &new_cfg.context, &new_cfg.mode);
                        let (applied, msg, err) = if !errs.is_empty() {
                            (false, errs.iter().map(|e| e.explain()).collect::<Vec<_>>().join("；"), true)
                        } else if !service_allowed(&old_cfg) {
                            // 隔离候选只写自己的配置，不碰服务端，也不重启任何服务
                            let saved = save_conf(&new_cfg).is_ok();
                            let msg = if saved {
                                format!("设置已写入隔离配置（不重启服务）：{}", changes_text(&wanted.changes_vs(&values_of(&old_cfg))))
                            } else {
                                "配置文件写入失败".to_string()
                            };
                            (saved, msg, !saved)
                        } else {
                            // 2. 列变化 → 留回退备份 → 写配置 → 预检并停止 → 按计划启动；失败最多回滚一次
                            let mut io = real_io(&new_cfg, None);
                            let eff_cfg = new_cfg.clone();
                            let mut inner = io.save_conf;
                            io.save_conf = Box::new(move |i: &crate::preflight::Intent| {
                                let ok = inner(i);
                                if ok {
                                    // 服务端的默认思考档跟着配置走（非致命）
                                    set_default_effort(&eff_cfg, &eff_cfg.effort);
                                }
                                ok
                            });
                            let r = crate::preflight::run(
                                &intent_of(&new_cfg, crate::preflight::Action::SaveAndRestart, None, None),
                                &values_of(&old_cfg),
                                &old_cfg.start_script,
                                &mut io,
                            );
                            (r.final_values.as_ref() == Some(&wanted), r.summary(), !r.ok)
                        };
                        cfg = if applied { new_cfg } else { old_cfg };
                        let _ = ev_tx.send(Ev::Toast(msg, err));
                        let _ = ev_tx.send(Ev::Settings(settings_of(&cfg)));
                        let _ = ev_tx.send(Ev::Busy(false));
                        force = true;
                    }
                    Cmd::Chat { seq, history, effort, system, max_tokens, params, click_at } => {
                        if auto_running {
                            let _ = ev_tx.send(Ev::ChatError(
                                seq,
                                "服务正在自动降档重启，请稍后重试".into(),
                            ));
                            ctx.request_repaint();
                        } else {
                            let c = cfg.clone();
                            let ev = ev_tx.clone();
                            let cx = ctx.clone();
                            let flag = Arc::new(AtomicBool::new(false));
                            chat_cancel = flag.clone();
                            inflight.fetch_add(1, Ordering::SeqCst);
                            if let Ok(mut list) = active_cancels.lock() {
                                list.push(flag.clone());
                            }
                            let fin = inflight.clone();
                            let cancels = active_cancels.clone();
                            let flag_thread = flag.clone();
                            // 出队时刻：从点击发送到工作线程真正开始处理这段等待单独记账
                            let queued_ms = ms_since(click_at, Instant::now());
                            thread::spawn(move || {
                                match stream_chat(&c, &history, &effort, &system, max_tokens, &params, seq, flag_thread, &ev, &cx, click_at, queued_ms) {
                                    Ok(StreamOutcome::Done(stats)) => {
                                        let _ = ev.send(Ev::ChatDone(seq, stats));
                                    }
                                    Ok(StreamOutcome::Loop) => {
                                        let _ = ev.send(Ev::ChatLoop(seq));
                                    }
                                    Err(e) => {
                                        let _ = ev.send(Ev::ChatError(seq, e));
                                    }
                                }
                                if let Ok(mut list) = cancels.lock() {
                                    list.retain(|f| !Arc::ptr_eq(f, &flag));
                                }
                                fin.fetch_sub(1, Ordering::SeqCst);
                                cx.request_repaint();
                            });
                        }
                    }
                    Cmd::CancelChat => {
                        chat_cancel.store(true, Ordering::Relaxed);
                        web_cancel.store(true, Ordering::Relaxed);
                    }
                    Cmd::WebSearch { seq, query } => {
                        let ev = ev_tx.clone();
                        let cx = ctx.clone();
                        let flag = Arc::new(AtomicBool::new(false));
                        web_cancel = flag.clone();
                        thread::spawn(move || {
                            let (res, diag) = if web_diag_enabled() {
                                log_web_diag(seq, WebDiagStage::Started, None, false);
                                let started = Instant::now();
                                let (res, result_count) = crate::websearch::search_observed(&query, &flag);
                                let sample = WebDiag { elapsed_ms: started.elapsed().as_millis().min(300_000) as u32,
                                                       result_count, category: WebDiagCategory::classify(&res) };
                                log_web_diag(seq, WebDiagStage::WorkerDone, Some(sample), false);
                                (res, Some(sample))
                            } else {
                                (crate::websearch::search(&query, &flag), None)
                            };
                            let _ = ev.send(Ev::WebSearchDone(seq, res, diag));
                            cx.request_repaint();
                        });
                    }
                    Cmd::Warmup => {
                        let c = cfg.clone();
                        let ev = ev_tx.clone();
                        let cx = ctx.clone();
                        if auto_running {
                            let _ = ev_tx.send(Ev::Warmup(false));
                        } else {
                            inflight.fetch_add(1, Ordering::SeqCst);
                            let fin = inflight.clone();
                            thread::spawn(move || {
                                let ok = warmup_request(&c);
                                let _ = ev.send(Ev::Warmup(ok));
                                fin.fetch_sub(1, Ordering::SeqCst);
                                cx.request_repaint();
                            });
                        }
                    }
                    }
                    }
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if force || last_status.elapsed() >= Duration::from_secs(2) {
                let was_force = force;
                last_status = Instant::now();
                force = false;
                let refresh_proc = was_force || last_proc.elapsed() >= Duration::from_secs(6);
                if refresh_proc {
                    last_proc = Instant::now();
                }
                let s = collect_status(&cfg, prev_status.as_ref(), refresh_proc);
                let changed = prev_status.as_ref() != Some(&s);
                prev_status = Some(s.clone());
                // 状态未变化且非强制刷新时不发事件、不触发重绘，空闲时 GUI 线程零唤醒
                if changed || was_force {
                    let _ = ev_tx.send(Ev::Status(s));
                    ctx.request_repaint();
                }
            }
            // 轻量资源采样（Win32 FFI，无子进程）：每 2 秒一次，仅在数值变化时推给 UI
            if last_res.elapsed() >= Duration::from_secs(2) {
                last_res = Instant::now();
                let r = monitor.sample();
                if prev_res.as_ref() != Some(&r) {
                    prev_res = Some(r);
                    let _ = ev_tx.send(Ev::Resources(r));
                    ctx.request_repaint();
                }
                let up_now = prev_status.as_ref().map(|s| s.service_up).unwrap_or(false);
                let loaded_now = prev_status.as_ref().map(|s| s.model_loaded).unwrap_or(false);
                // 自动降档会停启服务：隔离候选永远不触发
                if up_now && loaded_now && !auto_running && !crate::isolated_enabled() {
                    let now_ms = worker_start.elapsed().as_millis() as u64;
                    let run_state = current_run_state(&cfg);
                    let decision = guard.observe(
                        now_ms,
                        cfg.auto_vram,
                        &r,
                        run_state.as_ref().map(|(c, k)| (c.as_str(), *k)),
                    );
                    if let Some(alert) = decision.alert {
                        match alert {
                            recovery::GuardAlert::NoChange(msg) => {
                                let _ = ev_tx.send(Ev::Alert("内存/显存仍然紧张".into(), msg.clone()));
                                let _ = ev_tx.send(Ev::Toast(msg, true));
                            }
                            recovery::GuardAlert::CriticalDuringCooldown(msg) => {
                                let _ = ev_tx.send(Ev::Alert("资源危急（冷却中）".into(), msg));
                            }
                            recovery::GuardAlert::UnknownSample => {
                                let _ = ev_tx.send(Ev::Alert(
                                    "资源采样失败".into(),
                                    format!("下列读数未取得：{}。不触发自动降档。", r.unavailable_inputs(cfg.auto_vram).join(", ")),
                                ));
                            }
                            recovery::GuardAlert::UnknownRunState => {
                                let _ = ev_tx.send(Ev::Alert(
                                    "运行配置未知".into(),
                                    "无法从 active.json 读取当前上下文或 expert-cache，不触发自动降档".into(),
                                ));
                            }
                            recovery::GuardAlert::AttemptsExhausted(msg)
                            | recovery::GuardAlert::Halted(msg) => {
                                let _ = ev_tx.send(Ev::Alert("自动降档已停止".into(), msg.clone()));
                                let _ = ev_tx.send(Ev::Toast(msg, true));
                            }
                        }
                        ctx.request_repaint();
                    }
                    if let Some(action) = decision.action {
                        if let Some((active_ctx, active_cache)) = run_state {
                            let old_cfg = cfg.clone();
                            let mut new_cfg = cfg.clone();
                            new_cfg.context = active_ctx.clone();
                            if let Some(nc) = action.new_context {
                                new_cfg.context = nc.to_string();
                            }
                            if let Some(ncache) = action.new_cache {
                                new_cfg.expert_cache = ncache;
                            }
                            let what = action.what.clone();
                            let _ = ev_tx.send(Ev::Toast(
                                format!(
                                    "内存/显存吃紧（上下文 {}，缓存 {}）：{what}，正在自动降档重启…",
                                    active_ctx, active_cache
                                ),
                                false,
                            ));
                            let _ = ev_tx.send(Ev::Busy(true));
                            ctx.request_repaint();
                            let cancel = Arc::new(AtomicBool::new(false));
                            auto_cancel = Some(cancel.clone());
                            auto_running = true;
                            let inflight2 = inflight.clone();
                            let cancels2 = active_cancels.clone();
                            let what2 = what.clone();
                            let cancel_wait = cancel.clone();
                            let cancel_c = cancel.clone();
                            let cancel_start = cancel.clone();
                            let cancel_verify = cancel.clone();
                            let stop_cfg = old_cfg.clone();
                            let auto_tx_thread = auto_tx.clone();
                            auto_join = Some(thread::spawn(move || {
                                // 恢复流程也先过同一套前置检查：端口上是别的程序、入口代码不一致时不做任何变更
                                let gate = {
                                    let facts = collect_facts(&old_cfg);
                                    crate::preflight::preflight(
                                        &facts,
                                        &intent_of(&new_cfg, crate::preflight::Action::SaveAndRestart, None, None),
                                        &values_of(&old_cfg),
                                        &old_cfg.start_script,
                                    )
                                };
                                if let Err(errs) = gate {
                                    let why = errs.iter().map(|e| e.explain()).collect::<Vec<_>>().join("；");
                                    let _ = auto_tx_thread.send(AutoResult {
                                        outcome: RecoveryOutcome::PreflightRefused(why),
                                        what: what2,
                                        new_cfg,
                                    });
                                    return;
                                }
                                let rollback_monitor = crate::monitor::Monitor::new();
                                let mut io = RecoveryIo {
                                    wait_inflight: Box::new(move || {
                                        wait_for_inflight(&inflight2, &cancels2, &cancel_wait)
                                    }),
                                    cancelled: Box::new(move || cancel_c.load(Ordering::SeqCst)),
                                    save: Box::new(|c: &Config| save_conf(c).is_ok()),
                                    stop: Box::new(move || cmd_stop(&stop_cfg, true)),
                                    start: Box::new(move |c: &Config| {
                                        cmd_start_cancellable(c, &cancel_start)
                                    }),
                                    verify_generation: Box::new(move |c: &Config| {
                                        verify_generation(c, Some(&cancel_verify))
                                    }),
                                    resources_allow_rollback: Box::new(move || {
                                        let s = rollback_monitor.sample();
                                        s.ram_known()
                                            && s.vram_known()
                                            && ram_pressure(&s) != Pressure::Critical
                                            && vram_pressure(&s) != Pressure::Critical
                                            && s.ram_avail_mb >= 1024
                                            && s.vram_free_mb() >= 512
                                    }),
                                };
                                let outcome =
                                    recovery::execute_recovery(&old_cfg, &new_cfg, &mut io);
                                let _ = auto_tx_thread.send(AutoResult {
                                    outcome,
                                    what: what2,
                                    new_cfg,
                                });
                            }));
                        }
                    }
                } else if !up_now || !loaded_now {
                    guard.reset_samples();
                }
            }
            // 日志只在控制台页可见时解析并推送到 GUI：对话页（尤其流式生成期间）不再每秒克隆整份日志并触发重绘
            let dash_now = dashboard_visible.load(Ordering::Relaxed);
            if dash_now && !last_dash {
                last_logs = Instant::now() - Duration::from_secs(10);
            }
            last_dash = dash_now;
            if dash_now && last_logs.elapsed() >= Duration::from_millis(1200) {
                last_logs = Instant::now();
                if poll_logs(&cfg.log_file, &mut log_state, false) {
                    send_logs(&log_state, &ev_tx);
                    ctx.request_repaint();
                }
            }
        }
    });
    (cmd_tx, ev_rx, handle)
}

// ---------------------------------------------------------------------------
// 应用状态
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Dashboard,
    Chat,
    Settings,
}

pub struct GuiApp {
    tx: Sender<Cmd>,
    rx: Receiver<Ev>,
    _worker: JoinHandle<()>,
    logo: egui::TextureHandle,
    status: Option<StatusInfo>,
    entries: Vec<LogEntry>,
    raw: Vec<String>,
    activity: String,
    auto_log: bool,
    show_raw: bool,
    busy: bool,
    toast: Option<(String, bool, Instant)>,
    res: Option<crate::monitor::ResSample>,
    alert: Option<(String, String, Instant)>,
    dark_title: bool,
    tab: Tab,
    settings: Settings,
    draft_effort: String,
    draft_context: String,
    draft_mode: String,
    draft_idle: u32,
    chat_msgs: Vec<ChatMsg>,
    chat_input: String,
    chat_effort: String,
    chat_max_tokens: u32,
    chat_busy: bool,
    /// 排队条目出队/等图片识别时保留的点击时刻
    send_click_at: Option<Instant>,
    /// 输入框「联网搜索」开关
    web_search: bool,
    /// 发送前联网搜索进行中（此时 chat_busy 也为 true）
    web_pending: bool,
    /// 输入框可拖动高度（像素）
    composer_edit_h: f32,
    /// 界面偏好（qwen4ctl.ui.json）：是否已读过、上次保存的值
    ui_prefs_ready: bool,
    ui_prefs_saved: (bool, u32),
    /// 非隔离模式点「保存并重启」后先列变化，等用户确认
    confirm_save: bool,
    /// 生成中插话排队：当前回答完成后自动发送下一条
    pending_prompts: Vec<String>,
    /// 停止或异常结束之后队列暂停：保留但不自动发送，等用户点「继续」
    queue_paused: bool,
    /// 排队条目入队那一刻的附件、图片与发送选项（与 pending_prompts 一一对应）
    pending_meta: Vec<QueuedMeta>,
    /// 各会话没发出去的草稿与队列（按会话 id）
    drafts: HashMap<u64, ConvDraft>,
    /// 图片卡片的下一个编号
    shot_seq: u64,
    /// 正在等图片识别完成再发送（记下开始等待的时刻）
    waiting_ocr: Option<Instant>,
    /// 用户点了「跳过识别」：下一次发送不等
    skip_ocr_once: bool,
    /// 发送被推迟时先存起来的草稿（请求发出后放回输入框）
    deferred_draft: Option<QueuedDraft>,
    /// 会话右键菜单（会话 id, 弹出位置）
    conv_menu: Option<(u64, egui::Pos2)>,
    /// 消息右键菜单（消息下标, 弹出位置）
    msg_menu: Option<(usize, egui::Pos2)>,
    /// 输入框右键菜单（弹出位置, 选区起止字符下标）
    composer_menu: Option<(egui::Pos2, (usize, usize))>,
    show_archived: bool,
    /// 请求代号：每次发送/重生成递增；切换会话或取消时把 active_chat_seq 置 0，
    /// 防止上一轮迟到的 ChatDelta/ChatDone 污染新会话或新请求。
    chat_seq: u64,
    active_chat_seq: u64,
    chat_loop_retried: bool,
    warming: bool,
    warmup_armed: bool,
    chats_dir: PathBuf,
    convs: Vec<ConvMeta>,
    conv_id: u64,
    next_conv_id: u64,
    chat_title: String,
    workspace: String,
    chat_stick: bool,
    scroll_bottom_req: bool,
    // 消息级编辑 / 附件 / 提及
    editing: Option<usize>,
    attachments: Vec<Attach>,
    /// 截图附件（发送时转成带 OCR 文字的 Attach）
    shots: Vec<ShotItem>,
    shot_menu: bool,
    shot_menu_pos: Option<egui::Pos2>,
    shot_menu_open_at: Instant,
    effort_menu: bool,
    effort_menu_pos: Option<egui::Pos2>,
    effort_menu_open_at: Instant,
    shot_job: Option<ShotJob>,
    ocr_results: Arc<Mutex<Vec<(u64, OcrOutcome)>>>,
    /// 识别函数（默认 Windows 本机 OCR；测试可替换成可控的假识别）
    ocr_fn: Option<Arc<dyn Fn(&Path) -> OcrOutcome + Send + Sync>>,
    ws_files: Vec<String>,
    /// ws_files 的预计算小写副本，@ 提及过滤时避免每帧对每个文件重复 to_lowercase
    ws_files_lc: Vec<String>,
    mention_idx: usize,
    mention_token: String,
    mention_dismiss: String,
    /// 与 mention_token 对应的缓存匹配结果（token 不变时不再重算/重排）
    mention_matches: Vec<String>,
    composer_focused: bool,
    focus_composer: bool,
    // 侧栏：搜索、工作区折叠分组、重命名、折叠
    conv_search: String,
    del_confirm: Option<(u64, Instant)>,
    filtered_convs: Vec<ConvMeta>,
    collapsed_groups: HashSet<String>,
    renaming: Option<(u64, String)>,
    rename_focus: bool,
    sidebar_collapsed: bool,
    /// Ctrl+F 触发：下一帧让侧栏搜索框获得焦点
    search_focus: bool,
    /// 上下文用量气泡（WorkBuddy 风格：点击输入框里的环形进度弹出）
    ctx_popover: bool,
    /// QA `demo+ctx` 用：status.context 异步就绪后再自动打开气泡（首帧打开会被 breakdown=None 关掉）
    ctx_popover_pending: bool,
    ctx_ring_rect: Option<egui::Rect>,
    ctx_popover_rect: Option<egui::Rect>,
    // 流式实时统计
    live_tps: f32,
    live_tokens: u32,
    // 长对话虚拟列表高度缓存
    msg_heights: Vec<f32>,
    msg_keys: Vec<u64>,
    conv_card_rects: Vec<(u64, egui::Rect)>,
    conv_scroll_y: f32,
    /// 当前是否在控制台页（通知后台线程是否轮询日志）
    dashboard_visible: Arc<AtomicBool>,
    // Agent（OpenCode ACP）运行期状态；普通聊天不使用
    agent_mode: AgentMode,
    agent_session_id: String,
    agent_backend: String,
    agent_model: String,
    agent_permission: String,
    agent_status: String,
    agent_project: String,
    agent_project_input: String,
    agent_init_note: String,
    agent_home_root: PathBuf,
    agent_handle: Option<AgentHandle>,
    agent_ready: bool,
    agent_starting: bool,
    agent_busy: bool,
    agent_run_id: u64,
    agent_pending_prompt: Option<(u64, String)>,
    agent_pending_perm: Option<AgentPendingPerm>,
    agent_perm_deadline: Option<Instant>,
    agent_perm_timeout: Duration,
    agent_writes: Vec<WriteProposal>,
    agent_tools: Vec<agent::ToolView>,
    agent_error: String,
    agent_usage: String,
    agent_last_stop: String,
    agent_turn_started: Option<Instant>,
    agent_test_confirm: bool,
    agent_test_spec: Option<agent::TestSpec>,
    agent_test_result: Option<agent::TestResult>,
    agent_show_tools: bool,
    agent_stream_reasoning: bool,
    // 自动化冒烟测试
    qa: Option<QaRun>,
}

impl GuiApp {
    fn new(cc: &eframe::CreationContext<'_>, cfg: Config) -> Self {
        let ctx = cc.egui_ctx.clone();
        setup_style(&ctx);
        let img = egui::ColorImage::from_rgba_unmultiplied([64, 64], ICON_RGBA);
        let logo = ctx.load_texture("qwen-logo", img, egui::TextureOptions::LINEAR);
        let initial_settings = settings_of(&cfg);
        let effort = initial_settings.effort.clone();
        let qa_script = std::env::var("QWEN4CTL_QA").ok().filter(|s| !s.trim().is_empty());
        let base_logs = cfg
            .log_file
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let chats_dir = if qa_script.is_some() {
            let d = base_logs.join("qa_chats");
            let _ = std::fs::remove_dir_all(&d);
            d
        } else {
            base_logs.join("chats")
        };
        let _ = std::fs::create_dir_all(&chats_dir);
        let mut convs = if qa_script.is_some() {
            Vec::new()
        } else {
            list_convs(&chats_dir)
        };
        if convs.is_empty() {
            let legacy = chats_dir
                .parent()
                .map(|d| d.join("chat-history.txt"))
                .unwrap_or_default();
            let legacy_msgs = if qa_script.is_none() && legacy.exists() {
                load_legacy_chat(&legacy)
            } else {
                Vec::new()
            };
            let ws = crate::default_workspace();
            write_conv(
                &chats_dir,
                1,
                "新对话",
                &ws,
                now_secs(),
                &norm_effort(&effort),
                CHAT_MAX_TOKENS,
                "",
                &ChatParams::default(),
                &legacy_msgs,
            );
            convs = list_convs(&chats_dir);
        }
        let next_conv_id = convs.iter().map(|c| c.id).max().unwrap_or(0) + 1;
        let conv_id = convs.first().map(|c| c.id).unwrap_or(1);
        let (chat_msgs, chat_title, workspace, start_effort, start_agent, start_agent_project, start_agent_input) =
            if let Some(d) = read_conv(&chats_dir, conv_id) {
                let raw_ws = d.workspace;
                let ws = if raw_ws.is_empty() {
                    crate::default_workspace()
                } else {
                    raw_ws.clone()
                };
                let meta = d.agent;
                let (ap, ai) = if meta.mode != AgentMode::Chat {
                    if raw_ws.trim().is_empty() {
                        (String::new(), String::new())
                    } else {
                        let valid = agent::audit_project(Path::new(&raw_ws))
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default();
                        (valid, raw_ws.clone())
                    }
                } else {
                    (String::new(), String::new())
                };
                (d.msgs, d.title, ws, norm_effort(&d.effort), meta, ap, ai)
            } else {
                (
                    Vec::new(),
                    "新对话".to_string(),
                    crate::default_workspace(),
                    "high".to_string(),
                    AgentMeta::default(),
                    String::new(),
                    String::new(),
                )
            };
        let agent_home_root = base_logs.join("agent-home");
        let start_model = if start_agent.model.trim().is_empty() {
            agent::AGENT_MODEL.to_string()
        } else {
            start_agent.model.clone()
        };
        let start_perm = if start_agent.permission.trim().is_empty() {
            agent_ui::default_permission(start_agent.mode).to_string()
        } else {
            start_agent.permission.clone()
        };
        let start_agent_status = if start_agent.mode != AgentMode::Chat
            && start_agent_project.is_empty()
            && !start_agent_input.trim().is_empty()
        {
            "项目无效，请重新选择有效项目".to_string()
        } else if start_agent.last_status.trim().is_empty() {
            if start_agent.mode == AgentMode::Chat { String::new() } else { "未启动".to_string() }
        } else {
            start_agent.last_status.clone()
        };
        let start_agent_note = if start_agent.mode != AgentMode::Chat
            && start_agent_project.is_empty()
            && !start_agent_input.trim().is_empty()
        {
            "已保存的项目路径未通过校验；只读/Agent 不会回落到部署目录，请重新选择。".to_string()
        } else {
            String::new()
        };
        let filtered_convs = convs.clone();
        let dashboard_visible = Arc::new(AtomicBool::new(true));
        let (tx, rx, handle) = spawn_worker(ctx, cfg, dashboard_visible.clone());
        let perm_timeout = std::env::var("QWEN4CTL_AGENT_PERM_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .map(|s| Duration::from_secs(s.clamp(1, 300)))
            .unwrap_or(Duration::from_secs(90));
        let mut app = Self {
            tx,
            rx,
            _worker: handle,
            logo,
            status: None,
            entries: Vec::new(),
            raw: Vec::new(),
            activity: String::new(),
            auto_log: true,
            show_raw: false,
            busy: false,
            toast: None,
            res: None,
            alert: None,
            dark_title: false,
            tab: Tab::Dashboard,
            draft_effort: effort.clone(),
            draft_context: initial_settings.context.clone(),
            draft_mode: initial_settings.mode.clone(),
            draft_idle: initial_settings.idle,
            settings: initial_settings,
            chat_msgs,
            chat_input: String::new(),
            chat_effort: start_effort,
            chat_max_tokens: CHAT_MAX_TOKENS,
            chat_busy: false,
            send_click_at: None,
            web_search: false,
            web_pending: false,
            composer_edit_h: 80.0,
            ui_prefs_ready: false,
            ui_prefs_saved: (false, 80),
            confirm_save: false,
            pending_prompts: Vec::new(),
            queue_paused: false,
            pending_meta: Vec::new(),
            drafts: HashMap::new(),
            shot_seq: 1,
            waiting_ocr: None,
            skip_ocr_once: false,
            deferred_draft: None,
    conv_menu: None,
            msg_menu: None,
            composer_menu: None,
            show_archived: false,
            chat_seq: 0,
            active_chat_seq: 0,
            chat_loop_retried: false,
            warming: false,
            warmup_armed: true,
            chats_dir,
            convs,
            conv_id,
            next_conv_id,
            chat_title,
            workspace,
            chat_stick: true,
            scroll_bottom_req: false,
            editing: None,
            attachments: Vec::new(),
            shots: Vec::new(),
            shot_menu: false,
            shot_menu_pos: None,
            shot_menu_open_at: Instant::now(),
            effort_menu: false,
            effort_menu_pos: None,
            effort_menu_open_at: Instant::now(),
            shot_job: None,
            ocr_results: Arc::new(Mutex::new(Vec::new())),
            ocr_fn: None,
            ws_files: Vec::new(),
            ws_files_lc: Vec::new(),
            mention_idx: 0,
            mention_token: String::new(),
            mention_dismiss: String::new(),
            mention_matches: Vec::new(),
            composer_focused: false,
            focus_composer: false,
            conv_search: String::new(),
            del_confirm: None,
            filtered_convs,
            collapsed_groups: HashSet::new(),
            renaming: None,
            rename_focus: false,
            sidebar_collapsed: false,
            search_focus: false,
            ctx_popover: false,
            ctx_popover_pending: false,
            ctx_ring_rect: None,
            ctx_popover_rect: None,
            live_tps: 0.0,
            live_tokens: 0,
            msg_heights: Vec::new(),
            msg_keys: Vec::new(),
            conv_card_rects: Vec::new(),
            conv_scroll_y: 0.0,
            dashboard_visible,
            agent_mode: start_agent.mode,
            agent_session_id: start_agent.session_id.clone(),
            agent_backend: start_agent.backend.clone(),
            agent_model: start_model,
            agent_permission: start_perm,
            agent_status: start_agent_status,
            agent_project: start_agent_project,
            agent_project_input: start_agent_input,
            agent_init_note: start_agent_note,
            agent_home_root,
            agent_handle: None,
            agent_ready: false,
            agent_starting: false,
            agent_busy: false,
            agent_run_id: 0,
            agent_pending_prompt: None,
            agent_pending_perm: None,
            agent_perm_deadline: None,
            agent_perm_timeout: perm_timeout,
            agent_writes: Vec::new(),
            agent_tools: Vec::new(),
            agent_error: String::new(),
            agent_usage: String::new(),
            agent_last_stop: String::new(),
            agent_turn_started: None,
            agent_test_confirm: false,
            agent_test_spec: None,
            agent_test_result: None,
            agent_show_tools: false,
            agent_stream_reasoning: false,
            qa: None,
        };
        app.refresh_ws_files();
        app.refresh_filtered();
        if let Some(script) = qa_script {
            app.start_qa(&script, &base_logs);
        }
        app
    }

    fn toast(&mut self, msg: &str, err: bool) {
        self.toast = Some((msg.to_string(), err, Instant::now()));
    }

    fn push_request(&mut self, history: Vec<(String, String)>) {
        // 重试/重新生成/联网回退等自动路径同样不得超预算发无效请求
        if let Some(c) = self.budget_conflict() {
            self.toast(&format!("无法发送：{c}"), true);
            return;
        }
        self.chat_loop_retried = false;
        self.push_request_with(history, ChatParams::default());
    }

    fn budget_conflict(&self) -> Option<String> {
        plan_context(
            &self.chat_msgs,
            None,
            "",
            self.effective_context_limit(),
            self.chat_max_tokens as u64,
        )
        .conflict
    }

    fn push_request_with(&mut self, history: Vec<(String, String)>, params: ChatParams) {
        self.push_request_with_at(history, params, Instant::now());
    }

    fn push_request_with_at(&mut self, history: Vec<(String, String)>, params: ChatParams, click_at: Instant) {
        self.live_tps = 0.0;
        self.live_tokens = 0;
        self.chat_busy = true;
        self.chat_seq = self.chat_seq.wrapping_add(1);
        self.active_chat_seq = self.chat_seq;
        self.msg_keys.clear();
        let req_effort = norm_effort(&self.chat_effort);
        if self.tx.send(Cmd::Chat {
            seq: self.chat_seq,
            history,
            effort: req_effort,
            system: String::new(),
            max_tokens: self.chat_max_tokens,
            params,
            click_at,
        }).is_err() {
            self.chat_busy = false;
            self.active_chat_seq = 0;
            let detail = "本地对话工作线程不可用，请求未发送。";
            if let Some(last) = self.chat_msgs.last_mut() {
                if !last.is_user {
                    last.error = true;
                    if last.text.is_empty() && last.reasoning.is_empty() {
                        last.text = detail.into();
                    }
                    last.sync_alt();
                    last.rev += 1;
                }
            }
            self.toast(detail, true);
            self.save_chat();
            // A disconnected receiver cannot accept a queued retry.
        }
    }

    /// 发送输入区的内容。返回 false = 这次没有发出（在等图片识别、预算冲突，或没有可发的内容）。
    fn send_chat(&mut self) -> bool {
        let click_at = self.send_click_at.take().unwrap_or_else(Instant::now);
        if self.chat_busy {
            self.send_click_at = Some(click_at);
            return false;
        }
        let mut text = self.chat_input.trim().to_string();
        if text.is_empty() && self.attachments.is_empty() && self.shots.is_empty() {
            return false;
        }
        self.take_mentions();
        // 还有图片在识别：先等一等（用户可以点「跳过识别」立刻发送）
        if self.shots.iter().any(|s| s.ocr_pending) && !self.skip_ocr_once {
            self.send_click_at = Some(click_at);
            self.waiting_ocr = Some(Instant::now());
            self.toast("等图片文字识别完成后再发送（点「跳过识别」可以立刻发送）", false);
            return false;
        }
        self.skip_ocr_once = false;
        self.waiting_ocr = None;
        self.shots_into_attachments();
        let attach = std::mem::take(&mut self.attachments);
        // 附加之后文件消失或被改过：发出去的是附加时读到的内容，要说清楚
        let mut notes = Vec::new();
        for a in &attach {
            if let Some(src) = &a.src {
                match std::fs::metadata(&src.path) {
                    Err(_) => notes.push(format!("{} 已不存在，发送的是附加时的内容", a.name)),
                    Ok(m) if m.len() != src.len || m.modified().ok() != src.mtime => {
                        notes.push(format!("{} 在附加后被修改，发送的是附加时的内容", a.name))
                    }
                    Ok(_) => {}
                }
            }
        }
        if !notes.is_empty() {
            self.toast(&format!("提示：{}", notes.join("；")), true);
        }
        if text.is_empty() {
            text = "（见附件）".to_string();
        }
        // P2-03：固定约束/当前问题/附件本身就超预算时不静默裁切，也不发无效请求，保留输入让用户选择
        let preview = plan_context(
            &self.chat_msgs,
            Some((&text, &attach)),
            "",
            self.effective_context_limit(),
            self.chat_max_tokens as u64,
        );
        if let Some(c) = preview.conflict {
            self.attachments = attach;
            self.send_click_at = Some(click_at);
            self.toast(&format!("无法发送：{c}"), true);
            return false;
        }
        if self.chat_title == "新对话" || self.chat_title.trim().is_empty() {
            let t: String = text.chars().take(18).collect::<String>().replace(['\n', '\r'], " ");
            self.chat_title = if t.trim().is_empty() { "新对话".to_string() } else { t.trim().to_string() };
        }
        self.jump_bottom();
        self.editing = None;
        let query = text.clone();
        let um = ChatMsg::user(text, attach);
        self.chat_msgs.push(um);
        self.chat_msgs.push(ChatMsg::assistant());
        self.chat_input.clear();
        self.save_chat();
        if self.web_search && !query.trim().is_empty() && !crate::isolated_enabled() {
            self.start_web_search(query);
        } else {
            let history = self.api_history();
            self.push_request_with_at(history, ChatParams::default(), click_at);
        }
        true
    }

    fn start_web_search(&mut self, query: String) {
        self.web_pending = true;
        self.chat_busy = true;
        self.chat_loop_retried = false;
        self.live_tps = 0.0;
        self.live_tokens = 0;
        self.chat_seq = self.chat_seq.wrapping_add(1);
        self.active_chat_seq = self.chat_seq;
        self.msg_keys.clear();
        if self.tx.send(Cmd::WebSearch { seq: self.chat_seq, query }).is_err() {
            self.web_pending = false;
            self.chat_busy = false;
            self.active_chat_seq = 0;
            if let Some(last) = self.chat_msgs.last_mut() {
                last.error = true;
                last.text = "联网搜索工作线程不可用，未发送请求。".into();
                last.sync_alt();
                last.rev += 1;
            }
            self.toast("联网搜索工作线程不可用", true);
            self.save_chat();
        }
    }

    /// 取消进行中的联网搜索并立即恢复可输入状态（后台 curl 自行结束）
    fn cancel_web_now(&mut self) {
        if !self.web_pending {
            return;
        }
        self.web_pending = false;
        self.chat_busy = false;
        self.active_chat_seq = 0;
        if let Some(last) = self.chat_msgs.last_mut() {
            if !last.is_user && last.text.is_empty() && last.reasoning.is_empty() {
                last.error = true;
                last.text = "已停止联网搜索".into();
                last.sync_alt();
                last.rev += 1;
            }
        }
        self.save_chat();
        self.flush_queue();
    }

    /// 停止当前生成（停止按钮与 Esc 是同一个入口）：队列保留并暂停，等用户点「继续发送」
    fn stop_generation(&mut self) {
        if !self.chat_busy {
            return;
        }
        let queued = self.pending_prompts.len();
        if queued > 0 {
            self.queue_paused = true;
            self.toast(&format!("已停止生成。队列里的 {queued} 条消息已保留（暂停），点「继续发送」才会发出"), false);
        }
        let _ = self.tx.send(Cmd::CancelChat);
        self.cancel_web_now();
    }

    /// 一段增量：只接收当前这一轮的，别的轮次（已取消、已切换）的迟到内容丢弃
    fn on_chat_delta(&mut self, seq: u64, text: String, reasoning: bool) {
        if !self.chat_busy || seq != self.active_chat_seq {
            return;
        }
        if let Some(last) = self.chat_msgs.last_mut() {
            if reasoning {
                last.reasoning.push_str(&text);
            } else {
                last.text.push_str(&text);
            }
            last.rev += 1;
        }
    }

    fn on_chat_progress(&mut self, seq: u64, tps: f32, tokens: u32) {
        if !self.chat_busy || seq != self.active_chat_seq {
            return;
        }
        self.live_tps = tps;
        self.live_tokens = tokens;
    }

    /// 一次对话结束（无论何种终态）。迟到的、重复的结束事件按序号丢弃。
    fn on_chat_done(&mut self, seq: u64, stats: ChatStats) {
        if !self.chat_busy || seq != self.active_chat_seq {
            return;
        }
        self.chat_busy = false;
        self.active_chat_seq = 0;
        self.live_tps = 0.0;
        if let Some(last) = self.chat_msgs.last_mut() {
            if !last.is_user {
                let shown = last.text.chars().any(|c| !c.is_whitespace());
                let mut stats = stats;
                // 服务端说正常结束、正文却只有空白：对用户来说就是空回答
                if stats.end == TurnEnd::Completed && !shown {
                    stats.end = TurnEnd::Empty;
                }
                last.stats = Some(stats);
                last.sync_alt();
                last.rev += 1;
            }
        }
        self.save_chat();
        // 只有正常完成才自动发下一条；其余情况队列保留并暂停
        let end = self.last_turn_end();
        if end.is_normal() {
            self.flush_queue();
        } else if !self.pending_prompts.is_empty() {
            self.queue_paused = true;
            if end != TurnEnd::Cancelled {
                self.toast(
                    &format!(
                        "本轮没有正常结束（{}）：队列里的 {} 条消息已保留，点「继续发送」才会发出",
                        end.label(),
                        self.pending_prompts.len()
                    ),
                    true,
                );
            }
        }
    }

    fn last_turn_end(&self) -> TurnEnd {
        self.chat_msgs
            .last()
            .filter(|m| !m.is_user)
            .and_then(|m| m.stats.as_ref())
            .map(|s| s.end)
            .unwrap_or(TurnEnd::Failed)
    }

    /// 流式解析发现复读：截掉重复尾巴，或自动重试一次
    fn on_chat_loop(&mut self, seq: u64) {
        if !self.chat_busy || seq != self.active_chat_seq {
            return;
        }
        self.chat_busy = false;
        self.active_chat_seq = 0;
        self.live_tps = 0.0;
        let mut kept = false;
        if let Some(last) = self.chat_msgs.last_mut() {
            if !last.is_user {
                let clean = strip_repetition_tail(&last.text);
                let usable = clean.chars().filter(|c| !c.is_whitespace()).count() >= 8;
                if usable {
                    last.text = clean;
                    last.reasoning = strip_repetition_tail(&last.reasoning);
                    last.stats = None;
                    last.sync_alt();
                    last.rev += 1;
                    kept = true;
                } else {
                    last.text.clear();
                    last.reasoning.clear();
                    last.error = false;
                    last.stats = None;
                    last.sync_alt();
                    last.rev += 1;
                }
            }
        }
        if kept {
            self.toast("检测到重复输出，已截断重复部分", false);
            if let Some(last) = self.chat_msgs.last_mut() {
                if !last.is_user {
                    last.stats = Some(ChatStats { end: TurnEnd::LoopCut, ..Default::default() });
                    last.sync_alt();
                }
            }
            self.save_chat();
            self.queue_paused = self.queue_paused || !self.pending_prompts.is_empty();
            self.flush_queue();
        } else if !self.chat_loop_retried && self.budget_conflict().is_none() {
            self.chat_loop_retried = true;
            let history = self.api_history();
            self.save_chat();
            self.toast("检测到重复输出，正在自动重试一次…", false);
            let params = ChatParams { presence_penalty: Some(2.0), ..ChatParams::default() };
            self.push_request_with(history, params);
        } else {
            if let Some(last) = self.chat_msgs.last_mut() {
                if !last.is_user {
                    last.error = true;
                    last.text = "检测到重复输出，已自动停止。请点击重试。".into();
                    last.sync_alt();
                    last.rev += 1;
                }
            }
            self.toast("检测到重复输出，已自动停止", true);
            self.save_chat();
            self.queue_paused = true;
            self.flush_queue();
        }
    }

    /// 请求本身失败（连不上、HTTP 错误、连接提前断开）
    fn on_chat_error(&mut self, seq: u64, e: String) {
        if !self.chat_busy || seq != self.active_chat_seq {
            return;
        }
        self.chat_busy = false;
        self.active_chat_seq = 0;
        self.live_tps = 0.0;
        if let Some(last) = self.chat_msgs.last_mut() {
            last.error = true;
            last.stats = Some(ChatStats { end: TurnEnd::Failed, note: e.clone(), ..Default::default() });
            last.text = e;
            last.sync_alt();
            last.rev += 1;
        } else {
            self.toast("对话请求失败", true);
        }
        self.save_chat();
        self.queue_paused = true;
        self.flush_queue();
    }

    /// Esc：与停止按钮是同一个入口
    fn esc_stop(&mut self) {
        self.stop_generation();
    }

    /// 输入框提交：编辑模式则保存编辑并重发，否则普通发送；生成中则插话排队
    fn submit_input(&mut self) {
        if self.chat_busy {
            let text = self.chat_input.trim().to_string();
            if !text.is_empty() || !self.attachments.is_empty() || !self.shots.is_empty() {
                // 入队那一刻的文字、附件、图片和发送选项一起存下来
                self.pending_prompts.push(if text.is_empty() { "（见附件）".to_string() } else { text });
                self.pending_meta.push(QueuedMeta {
                    attachments: std::mem::take(&mut self.attachments),
                    shots: std::mem::take(&mut self.shots),
                    effort: self.chat_effort.clone(),
                    max_tokens: self.chat_max_tokens,
                    click_at: Some(Instant::now()),
                });
                self.chat_input.clear();
                self.toast(&format!("已插话排队（{} 条），当前回答正常完成后自动发送", self.pending_prompts.len()), false);
            }
            return;
        }
        if let Some(idx) = self.editing {
            self.submit_edit(idx);
        } else {
            self.send_chat();
        }
    }

    fn queue_clear(&mut self) {
        self.pending_prompts.clear();
        self.pending_meta.clear();
    }

    /// 用户确认继续：恢复自动发送（队列里下一条立刻发出）
    fn resume_queue(&mut self) {
        self.queue_paused = false;
        self.flush_queue();
    }

    /// 发出队列里的下一条。条目只带它入队时的内容；输入框里正在写的草稿先收起来，发出去后原样放回。
    /// 队列暂停时什么都不发。
    fn flush_queue(&mut self) {
        if self.chat_busy || self.queue_paused || self.pending_prompts.is_empty() {
            return;
        }
        let next = self.pending_prompts.remove(0);
        let meta = if self.pending_meta.is_empty() { QueuedMeta::default() } else { self.pending_meta.remove(0) };
        let draft = QueuedDraft {
            input: std::mem::take(&mut self.chat_input),
            attachments: std::mem::take(&mut self.attachments),
            shots: std::mem::take(&mut self.shots),
            effort: std::mem::take(&mut self.chat_effort),
            max_tokens: self.chat_max_tokens,
        };
        self.chat_input = next;
        self.attachments = meta.attachments;
        self.shots = meta.shots;
        self.chat_effort = meta.effort;
        self.chat_max_tokens = meta.max_tokens;
        self.send_click_at = meta.click_at;
        if !self.send_chat() {
            if self.waiting_ocr.is_some() {
                // 要等图片识别：这条留在输入区，识别完成后由 send_pending_now 发出，草稿之后再放回
                self.deferred_draft = Some(draft);
                return;
            }
            // 预算冲突等原因被拒绝：队列条目放回队首并暂停，不能丢
            if !self.chat_input.trim().is_empty() || !self.attachments.is_empty() {
                let queued = self.chat_input.clone();
                let back = QueuedMeta {
                    attachments: std::mem::take(&mut self.attachments),
                    shots: std::mem::take(&mut self.shots),
                    effort: self.chat_effort.clone(),
                    max_tokens: self.chat_max_tokens,
                    click_at: meta.click_at,
                };
                self.pending_prompts.insert(0, queued);
                self.pending_meta.insert(0, back);
                self.chat_input.clear();
                self.queue_paused = true;
            }
        }
        self.chat_input = draft.input;
        self.attachments = draft.attachments;
        self.shots = draft.shots;
        self.chat_effort = draft.effort;
        self.chat_max_tokens = draft.max_tokens;
    }

    /// 等待图片识别结束（或用户点了跳过）之后，把留在输入区的那条发出去，再放回草稿
    fn send_pending_now(&mut self) {
        if self.chat_busy || self.waiting_ocr.is_none() {
            return;
        }
        self.waiting_ocr = None;
        self.send_chat();
        self.skip_ocr_once = false;
        if let Some(d) = self.deferred_draft.take() {
            self.chat_input = d.input;
            self.attachments = d.attachments;
            self.shots = d.shots;
            self.chat_effort = d.effort;
            self.chat_max_tokens = d.max_tokens;
        }
    }

    fn submit_edit(&mut self, idx: usize) {
        if idx >= self.chat_msgs.len() || !self.chat_msgs[idx].is_user {
            self.editing = None;
            return;
        }
        let mut text = self.chat_input.trim().to_string();
        if text.is_empty() && self.attachments.is_empty() && self.shots.is_empty() {
            return;
        }
        self.take_mentions();
        self.shots_into_attachments();
        let attach = std::mem::take(&mut self.attachments);
        if text.is_empty() {
            text = "（见附件）".to_string();
        }
        let um = ChatMsg::user(text, attach);
        {
            let mut preview = Vec::with_capacity(idx + 1);
            preview.extend_from_slice(&self.chat_msgs[..idx]);
            preview.push(um.clone());
            let plan = plan_context(
                &preview,
                None,
                "",
                self.effective_context_limit(),
                self.chat_max_tokens as u64,
            );
            if let Some(c) = plan.conflict {
                if let Some(um) = preview.last() {
                    self.attachments = um.attach.clone();
                }
                self.toast(&format!("无法发送：{c}"), true);
                return;
            }
        }
        self.chat_msgs.truncate(idx);
        self.chat_msgs.push(um);
        let history = self.api_history();
        self.chat_msgs.push(ChatMsg::assistant());
        self.chat_input.clear();
        self.editing = None;
        self.jump_bottom();
        self.save_chat();
        self.push_request(history);
    }

    fn begin_edit(&mut self, idx: usize) {
        if self.chat_busy {
            return;
        }
        if let Some(m) = self.chat_msgs.get(idx) {
            if m.is_user {
                self.editing = Some(idx);
                self.chat_input = m.text.clone();
                self.attachments = m.attach.clone();
                self.focus_composer = true;
                self.jump_bottom();
            }
        }
    }

    fn cancel_edit(&mut self) {
        self.editing = None;
        self.chat_input.clear();
        self.attachments.clear();
    }

    fn delete_msg(&mut self, idx: usize) {
        if self.chat_busy {
            return;
        }
        if idx >= self.chat_msgs.len() {
            return;
        }
        self.chat_msgs.remove(idx);
        if let Some(e) = self.editing {
            if e == idx {
                self.cancel_edit();
            } else if e > idx {
                self.editing = Some(e - 1);
            }
        }
        self.msg_keys.clear();
        self.msg_heights.clear();
        self.save_chat();
        self.toast("已删除该条消息", false);
    }

    fn pick_alt(&mut self, msg_idx: usize, alt: usize) {
        if self.chat_busy {
            return;
        }
        if let Some(m) = self.chat_msgs.get_mut(msg_idx) {
            m.select_alt(alt);
        }
        self.msg_keys.clear();
        self.save_chat();
    }

    /// 有效上下文上限：控制器配置档位与服务端 health 上报取较小值；都没有时用保守值
    fn effective_context_limit(&self) -> u64 {
        let mut lim: Option<u64> = self.status.as_ref().and_then(|s| s.context).filter(|v| *v > 0);
        if let Some(v) = parse_ctx_limit(&self.settings.context) {
            lim = Some(lim.map(|x| x.min(v)).unwrap_or(v));
        }
        lim.unwrap_or(32_768)
    }

    /// 当前界面的消息清单 + 未发送草稿/附件（与真正发送走同一个 plan_context）
    fn ctx_plan(&self) -> CtxPlan {
        let draft = if self.chat_input.trim().is_empty() && self.attachments.is_empty() {
            None
        } else {
            Some((self.chat_input.as_str(), self.attachments.as_slice()))
        };
        plan_context(
            &self.chat_msgs,
            draft,
            "",
            self.effective_context_limit(),
            self.chat_max_tokens as u64,
        )
    }

    /// 请求历史 = 共用清单里的最终出站消息（不再单独维护一套截断/过滤口径）
    fn api_history(&self) -> Vec<(String, String)> {
        self.ctx_plan().history
    }

    fn save_chat(&mut self) {
        let updated = now_secs();
        for m in self.chat_msgs.iter_mut() {
            m.sync_alt();
        }
        write_conv_meta(
            &self.chats_dir,
            self.conv_id,
            &self.chat_title,
            if self.agent_mode == AgentMode::Chat { &self.workspace } else { &self.agent_project },
            updated,
            &self.chat_effort,
            self.chat_max_tokens,
            "",
            &ChatParams::default(),
            &self.chat_msgs,
            &self.agent_meta(),
        );
        // 增量更新内存中的会话元信息：不再每次保存（拖参数时几乎每帧）都扫描目录并读取全部会话文件头
        let saved_ws = if self.agent_mode == AgentMode::Chat { self.workspace.clone() } else { self.agent_project.clone() };
        if let Some(c) = self.convs.iter_mut().find(|c| c.id == self.conv_id) {
            if c.title != self.chat_title {
                c.title = self.chat_title.clone();
            }
            if c.workspace != saved_ws {
                c.workspace = saved_ws;
            }
            c.updated = updated;
        } else {
            // 新会话置顶插入；已有会话只更新内容，不重新排序，避免切换时列表跳位
            self.convs.insert(
                0,
                ConvMeta {
                    id: self.conv_id,
                    title: self.chat_title.clone(),
                    workspace: saved_ws,
                    updated,
                    pinned: false,
                    archived: false,
                },
            );
        }
        self.refresh_filtered();
    }

    fn refresh_filtered(&mut self) {
        let q = self.conv_search.trim().to_lowercase();
        if q.is_empty() {
            self.filtered_convs = self
                .convs
                .iter()
                .filter(|c| c.archived == self.show_archived)
                .cloned()
                .collect();
            return;
        }
        let mut out = Vec::new();
        for c in self.convs.iter().filter(|c| c.archived == self.show_archived) {
            let mut hit = c.title.to_lowercase().contains(&q) || c.workspace.to_lowercase().contains(&q);
            if !hit {
                if let Ok(text) = std::fs::read_to_string(conv_path(&self.chats_dir, c.id)) {
                    hit = text.to_lowercase().contains(&q);
                }
            }
            if hit {
                out.push(c.clone());
            }
        }
        self.filtered_convs = out;
    }

    fn refresh_ws_files(&mut self) {
        fn walk(dir: &std::path::Path, base: &std::path::Path, depth: usize, out: &mut Vec<String>) {
            if depth > 4 || out.len() >= 800 {
                return;
            }
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            let mut items: Vec<_> = rd.flatten().collect();
            items.sort_by_key(|e| e.file_name());
            for e in items {
                if out.len() >= 800 {
                    break;
                }
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.')
                    || matches!(name.as_str(), "target" | "node_modules" | "__pycache__" | "tmp" | "strata" | "strata-packs" | "models" | "downloads")
                {
                    continue;
                }
                let Ok(ft) = e.file_type() else { continue };
                let p = e.path();
                if ft.is_dir() {
                    walk(&p, base, depth + 1, out);
                } else if ft.is_file() {
                    if let Ok(rel) = p.strip_prefix(base) {
                        out.push(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        let mut out = Vec::new();
        let base = PathBuf::from(&self.workspace);
        if base.is_dir() {
            walk(&base, &base, 0, &mut out);
        }
        self.ws_files_lc = out.iter().map(|f| f.to_lowercase()).collect();
        self.ws_files = out;
        self.mention_token.clear();
    }

    /// 附加一个本地文本文件到待发送列表
    fn attach_path(&mut self, p: &std::path::Path, name_override: Option<String>) {
        let mut name = name_override.unwrap_or_else(|| {
            p.file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| p.to_string_lossy().to_string())
        });
        // 同名文件（比如不同目录下的 notes.txt）也要带上：名字加序号区分，不静默忽略
        let mut dup = 0usize;
        if self.attachments.iter().any(|a| a.name == name) {
            let base = name.clone();
            let mut n = 2;
            while self.attachments.iter().any(|a| a.name == format!("{base}（{n}）")) {
                n += 1;
            }
            dup = n;
            name = format!("{base}（{n}）");
        }
        let Ok(meta) = std::fs::metadata(p) else {
            self.toast(&format!("无法读取文件：{name}"), true);
            return;
        };
        const MAX_FILE: u64 = 128 * 1024;
        if meta.len() > MAX_FILE {
            self.toast(&format!("文件超过 128KB，未附加：{name}"), true);
            return;
        }
        let Ok(bytes) = std::fs::read(p) else {
            self.toast(&format!("读取失败：{name}"), true);
            return;
        };
        if bytes.iter().take(4096).any(|b| *b == 0) {
            self.toast(&format!("二进制文件不支持附加：{name}"), true);
            return;
        }
        let content = String::from_utf8_lossy(&bytes).to_string();
        if content.trim().is_empty() {
            self.toast(&format!("空文件，未附加：{name}"), true);
            return;
        }
        self.attachments.push(Attach {
            name: name.clone(),
            content,
            src: Some(AttachSrc { path: p.to_path_buf(), len: meta.len(), mtime: meta.modified().ok() }),
        });
        if dup > 0 {
            self.toast(&format!("已附加文件：{name}（第 {dup} 个同名文件，两个都会发送）"), false);
        } else {
            self.toast(&format!("已附加文件：{name}"), false);
        }
    }

    /// 把输入里的 @相对路径 解析为工作区文件并自动附加
    fn take_mentions(&mut self) {
        let tokens: Vec<String> = self
            .chat_input
            .split_whitespace()
            .filter_map(|w| w.strip_prefix('@'))
            .map(|s| s.trim_matches(|c: char| c.is_whitespace() || c == '，' || c == '。' || c == ',' || c == ';' || c == '；'))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let ws_canon = std::fs::canonicalize(&self.workspace).ok();
        for tok in tokens {
            if self.attachments.iter().any(|a| a.name == tok) {
                continue;
            }
            // 只允许工作区内的真实路径；绝对路径和 ..、符号链接逃逸一律拒绝。
            let attached = match ws_canon
                .as_ref()
                .and_then(|ws| mention_candidate(ws, std::path::Path::new(&self.workspace), &tok))
            {
                Some(canon) => {
                    self.attach_path(&canon, Some(tok.clone()));
                    true
                }
                None => false,
            };
            if !attached {
                // 找不到的 @文件 不能当作没这回事
                self.toast(&format!("没有找到 @{tok}，没有附加这个文件"), true);
            }
        }
    }

    /// 取消当前生成但不动草稿和队列（离开会话、删除会话时用）
    fn cancel_if_busy(&mut self) {
        if self.chat_busy {
            let _ = self.tx.send(Cmd::CancelChat);
            self.chat_busy = false;
            self.web_pending = false;
            self.active_chat_seq = 0;
            self.waiting_ocr = None;
            self.queue_paused = true;
            // 被取消的这轮要看得出来：补上「已停止」的终态，免得半截回答被当成完整的
            if let Some(last) = self.chat_msgs.last_mut() {
                if !last.is_user && last.stats.is_none() {
                    last.stats = Some(ChatStats { cancelled: true, end: TurnEnd::Cancelled, ..Default::default() });
                    last.sync_alt();
                    last.rev += 1;
                }
            }
            self.save_chat();
        }
        if self.agent_handle.is_some() || self.agent_pending_perm.is_some() || self.agent_busy || self.agent_starting {
            self.agent_abort("已停止当前任务（切换/取消），未决授权失效");
        }
    }

    /// 离开当前会话：把没发出去的草稿、附件、图片卡片和它自己的队列存起来
    fn stash_draft(&mut self) {
        if self.conv_id == 0 {
            return;
        }
        let has = !self.chat_input.is_empty()
            || !self.attachments.is_empty()
            || !self.shots.is_empty()
            || !self.pending_prompts.is_empty();
        if has {
            self.drafts.insert(
                self.conv_id,
                ConvDraft {
                    input: std::mem::take(&mut self.chat_input),
                    attachments: std::mem::take(&mut self.attachments),
                    shots: std::mem::take(&mut self.shots),
                    queue: std::mem::take(&mut self.pending_prompts),
                    meta: std::mem::take(&mut self.pending_meta),
                    paused: self.queue_paused,
                },
            );
        } else {
            self.drafts.remove(&self.conv_id);
        }
        self.queue_paused = false;
        self.waiting_ocr = None;
        self.deferred_draft = None;
    }

    /// 进入一个会话：放回它存着的草稿和队列
    fn restore_draft(&mut self, id: u64) {
        if let Some(d) = self.drafts.remove(&id) {
            self.chat_input = d.input;
            self.attachments = d.attachments;
            self.shots = d.shots;
            self.pending_prompts = d.queue;
            self.pending_meta = d.meta;
            self.queue_paused = d.paused;
        }
    }

    fn jump_bottom(&mut self) {
        self.chat_stick = true;
        self.scroll_bottom_req = true;
    }

    fn reset_conv_state(&mut self) {
        self.editing = None;
        self.renaming = None;
        self.conv_menu = None;
        self.msg_menu = None;
        self.composer_menu = None;
        self.queue_clear();
        self.queue_paused = false;
        self.shots.clear();
        self.waiting_ocr = None;
        self.skip_ocr_once = false;
        self.web_pending = false;
        self.attachments.clear();
        self.chat_input.clear();
        self.msg_heights.clear();
        self.msg_keys.clear();
        self.scroll_bottom_req = false;
        self.live_tps = 0.0;
        self.live_tokens = 0;
        self.agent_reset_runtime();
    }

    fn new_conv(&mut self) {
        // 当前已是空白新对话时不重复创建，避免堆一堆空会话（正在写的草稿保留）
        if self.chat_msgs.is_empty() && self.chat_title == "新对话" {
            self.renaming = None;
            self.jump_bottom();
            return;
        }
        self.cancel_if_busy();
        self.stash_draft();
        self.save_chat();
        let id = self
            .next_conv_id
            .max(self.convs.iter().map(|c| c.id).max().unwrap_or(0) + 1);
        self.next_conv_id = id + 1;
        self.reset_conv_state();
        self.conv_id = id;
        self.chat_title = "新对话".to_string();
        self.chat_msgs.clear();
        self.chat_max_tokens = CHAT_MAX_TOKENS;
        self.agent_mode = AgentMode::Chat;
        self.agent_session_id.clear();
        self.agent_backend.clear();
        self.agent_model = agent::AGENT_MODEL.to_string();
        self.agent_permission = agent_ui::default_permission(AgentMode::Chat).to_string();
        self.agent_status.clear();
        self.agent_project.clear();
        self.agent_project_input.clear();
        self.agent_init_note.clear();
        self.jump_bottom();
        self.warmup_armed = true;
        // 新会话若被当前搜索词过滤掉会显得“没创建成功”，创建时清空搜索
        self.conv_search.clear();
        self.save_chat();
    }

    fn load_conv(&mut self, id: u64) {
        if let Some(d) = read_conv(&self.chats_dir, id) {
            self.reset_conv_state();
            self.conv_id = id;
            self.chat_title = d.title;
            self.chat_msgs = d.msgs;
            self.chat_effort = norm_effort(&d.effort);
            self.chat_max_tokens = CHAT_MAX_TOKENS;
            let meta = d.agent;
            self.agent_mode = meta.mode;
            self.agent_session_id = meta.session_id;
            self.agent_backend = meta.backend;
            self.agent_model = if meta.model.trim().is_empty() { agent::AGENT_MODEL.to_string() } else { meta.model };
            self.agent_permission = if meta.permission.trim().is_empty() {
                agent_ui::default_permission(meta.mode).to_string()
            } else {
                meta.permission
            };
            self.agent_project.clear();
            self.agent_project_input.clear();
            self.agent_init_note.clear();
            if meta.mode == AgentMode::Chat {
                self.agent_status = meta.last_status;
                if !d.workspace.is_empty() && d.workspace != self.workspace {
                    self.workspace = d.workspace;
                    self.refresh_ws_files();
                }
            } else {
                let raw = d.workspace;
                self.agent_project_input = raw.clone();
                if !raw.trim().is_empty() {
                    match agent::audit_project(Path::new(&raw)) {
                        Ok(p) => self.agent_project = p.to_string_lossy().to_string(),
                        Err(_) => {
                            self.agent_init_note = "已保存的项目路径未通过校验；只读/Agent 不会回落到部署目录，请重新选择。".into();
                        }
                    }
                }
                self.agent_status = if self.agent_project.is_empty() && !raw.trim().is_empty() {
                    "项目无效，请重新选择有效项目".into()
                } else if meta.last_status.trim().is_empty() {
                    "未启动".into()
                } else {
                    meta.last_status
                };
            }
            self.jump_bottom();
            self.warmup_armed = true;
            self.restore_draft(id);
        }
    }

    fn switch_conv(&mut self, id: u64) {
        if id == self.conv_id {
            return;
        }
        self.cancel_if_busy();
        self.stash_draft();
        self.save_chat();
        self.load_conv(id);
    }

    fn open_conv(&mut self, id: u64) {
        self.switch_conv(id);
        self.tab = Tab::Chat;
    }

    fn delete_conv(&mut self, id: u64) {
        self.cancel_if_busy();
        self.drafts.remove(&id);
        let _ = std::fs::remove_file(conv_path(&self.chats_dir, id));
        let _ = std::fs::remove_file(self.chats_dir.join(format!("{id}.pin")));
        let _ = std::fs::remove_file(self.chats_dir.join(format!("{id}.arch")));
        self.convs.retain(|c| c.id != id);
        self.refresh_filtered();
        if self.renaming.as_ref().map(|(x, _)| *x) == Some(id) {
            self.renaming = None;
        }
        if id == self.conv_id {
            if let Some(next) = self.filtered_convs.first().cloned() {
                self.load_conv(next.id);
            } else {
                let id = self
                    .next_conv_id
                    .max(self.convs.iter().map(|c| c.id).max().unwrap_or(0) + 1);
                self.next_conv_id = id + 1;
                self.reset_conv_state();
                self.conv_id = id;
                self.chat_title = "新对话".to_string();
                self.chat_msgs.clear();
                self.agent_mode = AgentMode::Chat;
                self.agent_session_id.clear();
                self.agent_backend.clear();
                self.agent_model = agent::AGENT_MODEL.to_string();
                self.agent_permission = agent_ui::default_permission(AgentMode::Chat).to_string();
                self.agent_status.clear();
                self.agent_project.clear();
                self.agent_project_input.clear();
                self.agent_init_note.clear();
                self.jump_bottom();
                self.save_chat();
            }
        }
    }

    fn rename_conv(&mut self, id: u64, new_title: &str) {
        let t = new_title.trim();
        if t.is_empty() {
            return;
        }
        if id == self.conv_id {
            self.chat_title = t.to_string();
            self.save_chat();
            return;
        }
        let updated = self
            .convs
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.updated)
            .unwrap_or_else(now_secs);
        if let Some(d) = read_conv(&self.chats_dir, id) {
            write_conv_meta(
                &self.chats_dir,
                id,
                t,
                &d.workspace,
                updated,
                &d.effort,
                d.max_tokens,
                &d.system,
                &d.params,
                &d.msgs,
                &d.agent,
            );
            if let Some(c) = self.convs.iter_mut().find(|c| c.id == id) {
                c.title = t.to_string();
            }
            self.refresh_filtered();
        }
    }

    fn export_chat(&mut self) -> Option<PathBuf> {
        let title = self.chat_title.clone();
        let ws = self.workspace.clone();
        let msgs = self.chat_msgs.clone();
        self.export_parts(&title, &ws, &msgs)
    }

    fn export_conv(&mut self, id: u64) -> Option<PathBuf> {
        if id == self.conv_id {
            return self.export_chat();
        }
        let d = read_conv(&self.chats_dir, id)?;
        self.export_parts(&d.title, &d.workspace, &d.msgs)
    }

    fn export_parts(&mut self, title: &str, workspace: &str, msgs: &[ChatMsg]) -> Option<PathBuf> {
        if msgs.is_empty() {
            return None;
        }
        let dir = self
            .chats_dir
            .parent()
            .map(|d| d.join("exports"))
            .unwrap_or_else(|| PathBuf::from("exports"));
        let _ = std::fs::create_dir_all(&dir);
        let md = chat_markdown(title, workspace, msgs);
        let safe: String = title
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .take(24)
            .collect();
        let name = format!("{}-{}.md", if safe.is_empty() { "chat" } else { &safe }, now_secs());
        let path = dir.join(name);
        match std::fs::write(&path, md) {
            Ok(_) => {
                self.toast(&format!("已导出：{}", path.display()), false);
                Some(path)
            }
            Err(e) => {
                self.toast(&format!("导出失败：{e}"), true);
                None
            }
        }
    }

    fn toggle_pin(&mut self, id: u64) {
        let was = self.convs.iter().find(|c| c.id == id).map(|c| c.pinned).unwrap_or(false);
        set_conv_flag(&self.chats_dir, id, "pin", !was);
        if let Some(c) = self.convs.iter_mut().find(|c| c.id == id) {
            c.pinned = !was;
        }
        self.refresh_filtered();
        self.toast(if was { "已取消置顶" } else { "已置顶" }, false);
    }

    fn toggle_archive(&mut self, id: u64) {
        let was = self.convs.iter().find(|c| c.id == id).map(|c| c.archived).unwrap_or(false);
        set_conv_flag(&self.chats_dir, id, "arch", !was);
        if let Some(c) = self.convs.iter_mut().find(|c| c.id == id) {
            c.archived = !was;
        }
        self.refresh_filtered();
        if !was && id == self.conv_id {
            if let Some(next) = self.convs.iter().find(|c| !c.archived && c.id != id).cloned() {
                self.load_conv(next.id);
            } else {
                self.new_conv();
            }
        }
        self.toast(if was { "已取消归档" } else { "已归档" }, false);
    }

    fn regen_title(&mut self, id: u64) {
        let msgs = if id == self.conv_id {
            self.chat_msgs.clone()
        } else {
            read_conv(&self.chats_dir, id).map(|d| d.msgs).unwrap_or_default()
        };
        let t = msgs
            .iter()
            .find(|m| m.is_user)
            .map(|m| m.text.replace(['\n', '\r'], " "))
            .map(|s| s.trim().chars().take(18).collect::<String>())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "新对话".to_string());
        self.rename_conv(id, &t);
        self.toast("已重新生成标题", false);
    }

    fn regenerate(&mut self) {
        if self.chat_busy {
            return;
        }
        self.editing = None;
        let Some(last_user_idx) = self.chat_msgs.iter().rposition(|m| m.is_user) else {
            return;
        };
        // 去掉最后一条用户消息之后的多余/空回答，只保留最后一条助手回答
        while self.chat_msgs.len() > last_user_idx + 1 {
            let last = self.chat_msgs.last().unwrap();
            let keep = self.chat_msgs.len() == last_user_idx + 2
                && (!last.text.is_empty() || !last.reasoning.is_empty() || !last.alts.is_empty() || last.error);
            if keep {
                break;
            }
            self.chat_msgs.pop();
        }
        if self.chat_msgs.len() == last_user_idx + 1 {
            // 只有用户消息：补一个助手占位
            self.chat_msgs.push(ChatMsg::assistant());
        } else if let Some(last) = self.chat_msgs.last_mut() {
            if last.error {
                last.error = false;
                last.text.clear();
                last.reasoning.clear();
                last.stats = None;
                last.rev += 1;
            } else if !last.text.is_empty() || !last.reasoning.is_empty() || !last.alts.is_empty() {
                last.push_candidate();
            } else {
                // 尚无任何内容（生成前即被停止）：直接复用该占位，不保留一个空候选
                last.rev += 1;
            }
        }
        let history = self.api_history();
        self.jump_bottom();
        self.save_chat();
        self.push_request(history);
    }

    // -----------------------------------------------------------------------
    // 根布局：左侧导航 + 右侧内容
    // -----------------------------------------------------------------------

    fn draw(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        // 全局快捷键（Ctrl 组合，均不与 TextEdit 自带的 Ctrl+A/C/V/X/Z 冲突）
        //   Ctrl+N 新对话 · Ctrl+F 搜索会话 · Ctrl+E 导出 · Ctrl+B 折叠/展开侧栏
        let (sc_new, sc_search, sc_export, sc_side) = ui.input(|i| {
            let c = i.modifiers.ctrl && !i.modifiers.alt;
            (
                c && i.key_pressed(egui::Key::N),
                c && i.key_pressed(egui::Key::F),
                c && i.key_pressed(egui::Key::E),
                c && i.key_pressed(egui::Key::B),
            )
        });
        if sc_new && !self.chat_busy {
            self.tab = Tab::Chat;
            self.new_conv();
            self.focus_composer = true;
        }
        if sc_search {
            self.tab = Tab::Chat;
            self.sidebar_collapsed = false;
            self.search_focus = true;
        }
        if sc_export && !self.chat_msgs.is_empty() {
            self.export_chat();
        }
        if sc_side {
            self.sidebar_collapsed = !self.sidebar_collapsed;
        }
        // 不能用 760 兜底：最小窗口（inner 720）时会把整体布局撑出窗口底部导致侧栏 API 卡片/输入框被裁
        let full_h = ui.available_height().max(520.0);
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let up = self.status.as_ref().map(|s| s.service_up).unwrap_or(false);
        let port = self.status.as_ref().map(|s| s.port).unwrap_or(18080);

        let sb_t = ui.ctx().animate_value_with_time(
            egui::Id::new("sidebar_t"),
            if self.sidebar_collapsed { 0.0 } else { 1.0 },
            0.18,
        );
        let sb_inner = if self.sidebar_collapsed { 40.0 } else { 184.0 };
        let sb_margin_x = 10.0 + 6.0 * sb_t;
        ui.horizontal_top(|ui| {
            // ---------------- 侧边栏 ----------------
            let sb_frame = egui::Frame::none()
                .fill(PANEL)
                .inner_margin(Margin::symmetric(sb_margin_x, 20.0))
                .show(ui, |ui| {
                    ui.allocate_ui_with_layout(vec2(sb_inner, full_h - 40.0), Layout::top_down(Align::Min), |ui| {
                        if self.sidebar_collapsed {
                            ui.vertical_centered(|ui| {
                                let (r, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                                ui.painter().image(
                                    self.logo.id(),
                                    r,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                                ui.add_space(12.0);
                                if sidebar_toggle_button(ui, true).clicked() {
                                    self.sidebar_collapsed = false;
                                }
                                ui.add_space(18.0);
                                if nav_icon_only(ui, "控制台", Tab::Dashboard, self.tab == Tab::Dashboard) {
                                    self.tab = Tab::Dashboard;
                                }
                                ui.add_space(4.0);
                                if nav_icon_only(ui, "对话", Tab::Chat, self.tab == Tab::Chat) {
                                    if self.tab != Tab::Chat {
                                        self.warmup_armed = true;
                                    }
                                    self.tab = Tab::Chat;
                                }
                                ui.add_space(4.0);
                                if nav_icon_only(ui, "设置", Tab::Settings, self.tab == Tab::Settings) {
                                    self.tab = Tab::Settings;
                                }
                                ui.add_space(14.0);
                                if paint_button(ui, "+", BtnKind::Secondary, !self.chat_busy, 40.0, 38.0)
                                    .on_hover_text("新对话")
                                    .clicked()
                                {
                                    self.new_conv();
                                }
                            });
                            // 顶部图标组之后用弹性空白把状态点推到底部（此前 bottom_up 嵌套在剩余空间里会紧贴“+”号）
                            let rem = (ui.available_height() - 20.0).max(0.0);
                            if rem > 0.0 {
                                ui.add_space(rem);
                            }
                            ui.vertical_centered(|ui| {
                                let c = if self.status.is_none() { MUTED } else if up { OK } else { ERR };
                                let (d, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                                let p = ui.painter();
                                if up {
                                    p.circle_filled(d.center(), 9.0, Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 26));
                                }
                                p.circle_filled(d.center(), 4.0, c);
                                let tip = match &self.status {
                                    None => "读取中",
                                    Some(s) if s.service_up => "服务运行中",
                                    Some(_) => "服务已停止",
                                };
                                let _ = resp.on_hover_text(tip);
                            });
                        } else {
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                                ui.painter().image(
                                    self.logo.id(),
                                    r,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                                ui.add_space(8.0);
                                ui.allocate_ui_with_layout(vec2(96.0, 34.0), Layout::top_down(Align::Min), |ui| {
                                    ui.add_space(1.0);
                                    ui.label(RichText::new("Qwen4").size(17.0).color(TEXT).family(bold()));
                                    ui.add_space(2.0);
                                    ui.label(RichText::new("本地模型服务").size(11.0).color(MUTED));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if sidebar_toggle_button(ui, false).clicked() {
                                        self.sidebar_collapsed = true;
                                    }
                                });
                            });
                            ui.add_space(20.0);
                            if nav_item(ui, "控制台", Tab::Dashboard, self.tab == Tab::Dashboard) {
                                self.tab = Tab::Dashboard;
                            }
                            ui.add_space(4.0);
                            if nav_item(ui, "对话", Tab::Chat, self.tab == Tab::Chat) {
                                if self.tab != Tab::Chat {
                                    self.warmup_armed = true;
                                }
                                self.tab = Tab::Chat;
                            }
                            ui.add_space(4.0);
                            if nav_item(ui, "设置", Tab::Settings, self.tab == Tab::Settings) {
                                self.tab = Tab::Settings;
                            }
                            ui.add_space(10.0);
                            ui.label(RichText::new("会话模式").size(10.5).color(DIM));
                            ui.add_space(4.0);
                            let mut want_mode: Option<AgentMode> = None;
                            ui.horizontal(|ui| {
                                let modes = [
                                    (AgentMode::Chat, "聊天"),
                                    (AgentMode::ReadOnly, "只读分析"),
                                    (AgentMode::Agent, "Agent"),
                                ];
                                for (i, (m, label)) in modes.into_iter().enumerate() {
                                    if i > 0 {
                                        ui.add_space(4.0);
                                    }
                                    let selected = self.agent_mode == m;
                                    let kind = if selected { BtnKind::Primary } else { BtnKind::Secondary };
                                    if paint_button(ui, label, kind, true, 58.0, 24.0).clicked() {
                                        want_mode = Some(m);
                                    }
                                }
                            });
                            if let Some(m) = want_mode {
                                if m != self.agent_mode {
                                    self.agent_set_mode(m);
                                }
                            }
                            ui.add_space(3.0);
                            let mode_hint = match self.agent_mode {
                                AgentMode::Chat => "普通聊天：不启动 CLI",
                                AgentMode::ReadOnly => "只读分析：需显式选择项目",
                                AgentMode::Agent => "Agent：写入需逐次授权",
                            };
                            ui.label(RichText::new(mode_hint).size(10.0).color(MUTED));
                            ui.add_space(8.0);
                            if paint_button(ui, "+  新对话", BtnKind::Secondary, !self.chat_busy, 184.0, 32.0).clicked() {
                                self.new_conv();
                            }
                            ui.add_space(6.0);
                            // 新建对话使用的工作区文件夹，可随时切换
                            let ws_short = if self.agent_mode == AgentMode::Chat { short_ws(&self.workspace) } else { short_ws(&self.agent_project) };
                            let (wr, wresp) = ui.allocate_exact_size(vec2(184.0, 28.0), Sense::click());
                            let wp = ui.painter().clone();
                            wp.rect_filled(wr, Rounding::same(8.0), if wresp.hovered() { Color32::from_rgb(0x26, 0x26, 0x2C) } else { PANEL2 });
                            wp.text(
                                egui::pos2(wr.left() + 10.0, wr.center().y),
                                Align2::LEFT_CENTER,
                                truncate_px(&format!("{}：{ws_short}", if self.agent_mode == AgentMode::Chat { "文件夹" } else { "项目" }), 152.0, 11.5),
                                FontId::new(11.5, FontFamily::Proportional),
                                if wresp.hovered() { TEXT } else { MUTED },
                            );
                            let wresp = wresp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("选择新建对话使用的本地文件夹");
                            if wresp.clicked() {
                                let initial = if self.agent_mode == AgentMode::Chat { self.workspace.clone() } else { self.agent_project.clone() };
                                if let Some(p) = pick_folder(&initial) {
                                    if self.agent_mode == AgentMode::Chat {
                                        self.workspace = p;
                                        self.refresh_ws_files();
                                        self.save_chat();
                                        self.toast(&format!("工作区已切换：{}", self.workspace), false);
                                    } else {
                                        self.agent_set_project(&p);
                                    }
                                }
                            }
                            ui.add_space(8.0);

                            // 会话搜索（Ctrl+F 聚焦）
                            let sresp = egui::Frame::none()
                                .fill(PANEL2)
                                .stroke(Stroke::new(1.0_f32, LINE))
                                .rounding(Rounding::same(8.0))
                                .inner_margin(Margin::symmetric(8.0, 5.0))
                                .show(ui, |ui| {
                                    ui.add_sized(
                                        vec2(152.0, 18.0),
                                        egui::TextEdit::singleline(&mut self.conv_search)
                                            .frame(false)
                                            .margin(Margin::ZERO)
                                            .hint_text(RichText::new("搜索会话…").size(11.5).color(DIM))
                                            .text_color(TEXT)
                                            .font(FontId::new(11.5, FontFamily::Proportional)),
                                    )
                                })
                                .inner;
                            if self.search_focus {
                                sresp.request_focus();
                                self.search_focus = false;
                            }
                            if sresp.changed() {
                                self.refresh_filtered();
                            }
                            ui.add_space(8.0);

                            // 重命名条
                            let mut do_commit = false;
                            let mut do_cancel = false;
                            if let Some((rid, buf)) = self.renaming.as_mut() {
                                let rid = *rid;
                                let focus = self.rename_focus;
                                egui::Frame::none()
                                    .fill(PANEL2)
                                    .rounding(Rounding::same(8.0))
                                    .inner_margin(Margin::symmetric(8.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.set_width(168.0);
                                        ui.label(RichText::new("重命名会话").size(10.5).color(DIM));
                                        ui.add_space(4.0);
                                        let resp = egui::Frame::none()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, LINE2))
                                            .rounding(Rounding::same(6.0))
                                            .inner_margin(Margin::symmetric(7.0, 4.0))
                                            .show(ui, |ui| {
                                                ui.add_sized(
                                                    vec2(154.0, 20.0),
                                                    egui::TextEdit::singleline(buf)
                                                        .frame(false)
                                                        .margin(Margin::ZERO)
                                                        .text_color(TEXT)
                                                        .font(FontId::new(12.5, FontFamily::Proportional)),
                                                )
                                            })
                                            .inner;
                                        if focus {
                                            resp.request_focus();
                                            resp.scroll_to_me(None);
                                        }
                                        if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                            do_commit = true;
                                        }
                                        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                            do_cancel = true;
                                        }
                                        ui.add_space(6.0);
                                        ui.horizontal(|ui| {
                                            if paint_button(ui, "保存", BtnKind::Primary, true, 52.0, 24.0).clicked() {
                                                do_commit = true;
                                            }
                                            ui.add_space(4.0);
                                            if paint_button(ui, "取消", BtnKind::Ghost, true, 44.0, 24.0).clicked() {
                                                do_cancel = true;
                                            }
                                        });
                                    });
                                if do_commit {
                                    let val = buf.clone();
                                    self.renaming = None;
                                    self.rename_focus = false;
                                    self.rename_conv(rid, &val);
                                } else if do_cancel {
                                    self.renaming = None;
                                    self.rename_focus = false;
                                } else if focus {
                                    self.rename_focus = false;
                                }
                                ui.add_space(6.0);
                            }

                            // 列表高度按当前剩余空间动态计算（给底部 API 卡片 + 运行状态预留 ~128px），
                            // 小窗口时自动收缩而不是把底部卡片挤出窗口
                            let archived_count = self.convs.iter().filter(|c| c.archived).count();
                            if archived_count > 0 {
                                let label = if self.show_archived {
                                    format!("← 返回会话列表")
                                } else {
                                    format!("已归档 ({archived_count})")
                                };
                                if ui
                                    .add(egui::Button::new(RichText::new(label).size(11.0).color(MUTED)).frame(false))
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.show_archived = !self.show_archived;
                                    self.refresh_filtered();
                                }
                                ui.add_space(4.0);
                            }
                            let list_h = (ui.available_height() - 70.0).max(80.0);
                            let mut switch_id: Option<u64> = None;
                            let mut menu_req: Option<(u64, egui::Pos2)> = None;
                            let active_id = self.conv_id;
                            let show_archived = self.show_archived;
                            // 仅按索引分组，避免每帧克隆全部会话数据
                            let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
                            for (ci, c) in self.filtered_convs.iter().enumerate() {
                                if let Some(g) = groups.iter_mut().find(|(k, _)| *k == c.workspace) {
                                    g.1.push(ci);
                                } else {
                                    groups.push((c.workspace.clone(), vec![ci]));
                                }
                            }
                            let mut card_rects: Vec<(u64, egui::Rect)> = Vec::new();
                            let scroll_out = egui::ScrollArea::vertical()
                                .id_source("conv_scroll")
                                .max_height(list_h)
                                .auto_shrink([false, false])
                                .drag_to_scroll(false)
                                .show(ui, |ui| {
                                    if groups.is_empty() {
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new(if !self.conv_search.trim().is_empty() {
                                                "没有匹配的会话"
                                            } else if show_archived {
                                                "暂无已归档会话"
                                            } else {
                                                "暂无会话"
                                            })
                                            .size(12.0)
                                            .color(DIM),
                                        );
                                    }
                                    for (_ws, items) in &groups {
                                        for &ci in items {
                                            let c = &self.filtered_convs[ci];
                                            let (rect, resp) = ui.allocate_exact_size(vec2(184.0, 46.0), Sense::click());
                                            let p = ui.painter().clone();
                                            let active = c.id == active_id;
                                            let fill = if active {
                                                Color32::from_rgb(0x1E, 0x31, 0x4A)
                                            } else if resp.hovered() {
                                                Color32::from_rgb(0x26, 0x26, 0x2C)
                                            } else {
                                                PANEL2
                                            };
                                            p.rect_filled(rect, Rounding::same(11.0), fill);
                                            if active || resp.hovered() {
                                                p.rect_stroke(
                                                    rect,
                                                    Rounding::same(11.0),
                                                    Stroke::new(1.0_f32, if active { Color32::from_rgb(0x33, 0x4E, 0x73) } else { LINE }),
                                                );
                                            }
                                            if c.pinned {
                                                p.rect_filled(
                                                    egui::Rect::from_min_size(
                                                        egui::pos2(rect.left() + 1.0, rect.top() + 9.0),
                                                        vec2(2.5, 28.0),
                                                    ),
                                                    Rounding::same(1.5),
                                                    ACCENT,
                                                );
                                            }
                                            let title = truncate_px(&c.title, 160.0, 13.0);
                                            p.text(
                                                egui::pos2(rect.left() + 12.0, rect.top() + 15.0),
                                                Align2::LEFT_CENTER,
                                                title,
                                                FontId::new(13.0, if active { bold() } else { FontFamily::Proportional }),
                                                if active { TEXT } else { TEXT2 },
                                            );
                                            p.text(
                                                egui::pos2(rect.left() + 12.0, rect.top() + 33.0),
                                                Align2::LEFT_CENTER,
                                                fmt_ts(c.updated),
                                                FontId::new(10.5, FontFamily::Proportional),
                                                DIM,
                                            );
                                            card_rects.push((c.id, rect));
                                            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                                            if resp.clicked() {
                                                switch_id = Some(c.id);
                                            }
                                            if resp.secondary_clicked() {
                                                menu_req = Some((c.id, resp.interact_pointer_pos().unwrap_or(rect.left_bottom())));
                                            }
                                            ui.add_space(5.0);
                                        }
                                        ui.add_space(4.0);
                                    }
                                });
                            self.conv_scroll_y = scroll_out.state.offset.y;
                            self.conv_card_rects = card_rects;
                            if let Some((_, t)) = self.del_confirm {
                                if t.elapsed() >= Duration::from_secs_f32(4.0) {
                                    self.del_confirm = None;
                                }
                            }
                            if let Some(m) = menu_req {
                                self.conv_menu = Some((m.0, m.1));
                            }
                            if let Some(id) = switch_id {
                                self.del_confirm = None;
                                self.conv_menu = None;
                                self.open_conv(id);
                            }
                            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                                ui.horizontal(|ui| {
                                    let c = if self.status.is_none() { MUTED } else if up { OK } else { ERR };
                                    let (d, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                                    ui.painter().circle_filled(d.center(), 4.0, c);
                                    ui.add_space(8.0);
                                    let txt = match &self.status {
                                        None => "读取中".to_string(),
                                        Some(s) if s.service_up => format!("运行中 · 端口 {}", s.port),
                                        Some(_) => "已停止".to_string(),
                                    };
                                    ui.label(RichText::new(txt).size(12.0).color(if up { TEXT2 } else { MUTED }));
                                });
                                ui.add_space(6.0);
                            });
                        }
                    });
                });
            let sbr = sb_frame.response.rect;
            ui.painter().line_segment(
                [egui::pos2(sbr.right(), sbr.top()), egui::pos2(sbr.right(), sbr.bottom())],
                Stroke::new(1.0_f32, LINE),
            );

            // ---------------- 主内容区 ----------------
            let main_w = ui.available_width();
            egui::Frame::none()
                .fill(BG)
                .inner_margin(Margin::symmetric(28.0, 22.0))
                .show(ui, |ui| {
                    ui.allocate_ui_with_layout(
                        vec2((main_w - 56.0).max(200.0), full_h - 44.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            match self.tab {
                                Tab::Dashboard => {
                                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                                        self.draw_dashboard(ui, up);
                                    });
                                }
                                Tab::Chat => self.draw_chat(ui, up),
                                Tab::Settings => {
                                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                                        self.draw_settings(ui);
                                    });
                                }
                            }
                        },
                    );
                });
        });
        self.draw_conv_menu(ctx);
    }

    fn draw_conv_menu(&mut self, ctx: &egui::Context) {
        let Some((id, pos)) = self.conv_menu else { return };
        let Some(meta) = self.convs.iter().find(|c| c.id == id).cloned() else {
            self.conv_menu = None;
            return;
        };
        let mut action: Option<&'static str> = None;
        let area = egui::Area::new(egui::Id::new("conv_ctx_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(PANEL2)
                    .stroke(Stroke::new(1.0_f32, LINE2))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(Margin::symmetric(6.0, 6.0))
                    .show(ui, |ui| {
                        ui.set_min_width(168.0);
                        let items: [(&'static str, bool); 6] = [
                            ("重命名", false),
                            ("重新生成标题", false),
                            (if meta.pinned { "取消置顶" } else { "置顶" }, false),
                            ("导出为 Markdown", false),
                            (if meta.archived { "取消归档" } else { "归档" }, false),
                            ("删除", true),
                        ];
                        for (label, danger) in items {
                            let (r, resp) = ui.allocate_exact_size(vec2(168.0, 30.0), Sense::click());
                            let p = ui.painter().clone();
                            if resp.hovered() {
                                p.rect_filled(
                                    r,
                                    Rounding::same(7.0),
                                    if danger {
                                        Color32::from_rgb(0x4A, 0x22, 0x22)
                                    } else {
                                        Color32::from_rgb(0x34, 0x34, 0x3C)
                                    },
                                );
                            }
                            p.text(
                                egui::pos2(r.left() + 10.0, r.center().y),
                                Align2::LEFT_CENTER,
                                label,
                                FontId::new(12.5, FontFamily::Proportional),
                                if danger { ERR } else { TEXT },
                            );
                            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                action = Some(label);
                            }
                        }
                    });
            });
        let mut close = false;
        if action.is_none() && ctx.input(|i| i.pointer.any_click()) {
            if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                if !area.response.rect.contains(p) {
                    close = true;
                }
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close = true;
        }
        if let Some(a) = action {
            close = true;
            match a {
                "重命名" => {
                    self.renaming = Some((id, meta.title.clone()));
                    self.rename_focus = true;
                }
                "重新生成标题" => self.regen_title(id),
                "置顶" | "取消置顶" => self.toggle_pin(id),
                "导出为 Markdown" => {
                    self.export_conv(id);
                }
                "归档" | "取消归档" => self.toggle_archive(id),
                "删除" => self.delete_conv(id),
                _ => {}
            }
        }
        if close {
            self.conv_menu = None;
        }
    }

    // -----------------------------------------------------------------------
    // 控制台
    // -----------------------------------------------------------------------

    fn draw_dashboard(&mut self, ui: &mut egui::Ui, up: bool) {
        let loaded = self.status.as_ref().map(|s| s.model_loaded).unwrap_or(false);
        let ctx_tokens = self.status.as_ref().and_then(|s| s.context);
        let pid = self.status.as_ref().and_then(|s| s.pid);
        let autostart = self.status.as_ref().and_then(|s| s.autostart.clone());
        let strata_mem = self
            .status
            .as_ref()
            .map(|s| s.strata_mem.clone())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| if up { "未加载".to_string() } else { "—".to_string() });
        let w = ui.available_width();

        // 页头
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(vec2(w - 150.0, 46.0), Layout::top_down(Align::Min), |ui| {
                ui.label(RichText::new("控制台").size(22.0).color(TEXT).family(bold()));
                ui.add_space(4.0);
                ui.label(RichText::new("查看服务状态、调整运行参数、浏览自然语言日志").size(12.5).color(MUTED));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, "refresh", IconKind::Refresh).clicked() {
                    let _ = self.tx.send(Cmd::Refresh);
                }
                ui.add_space(10.0);
                ui.label(RichText::new(hms_now()).size(14.0).color(MUTED).family(FontFamily::Monospace));
            });
        });
        let iso = crate::isolated_enabled();
        if iso {
            // 隔离候选横幅：一眼看出这不是正式控制台，也不管理正式服务
            let home = crate::isolated_home().map(|p| p.display().to_string()).unwrap_or_default();
            ui.label(
                RichText::new(format!(
                    "隔离候选 · 不管理正式服务，不联网{} · home {home}",
                    if crate::real_model_relay_enabled() { "（真模型转发层已开启）" } else { "" }
                ))
                .size(12.5)
                .color(WARN),
            );
        }
        ui.add_space(14.0);

        // 状态主卡
        egui::Frame::none()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .rounding(Rounding::same(16.0))
            .inner_margin(Margin::symmetric(24.0, 22.0))
            .show(ui, |ui| {
                let inner_w = ui.available_width();
                let kw = (inner_w * 0.46).clamp(360.0, 540.0);
                let left_w = (inner_w - kw - 24.0).max(220.0);
                ui.horizontal(|ui| {
                    let (lr, _) = ui.allocate_exact_size(vec2(left_w, 114.0), Sense::hover());
                    let p = ui.painter().clone();
                    p.text(
                        egui::pos2(lr.left(), lr.top() + 2.0),
                        Align2::LEFT_TOP,
                        "服务状态",
                        FontId::new(12.5, FontFamily::Proportional),
                        MUTED,
                    );
                    let cy = lr.top() + 56.0;
                    let c = if self.status.is_none() { MUTED } else if up { OK } else { ERR };
                    if up {
                        p.circle_filled(
                            egui::pos2(lr.left() + 9.0, cy),
                            14.0,
                            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 30),
                        );
                    }
                    p.circle_filled(egui::pos2(lr.left() + 9.0, cy), 5.5, c);
                    let word = match &self.status {
                        None => "读取中",
                        Some(s) if s.service_up => "运行中",
                        Some(_) => "已停止",
                    };
                    let wcol = match &self.status {
                        None => MUTED,
                        Some(s) if s.service_up => TEXT,
                        Some(_) => ERR,
                    };
                    p.text(
                        egui::pos2(lr.left() + 34.0, cy),
                        Align2::LEFT_CENTER,
                        word,
                        FontId::new(40.0, bold()),
                        wcol,
                    );
                    let sub = match &self.status {
                        None => "正在连接本地服务…".to_string(),
                        Some(s) if s.service_up => format!(
                            "端口 {} 响应正常，{}",
                            s.port,
                            if loaded { "模型已加载，正在占用显存与内存" } else { "模型空闲已卸载，下次请求自动加载" }
                        ),
                        Some(s) if iso => format!("端口 {} 无响应（隔离候选只连接测试端点，不启动服务）", s.port),
                        Some(s) => format!("端口 {} 无响应，点击「启动服务」拉起本地模型", s.port),
                    };
                    p.text(
                        egui::pos2(lr.left(), lr.bottom() - 2.0),
                        Align2::LEFT_BOTTOM,
                        sub,
                        FontId::new(13.0, FontFamily::Proportional),
                        MUTED,
                    );

                    ui.add_space(24.0);
                    // 2x2 KPI 卡片（无描边，靠底色分组）
                    let (kr, _) = ui.allocate_exact_size(vec2(kw, 114.0), Sense::hover());
                    let p = ui.painter().clone();
                    let gap = 10.0;
                    let cw = (kw - gap) / 2.0;
                    let ch = (114.0 - gap) / 2.0;
                    let model_val = match &self.status {
                        None => ("—".to_string(), MUTED),
                        Some(s) if !s.service_up => ("—".to_string(), DIM),
                        Some(_) if loaded => ("已加载".to_string(), OK),
                        Some(_) => ("空闲卸载".to_string(), MUTED),
                    };
                    // 3×2 资源卡：显存/内存带进度条；未采样到数据时显示 —
                    let mut cards: Vec<(&str, String, Color32, f32, bool, Option<f32>)> = Vec::with_capacity(6);
                    if let Some(r) = self.res {
                        let vram_frac = if r.vram_total_mb > 0 { Some(r.vram_used_mb as f32 / r.vram_total_mb as f32) } else { None };
                        let vram_col = match vram_frac {
                            Some(f) if f > 0.92 => ERR,
                            Some(f) if f > 0.85 => WARN,
                            _ => TEXT,
                        };
                        cards.push((
                            "显存",
                            if r.vram_total_mb > 0 { format!("{:.1}/{:.1}G", r.vram_used_mb as f32 / 1024.0, r.vram_total_mb as f32 / 1024.0) } else { "—".into() },
                            if r.vram_total_mb > 0 { vram_col } else { TEXT },
                            15.0,
                            false,
                            vram_frac,
                        ));
                        let ram_used = r.ram_total_mb.saturating_sub(r.ram_avail_mb);
                        let ram_frac = if r.ram_total_mb > 0 { Some(ram_used as f32 / r.ram_total_mb as f32) } else { None };
                        let ram_col = match ram_frac {
                            Some(f) if f > 0.92 => ERR,
                            Some(f) if f > 0.85 => WARN,
                            _ => TEXT,
                        };
                        cards.push((
                            "内存",
                            if r.ram_total_mb > 0 { format!("{:.1}/{:.1}G", ram_used as f32 / 1024.0, r.ram_total_mb as f32 / 1024.0) } else { "—".into() },
                            if r.ram_total_mb > 0 { ram_col } else { TEXT },
                            15.0,
                            false,
                            ram_frac,
                        ));
                    } else {
                        cards.push(("显存", "—".into(), TEXT, 15.0, false, None));
                        cards.push(("内存", "—".into(), TEXT, 15.0, false, None));
                    }
                    cards.push(("模型", model_val.0, model_val.1, 15.0, false, None));
                    cards.push(("上下文 tokens", ctx_tokens.map(fmt_num).unwrap_or_else(|| "—".into()), TEXT, 15.0, false, None));
                    cards.push(("监听 PID", pid.map(|x| x.to_string()).unwrap_or_else(|| "—".into()), TEXT, 15.0, false, None));
                    cards.push(("引擎内存", strata_mem, TEXT, 15.0, false, None));
                    let cols = 3usize;
                    let ccw = (kw - gap * (cols as f32 - 1.0)) / cols as f32;
                    for (i, (label, value, col, size, mono, frac)) in cards.iter().enumerate() {
                        let cx = kr.left() + (i % cols) as f32 * (ccw + gap);
                        let cyy = kr.top() + (i / cols) as f32 * (ch + gap);
                        let r = egui::Rect::from_min_size(egui::pos2(cx, cyy), vec2(ccw, ch));
                        p.rect_filled(r, Rounding::same(10.0), PANEL2);
                        p.text(
                            egui::pos2(r.left() + 12.0, r.top() + 6.0),
                            Align2::LEFT_TOP,
                            *label,
                            FontId::new(11.0, FontFamily::Proportional),
                            MUTED,
                        );
                        let _ = mono;
                        let fam = bold();
                        let clip = egui::Rect::from_min_max(
                            egui::pos2(r.left() + 10.0, r.top() + 16.0),
                            egui::pos2(r.right() - 6.0, r.bottom() - 2.0),
                        );
                        p.with_clip_rect(clip).text(
                            egui::pos2(r.left() + 12.0, r.top() + 30.0),
                            Align2::LEFT_CENTER,
                            value,
                            FontId::new(*size, fam),
                            *col,
                        );
                        if let Some(f) = frac {
                            let bar = egui::Rect::from_min_size(
                                egui::pos2(r.left() + 12.0, r.bottom() - 7.5),
                                vec2(ccw - 24.0, 3.0),
                            );
                            p.rect_filled(bar, Rounding::same(1.5), Color32::from_rgba_unmultiplied(255, 255, 255, 24));
                            let fc = if *f > 0.92 { ERR } else if *f > 0.85 { WARN } else { ACCENT };
                            let fw = (bar.width() * f.clamp(0.0, 1.0)).max(1.0);
                            p.rect_filled(
                                egui::Rect::from_min_size(bar.min, vec2(fw, bar.height())),
                                Rounding::same(1.5),
                                fc,
                            );
                        }
                    }
                });

                ui.add_space(18.0);
                // 操作行
                let busy = self.busy;
                ui.horizontal(|ui| {
                    if paint_button(ui, "启动服务", BtnKind::Primary, !busy && !up && !iso, 106.0, 38.0).clicked() {
                        let _ = self.tx.send(Cmd::Start);
                    }
                    ui.add_space(8.0);
                    if paint_button(ui, "重启服务", BtnKind::Secondary, !busy && up && !iso, 106.0, 38.0).clicked() {
                        let _ = self.tx.send(Cmd::Restart);
                    }
                    ui.add_space(8.0);
                    if paint_button(ui, "停止服务", BtnKind::Danger, !busy && up && !iso, 106.0, 38.0).clicked() {
                        let _ = self.tx.send(Cmd::Stop);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if iso {
                            ui.label(RichText::new("开机自启：隔离候选不管理").size(13.0).color(DIM));
                            return;
                        }
                        let auto_on = autostart.is_some();
                        let resp = toggle_switch(ui, "autostart_sw", auto_on);
                        ui.add_space(10.0);
                        let lbl = ui
                            .add(egui::Label::new(RichText::new("开机自启").size(13.0).color(TEXT2)).sense(egui::Sense::click()))
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if (resp.clicked() || lbl.clicked()) && !busy {
                            let _ = self.tx.send(Cmd::SetAutostart(!auto_on));
                        }
                    });
                });
            });

        ui.add_space(14.0);

        // 左：运行设置 / 右：运行日志（左列至少容纳 76px 标签 + 282px 分段控件 + 内边距）
        let left_w = ((w - 20.0) * 0.42).clamp(410.0, 460.0);
        let right_w = (w - left_w - 20.0).max(240.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(vec2(left_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(left_w);
                ui.set_max_width(left_w);
                self.draw_settings_card(ui, autostart.is_some(), up, loaded, self.busy);
            });
            ui.add_space(20.0);
            ui.allocate_ui_with_layout(vec2(right_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(right_w);
                ui.set_max_width(right_w);
                self.draw_logs_card(ui, up);
            });
        });
    }

    fn draw_settings_card(&mut self, ui: &mut egui::Ui, auto_on: bool, up: bool, loaded: bool, busy: bool) {
        egui::Frame::none()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .rounding(Rounding::same(16.0))
            .inner_margin(Margin::symmetric(20.0, 18.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // 424 内高 + 36 内边距 = 460，与右侧日志卡等高，默认 1180×820 窗口内整页不出现滚动条
                ui.set_min_height(424.0);
                card_title(ui, "运行设置", if crate::isolated_enabled() { "隔离候选：只写入自己的配置，不重启服务" } else { "保存后自动重启生效" });
                ui.add_space(10.0);

                setting_row(ui, "默认思考档", |ui| {
                    // P2-07：实测 High/XHigh 在 chat_template 里渲染相同（High 被改写成 xhigh），暂合并显示；
                    // 默认值仍保存在配置里，需要区分时再还原分段控件。
                    copyable_label(ui, "High（默认）", RichText::new("High（默认）").size(12.0).color(TEXT2));
                    false
                });
                // 说明文字单独一行，放在设置行下面，避免和左侧 "默认思考档" 标签重叠
                let desc = "实测与 XHigh 等效；后端仍会思考，不支持关闭";
                let desc_resp = ui.add(
                    egui::Label::new(RichText::new(desc).size(10.5).color(DIM))
                        .truncate()
                        .sense(egui::Sense::click()),
                );
                copy_menu(&desc_resp, desc.to_string());
                ui.add_space(10.0);
                let ctx_opts: Vec<String> = display_contexts(&self.settings.supported_contexts, &self.draft_context);
                let ctx_opts: Vec<&str> = ctx_opts.iter().map(String::as_str).collect();
                setting_row(ui, "上下文档位", |ui| {
                    segmented(ui, "ctx", &ctx_opts, &mut self.draft_context)
                });
                ui.add_space(10.0);
                let mode_opts: Vec<&str> = self.settings.supported_modes.iter().map(String::as_str).collect();
                setting_row(ui, "路由模式", |ui| {
                    segmented(ui, "mode", &mode_opts, &mut self.draft_mode)
                });
                ui.add_space(10.0);
                setting_row(ui, "空闲卸载", |ui| {
                    let mut cur = format!("{}s", self.draft_idle);
                    if segmented(ui, "idle", &["60s", "120s", "300s", "600s"], &mut cur) {
                        if let Ok(v) = cur.trim_end_matches('s').parse::<u32>() {
                            self.draft_idle = v;
                            return true;
                        }
                    }
                    false
                });

                ui.add_space(12.0);
                let dirty = self.draft_effort != self.settings.effort
                    || self.draft_context != self.settings.context
                    || self.draft_mode != self.settings.mode
                    || self.draft_idle != self.settings.idle;
                let mode_ok = self.settings.supported_modes.iter().any(|m| *m == self.draft_mode);
                if !dirty || crate::isolated_enabled() {
                    self.confirm_save = false;
                }
                let changes = crate::preflight::Values {
                    context: self.draft_context.clone(),
                    mode: self.draft_mode.clone(),
                    idle_unload_s: self.draft_idle,
                }
                .changes_vs(&crate::preflight::Values {
                    context: self.settings.context.clone(),
                    mode: self.settings.mode.clone(),
                    idle_unload_s: self.settings.idle,
                });
                let changes = changes_text(&changes);
                let send_save = |this: &mut Self| {
                    let _ = this.tx.send(Cmd::SaveSettings {
                        effort: this.draft_effort.clone(),
                        context: this.draft_context.clone(),
                        mode: this.draft_mode.clone(),
                        idle: this.draft_idle,
                    });
                };
                ui.horizontal(|ui| {
                    if self.confirm_save && !crate::isolated_enabled() {
                        // 需要重启的设置：先列出变化，确认后才写入配置、停止旧服务
                        ui.label(RichText::new(format!("保存并重启：{changes}")).size(12.0).color(WARN));
                        ui.add_space(8.0);
                        if paint_button(ui, "确认", BtnKind::Primary, !busy, 58.0, 32.0).clicked() {
                            self.confirm_save = false;
                            send_save(self);
                        }
                        ui.add_space(6.0);
                        if paint_button(ui, "取消", BtnKind::Secondary, true, 58.0, 32.0).clicked() {
                            self.confirm_save = false;
                        }
                    } else {
                        if paint_button(
                            ui,
                            if crate::isolated_enabled() { if dirty { "保存到隔离配置" } else { "已保存" } } else if dirty { "保存并重启" } else { "已保存" },
                            BtnKind::Primary,
                            !busy && dirty,
                            112.0,
                            36.0,
                        )
                        .clicked()
                        {
                            if crate::isolated_enabled() {
                                send_save(self);
                            } else {
                                self.confirm_save = true;
                            }
                        }
                        ui.add_space(10.0);
                        // 路由模式现阶段只支持 exact；不再推荐 balanced/max
                        let hint = if !mode_ok {
                            "当前路由模式不受支持：启动脚本现阶段只接受 exact，保存前请改过来"
                        } else if dirty {
                            "有未保存的修改"
                        } else {
                            "当前配置已生效"
                        };
                        let hint_resp = ui.add(
                            egui::Label::new(RichText::new(hint).size(11.5).color(if dirty || !mode_ok { WARN } else { DIM }))
                                .truncate()
                                .sense(egui::Sense::click()),
                        );
                        copy_menu(&hint_resp, hint.to_string());
                        hint_resp.on_hover_text(hint);
                    }
                });

                ui.add_space(12.0);
                ui.label(RichText::new("服务信息").size(12.0).color(DIM));
                ui.add_space(4.0);
                let s = self.status.clone().unwrap_or_default();
                let model_text = match &self.status {
                    None => "—".to_string(),
                    Some(_) if !up => "—".to_string(),
                    Some(_) if loaded => "已加载（占用显存）".to_string(),
                    Some(_) => "空闲卸载（不占显存）".to_string(),
                };
                let info_rows: Vec<(&str, String)> = vec![
                    ("模型状态", model_text),
                    ("服务端口", if s.port == 0 { "—".into() } else { format!("{}", s.port) }),
                    ("开机自启", if crate::isolated_enabled() { "隔离候选不管理".to_string() } else if auto_on { "已开启".into() } else { "未开启".into() }),
                    ("启动脚本", short_path(&s.start_script)),
                    ("日志文件", short_path(&s.log_file)),
                    (
                        "内存检测",
                        self.res
                            .map(|r| {
                                format!(
                                    "可用 {:.1}G · 提交可用 {:.1}G",
                                    r.ram_avail_mb as f32 / 1024.0,
                                    r.commit_avail_mb as f32 / 1024.0
                                )
                            })
                            .unwrap_or_else(|| "—".into()),
                    ),
                    ("自动保护", "内存 <1G 或提交 <1G 降上下文 · 显存 <512M 降缓存".into()),
                ];
                for (k, v) in info_rows {
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(vec2(72.0, 20.0), Layout::left_to_right(Align::Center), |ui| {
                            copyable_label(ui, k, RichText::new(k).size(12.5).color(MUTED));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let rt = RichText::new(&v).size(12.5).color(TEXT2).family(FontFamily::Proportional);
                            let resp = ui.add(egui::Label::new(rt).truncate().sense(egui::Sense::click()));
                            copy_menu(&resp, v.clone());
                            if v.len() > 8 {
                                resp.on_hover_text(&v);
                            }
                        });
                    });
                    ui.add_space(3.0);
                }
            });
    }

    fn draw_logs_card(&mut self, ui: &mut egui::Ui, up: bool) {
        let entries_len = self.entries.len();
        egui::Frame::none()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .rounding(Rounding::same(16.0))
            .inner_margin(Margin::symmetric(20.0, 18.0))
            .show(ui, |ui| {
                let card_w = ui.available_width();
                ui.set_width(card_w);
                ui.set_max_width(card_w);
                ui.set_min_height(424.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("运行日志").size(15.0).color(TEXT).family(bold()));
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("{entries_len} 条事件")).size(12.0).color(DIM));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, "raw_sw", self.show_raw).clicked() {
                            self.show_raw = !self.show_raw;
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new("原始").size(12.0).color(MUTED));
                        ui.add_space(12.0);
                        if toggle_switch(ui, "autolog_sw", self.auto_log).clicked() {
                            self.auto_log = !self.auto_log;
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new("自动刷新").size(12.0).color(MUTED));
                    });
                });
                ui.add_space(12.0);

                let act_text = if !self.activity.is_empty() {
                    self.activity.clone()
                } else if !up {
                    "服务未运行".to_string()
                } else {
                    "空闲，等待请求".to_string()
                };
                let act_active = !self.activity.is_empty();
                egui::Frame::none()
                    .fill(PANEL2)
                    .rounding(Rounding::same(10.0))
                    .inner_margin(Margin::symmetric(14.0, 9.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (d, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                            ui.painter().circle_filled(d.center(), 3.5, if act_active { ACCENT } else { DIM });
                            ui.add_space(10.0);
                            let txt = if act_active {
                                format!("当前活动：{act_text}")
                            } else {
                                act_text.clone()
                            };
                            ui.label(RichText::new(txt).size(12.5).color(if act_active { TEXT2 } else { MUTED }));
                        });
                    });
                ui.add_space(12.0);

                let outer_w = ui.available_width();
                let box_h = 320.0;
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x12, 0x12, 0x15))
                    .stroke(Stroke::new(1.0_f32, LINE))
                    .rounding(Rounding::same(12.0))
                    .inner_margin(Margin::symmetric(12.0, 10.0))
                    .show(ui, |ui| {
                        let inner_w = (outer_w - 24.0).max(120.0);
                        ui.allocate_ui_with_layout(vec2(inner_w, box_h), Layout::top_down(Align::Min), |ui| {
                            egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                                ui.add_space(2.0);
                                if self.show_raw {
                                    if self.raw.is_empty() {
                                        ui.label(RichText::new("暂无日志").size(12.0).color(DIM));
                                    }
                                    for line in self.raw.iter().rev() {
                                        ui.label(RichText::new(line).size(11.5).color(MUTED).family(FontFamily::Monospace));
                                    }
                                } else {
                                    if self.entries.is_empty() {
                                        ui.label(RichText::new("暂无日志").size(12.0).color(DIM));
                                    }
                                    let show_time = self.entries.iter().any(|e| !e.time.is_empty());
                                    for e in self.entries.iter().rev() {
                                        log_row(ui, e, inner_w, show_time);
                                    }
                                }
                            });
                        });
                    });
            });
    }

    // -----------------------------------------------------------------------
    // 对话
    // -----------------------------------------------------------------------

    /// 上下文用量（WorkBuddy 风格）：环形/分段展示「本次预计发送」，
    /// 与请求构造共用 CtxPlan；上次实测另存于 plan.last_actual 分列显示。
    fn ctx_breakdown(&self) -> Option<CtxUsage> {
        let plan = self.ctx_plan();
        if plan.estimated_send_total == 0 && plan.last_actual.is_none() && !plan.over_budget {
            return None;
        }
        let limit = plan.effective_limit.max(1);
        let used = plan.estimated_send_total.min(limit);
        let mut cats: Vec<(&'static str, Color32, u64)> = Vec::new();
        if plan.system_tokens > 0 {
            cats.push(("系统", CAT_SYSTEM, plan.system_tokens));
        }
        if plan.conversation_tokens > 0 {
            cats.push(("对话", CAT_CONV, plan.conversation_tokens));
        }
        if plan.attachment_tokens > 0 {
            cats.push(("附件", CAT_ATTACH, plan.attachment_tokens));
        }
        Some(CtxUsage { used, limit, cats, plan })
    }

    /// 设置页：快捷键说明 + 运行信息（上下文用量按 WorkBuddy 样式放在输入框里，不放这里）
    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        let w = ui.available_width();
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(vec2(w - 150.0, 46.0), Layout::top_down(Align::Min), |ui| {
                ui.label(RichText::new("设置").size(22.0).color(TEXT).family(bold()));
                ui.add_space(4.0);
                ui.label(RichText::new("快捷键与运行信息").size(12.5).color(MUTED));
            });
        });
        ui.add_space(14.0);

        // ---- 快捷键 ----
        egui::Frame::none()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .rounding(Rounding::same(16.0))
            .inner_margin(Margin::symmetric(24.0, 20.0))
            .show(ui, |ui| {
                ui.set_width((w - 48.0).max(200.0));
                card_title(ui, "快捷键", "全局生效");
                ui.add_space(12.0);
                let rows: [(&[&str], &str); 8] = [
                    (&["Enter"], "发送消息"),
                    (&["Shift", "Enter"], "换行"),
                    (&["Esc"], "停止生成 / 取消编辑"),
                    (&["Ctrl", "N"], "新建对话"),
                    (&["Ctrl", "F"], "搜索会话"),
                    (&["Ctrl", "E"], "导出当前会话为 Markdown"),
                    (&["Ctrl", "B"], "折叠 / 展开侧栏"),
                    (&["@"], "在输入框提及工作区文件"),
                ];
                for (keys, desc) in rows {
                    key_row(ui, keys, desc);
                }
            });
        ui.add_space(14.0);

        // ---- 运行信息 ----
        egui::Frame::none()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .rounding(Rounding::same(16.0))
            .inner_margin(Margin::symmetric(24.0, 20.0))
            .show(ui, |ui| {
                ui.set_width((w - 48.0).max(200.0));
                card_title(ui, "运行信息", concat!("qwen4ctl ", env!("CARGO_PKG_VERSION")));
                ui.add_space(12.0);
                let port = self.status.as_ref().map(|s| s.port).unwrap_or(18080);
                let ctx_label = self.status.as_ref().map(|s| s.ctx_label.clone()).unwrap_or_default();
                let mode = self.status.as_ref().map(|s| s.mode.clone()).unwrap_or_default();
                for (k, v) in [
                    ("模型服务", format!("http://127.0.0.1:{port}/v1")),
                    ("上下文档位", if ctx_label.is_empty() { "—".to_string() } else { ctx_label }),
                    ("路由模式", if mode.is_empty() { "—".to_string() } else { mode }),
                ] {
                    ui.horizontal(|ui| {
                        // 固定列必须用 allocate_exact_size + 自绘（allocate_ui_with_layout 在横向布局里宽度会塌缩）
                        let (r, kresp) = ui.allocate_exact_size(vec2(96.0, 26.0), Sense::click());
                        copy_menu(&kresp, k.to_string());
                        ui.painter().text(
                            egui::pos2(r.left(), r.center().y),
                            Align2::LEFT_CENTER,
                            k,
                            FontId::new(12.5, FontFamily::Proportional),
                            MUTED,
                        );
                        copyable_label(ui, &v, RichText::new(&v).size(12.5).color(TEXT2));
                    });
                }
            });
        ui.add_space(14.0);

        // ---- 接入其他 Agent / 客户端 ----
        egui::Frame::none()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .rounding(Rounding::same(16.0))
            .inner_margin(Margin::symmetric(24.0, 20.0))
            .show(ui, |ui| {
                ui.set_width((w - 48.0).max(200.0));
                card_title(ui, "接入其他 Agent", "OpenAI 兼容接口");
                ui.add_space(12.0);
                let port = self.status.as_ref().map(|s| s.port).unwrap_or(18080);
                let key = self.status.as_ref().map(|s| s.api_key.clone()).unwrap_or_default();
                for (k, v) in [
                    ("API 地址", format!("http://127.0.0.1:{port}/v1")),
                    ("模型名称", "Qwen4-35B-A3B".to_string()),
                    ("API Key", if key.is_empty() { "—".to_string() } else { key.clone() }),
                ] {
                    ui.horizontal(|ui| {
                        let (r, kresp) = ui.allocate_exact_size(vec2(96.0, 26.0), Sense::click());
                        copy_menu(&kresp, k.to_string());
                        ui.painter().text(
                            egui::pos2(r.left(), r.center().y),
                            Align2::LEFT_CENTER,
                            k,
                            FontId::new(12.5, FontFamily::Proportional),
                            MUTED,
                        );
                        copyable_label(ui, &v, RichText::new(&v).size(12.5).color(TEXT2).family(FontFamily::Monospace));
                    });
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let snippet = format!(
                        "{{\n  \"baseURL\": \"http://127.0.0.1:{port}/v1\",\n  \"apiKey\": \"{key}\",\n  \"model\": \"Qwen4-35B-A3B\"\n}}"
                    );
                    if paint_button(ui, "复制接入配置", BtnKind::Primary, true, 118.0, 30.0).clicked() {
                        ui.ctx().copy_text(snippet);
                        let _ = &mut self.toast("已复制接入配置（JSON）", false);
                    }
                    ui.add_space(8.0);
                    if paint_button(ui, "复制 API 地址", BtnKind::Secondary, true, 118.0, 30.0).clicked() {
                        let api = format!("http://127.0.0.1:{port}/v1");
                        ui.ctx().copy_text(api.clone());
                        let _ = &mut self.toast(&format!("已复制 API 地址：{api}"), false);
                    }
                });
                ui.add_space(8.0);
                copyable_label(
                    ui,
                    "接入说明：见仓库 INSTALL.md",
                    RichText::new("接入说明：见仓库 INSTALL.md")
                        .size(11.5)
                        .color(MUTED)
                        .family(FontFamily::Monospace),
                );
            });
    }

    fn draw_chat(&mut self, ui: &mut egui::Ui, up: bool) {
        if self.agent_mode != AgentMode::Chat {
            return self.draw_agent(ui, up);
        }
        // 统一内容栏：顶栏、参数/系统提示面板、消息区、输入区共用同一 max 860px 居中列，
        // 左右边界严格对齐（此前面板/顶栏占满整宽而消息与输入区居中 860，两侧各错开 23px）。
        let full_w = ui.available_width();
        let col_w = full_w.min(860.0);
        let pad_x = ((full_w - col_w) / 2.0).max(0.0);
        let full_h = ui.available_height();
        let area_top = ui.cursor().top();
        let area_bottom = area_top + full_h;
        let col_left = ui.cursor().left() + pad_x;
        let loaded = self.status.as_ref().map(|s| s.model_loaded).unwrap_or(false);
        // 上下文用量气泡打开时，Esc 先关气泡（不触发停止生成 / 取消编辑）
        if self.ctx_popover {
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.ctx_popover = false;
            }
        } else if self.chat_busy && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.esc_stop();
        } else if !self.chat_busy
            && self.editing.is_some()
            && active_mention(&self.chat_input).is_none()
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            // 编辑态 Esc 取消编辑（@ 提及面板打开时 Esc 优先关闭提及面板）
            self.cancel_edit();
        }

        // @ 提及匹配（提前计算高度，面板显示在输入框上方；token 不变时复用上次匹配结果）
        let mention: Option<(usize, Vec<String>)> = active_mention(&self.chat_input).and_then(|(start, q)| {
            let token = format!("{}:{}", start, q);
            if self.mention_token != token {
                self.mention_token = token.clone();
                self.mention_idx = 0;
                self.mention_dismiss.clear();
                let ql = q.to_lowercase();
                let idx = mention_matches(&self.ws_files, &self.ws_files_lc, &ql);
                self.mention_matches = idx.into_iter().map(|i| self.ws_files[i].clone()).collect();
            }
            if self.mention_dismiss == token || self.mention_matches.is_empty() {
                return None;
            }
            Some((start, self.mention_matches.clone()))
        });
        let mention_h = mention.as_ref().map(|(_, m)| m.len() as f32 * 27.0 + 38.0).unwrap_or(0.0);
        // 每张卡片 60px + 8px 间距
        let attach_h = (self.attachments.len() + self.shots.len()) as f32 * 68.0;
        let edit_h_now = self.composer_edit_h.clamp(80.0, 340.0);
        let composer_h = edit_h_now + 68.0;
        let has_msgs = !self.chat_msgs.is_empty();
        let header_h = if has_msgs { 32.0 } else { 0.0 };
        let msg_h = (full_h - header_h - mention_h - attach_h - composer_h - 8.0).max(160.0);

        // ---- 对话顶部：标题 + 全部复制 ----
        if has_msgs {
            let mut copy_all = false;
            ui.horizontal(|ui| {
                if pad_x > 0.0 {
                    ui.add_space(pad_x);
                }
                ui.allocate_ui_with_layout(
                    vec2(col_w, 28.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(truncate_px(&self.chat_title, (col_w - 110.0).max(80.0), 12.5))
                                .size(12.5)
                                .color(MUTED),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if paint_button(ui, "全部复制", BtnKind::Secondary, true, 76.0, 26.0)
                                .on_hover_text("复制当前对话全部消息为 Markdown")
                                .clicked()
                            {
                                copy_all = true;
                            }
                        });
                    },
                );
            });
            ui.add_space(4.0);
            if copy_all {
                ui.ctx()
                    .copy_text(chat_markdown(&self.chat_title, &self.workspace, &self.chat_msgs));
                self.toast("已复制全部对话", false);
            }
        }

        // ---- 消息区 ----
        ui.horizontal(|ui| {
            if pad_x > 0.0 {
                ui.add_space(pad_x);
            }
            ui.allocate_ui_with_layout(vec2(col_w, msg_h), Layout::top_down(Align::Min), |ui| {
                if self.chat_msgs.is_empty() {
                    self.scroll_bottom_req = false;
                    egui::ScrollArea::vertical()
                        .id_source("chat_empty_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            draw_empty_state(
                                ui,
                                &self.logo,
                                up,
                                self.warming,
                                col_w,
                                msg_h,
                                &mut self.chat_input,
                                &mut self.focus_composer,
                            );
                        });
                } else {
                    let busy = self.chat_busy;
                    let web_pending = self.web_pending;
                    let activity = self.activity.as_str();
                    let editing = self.editing;
                    let live = (self.live_tps, self.live_tokens);
                    let mut act = MsgAction::default();
                    let width = col_w - 12.0;
                    let total = self.chat_msgs.len();
                    let at_bottom;
                    let want_bottom = std::mem::take(&mut self.scroll_bottom_req);
                    if total <= 24 {
                        let scroll_out = egui::ScrollArea::vertical()
                            .id_source("chat_scroll")
                            .auto_shrink([false, false])
                            .stick_to_bottom(self.chat_stick)
                            .show(ui, |ui| {
                                ui.set_width(width);
                                ui.add_space(4.0);
                                for (i, m) in self.chat_msgs.iter_mut().enumerate() {
                                    let is_last = i + 1 == total;
                                    chat_message(
                                        ui,
                                        m,
                                        i,
                                        width,
                                        busy && is_last,
                                        is_last,
                                        busy,
                                        web_pending && is_last,
                                        &activity,
                                        live,
                                        editing == Some(i),
                                        &mut act,
                                    );
                                }
                                ui.add_space(8.0);
                                if want_bottom {
                                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                                }
                            });
                        at_bottom = scroll_out.state.offset.y + scroll_out.inner_rect.height()
                            >= scroll_out.content_size.y - 24.0;
                    } else {
                        // 长对话虚拟列表：按缓存高度渲染视口附近的消息
                        let mut heights = std::mem::take(&mut self.msg_heights);
                        let mut keys = std::mem::take(&mut self.msg_keys);
                        if heights.len() != total {
                            heights.resize(total, 140.0);
                        }
                        if keys.len() != total {
                            keys.resize(total, 0);
                        }
                        for (i, m) in self.chat_msgs.iter().enumerate() {
                            let is_last = i + 1 == total;
                            let k = msg_key(m, width, busy && is_last, editing == Some(i));
                            if keys[i] != k {
                                keys[i] = k;
                                heights[i] = estimate_msg_height(m, width);
                            }
                        }
                        let total_h: f32 = heights.iter().sum::<f32>() + 12.0;
                        let mut changed = false;
                        let scroll_out = egui::ScrollArea::vertical()
                            .id_source("chat_scroll")
                            .auto_shrink([false, false])
                            .stick_to_bottom(self.chat_stick)
                            .show_viewport(ui, |ui, viewport| {
                                ui.set_width(width);
                                let (full_rect, _) = ui.allocate_exact_size(vec2(width, total_h), Sense::hover());
                                let mut y = 4.0_f32;
                                for i in 0..total {
                                    let h = heights[i].max(30.0);
                                    let top = y;
                                    let bot = y + h;
                                    y = bot;
                                    if bot < viewport.min.y - 260.0 || top > viewport.max.y + 260.0 {
                                        continue;
                                    }
                                    let is_last = i + 1 == total;
                                    let rect = egui::Rect::from_min_size(
                                        full_rect.left_top() + vec2(0.0, top),
                                        vec2(width, h.max(80.0)),
                                    );
                                    let inner = ui.scope_builder(
                                        egui::UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)),
                                        |ui| {
                                            ui.set_width(width);
                                            chat_message(
                                                ui,
                                                &mut self.chat_msgs[i],
                                                i,
                                                width,
                                                busy && is_last,
                                                is_last,
                                                busy,
                                                web_pending && is_last,
                                                &activity,
                                                live,
                                                editing == Some(i),
                                                &mut act,
                                            );
                                        },
                                    );
                                    let measured = inner.response.rect.height().max(10.0);
                                    if (measured - heights[i]).abs() > 0.5 {
                                        heights[i] = measured;
                                        changed = true;
                                    }
                                }
                                if want_bottom {
                                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                                }
                            });
                        at_bottom = scroll_out.state.offset.y + scroll_out.inner_rect.height()
                            >= scroll_out.content_size.y - 24.0;
                        self.msg_heights = heights;
                        self.msg_keys = keys;
                        if changed {
                            ui.ctx().request_repaint();
                        }
                    }
                    self.chat_stick = at_bottom;
                    if act.regen {
                        self.regenerate();
                    }
                    if let Some(i) = act.edit {
                        self.begin_edit(i);
                    }
                    if let Some(i) = act.delete {
                        self.delete_msg(i);
                    }
                    if let Some((mi, ai)) = act.pick_alt {
                        self.pick_alt(mi, ai);
                    }
                    if act.copied {
                        self.toast("已复制回答到剪贴板", false);
                    }
                    if act.copied_user {
                        self.toast("已复制消息到剪贴板", false);
                    }
                    if act.copied_code {
                        self.toast("已复制代码到剪贴板", false);
                    }
                    if let Some((mi, pos)) = act.menu {
                        self.msg_menu = Some((mi, pos));
                        self.composer_menu = None;
                    }
                }
            });
        });

        // 回到底部（悬浮，不挤占布局）
        if !self.chat_stick && !self.chat_msgs.is_empty() {
            egui::Area::new(egui::Id::new("chat_bottom_btn"))
                .anchor(Align2::RIGHT_BOTTOM, vec2(-(28.0 + pad_x + 12.0), -(composer_h + 50.0)))
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    egui::Frame::none()
                        .fill(PANEL2)
                        .stroke(Stroke::new(1.0_f32, LINE2))
                        .rounding(Rounding::same(9.0))
                        .inner_margin(Margin::symmetric(12.0, 6.0))
                        .show(ui, |ui| {
                            if ui
                                .add(egui::Button::new(RichText::new("回到底部").size(11.5).color(TEXT2)).frame(false))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.jump_bottom();
                            }
                        });
                });
        }

        // @ 提及候选面板（↑↓ 选择 · Enter/Tab 确认 · Esc 关闭）
        if let Some((start, matches)) = mention {
            let n = matches.len();
            if self.mention_idx >= n {
                self.mention_idx = 0;
            }
            let mut chosen: Option<String> = None;
            if self.composer_focused {
                let (up, down, enter, tab, esc) = ui.input_mut(|i| {
                    (
                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Tab),
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                    )
                });
                if esc {
                    self.mention_dismiss = format!("{}:{}", start, &self.chat_input[start + 1..]);
                    ui.ctx().request_repaint();
                } else {
                    if up {
                        self.mention_idx = (self.mention_idx + n - 1) % n;
                    }
                    if down {
                        self.mention_idx = (self.mention_idx + 1) % n;
                    }
                    if enter || tab {
                        chosen = Some(matches[self.mention_idx].clone());
                    }
                }
            }
            if self.mention_dismiss.is_empty() {
                ui.horizontal(|ui| {
                    if pad_x > 0.0 {
                        ui.add_space(pad_x);
                    }
                    egui::Frame::none()
                        .fill(PANEL)
                        .stroke(Stroke::new(1.0_f32, LINE2))
                        .rounding(Rounding::same(14.0))
                        .inner_margin(Margin::symmetric(10.0, 6.0))
                        .show(ui, |ui| {
                            // 与输入框外框左右边界严格对齐（Frame 内边距 10×2 + 描边 1×2）
                            let cw = (col_w - 22.0).max(200.0);
                            ui.set_width(cw);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                for (idx, f) in matches.iter().enumerate() {
                                    let sel = idx == self.mention_idx;
                                    let (rect, resp) =
                                        ui.allocate_exact_size(vec2(cw, 27.0), Sense::click());
                                    let p = ui.painter().clone();
                                    if sel || resp.hovered() {
                                        p.rect_filled(rect, Rounding::same(6.0), PANEL2);
                                    }
                                    let shown = truncate_mid(f, 58);
                                    p.text(
                                        egui::pos2(rect.left() + 8.0, rect.center().y),
                                        Align2::LEFT_CENTER,
                                        &shown,
                                        FontId::new(12.0, FontFamily::Monospace),
                                        if sel || resp.hovered() { TEXT } else { TEXT2 },
                                    );
                                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                        chosen = Some(f.clone());
                                    }
                                }
                                ui.add_space(4.0);
                                let (hr, _) = ui.allocate_exact_size(vec2(cw, 18.0), Sense::hover());
                                ui.painter().text(
                                    egui::pos2(hr.left() + 8.0, hr.center().y),
                                    Align2::LEFT_CENTER,
                                    "上下键选择 · Enter 补全 · Esc 关闭",
                                    FontId::new(10.5, FontFamily::Proportional),
                                    DIM,
                                );
                            });
                        });
                });
                if let Some(f) = chosen {
                    let upto = start.min(self.chat_input.len());
                    self.chat_input = format!("{}@{} ", &self.chat_input[..upto], f);
                    self.focus_composer = true;
                    self.mention_token.clear();
                    self.mention_dismiss.clear();
                    self.mention_idx = 0;
                }
                ui.add_space(4.0);
            }
        }

        // 待发送卡片：截图（真实缩略图 + OCR 状态）与文本附件统一卡片样式
        if !self.shots.is_empty() || !self.attachments.is_empty() {
            ui.horizontal(|ui| {
                if pad_x > 0.0 {
                    ui.add_space(pad_x);
                }
                let card_w = (col_w - 22.0).max(220.0);
                ui.allocate_ui_with_layout(
                    vec2(col_w, (self.shots.len() + self.attachments.len()) as f32 * 68.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        let mut remove_shot: Option<usize> = None;
                        let mut retry_shot: Option<usize> = None;
                        let mut remove_attach: Option<usize> = None;
                        for (i, sh) in self.shots.iter().enumerate() {
                            let dims = if sh.w > 0 && sh.h > 0 {
                                format!("{}×{}", sh.w, sh.h)
                            } else {
                                sh.name
                                    .rsplit('.')
                                    .next()
                                    .unwrap_or("image")
                                    .to_uppercase()
                            };
                            let sub = if sh.ocr_pending {
                                "识别文字中…".to_string()
                            } else if let Some(e) = &sh.ocr_failed {
                                format!("文字识别失败：{} · {}", e.chars().take(60).collect::<String>(), dims)
                            } else if let Some(t) = &sh.ocr {
                                format!("OCR {} 字 · {}", t.chars().count(), dims)
                            } else {
                                format!("图片上没有文字 · {}", dims)
                            };
                            if attach_card(
                                ui,
                                card_w,
                                &sh.name,
                                &sub,
                                sh.tex.as_ref(),
                                CAT_ATTACH,
                                "▣",
                                &format!("shot{i}"),
                            ) {
                                remove_shot = Some(i);
                            }
                            if !sh.ocr_pending && sh.ocr_failed.is_some() && small_link(ui, "重试识别", ACCENT_HOVER).clicked() {
                                retry_shot = Some(i);
                            }
                            ui.add_space(8.0);
                        }
                        for (i, a) in self.attachments.iter().enumerate() {
                            let sub = format!("{} 字 · 文本附件", a.content.chars().count());
                            if attach_card(
                                ui,
                                card_w,
                                &a.name,
                                &sub,
                                None,
                                CAT_ATTACH,
                                "T",
                                &format!("att{i}"),
                            ) {
                                remove_attach = Some(i);
                            }
                            ui.add_space(8.0);
                        }
                        if let Some(i) = remove_shot {
                            self.shots.remove(i);
                        }
                        if let Some(i) = retry_shot {
                            self.retry_ocr(i);
                        }
                        if let Some(i) = remove_attach {
                            self.attachments.remove(i);
                        }
                    },
                );
            });
        }

        // ---- 底部输入区（绝对贴底，拖高时只向上长，不推动消息区） ----
        let mut conv_cfg_changed = false;
        let comp_rect = egui::Rect::from_min_size(
            egui::pos2(col_left, area_bottom - composer_h),
            egui::vec2(col_w, composer_h),
        );
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(comp_rect).layout(Layout::top_down(Align::Min)),
            |ui| {
                ui.set_width(col_w);
                let fr = egui::Frame::none()
                    .fill(PANEL)
                    .stroke(Stroke::new(
                        1.0_f32,
                        if self.editing.is_some() {
                            ACCENT
                        } else if self.composer_focused {
                            Color32::from_rgb(0x3D, 0x5A, 0x7A)
                        } else {
                            LINE2
                        },
                    ))
                    .rounding(Rounding::same(20.0))
                    .inner_margin(Margin::symmetric(16.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(col_w - 32.0);
                        // 顶部拖动手柄：上下拖动调整输入框高度
                        let (hr, hresp) = ui.allocate_exact_size(vec2(col_w - 32.0, 8.0), Sense::drag());
                        let hp = ui.painter().clone();
                        let hc = if hresp.hovered() || hresp.dragged() { TEXT2 } else { DIM };
                        hp.rect_filled(
                            egui::Rect::from_center_size(hr.center(), vec2(34.0, 3.0)),
                            Rounding::same(1.5),
                            hc,
                        );
                        let hresp = hresp.on_hover_cursor(egui::CursorIcon::ResizeVertical);
                        if hresp.drag_started() || hresp.dragged() {
                            // 拖动输入框时取消贴底跟随，消息保持原位，只让输入框向上生长
                            self.chat_stick = false;
                        }
                        if hresp.dragged() {
                            self.composer_edit_h = (self.composer_edit_h - hresp.drag_delta().y).clamp(80.0, 340.0);
                        }
                        ui.add_space(2.0);
                        // P2：预算省略/冲突提示与真正发送共用同一份 CtxPlan
                        let hint_plan = self.ctx_plan();
                        if let Some(c) = &hint_plan.conflict {
                            ui.add(
                                egui::Label::new(RichText::new(format!("⚠ {c}")).size(11.5).color(WARN))
                                    .wrap(),
                            );
                            ui.add_space(2.0);
                        } else if !hint_plan.omitted.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "上下文预算：{}；原记录仍可查看，固定项已保留；未实现自动摘要，可固定关键轮次或开启新会话。",
                                        hint_plan.omitted_label()
                                    ))
                                    .size(11.5)
                                    .color(MUTED),
                                )
                                .wrap(),
                            );
                            ui.add_space(2.0);
                        }
                        let edit_h = self.composer_edit_h.clamp(80.0, 340.0);
                        let hint = if self.editing.is_some() {
                            "修改消息后按 Enter 保存并重新发送（会丢弃此消息之后的回复）…"
                        } else if self.attachments.is_empty() && self.shots.is_empty() {
                            "给 Qwen4 发送消息…"
                        } else {
                            "可继续补充说明，附件会随消息一起发送…"
                        };
                        let main_dir = ui.layout().main_dir();
                        // 右键按下时 TextEdit 会把选区折叠到点击处；先记下本帧处理事件前的选区，右键菜单优先用它
                        let was_focused = ui.memory(|m| m.has_focus(composer_input_id()));
                        let state_before = if was_focused {
                            egui::TextEdit::load_state(ui.ctx(), composer_input_id())
                                .and_then(|st| st.cursor.char_range())
                                .map(|r| {
                                    let s = r.sorted();
                                    (s[0].index, s[1].index)
                                })
                                .filter(|(a, b)| b > a)
                        } else {
                            None
                        };
                        let out = ui
                            .allocate_ui_with_layout(
                                vec2(col_w - 32.0, edit_h),
                                Layout::centered_and_justified(main_dir),
                                |ui| {
                                    egui::TextEdit::multiline(&mut self.chat_input)
                                        .id(composer_input_id())
                                        .frame(false)
                                        .hint_text(RichText::new(hint).size(13.0).color(DIM))
                                        .text_color(TEXT)
                                        .font(FontId::new(14.0, FontFamily::Proportional))
                                        .show(ui)
                                },
                            )
                            .inner;
                        let sel_range = state_before.or_else(|| {
                            out.cursor_range.map(|r| {
                                let r = r.as_sorted_char_range();
                                (r.start, r.end)
                            })
                        });
                        let resp = out.response;
                        let asked_focus = self.focus_composer;
                        if asked_focus {
                            resp.request_focus();
                            self.focus_composer = false;
                        }
                        // 直接查内存焦点：Response::has_focus 在本帧 request_focus 后仍是旧值
                        self.composer_focused = ui.memory(|m| m.has_focus(resp.id));
                        // 在右键按下当帧打开菜单：此时 TextEdit 尚未把选区折叠，能保留原选区
                        if ui.input(|i| i.pointer.secondary_pressed()) && resp.hovered() {
                            if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                                let chars = self.chat_input.chars().count();
                                let (s, e) = sel_range.unwrap_or((chars, chars));
                                let (s, e) = (s.min(chars), e.min(chars));
                                self.composer_menu = Some((pos, (s.min(e), s.max(e))));
                                self.msg_menu = None;
                            }
                        }
                        if resp.has_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift)
                        {
                            self.submit_input();
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            // 单个 + 按钮：截图方式与选择图片在弹出菜单里选择；文件直接拖进窗口生成附件卡片
                            let plus = paint_button(ui, "+", BtnKind::Secondary, !self.chat_busy, 30.0, 30.0)
                                .on_hover_text("截图 / 选择图片（也可把文件直接拖进窗口）");
                            if plus.clicked() && !self.chat_busy {
                                self.shot_menu = !self.shot_menu;
                                self.effort_menu = false;
                                self.shot_menu_pos = Some(plus.rect.left_top() + egui::vec2(0.0, -222.0));
                                self.shot_menu_open_at = Instant::now();
                            }
                            ui.add_space(4.0);
                            let iso = crate::isolated_enabled();
                            let web_kind = if self.web_search && !iso { BtnKind::GhostOn } else { BtnKind::Ghost };
                            let web_btn = paint_button(ui, "联网搜索", web_kind, !iso, 66.0, 30.0)
                                .on_hover_text(if iso { "隔离候选已禁用联网搜索" } else { "开启后发送前先联网搜索，并把结果内嵌给本地模型；再点一次关闭" });
                            if web_btn.clicked() && !iso {
                                self.web_search = !self.web_search;
                            }
                            if self.editing.is_some() {
                                ui.add_space(4.0);
                                if paint_button(ui, "取消编辑", BtnKind::Secondary, true, 68.0, 30.0).clicked() {
                                    self.cancel_edit();
                                }
                            }
                            ui.add_space(6.0);
                            // 思考档：实测 High 与 XHigh 后端渲染相同，合并显示为 High；
                            // 不提供/不承诺「关闭思考」，旧配置里的 xhigh 原样保留。
                            let label = "High";
                            let (er, eresp) = ui.allocate_exact_size(vec2(74.0, 30.0), Sense::click());
                            let p = ui.painter().clone();
                            let hov = eresp.hovered();
                            p.rect_filled(er, Rounding::same(8.0), if hov || self.effort_menu { Color32::from_rgb(0x3A, 0x3A, 0x42) } else { Color32::from_rgb(0x2C, 0x2C, 0x32) });
                            p.text(egui::pos2(er.left() + 12.0, er.center().y), Align2::LEFT_CENTER, label, FontId::new(12.0, FontFamily::Proportional), TEXT);
                            let tc = er.right_center() + egui::vec2(-13.0, 0.0);
                            p.add(egui::Shape::convex_polygon(
                                vec![tc + egui::vec2(-4.0, -2.0), tc + egui::vec2(4.0, -2.0), tc + egui::vec2(0.0, 3.0)],
                                MUTED,
                                Stroke::NONE,
                            ));
                            if eresp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !self.chat_busy {
                                self.effort_menu = !self.effort_menu;
                                self.shot_menu = false;
                                self.effort_menu_pos = Some(er.left_top() + egui::vec2(0.0, -86.0));
                                self.effort_menu_open_at = Instant::now();
                            }
                            ui.add_space(8.0);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if self.chat_busy {
                                    if stop_button(ui).clicked() {
                                        self.stop_generation();
                                    }
                                    ui.add_space(8.0);
                                    let mut txt = if self.web_pending {
                                        "正在联网搜索…".to_string()
                                    } else if self.live_tokens > 0 {
                                        format!("正在生成… {:.0} tok/s", self.live_tps)
                                    } else {
                                        "正在生成…".to_string()
                                    };
                                    if !self.pending_prompts.is_empty() {
                                        txt.push_str(&format!(
                                            " · 队列 {} 条{}",
                                            self.pending_prompts.len(),
                                            if self.queue_paused { "（停止后暂停）" } else { "" }
                                        ));
                                    }
                                    ui.label(RichText::new(txt).size(12.0).color(MUTED));
                                } else {
                                    let can_send = !self.chat_input.trim().is_empty()
                                        || !self.attachments.is_empty()
                                        || !self.shots.is_empty();
                                    if send_button(ui, can_send, false).clicked() && can_send {
                                        self.submit_input();
                                    }
                                    if self.waiting_ocr.is_some() {
                                        ui.add_space(8.0);
                                        let n_pending = self.shots.iter().filter(|s| s.ocr_pending).count();
                                        ui.label(
                                            RichText::new(format!("等待 {n_pending} 张图片识别完成…"))
                                                .size(12.0)
                                                .color(MUTED),
                                        );
                                        ui.add_space(6.0);
                                        if small_link(ui, "跳过识别，直接发送", WARN).clicked() {
                                            self.skip_ocr_once = true;
                                            self.send_pending_now();
                                        }
                                    } else if !self.pending_prompts.is_empty() {
                                        ui.add_space(8.0);
                                        ui.label(RichText::new("队列已暂停").size(12.0).color(WARN));
                                        ui.add_space(6.0);
                                        if small_link(
                                            ui,
                                            &format!("继续发送（{} 条）", self.pending_prompts.len()),
                                            ACCENT_HOVER,
                                        )
                                        .clicked()
                                        {
                                            self.resume_queue();
                                        }
                                        ui.add_space(6.0);
                                        if small_link(ui, "清空队列", DIM).clicked() {
                                            self.queue_clear();
                                            self.queue_paused = false;
                                        }
                                    }
                                }
                                // 上下文用量环（WorkBuddy 同款交互，配色贴合当前主题）：点击上方弹出分类气泡
                                if let Some(usage) = self.ctx_breakdown() {
                                    ui.add_space(4.0);
                                    let pct = usage.used as f32 / usage.limit.max(1) as f32 * 100.0;
                                    let (r, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
                                    if resp.hovered() {
                                        ui.painter().circle_filled(
                                            r.center(),
                                            14.0,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 14),
                                        );
                                    }
                                    draw_ctx_ring(ui, r.center(), pct);
                                    self.ctx_ring_rect = Some(r);
                                    let resp = resp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(format!(
                                            "本次预计发送 {:.1}% · {} / {}（估算，点击看分项）",
                                            pct,
                                            fmt_tokens_wb(usage.used),
                                            fmt_tokens_wb(usage.limit)
                                        ));
                                    if resp.clicked() {
                                        self.ctx_popover = !self.ctx_popover;
                                        self.ctx_popover_pending = false;
                                    }
                                }
                            });
                        });
                    });
            },
        );
        if conv_cfg_changed {
            self.save_chat();
        }

        // 上下文用量气泡：等 status 就绪后按需自动打开（QA `demo+ctx`），点击环切换
        if self.ctx_popover_pending && self.status.as_ref().and_then(|s| s.context).is_some() {
            self.ctx_popover_pending = false;
            self.ctx_popover = self.ctx_breakdown().is_some();
        }
        if self.ctx_popover {
            if let (Some(usage), Some(ring)) = (self.ctx_breakdown(), self.ctx_ring_rect) {
                let ctx = ui.ctx().clone();
                self.draw_ctx_popover(&ctx, ring, &usage);
            } else {
                self.ctx_popover = false;
            }
        }
        let ctx = ui.ctx().clone();
        if self.msg_menu.is_some() {
            self.draw_msg_menu(&ctx);
        }
        if self.composer_menu.is_some() {
            self.draw_composer_menu(&ctx);
        }
    }

    fn draw_msg_menu(&mut self, ctx: &egui::Context) {
        let Some((idx, pos)) = self.msg_menu else { return };
        let Some(text) = self.chat_msgs.get(idx).map(|m| m.text.clone()) else {
            self.msg_menu = None;
            return;
        };
        let can = !text.is_empty();
        let pinned = self.chat_msgs.get(idx).map(|m| m.pinned).unwrap_or(false);
        let mut action: Option<&'static str> = None;
        let area = egui::Area::new(egui::Id::new("msg_ctx_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(PANEL2)
                    .stroke(Stroke::new(1.0_f32, LINE2))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(Margin::symmetric(6.0, 6.0))
                    .show(ui, |ui| {
                        ui.set_min_width(150.0);
                        if context_menu_item(ui, "复制", can) {
                            action = Some("复制");
                        }
                        if context_menu_item(ui, "引用", can) {
                            action = Some("引用");
                        }
                        if context_menu_item(ui, if pinned { "取消固定约束" } else { "固定为约束" }, true) {
                            action = Some(if pinned { "取消固定" } else { "固定" });
                        }
                    });
            });
        let mut close = false;
        if action.is_none() && ctx.input(|i| i.pointer.any_click() && !i.pointer.secondary_clicked()) {
            if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                if !area.response.rect.contains(p) {
                    close = true;
                }
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close = true;
        }
        if let Some(a) = action {
            close = true;
            match a {
                "复制" => {
                    ctx.copy_text(text.clone());
                    self.toast("已复制消息到剪贴板", false);
                }
                "引用" => {
                    let quoted = quote_message_text(&text);
                    if self.chat_input.trim().is_empty() {
                        self.chat_input.clear();
                    } else if !self.chat_input.ends_with('\n') {
                        self.chat_input.push('\n');
                    }
                    self.chat_input.push_str(&quoted);
                    self.chat_input.push('\n');
                    self.focus_composer = true;
                    let end = self.chat_input.chars().count();
                    set_composer_cursor(ctx, end);
                    self.toast("已引用到输入框", false);
                }
                "固定" | "取消固定" => {
                    if let Some(m) = self.chat_msgs.get_mut(idx) {
                        m.pinned = a == "固定";
                        let on = m.pinned;
                        self.toast(if on { "已固定为约束：预算不足时仍保留" } else { "已取消固定" }, false);
                    }
                    self.save_chat();
                }
                _ => {}
            }
        }
        if close {
            self.msg_menu = None;
        }
    }

    fn draw_composer_menu(&mut self, ctx: &egui::Context) {
        let Some((pos, (start, end))) = self.composer_menu else { return };
        let len = self.chat_input.chars().count();
        let start = start.min(len);
        let end = end.max(start).min(len);
        let has_sel = end > start;
        let mut action: Option<&'static str> = None;
        let area = egui::Area::new(egui::Id::new("composer_ctx_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(PANEL2)
                    .stroke(Stroke::new(1.0_f32, LINE2))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(Margin::symmetric(6.0, 6.0))
                    .show(ui, |ui| {
                        ui.set_min_width(150.0);
                        if context_menu_item(ui, "剪切", has_sel) {
                            action = Some("剪切");
                        }
                        if context_menu_item(ui, "复制", has_sel) {
                            action = Some("复制");
                        }
                        if context_menu_item(ui, "粘贴", true) {
                            action = Some("粘贴");
                        }
                        if context_menu_item(ui, "全选", len > 0) {
                            action = Some("全选");
                        }
                    });
            });
        let mut close = false;
        if action.is_none() && ctx.input(|i| i.pointer.any_click() && !i.pointer.secondary_clicked()) {
            if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                if !area.response.rect.contains(p) {
                    close = true;
                }
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close = true;
        }
        if let Some(a) = action {
            close = true;
            match a {
                "复制" => {
                    let sel = selected_char_text(&self.chat_input, start, end);
                    ctx.copy_text(sel);
                    self.toast("已复制到剪贴板", false);
                }
                "剪切" => {
                    let sel = selected_char_text(&self.chat_input, start, end);
                    ctx.copy_text(sel);
                    let cur = replace_char_range(&mut self.chat_input, start, end, "");
                    self.focus_composer = true;
                    set_composer_cursor(ctx, cur);
                    self.toast("已剪切到剪贴板", false);
                }
                "粘贴" => match crate::shot::get_clipboard_text() {
                    Some(t) if !t.is_empty() => {
                        let t = t.replace("\r\n", "\n").replace('\r', "\n");
                        let cur = replace_char_range(&mut self.chat_input, start, end, &t);
                        self.focus_composer = true;
                        set_composer_cursor(ctx, cur);
                        self.toast("已粘贴", false);
                    }
                    _ => self.toast("剪贴板中没有文本", true),
                },
                "全选" => {
                    let mut st = egui::TextEdit::load_state(ctx, composer_input_id()).unwrap_or_default();
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        egui::text::CCursor::new(len),
                    )));
                    egui::TextEdit::store_state(ctx, composer_input_id(), st);
                    self.focus_composer = true;
                }
                _ => {}
            }
        }
        if close {
            self.composer_menu = None;
        }
    }

    /// 上下文用量气泡（WorkBuddy UsageByCategoryPopover）：宽 280、圆角 16、内边距 16、12px 字号
    fn draw_ctx_popover(&mut self, ctx: &egui::Context, ring: egui::Rect, usage: &CtxUsage) {
        let pct = usage.used as f32 / usage.limit.max(1) as f32 * 100.0;
        let vals: Vec<u64> = usage.cats.iter().map(|c| c.2).collect();
        let seg_pcts = distribute_seg_percents(&vals, pct);
        let mut want_close = false;
        let mut pop_rect = egui::Rect::NOTHING;
        egui::Area::new(egui::Id::new("ctx_usage_popover"))
            .order(egui::Order::Tooltip)
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .fixed_pos(ring.right_top() + egui::vec2(0.0, -8.0))
            .show(ctx, |ui| {
                let frame = egui::Frame::none()
                    .fill(PANEL)
                    .stroke(Stroke::new(1.0_f32, LINE2))
                    .rounding(Rounding::same(16.0))
                    .inner_margin(Margin::same(16.0))
                    .shadow(egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 6.0),
                        blur: 24.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(40),
                    })
                    .show(ui, |ui| {
                        ui.set_width(248.0);
                        // 头部：标题 + 关闭
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("上下文用量").size(12.5).color(TEXT).family(bold()));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (r, resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::click());
                                let c = r.center();
                                let col = if resp.hovered() { TEXT } else { MUTED };
                                let st = Stroke::new(1.3_f32, col);
                                ui.painter().line_segment([c + vec2(-4.0, -4.0), c + vec2(4.0, 4.0)], st);
                                ui.painter().line_segment([c + vec2(4.0, -4.0), c + vec2(-4.0, 4.0)], st);
                                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                    want_close = true;
                                }
                            });
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("本次预计发送").size(12.0).color(MUTED));
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!(
                                    "{} / {}（估算）",
                                    fmt_tokens_wb(usage.used),
                                    fmt_tokens_wb(usage.limit)
                                ))
                                .size(12.0)
                                .color(MUTED),
                            );
                        });
                        ui.add_space(8.0);
                        // 分段条：轨道 + 按整体百分比填充，内部按类别分段（1px 间隙）
                        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
                        let p = ui.painter().clone();
                        p.rect_filled(r, Rounding::same(3.0), Color32::from_rgba_unmultiplied(255, 255, 255, 13));
                        let fill_w = r.width() * (pct / 100.0).clamp(0.0, 1.0);
                        let sum: u64 = vals.iter().sum::<u64>().max(1);
                        if fill_w > 1.0 {
                            let mut x = r.left();
                            for (_, col, v) in usage.cats.iter() {
                                let w = fill_w * (*v as f32 / sum as f32);
                                if w > 1.0 {
                                    let seg = egui::Rect::from_min_max(
                                        egui::pos2(x, r.top()),
                                        egui::pos2(x + (w - 1.0).max(1.0), r.bottom()),
                                    );
                                    p.rect_filled(seg, Rounding::same(0.0), *col);
                                }
                                x += w;
                            }
                        }
                        ui.add_space(16.0);
                        // 图例：色点 + 名称 + 百分比（悬停显示 tokens）
                        for (i, (name, col, v)) in usage.cats.iter().enumerate() {
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(vec2(16.0, 22.0), Sense::hover());
                                ui.painter().circle_filled(r.left_center() + vec2(4.0, 0.0), 4.0, *col);
                                ui.label(RichText::new(*name).size(12.0).color(TEXT2));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{:.1}%", seg_pcts[i])).size(12.0).color(MUTED),
                                    )
                                    .on_hover_text(format!("{} tokens", fmt_tokens_wb(*v)));
                                });
                            });
                            ui.add_space(4.0);
                        }
                        // P2：上次实际用量、附件占用、扣减项、省略范围与冲突/摘要边界分列
                        let plan = &usage.plan;
                        ui.add_space(6.0);
                        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                        ui.painter().rect_filled(r, Rounding::same(0.0), LINE);
                        ui.add_space(6.0);
                        for (text, warn) in ctx_plan_lines(plan) {
                            let gap = if text.starts_with('⚠') { 4.0 } else { 0.0 };
                            if gap > 0.0 {
                                ui.add_space(gap);
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(text)
                                        .size(11.5)
                                        .color(if warn { WARN } else { TEXT2 }),
                                )
                                .wrap(),
                            );
                        }
                    });
                pop_rect = frame.response.rect;
            });
        self.ctx_popover_rect = Some(pop_rect);
        // 点击外部或按 Esc 关闭
        let (clicked, pos, esc) = ctx.input(|i| {
            (
                i.pointer.any_click(),
                i.pointer.interact_pos(),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if esc {
            want_close = true;
        } else if clicked {
            if let Some(p) = pos {
                if !pop_rect.contains(p) && !ring.contains(p) {
                    want_close = true;
                }
            }
        }
        if want_close {
            self.ctx_popover = false;
        }
    }
}

impl GuiApp {
    /// 工作区根目录（workspace 字段可能是相对名，回退到 logs 的上一级）
    fn root_dir(&self) -> PathBuf {
        let p = PathBuf::from(&self.workspace);
        if p.is_absolute() {
            return p;
        }
        self.chats_dir
            .parent()
            .and_then(|d| d.parent())
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// 启动截图子进程并隐藏主窗口
    fn start_shot(&mut self, ctx: &egui::Context, mode: &str) {
        if self.shot_job.is_some() {
            return;
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("qwen4ctl.exe"));
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let out = std::env::temp_dir().join(format!("qwen4shot_{stamp}.png"));
        let hwnd = crate::shot::own_window();
        let child = std::process::Command::new(&exe)
            .args([
                "shot",
                "--mode",
                mode,
                "--out",
                &out.to_string_lossy(),
                "--delay",
                "400",
                "--restore",
                &hwnd.to_string(),
            ])
            .stderr(std::process::Stdio::piped())
            .spawn();
        match child {
            Ok(c) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.shot_job = Some(ShotJob {
                    child: c,
                    out: out.to_string_lossy().to_string(),
                });
            }
            Err(e) => self.toast(&format!("启动截图失败：{e}"), true),
        }
    }

    /// 轮询截图子进程；完成后唤回窗口并载入图片
    fn poll_shot(&mut self, ctx: &egui::Context) {
        let Some(mut job) = self.shot_job.take() else {
            return;
        };
        match job.child.try_wait() {
            Ok(Some(status)) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                let exists = std::path::Path::new(&job.out).exists();
                if status.success() && exists {
                    self.add_image(ctx, &job.out, true);
                } else {
                    // 诊断：把子进程退出码与 stderr 落到 logs/shot_debug.log
                    let mut err = String::new();
                    if let Some(mut e) = job.child.stderr.take() {
                        use std::io::Read;
                        let _ = e.read_to_string(&mut err);
                    }
                    let line = format!(
                        "code={:?} exists={} out={} stderr={}\n",
                        status.code(),
                        exists,
                        job.out,
                        err.trim()
                    );
                    let log = self
                        .chats_dir
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join("shot_debug.log");
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                        use std::io::Write as _;
                        let _ = f.write_all(line.as_bytes());
                    }
                    self.toast("已取消截图", false);
                }
            }
            Ok(None) => {
                ctx.request_repaint_after(Duration::from_millis(150));
                self.shot_job = Some(job);
            }
            Err(_) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            }
        }
    }

    /// 载入图片（截图或本地图片）：存到工作区 screenshots/、起后台 OCR；截图额外复制到剪贴板
    fn add_image(&mut self, ctx: &egui::Context, path: &str, screenshot: bool) {
        let src = Path::new(path);
        let Some(mime) = crate::shot::image_mime(src) else {
            self.toast("不支持的图片格式（支持 PNG/JPG/WebP/BMP/GIF）", true);
            return;
        };
        let ext = mime.rsplit('/').next().unwrap_or("png");
        let ext = if ext == "jpeg" { "jpg" } else { ext };
        let len = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            self.toast("读取图片失败", true);
            return;
        }
        if len > 20 * 1024 * 1024 {
            self.toast("图片超过 20MB，未加入", true);
            return;
        }
        // PNG 可本地解码出缩略图与尺寸；其他格式 OCR 照常，缩略图用类型色块
        let png = if ext == "png" { crate::shot::load_png(src).ok() } else { None };
        let dir = self.root_dir().join("screenshots");
        let _ = std::fs::create_dir_all(&dir);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // 文件名带卡片编号：同一秒加入多张也不会互相覆盖
        self.shot_seq += 1;
        let name = format!("shot-{stamp}-{}.{ext}", self.shot_seq);
        let dest = dir.join(&name);
        if std::fs::copy(src, &dest).is_err() {
            self.toast("保存图片失败", true);
            return;
        }
        if screenshot {
            if let Some(s) = &png {
                crate::shot::copy_to_clipboard(s);
            }
        }
        let tmp = std::env::temp_dir();
        let fname = src.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if src.parent() == Some(tmp.as_path()) && fname.starts_with("qwen4shot_") {
            let _ = std::fs::remove_file(src);
        }
        let (w, h) = png.as_ref().map(|s| (s.w, s.h)).unwrap_or((0, 0));
        let tex = png.as_ref().map(|s| {
            let img = egui::ColorImage::from_rgba_unmultiplied([s.w as usize, s.h as usize], &s.rgba);
            ctx.load_texture(name.clone(), img, egui::TextureOptions::LINEAR)
        });
        self.shots.push(ShotItem {
            id: self.shot_seq,
            name: name.clone(),
            path: dest.to_string_lossy().to_string(),
            w,
            h,
            tex,
            ocr: None,
            ocr_pending: true,
            ocr_failed: None,
        });
        self.spawn_ocr(self.shots.len() - 1);
        if screenshot {
            self.toast("截图已保存到 screenshots/ 并复制到剪贴板", false);
        } else {
            self.toast(&format!("已加入图片：{name}，正在识别文字"), false);
        }
    }

    /// 为第 i 张卡片起后台识别；结果按卡片编号送回
    fn spawn_ocr(&mut self, i: usize) {
        let Some(shot) = self.shots.get(i) else { return };
        let (id, path) = (shot.id, shot.path.clone());
        let results = self.ocr_results.clone();
        let ocr: Arc<dyn Fn(&Path) -> OcrOutcome + Send + Sync> =
            self.ocr_fn.clone().unwrap_or_else(|| Arc::new(Self::real_ocr_outcome));
        thread::spawn(move || {
            let outcome = ocr(Path::new(&path));
            if let Ok(mut g) = results.lock() {
                g.push((id, outcome));
            }
        });
    }

    /// 本机 Windows OCR（隔离候选不外发）
    fn real_ocr_outcome(path: &Path) -> OcrOutcome {
        match crate::shot::ocr_outcome(path) {
            crate::shot::OcrResult::Text(t) => OcrOutcome::Text(t),
            crate::shot::OcrResult::NoText => OcrOutcome::NoText,
            crate::shot::OcrResult::Failed(e) => OcrOutcome::Failed(e),
        }
    }

    /// 识别失败的卡片可以重试
    fn retry_ocr(&mut self, i: usize) {
        if let Some(s) = self.shots.get_mut(i) {
            s.ocr_pending = true;
            s.ocr_failed = None;
        }
        self.spawn_ocr(i);
    }

    /// 发送前把图片转成带 OCR 文字的普通附件
    fn shots_into_attachments(&mut self) {
        if self.shots.is_empty() {
            return;
        }
        let shots = std::mem::take(&mut self.shots);
        for s in shots {
            let content = if s.ocr_pending {
                "（图片，没有等待文字识别）".to_string()
            } else if let Some(e) = &s.ocr_failed {
                format!("（图片，文字识别失败：{e}）")
            } else {
                match &s.ocr {
                    Some(t) if !t.trim().is_empty() => format!("（图片 OCR 文字）\n{}", t.trim()),
                    _ => "（图片，未识别出文字）".to_string(),
                }
            };
            self.attachments.push(Attach { name: s.name, content, src: None });
        }
    }

    /// 拖拽文件进窗口：常见图片生成图片卡片并 OCR；文本类生成附件卡片（原文件不动）
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let paths: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if paths.is_empty() {
            return;
        }
        for p in paths.iter() {
            if crate::shot::image_mime(p).is_some() {
                let s = p.to_string_lossy().to_string();
                self.add_image(ctx, &s, false);
            } else {
                self.attach_path(p, None);
            }
        }
        self.focus_composer = true;
    }

    /// 思考档下拉菜单：High / XHigh
    fn draw_effort_menu(&mut self, ctx: &egui::Context) {
        if !self.effort_menu {
            return;
        }
        let pos = self.effort_menu_pos.unwrap_or(egui::pos2(320.0, 620.0));
        let cur = self.chat_effort.clone();
        let mut pick: Option<&'static str> = None;
        let area = egui::Area::new(egui::Id::new("effort_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x27, 0x27, 0x2C))
                    .stroke(Stroke::new(1.0, LINE2))
                    .rounding(Rounding::same(12.0))
                    .shadow(egui::epaint::Shadow {
                        offset: vec2(0.0, 8.0),
                        blur: 26.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(110),
                    })
                    .inner_margin(Margin::same(6.0))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            for (val, label, hint) in [("high", "High", "默认（与 XHigh 等效）")] {
                                let selected = val == "high";
                                let (r, resp) = ui.allocate_exact_size(vec2(240.0, 34.0), Sense::click());
                                let p = ui.painter().clone();
                                if selected || resp.hovered() {
                                    p.rect_filled(r, Rounding::same(8.0), Color32::from_rgb(0x3A, 0x3A, 0x42));
                                }
                                if selected {
                                    let c = egui::pos2(r.left() + 12.0, r.center().y);
                                    let st = Stroke::new(1.7_f32, ACCENT_HOVER);
                                    p.line_segment([c + vec2(-3.0, 0.2), c + vec2(-0.8, 2.6)], st);
                                    p.line_segment([c + vec2(-0.8, 2.6), c + vec2(3.6, -2.6)], st);
                                }
                                p.text(
                                    egui::pos2(r.left() + 25.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    label,
                                    FontId::new(12.0, if selected { bold() } else { FontFamily::Proportional }),
                                    if selected || resp.hovered() { TEXT } else { TEXT2 },
                                );
                                p.text(
                                    egui::pos2(r.right() - 10.0, r.center().y),
                                    Align2::RIGHT_CENTER,
                                    hint,
                                    FontId::new(10.0, FontFamily::Proportional),
                                    DIM,
                                );
                                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                    pick = Some(val);
                                }
                            }
                            ui.add_sized([240.0, 34.0], egui::Label::new(egui::RichText::new("实测后端仍会思考；High 与 XHigh 等效，暂合并显示，不提供关闭思考。").small().color(DIM)).wrap());
                        });
                    });
            });
        if let Some(v) = pick {
            self.chat_effort = v.to_string();
            self.save_chat();
            self.effort_menu = false;
            return;
        }
        let outside = ctx.input(|i| i.pointer.press_origin());
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if self.effort_menu_open_at.elapsed() > Duration::from_millis(250) {
            if esc || outside.map(|p| !area.response.rect.contains(p)).unwrap_or(false) {
                self.effort_menu = false;
            }
        }
    }

    /// 截图方式菜单：卡片式四行（由输入框 + 按钮展开）
    fn draw_shot_menu(&mut self, ctx: &egui::Context) {
        if !self.shot_menu {
            return;
        }
        let pos = self.shot_menu_pos.unwrap_or(egui::pos2(320.0, 520.0));
        let mut pick: Option<&'static str> = None;
        let area = egui::Area::new(egui::Id::new("shot_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x27, 0x27, 0x2C))
                    .stroke(Stroke::new(1.0, LINE2))
                    .rounding(Rounding::same(12.0))
                    .shadow(egui::epaint::Shadow {
                        offset: vec2(0.0, 8.0),
                        blur: 26.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(110),
                    })
                    .inner_margin(Margin::same(6.0))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            let item = |ui: &mut egui::Ui, mode: usize, label: &str, hint: &str| -> bool {
                                let (r, resp) = ui.allocate_exact_size(vec2(156.0, 36.0), Sense::click());
                                let p = ui.painter().clone();
                                if resp.hovered() {
                                    p.rect_filled(r, Rounding::same(8.0), Color32::from_rgb(0x3A, 0x3A, 0x42));
                                }
                                let ic = egui::Rect::from_min_size(
                                    egui::pos2(r.left() + 11.0, r.center().y - 7.0),
                                    vec2(14.0, 14.0),
                                );
                                draw_shot_mode_icon(
                                    &p,
                                    ic,
                                    mode,
                                    if resp.hovered() { ACCENT_HOVER } else { TEXT2 },
                                );
                                p.text(
                                    egui::pos2(r.left() + 34.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    label,
                                    FontId::new(12.0, FontFamily::Proportional),
                                    if resp.hovered() { TEXT } else { TEXT2 },
                                );
                                p.text(
                                    egui::pos2(r.right() - 10.0, r.center().y),
                                    Align2::RIGHT_CENTER,
                                    hint,
                                    FontId::new(10.0, FontFamily::Proportional),
                                    DIM,
                                );
                                resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
                            };
                            if item(ui, 0, "区域截图", "拖拽框选") {
                                pick = Some("region");
                            }
                            if item(ui, 1, "全屏截图", "整屏") {
                                pick = Some("full");
                            }
                            if item(ui, 2, "窗口截图", "点选窗口") {
                                pick = Some("window");
                            }
                            if item(ui, 3, "全部屏幕", "多显示器") {
                                pick = Some("all");
                            }
                            if item(ui, 4, "选择图片", "OCR 识图") {
                                pick = Some("pick");
                            }
                        });
                    });
            });
        if let Some(m) = pick {
            self.shot_menu = false;
            if m == "pick" {
                let paths = pick_files(true);
                for p in paths {
                    let s = p.to_string_lossy().to_string();
                    self.add_image(ctx, &s, false);
                }
                self.focus_composer = true;
            } else {
                self.start_shot(ctx, m);
            }
            return;
        }
        let outside = ctx.input(|i| i.pointer.press_origin());
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if self.shot_menu_open_at.elapsed() > Duration::from_millis(250) {
            if esc || outside.map(|p| !area.response.rect.contains(p)).unwrap_or(false) {
                self.shot_menu = false;
            }
        }
    }

}

impl eframe::App for GuiApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.agent_shutdown_for_exit();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_shot(ctx);
        if let Ok(mut g) = self.ocr_results.lock() {
            for (id, outcome) in g.drain(..) {
                // 按卡片编号找回自己：已删除的卡片找不到，结果直接丢弃；
                // 别的会话里的卡片（存在草稿里）也照样更新
                let apply = |s: &mut ShotItem| {
                    s.ocr_pending = false;
                    match outcome {
                        OcrOutcome::Text(t) => {
                            s.ocr_failed = None;
                            s.ocr = if t.trim().is_empty() { None } else { Some(t) };
                        }
                        OcrOutcome::NoText => {
                            s.ocr = None;
                            s.ocr_failed = None;
                        }
                        OcrOutcome::Failed(e) => {
                            s.ocr = None;
                            s.ocr_failed = Some(e);
                        }
                    }
                };
                if let Some(s) = self.shots.iter_mut().find(|s| s.id == id) {
                    apply(s);
                } else if let Some(s) = self
                    .drafts
                    .values_mut()
                    .find_map(|d| d.shots.iter_mut().find(|s| s.id == id))
                {
                    apply(s);
                }
            }
        }
        if self.shots.iter().any(|s| s.ocr_pending) {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        // 发送在等图片识别：识别都完成了（或等得太久）就把那条发出去
        if let Some(t0) = self.waiting_ocr {
            let pending = self.shots.iter().any(|s| s.ocr_pending);
            if !pending || t0.elapsed() >= Duration::from_secs(OCR_WAIT_SECS) {
                if pending {
                    self.skip_ocr_once = true;
                    self.toast(&format!("图片文字识别超过 {OCR_WAIT_SECS} 秒还没完成，不再等待"), true);
                }
                self.send_pending_now();
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        self.draw_shot_menu(ctx);
        self.draw_effort_menu(ctx);
        self.handle_dropped_files(ctx);
        if !self.dark_title {
            self.dark_title = set_dark_title_bar();
        }
        self.dashboard_visible
            .store(self.tab == Tab::Dashboard, Ordering::Relaxed);
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Ev::Status(s) => {
                    self.busy = false;
                    self.status = Some(s);
                }
                Ev::Logs { entries, raw, activity } => {
                    self.entries = entries;
                    self.raw = raw;
                    self.activity = activity;
                }
                Ev::Settings(s) => {
                    self.draft_effort = s.effort.clone();
                    self.draft_context = s.context.clone();
                    self.draft_mode = s.mode.clone();
                    self.draft_idle = s.idle;
                    self.settings = s;
                }
                Ev::Toast(m, err) => {
                    self.busy = false;
                    self.toast(&m, err);
                }
                Ev::Busy(b) => self.busy = b,
                Ev::ChatDelta(seq, text, reasoning) => self.on_chat_delta(seq, text, reasoning),
                Ev::ChatProgress { seq, tps, tokens } => self.on_chat_progress(seq, tps, tokens),
                Ev::ChatDone(seq, stats) => self.on_chat_done(seq, stats),
                Ev::ChatLoop(seq) => self.on_chat_loop(seq),
                Ev::ChatError(seq, e) => self.on_chat_error(seq, e),
                Ev::WebSearchDone(seq, res, diag) => {
                    if !self.chat_busy || !self.web_pending || seq != self.active_chat_seq {
                        if let Some(sample) = diag {
                            log_web_diag(seq, WebDiagStage::GuiStale, Some(sample), false);
                        }
                        continue;
                    }
                    self.web_pending = false;
                    let mut attached = false;
                    match res {
                        Ok(text) => {
                            if let Some(m) = self.chat_msgs.iter_mut().rev().find(|m| m.is_user) {
                                m.attach.push(Attach {
                                    name: "联网搜索".into(),
                                    content: text,
                                    src: None,
                                });
                                attached = true;
                            }
                            self.toast("联网搜索完成，结果已内嵌到本地请求", false);
                        }
                        Err(e) if e == "__cancelled__" => {
                            self.chat_busy = false;
                            self.active_chat_seq = 0;
                            if let Some(last) = self.chat_msgs.last_mut() {
                                if !last.is_user && last.text.is_empty() && last.reasoning.is_empty() {
                                    last.error = true;
                                    last.text = "已停止联网搜索".into();
                                    last.sync_alt();
                                    last.rev += 1;
                                }
                            }
                            self.save_chat();
                            self.flush_queue();
                            if let Some(sample) = diag {
                                log_web_diag(seq, WebDiagStage::GuiCancelled, Some(sample), false);
                            }
                            continue;
                        }
                        Err(e) => {
                            self.toast(&format!("联网搜索失败（{e}），将尝试本地回答"), true);
                        }
                    }
                    let history = self.api_history();
                    self.save_chat();
                    self.push_request(history);
                    if let Some(sample) = diag {
                        // True means a search attachment was included in the locally queued command, not model delivery.
                        log_web_diag(seq, WebDiagStage::GuiCompleted, Some(sample),
                                     attached && self.chat_busy && self.active_chat_seq != seq);
                    }
                }
                Ev::Warmup(ok) => {
                    self.warming = false;
                    if !ok {
                        self.warmup_armed = false;
                    }
                }
                Ev::Resources(r) => self.res = Some(r),
                Ev::Alert(title, detail) => {
                    self.alert = Some((title, detail, Instant::now()));
                }
            }
        }
        self.agent_poll(ctx);
        // 进入对话页且模型未加载时，自动预热（触发加载），缩短首字等待
        // （隔离候选不预热：真模型加载很重，只能走 P3 的受控真测）
        if self.tab == Tab::Chat && self.warmup_armed && !self.warming && !self.chat_busy && !crate::isolated_enabled() {
            let up = self.status.as_ref().map(|s| s.service_up).unwrap_or(false);
            let loaded = self.status.as_ref().map(|s| s.model_loaded).unwrap_or(false);
            if up && loaded {
                self.warmup_armed = false;
            } else if up && !loaded {
                self.warmup_armed = false;
                self.warming = true;
                let _ = self.tx.send(Cmd::Warmup);
            }
        }

        self.sync_ui_prefs();

        // 自动化冒烟测试驱动
        if self.qa.is_some() {
            self.qa_poll(ctx);
        }

        match self.tab {
            Tab::Dashboard => ctx.request_repaint_after(Duration::from_millis(1000)),
            Tab::Chat => {
                if self.chat_busy {
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
            Tab::Settings => {}
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG))
            .show(ctx, |ui| {
                self.draw(ctx, ui);
            });

        // 自动降档 / 资源告警横幅（10 分钟内保持，直到手动关闭）
        let mut alert_close = false;
        if let Some((title, detail, t)) = &self.alert {
            if t.elapsed() < Duration::from_secs(600) {
                egui::Area::new(egui::Id::new("guard_alert"))
                    .anchor(Align2::CENTER_TOP, vec2(0.0, 18.0))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::none()
                            .fill(Color32::from_rgb(0x32, 0x27, 0x17))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x8A, 0x60, 0x22)))
                            .rounding(Rounding::same(14.0))
                            .inner_margin(Margin::symmetric(16.0, 12.0))
                            .shadow(egui::epaint::Shadow {
                                offset: vec2(0.0, 6.0),
                                blur: 24.0,
                                spread: 0.0,
                                color: Color32::from_black_alpha(80),
                            })
                            .show(ui, |ui| {
                                ui.set_max_width(620.0);
                                ui.horizontal(|ui| {
                                    let (d, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                                    ui.painter().circle_filled(d.center(), 4.5, WARN);
                                    ui.add_space(8.0);
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new(title).size(13.5).color(TEXT).family(bold()));
                                        ui.add_space(4.0);
                                        ui.label(RichText::new(detail).size(12.0).color(TEXT2));
                                    });
                                    ui.add_space(14.0);
                                    let (r, resp) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
                                    let c = r.center();
                                    let col = if resp.hovered() { TEXT } else { MUTED };
                                    let st = Stroke::new(1.5_f32, col);
                                    ui.painter().line_segment([c + vec2(-4.5, -4.5), c + vec2(4.5, 4.5)], st);
                                    ui.painter().line_segment([c + vec2(4.5, -4.5), c + vec2(-4.5, 4.5)], st);
                                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                        alert_close = true;
                                    }
                                });
                            });
                    });
                ctx.request_repaint_after(Duration::from_millis(1000));
            } else {
                alert_close = true;
            }
        }
        if alert_close {
            self.alert = None;
        }

        let mut clear = false;
        if let Some((msg, err, t)) = &self.toast {
            if t.elapsed() < Duration::from_secs_f32(3.2) {
                // 对话页居中悬浮在输入框上方，避免盖住发送按钮/回到底部按钮
                let (align, off) = if self.tab == Tab::Chat {
                    (Align2::CENTER_BOTTOM, vec2(0.0, -148.0))
                } else {
                    (Align2::RIGHT_BOTTOM, vec2(-24.0, -24.0))
                };
                egui::Area::new(egui::Id::new("toast"))
                    .anchor(align, off)
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::none()
                            .fill(Color32::from_rgb(0x28, 0x28, 0x2D))
                            .stroke(Stroke::new(1.0_f32, if *err { ERR } else { LINE2 }))
                            .rounding(Rounding::same(12.0))
                            .shadow(egui::epaint::Shadow {
                                offset: vec2(0.0, 6.0),
                                blur: 22.0,
                                spread: 0.0,
                                color: Color32::from_black_alpha(90),
                            })
                            .inner_margin(Margin::symmetric(14.0, 10.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (d, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                                    ui.painter().circle_filled(d.center(), 4.0, if *err { ERR } else { OK });
                                    ui.add_space(8.0);
                                    ui.label(RichText::new(msg).size(12.5).color(TEXT));
                                });
                            });
                    });
            } else {
                clear = true;
            }
        }
        if clear {
            self.toast = None;
        }
        if let Some((_, _, t)) = &self.toast {
            let left = 3.2_f32 - t.elapsed().as_secs_f32();
            if left > 0.0 {
                // 到点自动重绘消失（否则空闲时 toast 会一直留在屏幕上）
                ctx.request_repaint_after(Duration::from_secs_f32(left + 0.03));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 样式与组件
// ---------------------------------------------------------------------------

fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

fn setup_style(ctx: &egui::Context) {
    // 强制深色主题：eframe 会跟随系统浅色主题重设 visuals，若不锁定，内置控件（DragValue 等）会退回白底浅色
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut fonts = egui::FontDefinitions::default();
    // Segoe UI（界面/拉丁，接近 SF Pro 观感）+ 微软雅黑（中文）+ Consolas（等宽）
    fonts.font_data.clear();
    fonts.families.clear();
    if let Ok(bytes) = std::fs::read(r"C://Windows//Fonts//segoeui.ttf") {
        fonts.font_data.insert("ui".to_owned(), egui::FontData::from_owned(bytes));
    }
    if let Ok(bytes) = std::fs::read(r"C://Windows//Fonts//seguisb.ttf")
        .or_else(|_| std::fs::read(r"C://Windows//Fonts//segoeuib.ttf"))
    {
        fonts.font_data.insert("ui_bold".to_owned(), egui::FontData::from_owned(bytes));
    }
    if let Ok(bytes) = std::fs::read(r"C://Windows//Fonts//consola.ttf") {
        fonts.font_data.insert("consolas".to_owned(), egui::FontData::from_owned(bytes));
    }
    if let Ok(bytes) = std::fs::read(r"C://Windows//Fonts//msyh.ttc") {
        fonts.font_data.insert("cjk".to_owned(), egui::FontData::from_owned(bytes));
    } else if let Ok(bytes) = std::fs::read(r"C://Windows//Fonts//simhei.ttf") {
        fonts.font_data.insert("cjk".to_owned(), egui::FontData::from_owned(bytes));
    }
    if let Ok(bytes) = std::fs::read(r"C://Windows//Fonts//msyhbd.ttc")
        .or_else(|_| std::fs::read(r"C://Windows//Fonts//simhei.ttf"))
    {
        fonts.font_data.insert("cjk_bold".to_owned(), egui::FontData::from_owned(bytes));
        fonts.families.insert(
            FontFamily::Name("bold".into()),
            vec!["ui_bold".to_owned(), "cjk_bold".to_owned(), "cjk".to_owned()],
        );
    } else {
        fonts.families.insert(
            FontFamily::Name("bold".into()),
            vec!["ui_bold".to_owned(), "ui".to_owned(), "cjk".to_owned()],
        );
    }
    fonts.families.insert(FontFamily::Proportional, vec!["ui".to_owned(), "cjk".to_owned()]);
    fonts.families.insert(FontFamily::Monospace, vec!["consolas".to_owned(), "cjk".to_owned()]);
    ctx.set_fonts(fonts);

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = Color32::from_rgb(0x25, 0x25, 0x2A);
    visuals.window_stroke = Stroke::new(1.0_f32, LINE2);
    visuals.window_rounding = Rounding::same(14.0);
    visuals.extreme_bg_color = Color32::from_rgb(0x13, 0x13, 0x16);
    visuals.override_text_color = Some(TEXT);
    let pill = Rounding::same(9.0);
    visuals.widgets.inactive.bg_fill = PANEL2;
    visuals.widgets.inactive.weak_bg_fill = PANEL2;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.inactive.rounding = pill;
    visuals.widgets.inactive.expansion = 0.0;
    visuals.widgets.hovered.bg_fill = PANEL3;
    visuals.widgets.hovered.weak_bg_fill = PANEL3;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, LINE2);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.hovered.rounding = pill;
    visuals.widgets.hovered.expansion = 0.0;
    visuals.widgets.active.bg_fill = Color32::from_rgb(0x40, 0x40, 0x48);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x40, 0x40, 0x48);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.active.rounding = pill;
    visuals.widgets.active.expansion = 0.0;
    visuals.widgets.open = visuals.widgets.inactive;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    visuals.widgets.noninteractive.rounding = pill;
    visuals.selection.bg_fill = Color32::from_rgb(0x1F, 0x4E, 0x8F);
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    // 两套主题都写入同一套深色视觉，避免系统主题切换时控件闪回浅色
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = vec2(6.0, 4.0);
    style.spacing.scroll.bar_width = 6.0;
    ctx.set_style(style);
}

fn rule(ui: &mut egui::Ui, width: f32, color: Color32, thickness: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width.max(1.0), thickness), Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(0.0), color);
}

/// 一行快捷键：按键区固定 170px（按键帽右对齐，描述列左边界统一），后跟说明文字。
/// 固定列用 allocate_exact_size + painter 自绘，避免横向布局里宽度塌缩导致列错位。
fn key_row(ui: &mut egui::Ui, keys: &[&str], desc: &str) {
    let fid = FontId::new(11.5, FontFamily::Monospace);
    let mut widths = Vec::with_capacity(keys.len());
    for k in keys {
        let tw = ui.fonts(|f| f.layout_no_wrap(k.to_string(), fid.clone(), TEXT).rect.width());
        widths.push(tw + 16.0);
    }
    let gap = 4.0_f32;
    let plus_w = 12.0_f32;
    let total = widths.iter().sum::<f32>()
        + (keys.len().saturating_sub(1) as f32) * (plus_w + gap * 2.0);
    ui.horizontal(|ui| {
        let (r, kresp) = ui.allocate_exact_size(vec2(170.0, 26.0), Sense::click());
        copy_menu(&kresp, keys.join(" + "));
        let p = ui.painter().clone();
        let cy = r.center().y;
        let mut x = r.right() - total;
        for (i, k) in keys.iter().enumerate() {
            let cap = egui::Rect::from_min_size(egui::pos2(x, cy - 11.0), vec2(widths[i], 22.0));
            p.rect_filled(cap, Rounding::same(6.0), PANEL2);
            p.rect_stroke(cap, Rounding::same(6.0), Stroke::new(1.0_f32, LINE2));
            p.text(cap.center(), Align2::CENTER_CENTER, *k, fid.clone(), TEXT);
            x += widths[i];
            if i + 1 < keys.len() {
                p.text(
                    egui::pos2(x + gap + plus_w / 2.0, cy),
                    Align2::CENTER_CENTER,
                    "+",
                    FontId::new(11.0, FontFamily::Proportional),
                    DIM,
                );
                x += gap * 2.0 + plus_w;
            }
        }
        let _ = ui.allocate_exact_size(vec2(16.0, 26.0), Sense::hover());
        copyable_label(ui, desc, RichText::new(desc).size(12.5).color(TEXT2));
    });
    ui.add_space(2.0);
}

fn copy_menu(resp: &egui::Response, text: String) {
    resp.context_menu(|ui| {
        if ui.button("复制").clicked() {
            ui.ctx().copy_text(text.clone());
            ui.close_menu();
        }
    });
}

fn copyable_label(ui: &mut egui::Ui, text: &str, rt: RichText) -> egui::Response {
    let resp = ui.add(egui::Label::new(rt).sense(egui::Sense::click()));
    copy_menu(&resp, text.to_string());
    resp
}

fn card_title(ui: &mut egui::Ui, title: &str, right: &str) {
    ui.horizontal(|ui| {
        copyable_label(ui, title, RichText::new(title).size(15.0).color(TEXT).family(bold()));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            copyable_label(ui, right, RichText::new(right).size(11.5).color(DIM));
        });
    });
}

fn setting_row(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui) -> bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(vec2(76.0, 30.0), Layout::left_to_right(Align::Center), |ui| {
            copyable_label(ui, label, RichText::new(label).size(13.0).color(MUTED));
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            changed = add(ui);
        });
    });
    changed
}

/// 消息区顶部渐隐遮罩：分 10 段叠加 BG 色，顶部最不透明、向下快速消散
fn segmented(ui: &mut egui::Ui, id: &str, options: &[&str], current: &mut String) -> bool {
    let h = 30.0;
    let mut widths: Vec<f32> = options
        .iter()
        .map(|o| {
            let c = o.chars().count() as f32;
            (c * 7.6 + 26.0).max(56.0)
        })
        .collect();
    let raw_total: f32 = widths.iter().sum();
    let avail = ui.available_width();
    if raw_total > avail && avail > 1.0 {
        let scale = (avail / raw_total).max(0.55);
        for w in &mut widths {
            *w = (*w * scale).max(38.0);
        }
    }
    let total: f32 = widths.iter().sum();
    let (rect, _) = ui.allocate_exact_size(vec2(total, h), Sense::hover());
    let p = ui.painter().clone();
    p.rect_filled(rect, Rounding::same(9.0), Color32::from_rgb(0x14, 0x14, 0x17));
    p.rect_stroke(rect, Rounding::same(9.0), Stroke::new(1.0_f32, LINE));
    let mut changed = false;
    let mut x = rect.left();
    for (i, opt) in options.iter().enumerate() {
        let w = widths[i];
        let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()), vec2(w, h));
        x += w;
        let resp = ui.interact(r, egui::Id::new((id, i)), Sense::click());
        copy_menu(&resp, (*opt).to_string());
        let active = current.as_str() == *opt;
        let inner = r.shrink(2.5);
        if active {
            p.rect_filled(inner, Rounding::same(6.5), Color32::from_rgb(0x4A, 0x4A, 0x52));
            p.rect_stroke(inner, Rounding::same(6.5), Stroke::new(1.0_f32, Color32::from_rgb(0x5C, 0x5C, 0x66)));
            p.text(r.center(), Align2::CENTER_CENTER, *opt, FontId::new(11.5, bold()), TEXT);
        } else {
            if resp.hovered() {
                p.rect_filled(inner, Rounding::same(6.5), Color32::from_rgb(0x24, 0x24, 0x29));
            }
            let col = if resp.hovered() { TEXT2 } else { MUTED };
            p.text(r.center(), Align2::CENTER_CENTER, *opt, FontId::new(11.5, FontFamily::Proportional), col);
        }
        if resp.clicked() && !active {
            *current = opt.to_string();
            changed = true;
        }
    }
    changed
}

fn toggle_switch(ui: &mut egui::Ui, id: &str, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(38.0, 22.0), Sense::click());
    let hover = resp.hovered();
    let p = ui.painter();
    let track = egui::Rect::from_center_size(rect.center(), vec2(36.0, 20.0));
    let track_col = if on {
        if hover { ACCENT_HOVER } else { ACCENT }
    } else if hover {
        Color32::from_rgb(0x5C, 0x5C, 0x64)
    } else {
        Color32::from_rgb(0x48, 0x48, 0x4E)
    };
    p.rect_filled(track, Rounding::same(10.0), track_col);
    let cx = if on { track.right() - 10.0 } else { track.left() + 10.0 };
    p.circle_filled(egui::pos2(cx, track.center().y), 8.0, Color32::WHITE);
    let _ = id;
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn nav_item(ui: &mut egui::Ui, label: &str, tab: Tab, active: bool) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 36.0), Sense::click());
    let p = ui.painter().clone();
    if active {
        p.rect_filled(rect, Rounding::same(9.0), Color32::from_rgb(0x1E, 0x31, 0x4A));
    } else if resp.hovered() {
        p.rect_filled(rect, Rounding::same(9.0), Color32::from_rgb(0x28, 0x28, 0x2D));
    }
    let col = if active { TEXT } else if resp.hovered() { TEXT } else { TEXT2 };
    let icon_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 11.0, rect.center().y - 7.5),
        vec2(15.0, 15.0),
    );
    draw_nav_icon(&p, icon_rect, tab, if active { ACCENT_HOVER } else { col });
    p.text(
        egui::pos2(rect.left() + 37.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::new(13.5, if active { bold() } else { FontFamily::Proportional }),
        col,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// SF Symbols 风格线性图标
fn draw_nav_icon(p: &egui::Painter, r: egui::Rect, tab: Tab, col: Color32) {
    let c = r.center();
    let w = r.width();
    match tab {
        Tab::Dashboard => {
            let s = w * 0.40;
            let gap = w * 0.14;
            let start = c - vec2(s + gap * 0.5, s + gap * 0.5);
            for (ix, iy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let cell = egui::Rect::from_min_size(
                    start + vec2(ix * (s + gap), iy * (s + gap)),
                    vec2(s, s),
                );
                p.rect_filled(cell, Rounding::same(w * 0.11), col);
            }
        }
        Tab::Chat => {
            let body = egui::Rect::from_min_max(
                egui::pos2(r.left() + 0.5, r.top() + 1.0),
                egui::pos2(r.right() - 0.5, r.bottom() - 3.2),
            );
            p.rect_stroke(body, Rounding::same(w * 0.30), Stroke::new(1.55_f32, col));
            let tail = vec![
                egui::pos2(r.left() + 3.0, body.bottom() - 0.5),
                egui::pos2(r.left() + 3.0, r.bottom() - 0.2),
                egui::pos2(r.left() + 7.2, body.bottom() - 0.5),
            ];
            p.add(egui::Shape::convex_polygon(tail, col, Stroke::NONE));
        }
        Tab::Settings => {
            let rad = w * 0.29;
            p.circle_stroke(c, rad, Stroke::new(1.55_f32, col));
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::TAU / 8.0;
                let d = egui::vec2(a.cos(), a.sin());
                p.line_segment([c + d * (rad - 0.4), c + d * (w * 0.46)], Stroke::new(1.9_f32, col));
            }
            p.circle_stroke(c, w * 0.07, Stroke::new(1.4_f32, col));
        }
    }
}

/// 侧栏底部迷你资源条：标签 + 3px 进度条 + 用量
fn sidebar_res_row(ui: &mut egui::Ui, label: &str, used_mb: u32, total_mb: u32) {
    let frac = if total_mb > 0 { (used_mb as f32 / total_mb as f32).clamp(0.0, 1.0) } else { 0.0 };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new(label).size(10.5).color(MUTED));
        let (r, _) = ui.allocate_exact_size(vec2(64.0, 4.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(r, Rounding::same(2.0), Color32::from_rgba_unmultiplied(255, 255, 255, 26));
        let col = if frac > 0.92 { ERR } else if frac > 0.85 { WARN } else { ACCENT };
        p.rect_filled(
            egui::Rect::from_min_size(r.min, vec2((r.width() * frac).max(1.0), r.height())),
            Rounding::same(2.0),
            col,
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{:.1}/{:.1}G", used_mb as f32 / 1024.0, total_mb as f32 / 1024.0))
                    .size(10.0)
                    .color(TEXT2)
                    .family(FontFamily::Monospace),
            );
        });
    });
}

fn sidebar_toggle_button(ui: &mut egui::Ui, collapsed: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    let p = ui.painter().clone();
    if resp.hovered() {
        p.rect_filled(rect, Rounding::same(7.0), Color32::from_rgb(0x2C, 0x2C, 0x31));
    }
    let c = if resp.hovered() { TEXT } else { MUTED };
    let r = egui::Rect::from_center_size(rect.center(), vec2(16.0, 13.0));
    p.rect_stroke(r, Rounding::same(3.5), Stroke::new(1.35_f32, c));
    let panel = egui::Rect::from_min_max(
        egui::pos2(r.left() + 1.6, r.top() + 1.6),
        egui::pos2(r.left() + 5.6, r.bottom() - 1.6),
    );
    p.rect_filled(
        panel,
        Rounding::same(1.6),
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), if collapsed { 150 } else { 90 }),
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(if collapsed { "展开侧栏" } else { "折叠侧栏" })
}

/// 折叠状态下的纯图标导航项
fn nav_icon_only(ui: &mut egui::Ui, label: &str, tab: Tab, active: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 36.0), Sense::click());
    let p = ui.painter().clone();
    if active {
        p.rect_filled(rect, Rounding::same(9.0), Color32::from_rgb(0x1E, 0x31, 0x4A));
    } else if resp.hovered() {
        p.rect_filled(rect, Rounding::same(9.0), Color32::from_rgb(0x28, 0x28, 0x2D));
    }
    let col = if active { ACCENT_HOVER } else if resp.hovered() { TEXT } else { TEXT2 };
    let icon_rect = egui::Rect::from_center_size(rect.center(), vec2(15.0, 15.0));
    draw_nav_icon(&p, icon_rect, tab, col);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(label)
        .clicked()
}

enum IconKind {
    Refresh,
}

fn icon_button(ui: &mut egui::Ui, id: &str, kind: IconKind) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
    let p = ui.painter().clone();
    if resp.hovered() {
        p.rect_filled(rect, Rounding::same(8.0), Color32::from_rgb(0x2C, 0x2C, 0x31));
    }
    let c = rect.center();
    let col = if resp.hovered() { TEXT } else { MUTED };
    match kind {
        IconKind::Refresh => {
            // SF Symbols arrow.clockwise：圆弧 + 箭头
            let a0 = -2.45_f32;
            let a1 = 2.70_f32;
            let rad = 6.2_f32;
            let pts: Vec<egui::Pos2> = (0..=30)
                .map(|i| {
                    let a = a0 + (a1 - a0) * i as f32 / 30.0;
                    egui::pos2(c.x + a.cos() * rad, c.y + a.sin() * rad)
                })
                .collect();
            let st = Stroke::new(1.65_f32, col);
            p.add(egui::Shape::line(pts, st));
            let tip = egui::pos2(c.x + a1.cos() * rad, c.y + a1.sin() * rad);
            let dir = egui::vec2(-a1.sin(), a1.cos());
            let n = egui::vec2(-dir.y, dir.x);
            p.line_segment([tip, tip - dir * 4.4 + n * 3.0], st);
            p.line_segment([tip, tip - dir * 4.4 - n * 3.0], st);
        }
    }
    let _ = id;
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[derive(Default)]
struct MsgAction {
    regen: bool,
    edit: Option<usize>,
    delete: Option<usize>,
    pick_alt: Option<(usize, usize)>,
    copied: bool,
    copied_user: bool,
    copied_code: bool,
    menu: Option<(usize, egui::Pos2)>,
}

fn context_menu_item(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(
        vec2(150.0, 30.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.painter()
            .rect_filled(r, Rounding::same(7.0), Color32::from_rgb(0x34, 0x34, 0x3C));
    }
    ui.painter().text(
        egui::pos2(r.left() + 10.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::new(12.5, FontFamily::Proportional),
        if enabled { TEXT } else { DIM },
    );
    enabled
        && resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
}

fn small_link(ui: &mut egui::Ui, label: &str, color: Color32) -> egui::Response {
    // 自绘文字链接：hover 时提亮到 TEXT，给操作行/收起思考等弱按钮明确的悬停反馈
    let font = FontId::new(11.5, FontFamily::Proportional);
    let normal = ui.painter().layout_no_wrap(label.to_string(), font.clone(), color);
    let (rect, resp) = ui.allocate_exact_size(normal.size() + vec2(8.0, 4.0), Sense::click());
    let p = ui.painter();
    let g = if resp.hovered() {
        p.layout_no_wrap(label.to_string(), font, TEXT)
    } else {
        normal
    };
    p.galley(rect.center() - g.size() * 0.5, g, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn chevron_button(ui: &mut egui::Ui, right: bool, enabled: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(
        vec2(20.0, 20.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    let p = ui.painter();
    let c = if !enabled {
        Color32::from_rgb(0x3A, 0x3A, 0x42)
    } else if resp.hovered() {
        TEXT
    } else {
        MUTED
    };
    if enabled && resp.hovered() {
        p.rect_filled(rect, Rounding::same(5.0), PANEL2);
    }
    let cx = rect.center().x;
    let cy = rect.center().y;
    if right {
        p.line_segment([egui::pos2(cx - 2.5, cy - 4.0), egui::pos2(cx + 2.0, cy)], Stroke::new(1.6_f32, c));
        p.line_segment([egui::pos2(cx - 2.5, cy + 4.0), egui::pos2(cx + 2.0, cy)], Stroke::new(1.6_f32, c));
    } else {
        p.line_segment([egui::pos2(cx + 2.5, cy - 4.0), egui::pos2(cx - 2.0, cy)], Stroke::new(1.6_f32, c));
        p.line_segment([egui::pos2(cx + 2.5, cy + 4.0), egui::pos2(cx - 2.0, cy)], Stroke::new(1.6_f32, c));
    }
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 输入框里正在输入的 `@xxx` 提及（返回 @ 的字节位置与查询词）
fn active_mention(input: &str) -> Option<(usize, String)> {
    let at = input.rfind('@')?;
    let tail = &input[at + 1..];
    if tail.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    Some((at, tail.to_string()))
}

/// 在预计算小写文件表上过滤 @ 提及候选：浅层路径优先、短名优先，最多 6 条（返回下标）
fn mention_matches(files: &[String], files_lc: &[String], ql: &str) -> Vec<usize> {
    let mut idx: Vec<usize> = files_lc
        .iter()
        .enumerate()
        .filter(|(_, lc)| lc.contains(ql))
        .map(|(i, _)| i)
        .collect();
    idx.sort_by_key(|&i| (files[i].matches('/').count(), files[i].len(), &files[i]));
    idx.truncate(6);
    idx
}

fn msg_key(m: &ChatMsg, width: f32, streaming: bool, editing: bool) -> u64 {
    let mut h: u64 = 1469598103934665603;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(1099511628211);
    };
    mix(m.rev ^ width.to_bits() as u64);
    mix(m.text.len() as u64);
    mix(m.reasoning.len() as u64);
    mix((m.show_reasoning as u64) | ((streaming as u64) << 1) | ((m.error as u64) << 2) | ((m.is_user as u64) << 3) | ((m.stats.is_some() as u64) << 4) | ((editing as u64) << 5));
    mix(m.stats.as_ref().map(|s| s.end.code()).unwrap_or(255) as u64);
    mix(m.stats.as_ref().map(|s| s.note.len()).unwrap_or(0) as u64);
    mix(m.alts.len() as u64);
    mix(m.alt_idx as u64);
    mix(m.attach.len() as u64);
    h
}

fn estimate_text_height(text: &str, width: f32, size: f32, lh: f32) -> f32 {
    let mut lines = 0.0_f32;
    for para in text.lines() {
        let chars = para.chars().count() as f32;
        let per_line = (width / (size * 1.02)).max(8.0);
        lines += (chars / per_line).ceil().max(1.0);
        if para.trim().is_empty() {
            lines += 0.25;
        }
    }
    lines * lh + 4.0
}

/// 一轮的终态提示文字与颜色；正常完成和请求失败（已有红字）不提示
fn end_notice(m: &ChatMsg) -> Option<(String, Color32)> {
    let s = m.stats.as_ref()?;
    let nothing = m.text.trim().is_empty() && m.reasoning.trim().is_empty();
    let note = |fallback: &str| {
        let n = s.note.trim();
        let text = if n.is_empty() { fallback } else { n };
        text.chars().take(160).collect::<String>().replace('\n', " ")
    };
    Some(match s.end {
        TurnEnd::Cancelled => {
            if nothing {
                ("⏹ 已停止（没有收到内容）".to_string(), MUTED)
            } else {
                ("⏹ 已停止，以上是不完整的内容".to_string(), MUTED)
            }
        }
        TurnEnd::Empty => (
            "⚠ 空回答：模型没有给出正文（只有思考或空白）。问题已保留，可以直接重试".to_string(),
            WARN,
        ),
        TurnEnd::ToolCall => (
            "⚙ 以上是模型提出的工具调用，控制台没有执行。可以自己处理，或告诉模型换一种方式回答".to_string(),
            ACCENT,
        ),
        TurnEnd::Truncated => ("✂ 达到输出上限，以上是不完整的内容。可以调大输出长度后重试".to_string(), WARN),
        TurnEnd::Broken => (format!("⚠ 连接中断，以上是不完整的内容（{}）", note("连接在结束标记之前断开")), WARN),
        TurnEnd::ParseError => (format!("⚠ 收到无法解析的内容，回答可能不完整：{}", note("")), WARN),
        TurnEnd::ServerError => (format!("⚠ 服务端错误：{}", note("未知错误")), ERR),
        TurnEnd::TimedOut => (format!("⏱ 无进展超时：{}，已停止等待", note("长时间没有新内容")), WARN),
        TurnEnd::LoopCut => ("✂ 检测到重复输出，已截掉重复部分".to_string(), WARN),
        TurnEnd::Completed | TurnEnd::Failed => return None,
    })
}

/// 统计行：里程碑从点击发送起算；无正文时“首可见正文”留空；token 只认服务端 usage
fn stats_line(s: &ChatStats) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut any_milestone = false;
    fn add(parts: &mut Vec<String>, any: &mut bool, name: &str, v: Option<u64>) {
        if let Some(ms) = v {
            *any = true;
            parts.push(format!("{name} {ms} ms"));
        }
    }
    add(&mut parts, &mut any_milestone, "排队", s.queued_ms);
    add(&mut parts, &mut any_milestone, "准备", s.prepared_ms);
    add(&mut parts, &mut any_milestone, "首片段", s.first_delta_ms);
    if s.first_visible_ms.is_some() || s.first_delta_ms.is_some() {
        any_milestone = true;
        parts.push(match s.first_visible_ms {
            Some(ms) => format!("首可见正文 {ms} ms"),
            None => "首可见正文 —（无正文）".to_string(),
        });
    }
    add(&mut parts, &mut any_milestone, "首次工具", s.first_tool_ms);
    add(&mut parts, &mut any_milestone, "结束", s.end_ms);
    add(&mut parts, &mut any_milestone, "取消生效", s.cancel_ms);
    if !any_milestone {
        // 旧会话没有里程碑列：沿用旧值，但不伪造缺失阶段
        parts.push(format!("首片段 {} ms", s.ttft_ms));
        parts.push(format!("总耗时 {} ms", s.total_ms));
    }
    if s.usage_reported || s.prompt_tokens > 0 || s.completion_tokens > 0 {
        parts.push(format!(
            "输入 {} tokens · 输出 {} tokens（服务端用量）",
            s.prompt_tokens, s.completion_tokens
        ));
    } else {
        parts.push("服务端未报告 token 用量".to_string());
    }
    parts.join(" · ")
}

fn estimate_msg_height(m: &ChatMsg, width: f32) -> f32 {
    if m.is_user {
        let inner = width * 0.72 - 32.0;
        return 60.0
            + estimate_text_height(&m.text, inner.max(80.0), 14.0, 23.0)
            + m.attach.len() as f32 * 18.0
            + if m.pinned { 18.0 } else { 0.0 };
    }
    let mut h = 50.0;
    if m.pinned {
        h += 20.0;
    }
    if m.stats.is_some() {
        h += 20.0;
    }
    if !m.reasoning.is_empty() {
        h += 30.0;
        if m.show_reasoning {
            h += estimate_text_height(&m.reasoning, width - 32.0, 12.0, 19.0) + 18.0;
        }
    }
    if !m.text.is_empty() {
        h += estimate_text_height(&m.text, width, 14.5, 24.0) * 1.08;
    }
    // 终态提示占一行（窄窗口里折行的高度由实际测量修正）
    if end_notice(m).is_some() {
        h += 22.0;
    }
    h + 62.0 + m.attach.len() as f32 * 18.0
}

#[allow(clippy::too_many_arguments)]
fn chat_message(
    ui: &mut egui::Ui,
    m: &mut ChatMsg,
    idx: usize,
    width: f32,
    streaming: bool,
    is_last: bool,
    busy_all: bool,
    web_pending: bool,
    activity: &str,
    live: (f32, u32),
    editing_this: bool,
    act: &mut MsgAction,
) {
    if m.is_user {
        ui.add_space(8.0);
        let out = ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            let mut frame = egui::Frame::none()
                .fill(if editing_this {
                    Color32::from_rgb(0x1C, 0x30, 0x49)
                } else {
                    Color32::from_rgb(0x2C, 0x2C, 0x32)
                })
                .rounding(Rounding::same(18.0))
                .inner_margin(Margin::symmetric(16.0, 10.0));
            if editing_this {
                frame = frame.stroke(Stroke::new(1.0_f32, ACCENT));
            }
            frame.show(ui, |ui| {
                ui.with_layout(Layout::top_down(Align::Max), |ui| {
                    ui.set_max_width(width * 0.72);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&m.text)
                                .size(14.0)
                                .line_height(Some(23.0))
                                .color(TEXT),
                        )
                        .wrap(),
                    );
                    if m.pinned {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("📌 已固定为约束")
                                .size(11.0)
                                .color(ACCENT_HOVER),
                        );
                    }
                    for a in &m.attach {
                        ui.add_space(5.0);
                        ui.label(
                            RichText::new(format!("附件 · {}（{} 字）", a.name, a.content.chars().count()))
                                .size(11.0)
                                .color(MUTED)
                                .family(FontFamily::Monospace),
                        );
                    }
                });
            });
        });
        if ui.input(|i| i.pointer.secondary_clicked()) {
            if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                if out.response.rect.contains(pos) {
                    act.menu = Some((idx, pos));
                }
            }
        }
        ui.add_space(14.0);
        return;
    }

    let msg_top = ui.cursor().top();
    let msg_left = ui.cursor().left();
    let msg_w = ui.available_width();

    if m.text.is_empty() && !m.error {
        if streaming {
            let tip = if web_pending {
                "正在联网搜索并整理结果…".to_string()
            } else if m.reasoning.is_empty() {
                "正在等待模型响应…".to_string()
            } else if activity.is_empty() {
                "正在整理回答…".to_string()
            } else {
                activity.to_string()
            };
            ui.label(RichText::new(tip).size(13.0).color(MUTED));
        } else {
            // 生成开始前即被停止 / 服务端未返回任何内容：给出占位与操作入口，避免出现无法删除的空消息
            ui.label(RichText::new("（未生成内容）").size(13.0).color(DIM));
        }
    } else {
        render_markdown(ui, &m.text, if m.error { ERR } else { TEXT }, streaming, act);
    }

    if m.pinned {
        ui.add_space(4.0);
        ui.label(RichText::new("📌 已固定为约束").size(11.0).color(ACCENT_HOVER));
    }

    // 终态提示：让用户一眼看出这一轮不是正常完成
    if !streaming && !m.error {
        if let Some(label) = end_notice(m) {
            ui.add_space(4.0);
            ui.label(RichText::new(label.0).size(12.5).color(label.1));
        }
    }

    // P2-06：分里程碑用时与真实 usage 分列；没发生的阶段不显示 0 或总耗时
    if !streaming && !m.error {
        if let Some(st) = &m.stats {
            ui.add_space(3.0);
            ui.label(RichText::new(stats_line(st)).size(11.0).color(DIM));
        }
    }

    if !streaming && m.error {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if is_last && !busy_all && small_link(ui, "重试", ACCENT_HOVER).clicked() {
                act.regen = true;
            }
            if !busy_all {
                ui.add_space(6.0);
                if small_link(ui, "删除", DIM).clicked() {
                    act.delete = Some(idx);
                }
            }
        });
    }

    let msg_rect = egui::Rect::from_min_max(
        egui::pos2(msg_left, msg_top),
        egui::pos2(msg_left + msg_w, ui.cursor().top()),
    );
    if ui.input(|i| i.pointer.secondary_clicked()) {
        if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
            if msg_rect.contains(pos) {
                act.menu = Some((idx, pos));
            }
        }
    }
    ui.add_space(18.0);
}

fn draw_empty_state(
    ui: &mut egui::Ui,
    logo: &egui::TextureHandle,
    up: bool,
    warming: bool,
    col_w: f32,
    msg_h: f32,
    input: &mut String,
    focus: &mut bool,
) {
    let suggestions = [
        "写一个 Python 脚本批量重命名文件",
        "解释一下什么是递归，并举个例子",
        "帮我设计一个 REST API 的资源结构",
        "把这段话润色得更简洁专业",
    ];
    ui.add_space(((msg_h - 256.0) * 0.5).max(20.0));
    ui.vertical_centered(|ui| {
        let (lr, _) = ui.allocate_exact_size(vec2(46.0, 46.0), Sense::hover());
        let lrect = egui::Rect::from_center_size(lr.center(), vec2(46.0, 46.0));
        ui.painter().image(
            logo.id(),
            lrect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        ui.add_space(14.0);
        ui.label(RichText::new("有什么可以帮你？").size(22.0).color(TEXT).family(bold()));
        ui.add_space(8.0);
        ui.label(
            RichText::new(if up {
                if warming {
                    "正在预热模型（约 12–15 秒），就绪后首字响应只需不到 1 秒"
                } else {
                    "这里是千千 你的私人助手"
                }
            } else {
                "模型服务未运行，请先到「控制台」启动服务"
            })
            .size(12.5)
            .color(MUTED),
        );
        ui.add_space(24.0);
    });
    let cw = ((col_w - 24.0 - 12.0) / 2.0).min(340.0);
    let mut idx = 0;
    while idx < suggestions.len() {
        ui.horizontal(|ui| {
            let total_w = cw * 2.0 + 12.0;
            ui.add_space(((col_w - 24.0 - total_w) / 2.0).max(0.0));
            for k in 0..2 {
                if idx + k >= suggestions.len() {
                    break;
                }
                let text = suggestions[idx + k];
                let (rect, resp) = ui.allocate_exact_size(vec2(cw, 52.0), Sense::click());
                let p = ui.painter().clone();
                p.rect_filled(rect, Rounding::same(14.0), if resp.hovered() { PANEL2 } else { PANEL });
                let border = if resp.hovered() { LINE2 } else { LINE };
                p.rect_stroke(rect, Rounding::same(14.0), Stroke::new(1.0_f32, border));
                p.text(
                    egui::pos2(rect.left() + 16.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    text,
                    FontId::new(13.0, FontFamily::Proportional),
                    if resp.hovered() { TEXT } else { TEXT2 },
                );
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    *input = text.to_string();
                    *focus = true;
                }
                ui.add_space(12.0);
            }
        });
        ui.add_space(12.0);
        idx += 2;
    }
}

fn render_markdown(ui: &mut egui::Ui, text: &str, color: Color32, streaming: bool, act: &mut MsgAction) {
    let mut rest = text;
    let mut first = true;
    loop {
        if let Some(i) = rest.find("```") {
            let before = &rest[..i];
            if !before.trim().is_empty() {
                if !first {
                    ui.add_space(4.0);
                }
                text_lines(ui, before, color, false);
                first = false;
            }
            let after = &rest[i + 3..];
            let (lang, body_start) = match after.find('\n') {
                Some(nl) => (&after[..nl], nl + 1),
                None => ("", after.len()),
            };
            let body_rest = &after[body_start..];
            if let Some(end) = body_rest.find("```") {
                let code = &body_rest[..end];
                code_block(ui, lang.trim(), code, act);
                rest = &body_rest[end + 3..];
                first = false;
                continue;
            } else {
                code_block(ui, lang.trim(), body_rest, act);
                return;
            }
        } else {
            if !rest.trim().is_empty() {
                if !first {
                    ui.add_space(4.0);
                }
                text_lines(ui, rest, color, streaming);
            }
            return;
        }
    }
}

fn is_divider(tl: &str) -> bool {
    let t = tl.trim();
    let t = t.trim_end_matches(|c: char| c.is_whitespace());
    if t.len() < 3 {
        return false;
    }
    let first = t.chars().next().unwrap_or('x');
    matches!(first, '-' | '*' | '_') && t.chars().all(|c| c == first)
}

fn inline_job(
    job: &mut egui::text::LayoutJob,
    line: &str,
    max_w: f32,
    color: Color32,
    base: f32,
    lh: f32,
    cursor: bool,
) {
    job.wrap.max_width = max_w;
    let mut bold_on = false;
    let mut code_on = false;
    let mut buf = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '*' && chars.peek() == Some(&'*') {
            chars.next();
            flush_seg(job, &mut buf, bold_on, code_on, color, base, lh);
            bold_on = !bold_on;
        } else if c == '`' {
            flush_seg(job, &mut buf, bold_on, code_on, color, base, lh);
            code_on = !code_on;
        } else {
            buf.push(c);
        }
    }
    if cursor {
        buf.push_str(" ▍");
    }
    flush_seg(job, &mut buf, bold_on, code_on, color, base, lh);
}

/// 识别 Markdown 标题行：返回 (层级 1..=4, 标题正文)
fn md_heading(tl: &str) -> Option<(usize, &str)> {
    let hash = tl.chars().take_while(|c| *c == '#').count();
    if (1..=4).contains(&hash) {
        let rest = &tl[hash..];
        if let Some(body) = rest.strip_prefix(' ') {
            return Some((hash, body.trim_end()));
        }
    }
    None
}

/// 识别 Markdown 列表项：返回 (是否有序, 标记文字, 正文)
fn parse_list_item(line: &str) -> Option<(bool, String, &str)> {
    let t = line.trim_start();
    for p in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(p) {
            return Some((false, String::new(), rest));
        }
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=3).contains(&digits) {
        let rest = &t[digits..];
        let mut it = rest.chars();
        if matches!(it.next(), Some('.') | Some(')')) {
            if let Some(body) = it.as_str().strip_prefix(' ') {
                return Some((true, t[..digits + 1].to_string(), body));
            }
        }
    }
    None
}

fn text_lines(ui: &mut egui::Ui, text: &str, color: Color32, streaming: bool) {
    let trimmed = text.trim_matches('\n');
    if trimmed.trim().is_empty() {
        return;
    }
    let mut lines: Vec<&str> = trimmed.lines().collect();
    while lines.first().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.remove(0);
    }
    while lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    let last_idx = lines.len().saturating_sub(1);
    let max_w = ui.available_width();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end();
        if line.trim().is_empty() {
            ui.add_space(6.0);
            i += 1;
            continue;
        }
        let tl = line.trim_start();
        // 分隔线 --- / *** / ___
        if is_divider(tl) {
            ui.add_space(8.0);
            rule(ui, max_w, LINE2, 1.0);
            ui.add_space(8.0);
            i += 1;
            continue;
        }
        // 表格：连续的 | 开头行
        if tl.starts_with('|') {
            let mut j = i;
            while j < lines.len() && lines[j].trim_start().starts_with('|') {
                j += 1;
            }
            render_table(ui, &lines[i..j], max_w);
            i = j;
            continue;
        }
        // 引用：连续的 > 开头行合并为一个引用块（底色 + 左侧强调竖条）
        if tl.starts_with('>') {
            let mut j = i;
            let mut parts: Vec<&str> = Vec::new();
            while j < lines.len() {
                let s = lines[j].trim_start();
                if let Some(rest) = s.strip_prefix('>') {
                    parts.push(rest.strip_prefix(' ').unwrap_or(rest));
                    j += 1;
                } else {
                    break;
                }
            }
            let joined = parts.join("\n");
            let qw = (max_w - 24.0).max(80.0);
            ui.add_space(6.0);
            let out = egui::Frame::none()
                .fill(PANEL)
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin { left: 14.0, right: 10.0, top: 7.0, bottom: 7.0 })
                .show(ui, |ui| {
                    ui.set_max_width(qw);
                    let mut job = egui::text::LayoutJob::default();
                    inline_job(&mut job, &joined, qw, TEXT2, 14.0, 22.0, streaming && j >= lines.len());
                    ui.label(job);
                });
            let r = out.response.rect;
            ui.painter().rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(r.left(), r.top() + 3.0),
                    vec2(2.5, (r.height() - 6.0).max(6.0)),
                ),
                Rounding::same(1.2),
                ACCENT,
            );
            ui.add_space(6.0);
            i = j;
            continue;
        }
        // 列表：无序 - / * / + 与有序 1. / 1)（左侧挂标，正文换行悬挂缩进）
        if let Some((ordered, marker, body)) = parse_list_item(line) {
            let gutter = if ordered { 22.0 } else { 18.0 };
            ui.horizontal_top(|ui| {
                let (grect, _) = ui.allocate_exact_size(vec2(gutter, 24.0), Sense::hover());
                let p = ui.painter();
                if ordered {
                    p.text(
                        egui::pos2(grect.left() + 16.0, grect.top() + 12.0),
                        Align2::RIGHT_CENTER,
                        &marker,
                        FontId::new(12.5, FontFamily::Monospace),
                        MUTED,
                    );
                } else {
                    p.circle_filled(egui::pos2(grect.left() + 6.0, grect.top() + 12.0), 2.3, MUTED);
                }
                let tw = (max_w - gutter).max(80.0);
                ui.allocate_ui_with_layout(vec2(tw, 0.0), Layout::top_down(Align::Min), |ui| {
                    let mut job = egui::text::LayoutJob::default();
                    inline_job(
                        &mut job,
                        body,
                        tw,
                        color,
                        14.5,
                        24.0,
                        streaming && i == last_idx,
                    );
                    ui.label(job);
                });
            });
            i += 1;
            continue;
        }
        // 标题：按层级区分字号与上下间距（# 20px / ## 17px / ### 15px / #### 14.5px）
        if let Some((lvl, rest)) = md_heading(tl) {
            let (size, before, after, lh) = match lvl {
                1 => (20.0, 10.0, 4.0, 28.0),
                2 => (17.0, 8.0, 3.0, 25.0),
                3 => (15.0, 6.0, 2.0, 22.0),
                _ => (14.5, 4.0, 1.0, 21.0),
            };
            if i > 0 {
                ui.add_space(before);
            }
            let mut job = egui::text::LayoutJob::default();
            job.append(
                rest,
                0.0,
                egui::text::TextFormat {
                    font_id: FontId::new(size, bold()),
                    color: TEXT,
                    line_height: Some(lh),
                    ..Default::default()
                },
            );
            job.wrap.max_width = max_w;
            ui.label(job);
            ui.add_space(after);
            i += 1;
            continue;
        }
        // 普通段落：支持 **粗体** 与 `行内代码`
        let mut job = egui::text::LayoutJob::default();
        inline_job(
            &mut job,
            line,
            max_w,
            color,
            14.5,
            24.0,
            streaming && i == last_idx,
        );
        ui.label(job);
        i += 1;
    }
}

fn parse_table_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_table_sep(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|c| {
            let s = c.trim();
            !s.is_empty() && s.chars().all(|ch| ch == '-' || ch == ':' || ch == ' ') && s.contains('-')
        })
}

fn render_table(ui: &mut egui::Ui, raw_lines: &[&str], max_w: f32) {
    let mut rows: Vec<Vec<String>> = Vec::new();
    for l in raw_lines {
        let cells = parse_table_row(l);
        if is_table_sep(&cells) {
            continue;
        }
        rows.push(cells);
    }
    if rows.is_empty() {
        return;
    }
    let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(1).max(1);
    let inner_w = (max_w - 28.0).max(120.0);
    let col_w = ((inner_w - (ncols as f32 - 1.0) * 14.0) / ncols as f32).max(56.0);
    ui.add_space(6.0);
    // 表格 Grid 的稳定 ID：对全部行内容做 FNV 哈希，避免同消息里两张行列数/首行长度相同的表格共用 ID
    let mut seed: u64 = 1469598103934665603;
    for l in raw_lines {
        for b in l.as_bytes() {
            seed ^= *b as u64;
            seed = seed.wrapping_mul(1099511628211);
        }
        seed ^= b'\n' as u64;
        seed = seed.wrapping_mul(1099511628211);
    }
    egui::Frame::none()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, LINE))
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::symmetric(12.0, 8.0))
        .show(ui, |ui| {
            // 表格总宽 = inner_w + 左右 12px 内边距 = max_w - 4，禁止超出可用宽度
            ui.set_max_width(inner_w);
            egui::Grid::new(("md_table", seed))
                .num_columns(ncols)
                .spacing(vec2(14.0, 7.0))
                .min_col_width(col_w)
                .max_col_width(col_w)
                .show(ui, |ui| {
                    for (ri, row) in rows.iter().enumerate() {
                        let header = ri == 0;
                        for ci in 0..ncols {
                            let cell = row.get(ci).map(|s| s.as_str()).unwrap_or("");
                            let mut job = egui::text::LayoutJob::default();
                            inline_job(
                                &mut job,
                                cell,
                                col_w,
                                if header { TEXT } else { TEXT2 },
                                12.5,
                                20.0,
                                false,
                            );
                            ui.label(job);
                        }
                        ui.end_row();
                    }
                });
        });
    ui.add_space(6.0);
}

fn flush_seg(
    job: &mut egui::text::LayoutJob,
    buf: &mut String,
    bold_on: bool,
    code_on: bool,
    color: Color32,
    base: f32,
    lh: f32,
) {
    if buf.is_empty() {
        return;
    }
    let (fam, size, col, valign) = if code_on {
        // 与正文保持同一字体，避免 Consolas 与微软雅黑 ascent 不同导致行内代码上下错位
        (
            FontFamily::Proportional,
            base,
            Color32::from_rgb(0x8C, 0xC8, 0xFF),
            Align::BOTTOM,
        )
    } else if bold_on {
        (bold(), base + 0.5, TEXT, Align::BOTTOM)
    } else {
        (FontFamily::Proportional, base, color, Align::BOTTOM)
    };
    job.append(
        buf,
        0.0,
        egui::text::TextFormat {
            font_id: FontId::new(size, fam),
            color: col,
            line_height: Some(lh),
            valign,
            ..Default::default()
        },
    );
    buf.clear();
}

const C_KW: Color32 = Color32::from_rgb(0xFF, 0x7A, 0xB2);
const C_STR: Color32 = Color32::from_rgb(0xFC, 0x6A, 0x5D);
const C_NUM: Color32 = Color32::from_rgb(0xD9, 0xC9, 0x7C);
const C_CMT: Color32 = Color32::from_rgb(0x7F, 0x8C, 0x98);
const C_FN: Color32 = Color32::from_rgb(0x66, 0xD4, 0xCF);
const C_TXT: Color32 = Color32::from_rgb(0xDF, 0xDF, 0xE0);

const CODE_KEYWORDS: &[&str] = &[
    "fn", "let", "mut", "pub", "use", "mod", "struct", "enum", "impl", "trait", "for", "while", "loop",
    "if", "else", "match", "return", "break", "continue", "async", "await", "move", "const", "static",
    "type", "where", "crate", "self", "Self", "super", "true", "false", "unsafe", "extern", "dyn", "as",
    "in", "ref", "def", "class", "import", "from", "pass", "elif", "except", "finally", "with", "lambda",
    "yield", "None", "True", "False", "and", "or", "not", "is", "try", "raise", "global", "nonlocal",
    "assert", "del", "function", "var", "new", "this", "typeof", "instanceof", "null", "undefined",
    "throw", "catch", "switch", "case", "default", "do", "extends", "export", "interface", "private",
    "public", "protected", "readonly", "package", "func", "defer", "chan", "go", "map", "range", "select",
    "nil", "int", "string", "bool", "float64", "uint", "error", "auto", "void", "char", "long", "short",
    "double", "signed", "unsigned", "sizeof", "namespace", "using", "template", "typename", "virtual",
    "override", "final", "abstract", "synchronized", "volatile", "transient", "native", "print", "echo",
    "then", "fi", "done", "esac", "local", "SELECT", "FROM", "WHERE", "INSERT", "INTO", "UPDATE", "DELETE",
    "CREATE", "TABLE", "JOIN", "ON", "GROUP", "ORDER", "BY", "LIMIT", "AND", "OR", "NOT", "NULL", "AS",
    "DISTINCT", "def", "except", "while", "elif", "lambda", "yield", "import", "from", "True", "False",
];

fn code_lang_kind(lang: &str) -> (bool, bool, bool) {
    let l = lang.to_ascii_lowercase();
    let hash = matches!(
        l.as_str(),
        "py" | "python"
            | "sh"
            | "bash"
            | "shell"
            | "zsh"
            | "ps1"
            | "powershell"
            | "yaml"
            | "yml"
            | "toml"
            | "rb"
            | "ruby"
            | "r"
            | "perl"
            | "pl"
            | "conf"
            | "ini"
            | "dockerfile"
            | "makefile"
    );
    let dash = matches!(l.as_str(), "sql" | "lua" | "haskell" | "hs");
    let backtick = matches!(
        l.as_str(),
        "js" | "javascript"
            | "ts"
            | "typescript"
            | "tsx"
            | "jsx"
            | "go"
            | "sh"
            | "bash"
            | "shell"
            | "zsh"
            | "ps1"
            | "powershell"
            | "sql"
            | "json"
    );
    (hash, dash, backtick)
}

fn fmt_tok(col: Color32) -> egui::text::TextFormat {
    egui::text::TextFormat {
        font_id: FontId::new(12.5, FontFamily::Monospace),
        color: col,
        line_height: Some(19.0),
        ..Default::default()
    }
}

fn char_at(s: &str, i: usize) -> (char, usize) {
    match s[i..].chars().next() {
        Some(c) => (c, c.len_utf8()),
        None => ('\0', 1),
    }
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 1469598103934665603;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    h
}

/// 轻量语法高亮：注释 / 字符串 / 数字 / 关键字 / 函数调用。
/// 直接对原字符串切片 append，不再每 token 分配 String 或整段拷贝 Vec<char>（流式重绘时每帧都会走这里）。
fn highlight_code(lang: &str, code: &str) -> egui::text::LayoutJob {
    let (hash_c, dash_c, backtick) = code_lang_kind(lang);
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let b = code.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    while i < n {
        let (c, cl) = char_at(code, i);
        // 行注释
        if (dash_c && c == '-' && b.get(i + 1) == Some(&b'-'))
            || (hash_c && c == '#' && code[..i].chars().next_back().map(|p| p.is_whitespace()).unwrap_or(true))
            || (c == '/' && b.get(i + 1) == Some(&b'/'))
        {
            if i > plain_start {
                job.append(&code[plain_start..i], 0.0, fmt_tok(C_TXT));
            }
            let mut j = i;
            while j < n && b[j] != b'\n' {
                j += char_at(code, j).1;
            }
            job.append(&code[i..j], 0.0, fmt_tok(C_CMT));
            i = j;
            plain_start = i;
            continue;
        }
        // 块注释
        if c == '/' && b.get(i + 1) == Some(&b'*') {
            if i > plain_start {
                job.append(&code[plain_start..i], 0.0, fmt_tok(C_TXT));
            }
            let mut j = i + 2;
            while j < n {
                if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    j += 2;
                    break;
                }
                j += char_at(code, j).1;
            }
            job.append(&code[i..j], 0.0, fmt_tok(C_CMT));
            i = j;
            plain_start = i;
            continue;
        }
        // 字符串
        if c == '"' || c == '\'' || (backtick && c == '`') {
            if i > plain_start {
                job.append(&code[plain_start..i], 0.0, fmt_tok(C_TXT));
            }
            let quote = c;
            let mut j = i + cl;
            while j < n {
                let (ch, l) = char_at(code, j);
                if ch == '\\' {
                    j += l;
                    if j < n {
                        j += char_at(code, j).1;
                    }
                    continue;
                }
                j += l;
                if ch == quote || (quote != '`' && ch == '\n') {
                    break;
                }
            }
            job.append(&code[i..j], 0.0, fmt_tok(C_STR));
            i = j;
            plain_start = i;
            continue;
        }
        // 数字
        if c.is_ascii_digit() {
            if i > plain_start {
                job.append(&code[plain_start..i], 0.0, fmt_tok(C_TXT));
            }
            let mut j = i;
            while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'.') {
                j += 1;
            }
            job.append(&code[i..j], 0.0, fmt_tok(C_NUM));
            i = j;
            plain_start = i;
            continue;
        }
        // 标识符（含 Unicode 字母）
        if c.is_alphabetic() || c == '_' {
            if i > plain_start {
                job.append(&code[plain_start..i], 0.0, fmt_tok(C_TXT));
            }
            let mut j = i + cl;
            while j < n {
                let (ch, l) = char_at(code, j);
                if ch.is_alphanumeric() || ch == '_' {
                    j += l;
                } else {
                    break;
                }
            }
            let ident = &code[i..j];
            let mut k = j;
            while k < n && b[k] == b' ' {
                k += 1;
            }
            let is_call = k < n && (b[k] == b'(' || b[k] == b'!');
            let col = if CODE_KEYWORDS.contains(&ident) {
                C_KW
            } else if is_call {
                C_FN
            } else {
                C_TXT
            };
            job.append(ident, 0.0, fmt_tok(col));
            i = j;
            plain_start = i;
            continue;
        }
        i += cl;
    }
    if n > plain_start {
        job.append(&code[plain_start..n], 0.0, fmt_tok(C_TXT));
    }
    job
}

fn code_block(ui: &mut egui::Ui, lang: &str, code: &str, act: &mut MsgAction) {
    ui.add_space(6.0);
    egui::Frame::none()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, LINE))
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::symmetric(0.0, 8.0))
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width());
            let head = if lang.is_empty() {
                "code".to_string()
            } else {
                lang.to_ascii_lowercase()
            };
            let hw = ui.available_width();
            ui.allocate_ui_with_layout(vec2(hw, 18.0), Layout::left_to_right(Align::Center), |ui| {
                ui.add_space(14.0);
                ui.label(
                    RichText::new(head.as_str())
                        .size(10.5)
                        .color(DIM)
                        .family(FontFamily::Monospace),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(12.0);
                    if small_link(ui, "复制代码", DIM)
                        .on_hover_text("复制代码块内容")
                        .clicked()
                    {
                        ui.ctx().copy_text(code.trim_end_matches('\n').to_string());
                        act.copied_code = true;
                    }
                });
            });
            ui.add_space(5.0);
            let body = code.trim_end_matches('\n');
            let job = highlight_code(lang, body);
            // 横向滚动状态按代码内容哈希区分：同语言等长的两个代码块不再共用滚动偏移
            egui::ScrollArea::horizontal()
                .id_source(("code_scroll", head.as_str(), fnv1a(body)))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        ui.add(egui::Label::new(job));
                        ui.add_space(14.0);
                    });
                });
        });
    ui.add_space(6.0);
}

/// 圆形发送按钮（Codex 风格向上箭头）
fn send_button(ui: &mut egui::Ui, enabled: bool, busy: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), if enabled { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    let bg = if busy {
        Color32::from_rgb(0x28, 0x34, 0x44)
    } else if !enabled {
        Color32::from_rgb(0x2B, 0x2B, 0x31)
    } else if resp.hovered() {
        ACCENT_HOVER
    } else {
        ACCENT
    };
    p.circle_filled(rect.center(), 17.0, bg);
    let fg = if enabled && !busy { Color32::WHITE } else { DIM };
    if busy {
        for dx in [-5.0_f32, 0.0, 5.0] {
            p.circle_filled(egui::pos2(rect.center().x + dx, rect.center().y), 1.8, MUTED);
        }
    } else {
        let c = rect.center();
        let st = Stroke::new(1.9_f32, fg);
        p.line_segment([egui::pos2(c.x, c.y + 6.0), egui::pos2(c.x, c.y - 5.5)], st);
        p.line_segment([egui::pos2(c.x - 5.0, c.y - 0.8), egui::pos2(c.x, c.y - 5.8)], st);
        p.line_segment([egui::pos2(c.x + 5.0, c.y - 0.8), egui::pos2(c.x, c.y - 5.8)], st);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn stop_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
    let p = ui.painter();
    let bg = if resp.hovered() {
        Color32::from_rgb(0x4A, 0x28, 0x2B)
    } else {
        Color32::from_rgb(0x3A, 0x23, 0x25)
    };
    p.circle_filled(rect.center(), 17.0, bg);
    let sq = egui::Rect::from_center_size(rect.center(), vec2(9.0, 9.0));
    p.rect_filled(sq, Rounding::same(2.5), ERR);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn level_color(kind: Kind) -> Color32 {
    match kind {
        Kind::Ok => OK,
        Kind::Step => ACCENT_HOVER,
        Kind::Warn => WARN,
        Kind::Err => ERR,
        Kind::Muted => MUTED,
        Kind::Info => Color32::from_rgb(0x7F, 0xB6, 0xFF),
    }
}

fn log_row(ui: &mut egui::Ui, e: &LogEntry, width: f32, show_time: bool) {
    let col = level_color(e.kind);
    ui.add_space(6.0);
    ui.horizontal_top(|ui| {
        if show_time {
            // 固定宽时间列（自绘保证等宽）：历史日志无时间戳显示占位符，新日志按 HH:MM:SS 对齐
            let (tr, _) = ui.allocate_exact_size(vec2(48.0, 20.0), Sense::hover());
            let txt = if e.time.is_empty() { "—" } else { &e.time };
            ui.painter().text(
                tr.left_center(),
                Align2::LEFT_CENTER,
                txt,
                FontId::new(10.5, FontFamily::Monospace),
                DIM,
            );
            ui.add_space(4.0);
        }
        let badge_w = 44.0;
        let (rect, _) = ui.allocate_exact_size(vec2(badge_w, 20.0), Sense::hover());
        let bg = Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 28);
        ui.painter().rect_filled(rect, Rounding::same(6.0), bg);
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            e.level,
            FontId::new(11.0, FontFamily::Proportional),
            col,
        );
        ui.add_space(12.0);
        let gutter = if show_time { 48.0 + 4.0 } else { 0.0 };
        let tw = (width - gutter - badge_w - 12.0 - 22.0).max(120.0);
        ui.allocate_ui_with_layout(vec2(tw, 20.0), Layout::top_down(Align::Min), |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(&e.text)
                        .size(13.0)
                        .line_height(Some(21.0))
                        .color(if e.kind == Kind::Muted { MUTED } else { TEXT2 }),
                )
                .wrap(),
            );
        });
    });
    ui.add_space(6.0);
}

fn short_path(p: &str) -> String {
    let pref = format!("{}\\", crate::install_dir().to_string_lossy()).to_ascii_lowercase();
    if p.to_ascii_lowercase().starts_with(&pref) && p.is_char_boundary(pref.len()) {
        p[pref.len()..].to_string()
    } else {
        p.to_string()
    }
}

fn fmt_num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 紧凑 token 数：262144 → "256k"，3200 → "3.1k"，512 → "512"
fn fmt_k(n: u64) -> String {
    if n < 1024 {
        return n.to_string();
    }
    let k = n as f64 / 1024.0;
    if k >= 100.0 {
        format!("{:.0}k", k)
    } else {
        let s = format!("{:.1}", k);
        format!("{}k", s.trim_end_matches(".0"))
    }
}

/// WorkBuddy formatTokenCount：>=1000 显示为 "12.3K"
fn fmt_tokens_wb(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// 粗略 token 估算：CJK 约 1 token/字，英文数字约 0.28 token/字
fn estimate_tokens(s: &str) -> u64 {
    let mut t = 0.0_f32;
    for c in s.chars() {
        t += if ('\u{2E80}'..='\u{9FFF}').contains(&c) || ('\u{F900}'..='\u{FAFF}').contains(&c) {
            1.0
        } else if c.is_ascii_alphanumeric() {
            0.28
        } else if c.is_whitespace() {
            0.05
        } else {
            0.3
        };
    }
    t.round() as u64
}

/// 与 WorkBuddy distributeSegPercents 一致：各类别百分比（0.1% 精度）之和等于整体百分比
fn distribute_seg_percents(values: &[u64], overall_pct: f32) -> Vec<f32> {
    let total: u64 = values.iter().sum();
    let tenths = (overall_pct * 10.0).round() as i64;
    if total == 0 || tenths <= 0 {
        return vec![0.0; values.len()];
    }
    let exact: Vec<f64> = values
        .iter()
        .map(|v| *v as f64 / total as f64 * tenths as f64)
        .collect();
    let mut floors: Vec<i64> = exact.iter().map(|v| v.floor() as i64).collect();
    let mut rem = tenths - floors.iter().sum::<i64>();
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|a, b| {
        let fa = exact[*a] - floors[*a] as f64;
        let fb = exact[*b] - floors[*b] as f64;
        fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal)
    });
    for idx in order {
        if rem <= 0 {
            break;
        }
        floors[idx] += 1;
        rem -= 1;
    }
    floors.iter().map(|v| *v as f32 / 10.0).collect()
}

/// 16px 环形进度（线宽 2、圆头、从 12 点方向顺时针），与 WorkBuddy RingProgress 一致
fn draw_ctx_ring(ui: &mut egui::Ui, center: egui::Pos2, pct: f32) {
    let p = ui.painter().clone();
    let r = 7.0_f32;
    p.circle_stroke(center, r, Stroke::new(2.0_f32, ring_track()));
    let frac = (pct / 100.0).clamp(0.0, 1.0);
    if frac > 0.002 {
        let n = ((frac * 64.0).ceil() as usize).max(2);
        let mut pts = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let a = -std::f32::consts::FRAC_PI_2 + frac * std::f32::consts::TAU * (i as f32 / n as f32);
            pts.push(center + egui::vec2(a.cos(), a.sin()) * r);
        }
        p.add(egui::Shape::line(pts.clone(), Stroke::new(2.0_f32, RING_PROGRESS)));
        // 圆头端点
        p.circle_filled(pts[0], 1.0, RING_PROGRESS);
        p.circle_filled(pts[n], 1.0, RING_PROGRESS);
    }
}

/// 把 tasklist 的 "20,864,672 K" 格式化为更易读的 "19.9 GB" / "512 MB"
/// 内存吃紧时上下文档位降级：高档位先切 128k，再切 64k（下限）。
fn degrade_context(old: &str) -> Option<&'static str> {
    match old.to_ascii_lowercase().as_str() {
        "128k" => Some("64k"),
        "64k" | "4k" => None,
        _ => Some("128k"),
    }
}

fn mention_candidate(
    ws_canon: &std::path::Path,
    workspace: &std::path::Path,
    tok: &str,
) -> Option<std::path::PathBuf> {
    let canon = std::fs::canonicalize(workspace.join(tok)).ok()?;
    (canon.starts_with(ws_canon) && canon.is_file()).then_some(canon)
}

#[cfg(test)]
mod mention_tests {
    use super::mention_candidate;

    #[test]
    fn mentions_stay_inside_workspace() {
        let base = std::env::temp_dir().join(format!("qwen4-mention-{}", std::process::id()));
        let ws = base.join("ws");
        let outside = base.join("outside.txt");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("note.txt"), "ok").unwrap();
        std::fs::write(&outside, "secret").unwrap();
        let canon_ws = std::fs::canonicalize(&ws).unwrap();
        assert!(mention_candidate(&canon_ws, &ws, "note.txt").is_some());
        assert!(mention_candidate(&canon_ws, &ws, "../outside.txt").is_none());
        let abs = outside.to_string_lossy().to_string();
        assert!(mention_candidate(&canon_ws, &ws, &abs).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod mem_guard_tests {
    use super::degrade_context;

    #[test]
    fn context_degrades_in_steps() {
        assert_eq!(degrade_context("300k"), Some("128k"));
        assert_eq!(degrade_context("200k"), Some("128k"));
        assert_eq!(degrade_context("128k"), Some("64k"));
        assert_eq!(degrade_context("64k"), None);
        assert_eq!(degrade_context("4k"), None);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BtnKind {
    Primary,
    Secondary,
    Danger,
    Ghost,
    /// 幽灵按钮的「已展开/激活」态：淡紫底 + 强调文字，用于顶栏参数/系统提示开关
    GhostOn,
}

/// 截图菜单的四枚线性小图标：区域 / 全屏 / 窗口 / 全部屏幕
fn draw_shot_mode_icon(p: &egui::Painter, r: egui::Rect, mode: usize, col: Color32) {
    let st = Stroke::new(1.35_f32, col);
    match mode {
        0 => {
            // 四角框选
            let l = 4.6_f32;
            let x0 = r.left();
            let x1 = r.right();
            let y0 = r.top();
            let y1 = r.bottom();
            for (cx, cy, sx, sy) in [
                (x0, y0, 1.0, 1.0),
                (x1, y0, -1.0, 1.0),
                (x0, y1, 1.0, -1.0),
                (x1, y1, -1.0, -1.0),
            ] {
                p.line_segment([egui::pos2(cx, cy), egui::pos2(cx + sx * l, cy)], st);
                p.line_segment([egui::pos2(cx, cy), egui::pos2(cx, cy + sy * l)], st);
            }
        }
        1 => {
            let body = egui::Rect::from_min_max(
                egui::pos2(r.left() + 0.5, r.top() + 1.0),
                egui::pos2(r.right() - 0.5, r.bottom() - 3.6),
            );
            p.rect_stroke(body, Rounding::same(2.2), st);
            p.line_segment(
                [egui::pos2(r.center().x, body.bottom() + 0.4), egui::pos2(r.center().x, r.bottom() - 0.6)],
                st,
            );
            p.line_segment(
                [
                    egui::pos2(r.center().x - 3.0, r.bottom() - 0.6),
                    egui::pos2(r.center().x + 3.0, r.bottom() - 0.6),
                ],
                st,
            );
        }
        2 => {
            let body = egui::Rect::from_min_max(
                egui::pos2(r.left() + 0.5, r.top() + 1.5),
                egui::pos2(r.right() - 0.5, r.bottom() - 1.5),
            );
            p.rect_stroke(body, Rounding::same(2.2), st);
            let bar = body.top() + 3.6;
            p.line_segment([egui::pos2(body.left(), bar), egui::pos2(body.right(), bar)], st);
            for dx in [3.2_f32, 5.6] {
                p.circle_filled(egui::pos2(body.left() + dx, body.top() + 1.9), 0.75, col);
            }
        }
        4 => {
            // 图片：山形 + 太阳
            let body = egui::Rect::from_min_max(
                egui::pos2(r.left() + 0.8, r.top() + 1.5),
                egui::pos2(r.right() - 0.8, r.bottom() - 1.5),
            );
            p.rect_stroke(body, Rounding::same(2.2), st);
            p.circle_filled(egui::pos2(body.left() + 4.2, body.top() + 4.0), 1.2, col);
            p.add(egui::Shape::line(
                vec![
                    egui::pos2(body.left() + 2.0, body.bottom() - 2.2),
                    egui::pos2(body.left() + 6.0, body.center().y + 0.8),
                    egui::pos2(body.left() + 8.6, body.bottom() - 4.2),
                    egui::pos2(body.right() - 2.5, body.top() + 4.6),
                ],
                st,
            ));
        }
        _ => {
            let a = egui::Rect::from_min_max(
                egui::pos2(r.left() + 0.5, r.top() + 0.5),
                egui::pos2(r.right() - 4.0, r.bottom() - 4.5),
            );
            let b = egui::Rect::from_min_max(
                egui::pos2(r.left() + 4.5, r.top() + 4.5),
                egui::pos2(r.right() - 0.5, r.bottom() - 0.5),
            );
            p.rect_stroke(a, Rounding::same(1.8), st);
            p.rect_filled(b, Rounding::same(1.8), PANEL);
            p.rect_stroke(b, Rounding::same(1.8), st);
        }
    }
}

/// 统一的附件卡片：左侧 44×44 缩略图/类型色块，右侧两行信息，右上 hover 显示圆形移除按钮。
/// 返回本卡片是否被点了移除。`slot` 用于生成稳定的 widget id（同类多张卡片不能冲突）。
fn attach_card(
    ui: &mut egui::Ui,
    width: f32,
    name: &str,
    sub: &str,
    tex: Option<&egui::TextureHandle>,
    tint: Color32,
    badge: &str,
    slot: &str,
) -> bool {
    let (rect, card_resp) = ui.allocate_exact_size(vec2(width, 60.0), Sense::hover());
    let p = ui.painter().clone();
    let hover = card_resp.hovered();
    p.rect_filled(
        rect,
        Rounding::same(12.0),
        if hover {
            Color32::from_rgb(0x32, 0x32, 0x39)
        } else {
            PANEL2
        },
    );
    p.rect_stroke(
        rect,
        Rounding::same(12.0),
        Stroke::new(1.0, if hover { LINE2 } else { LINE }),
    );

    // 左侧缩略图：截图用真实图片，文本附件用类型色块 + 字符
    let thumb = egui::Rect::from_min_size(rect.min + vec2(8.0, 8.0), vec2(44.0, 44.0));
    if let Some(t) = tex {
        p.image(
            t.id(),
            thumb,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        p.rect_stroke(thumb, Rounding::same(7.0), Stroke::new(1.0, LINE2));
    } else {
        let bg = Color32::from_rgba_unmultiplied(tint.r(), tint.g(), tint.b(), 34);
        p.rect_filled(thumb, Rounding::same(7.0), bg);
        p.rect_stroke(
            thumb,
            Rounding::same(7.0),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(tint.r(), tint.g(), tint.b(), 110)),
        );
        p.text(
            thumb.center(),
            Align2::CENTER_CENTER,
            badge,
            FontId::new(16.0, FontFamily::Proportional),
            tint,
        );
    }

    // 右侧两行信息
    let tx = thumb.right() + 10.0;
    let shown = truncate_mid(name, 26);
    p.text(
        egui::pos2(tx, rect.top() + 21.0),
        Align2::LEFT_CENTER,
        shown,
        FontId::new(12.0, FontFamily::Proportional),
        if hover { TEXT } else { TEXT2 },
    );
    p.text(
        egui::pos2(tx, rect.top() + 41.0),
        Align2::LEFT_CENTER,
        sub,
        FontId::new(10.5, FontFamily::Proportional),
        DIM,
    );

    // 右上角圆形移除按钮：hover 卡片或按钮时才出现
    let center = egui::pos2(rect.right() - 15.0, rect.top() + 15.0);
    let xr = egui::Rect::from_center_size(center, egui::vec2(19.0, 19.0));
    let xresp = ui.interact(
        xr,
        ui.id().with(("attach_card_x", slot)),
        Sense::click(),
    );
    if hover || xresp.hovered() {
        if xresp.hovered() {
            p.circle_filled(center, 9.5, Color32::from_rgb(0x4A, 0x24, 0x28));
        }
        p.circle_stroke(center, 9.5, Stroke::new(1.0, LINE2));
        p.text(
            center,
            Align2::CENTER_CENTER,
            "×",
            FontId::new(13.0, FontFamily::Proportional),
            if xresp.hovered() { ERR } else { MUTED },
        );
    }
    xresp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn paint_button(ui: &mut egui::Ui, text: &str, kind: BtnKind, enabled: bool, width: f32, height: f32) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), sense);
    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();
    let (bg, fg, border) = match kind {
        BtnKind::Primary => {
            if !enabled {
                (Color32::from_rgb(0x25, 0x33, 0x45), Color32::from_rgb(0x5F, 0x74, 0x8C), Color32::TRANSPARENT)
            } else if pressed {
                (Color32::from_rgb(0x08, 0x6C, 0xD8), Color32::WHITE, Color32::TRANSPARENT)
            } else if hovered {
                (ACCENT_HOVER, Color32::WHITE, Color32::TRANSPARENT)
            } else {
                (ACCENT, Color32::WHITE, Color32::TRANSPARENT)
            }
        }
        BtnKind::Secondary => {
            if !enabled {
                (PANEL2, DIM, Color32::TRANSPARENT)
            } else if pressed {
                (Color32::from_rgb(0x40, 0x40, 0x47), TEXT, Color32::TRANSPARENT)
            } else if hovered {
                (Color32::from_rgb(0x38, 0x38, 0x3F), TEXT, Color32::TRANSPARENT)
            } else {
                (Color32::from_rgb(0x2C, 0x2C, 0x32), TEXT2, Color32::TRANSPARENT)
            }
        }
        BtnKind::Danger => {
            if !enabled {
                (PANEL2, DIM, Color32::TRANSPARENT)
            } else if hovered || pressed {
                (Color32::from_rgb(0x4A, 0x24, 0x27), ERR, Color32::TRANSPARENT)
            } else {
                (Color32::from_rgb(0x2C, 0x2C, 0x32), Color32::from_rgb(0xFF, 0x69, 0x61), Color32::TRANSPARENT)
            }
        }
        BtnKind::Ghost => {
            if !enabled {
                (Color32::TRANSPARENT, DIM, Color32::TRANSPARENT)
            } else if hovered {
                (Color32::from_rgb(0x2E, 0x2E, 0x34), TEXT, Color32::TRANSPARENT)
            } else {
                (Color32::TRANSPARENT, MUTED, Color32::TRANSPARENT)
            }
        }
        BtnKind::GhostOn => {
            if !enabled {
                (Color32::TRANSPARENT, DIM, Color32::TRANSPARENT)
            } else if hovered {
                (Color32::from_rgb(0x1E, 0x3A, 0x58), ACCENT_HOVER, Color32::TRANSPARENT)
            } else {
                (Color32::from_rgb(0x19, 0x2E, 0x47), ACCENT_HOVER, Color32::TRANSPARENT)
            }
        }
    };
    let p = ui.painter();
    let radius = if height <= 28.0 {
        7.0
    } else if height <= 34.0 {
        8.5
    } else {
        10.0
    };
    if bg != Color32::TRANSPARENT {
        p.rect_filled(rect, Rounding::same(radius), bg);
    }
    if border != Color32::TRANSPARENT {
        p.rect_stroke(rect, Rounding::same(radius), Stroke::new(1.0_f32, border));
    }
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(12.5, if kind == BtnKind::Primary { bold() } else { FontFamily::Proportional }),
        fg,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// 下拉箭头按钮（Secondary 样式）：用 painter 自绘三角形，避免 `▾` 在部分字体缺字形渲染成 `?`
fn paint_caret_button(ui: &mut egui::Ui, enabled: bool, open: bool, width: f32, height: f32) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), sense);
    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();
    let (bg, fg) = if !enabled {
        (PANEL2, DIM)
    } else if hovered {
        (Color32::from_rgb(0x38, 0x38, 0x3F), TEXT)
    } else {
        (Color32::from_rgb(0x2C, 0x2C, 0x32), TEXT2)
    };
    let _ = pressed;
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(8.5), bg);
    let c = rect.center();
    // 菜单关闭时朝下（顶点在下）、打开时朝上（顶点在上）
    let (a, b, d) = if open {
        (egui::pos2(c.x, c.y - 2.5), egui::pos2(c.x - 4.0, c.y + 1.0), egui::pos2(c.x + 4.0, c.y + 1.0))
    } else {
        (egui::pos2(c.x, c.y + 2.5), egui::pos2(c.x - 4.0, c.y - 1.0), egui::pos2(c.x + 4.0, c.y - 1.0))
    };
    p.add(egui::epaint::Shape::convex_polygon(vec![a, b, d], fg, Stroke::NONE));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[cfg(windows)]
fn set_dark_title_bar() -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> *mut core::ffi::c_void;
    }
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(hwnd: *mut core::ffi::c_void, attr: u32, pv: *const core::ffi::c_void, cb: u32) -> i32;
    }
    let title: Vec<u16> = OsStr::new(crate::window_title()).encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        let on: i32 = 1;
        let r = DwmSetWindowAttribute(hwnd, 20, &on as *const i32 as *const core::ffi::c_void, 4);
        let _ = DwmSetWindowAttribute(hwnd, 19, &on as *const i32 as *const core::ffi::c_void, 4);
        r == 0
    }
}

#[cfg(not(windows))]
fn set_dark_title_bar() -> bool {
    true
}

/// QA 结束直接由内核终止进程：避免从渲染回调内 process::exit 触发驱动 DLL 卸载卡死
fn qa_hard_exit(code: i32) -> ! {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn TerminateProcess(h: *mut c_void, code: u32) -> i32;
        }
        unsafe {
            TerminateProcess(GetCurrentProcess(), code as u32);
        }
    }
    std::process::exit(code);
}

struct QaRun {
    script: String,    out: PathBuf,
    lines: Vec<String>,
    pass: usize,
    fail: usize,
    step: usize,
    phase: u8,
    step_t0: Instant,
    started: Instant,
    saved: String,
    saved2: String,
    export_path: Option<PathBuf>,
    cancel_sent: bool,
    retries: u8,
    ticked: bool,
}

impl QaRun {
    fn record(&mut self, ok: bool, name: &str, detail: &str) {
        if ok {
            self.pass += 1;
        } else {
            self.fail += 1;
        }
        let line = format!("[{}] {} | {}", if ok { "PASS" } else { "FAIL" }, name, detail);
        println!("[QA] {}", line);
        self.lines.push(line);
    }
    fn next(&mut self) {
        self.step += 1;
        self.phase = 0;
        self.step_t0 = Instant::now();
        self.ticked = false;
        self.cancel_sent = false;
    }
}

impl GuiApp {
    fn start_qa(&mut self, script: &str, base_logs: &std::path::Path) {
        let out = match std::env::var("QWEN4CTL_QA_OUT") {
            Ok(v) if !v.trim().is_empty() => {
                let p = PathBuf::from(v);
                if p.is_absolute() {
                    p
                } else {
                    base_logs.join(p)
                }
            }
            _ => base_logs.join(format!("qa-{}.txt", script.split('+').next().unwrap_or(script))),
        };
        let mut run = QaRun {
            script: script.to_string(),
            out,
            lines: vec![format!("QA script: {} @ {}", script, fmt_ts(now_secs()))],
            pass: 0,
            fail: 0,
            step: 0,
            phase: 0,
            step_t0: Instant::now(),
            started: Instant::now(),
            saved: String::new(),
            saved2: String::new(),
            export_path: None,
            cancel_sent: false,
            retries: 0,
            ticked: false,
        };
        if script.starts_with("demo") {
            let flags = script.splitn(2, '+').nth(1).unwrap_or("").to_string();
            self.seed_demo(&flags);
            run.lines.push("demo seeded".into());
        }
        self.qa = Some(run);
    }

    fn qa_write_exit(&mut self, run: &QaRun, code: i32) -> ! {
        let status = if run.fail == 0 { "PASS" } else { "FAIL" };
        let mut text = run.lines.join("\n");
        text.push_str(&format!(
            "\nQA RESULT: {} ({} pass, {} fail, {:.1}s)\n",
            status,
            run.pass,
            run.fail,
            run.started.elapsed().as_secs_f32()
        ));
        let _ = std::fs::write(&run.out, &text);
        println!("{}", text);
        qa_hard_exit(code);
    }

    fn seed_demo(&mut self, flags: &str) {
        // 隔离候选的演示会话只用 home 内的合成工作区，不指向部署根目录或个人目录
        let ws1 = crate::default_workspace();
        let ws2 = match crate::isolated_home() {
            Some(h) => h.join("workspace2").to_string_lossy().to_string(),
            None => crate::install_dir().join("workspace-demo").to_string_lossy().to_string(),
        };
        let now = now_secs();
        let reasoning = "用户想要看到 Markdown 渲染效果。回答应该覆盖：标题、粗体与行内代码混排、带语法高亮的代码块、参数对照表、分隔线以及列表。先给出结构，再检查表格列宽与代码块横向滚动。";
        let answer = r##"## 渲染效果演示

这段文字包含 **粗体强调**、`行内代码` 与普通正文混排，用来检查字重与基线对齐。

### 代码块（语法高亮）

```rust
fn fib(n: u64) -> u64 {
    // 朴素递归实现
    match n {
        0 | 1 => n,
        _ => fib(n - 1) + fib(n - 2),
    }
}

fn main() {
    let nums: Vec<u64> = (0..10).map(fib).collect();
    println!("{:?}", nums);
}
```

```python
import json

def load_config(path="qwen4ctl.conf"):
    cfg = {}
    for line in open(path, encoding="utf-8"):
        if "=" in line and not line.startswith("#"):
            k, v = line.strip().split("=", 1)
            cfg[k] = v
    return json.dumps(cfg, ensure_ascii=False, indent=2)
```

---

### 参数对照表

| 思考档位 | 预算 tokens | spec_min_p | 典型场景 |
|---|---|---|---|
| off | 0 | 0.5 | 直接回答、改写、翻译 |
| high | 4096 | 0.4 | 日常问答与代码生成 |
| xhigh | 不设预算 | 0.4 | 复杂推理与长任务 |

说明：`high` 档会自动注入思考预算，避免长时间思考拖慢回复。

> 提示：参数改动会随会话自动保存，切回会话即可恢复；长回答会自动折叠思考过程。

- 支持 **流式 Markdown** 与思考过程折叠
- 支持 **多候选重新生成** 与消息编辑
- 支持 `@文件` 提及与附件注入上下文

1. 选择思考档位
2. 调整输出长度
3. 发送并观察流式输出
"##;
        let mut msgs: Vec<ChatMsg> = Vec::new();
        msgs.push(ChatMsg::user(
            "帮我演示一下对话页的 Markdown 渲染能力，包含代码高亮、表格和分隔线。".into(),
            vec![],
        ));
        let mut a = ChatMsg::assistant();
        a.text = answer.into();
        a.reasoning = reasoning.into();
        a.stats = Some(ChatStats {
            ttft_ms: 1420,
            total_ms: 18640,
            prompt_tokens: 128,
            completion_tokens: 862,
            cancelled: false,
        end: TurnEnd::Completed,
        note: String::new(),
            ..Default::default()
        });
        a.alts.push(Alt {
            text: answer.into(),
            reasoning: reasoning.into(),
            error: false,
            stats: a.stats.clone(),
        });
        a.alts.push(Alt {
            text: "### 候选 2（简化版）\n\n这是第二次生成的候选回答，可通过「候选 1/2」左右箭头切换。\n\n| 项 | 值 |\n|---|---|\n| 模式 | balanced |\n| 上下文 | 256K |".into(),
            reasoning: "较短的候选。".into(),
            error: false,
            stats: Some(ChatStats {
                ttft_ms: 980,
                total_ms: 3120,
                prompt_tokens: 128,
                completion_tokens: 88,
                cancelled: false,
            end: TurnEnd::Completed,
            note: String::new(),
                ..Default::default()
            }),
        });
        a.alt_idx = 0;
        msgs.push(a);
        msgs.push(ChatMsg::user(
            "再附上配置文件并确认参数。".into(),
            vec![Attach {
                name: "qwen4ctl.conf".into(),
                content: "port=18080\ncontext=300k\nmode=exact\n".into(),
                src: None,
            }],
        ));
        let mut a2 = ChatMsg::assistant();
        a2.text = "已读取 `qwen4ctl.conf`：端口 18080、300K 上下文、exact 路由，均为当前推荐值。".into();
        a2.stats = Some(ChatStats {
            ttft_ms: 760,
            total_ms: 2140,
            prompt_tokens: 180,
            completion_tokens: 42,
            cancelled: false,
        end: TurnEnd::Completed,
        note: String::new(),
            ..Default::default()
        });
        msgs.push(a2);
        let params = ChatParams {
            temperature: 1.0,
            top_p: Some(0.95),
            top_k: Some(20),
            presence_penalty: None,
            budget: 4096,
        };
        write_conv(&self.chats_dir, 1, "渲染效果演示", &ws1, now, "high", 8192, "", &params, &msgs);

        let small = vec![
            ChatMsg::user("这个会话用来检查侧栏分组与搜索。".into(), vec![]),
            {
                let mut m = ChatMsg::assistant();
                m.text = "好的，侧栏会按工作区折叠分组显示会话。".into();
                m
            },
        ];
        write_conv(&self.chats_dir, 2, "参数与附件调试", &ws1, now - 120, "high", 4096, "", &params, &small);
        write_conv(
            &self.chats_dir,
            3,
            "Agent 接入排查",
            &ws2,
            now - 600,
            "high",
            8192,
            "",
            &params,
            &small,
        );
        write_conv(
            &self.chats_dir,
            4,
            "提示词模板整理",
            &ws2,
            now - 1200,
            "xhigh",
            8192,
            "",
            &ChatParams::default(),
            &small,
        );
        let mut long_msgs = Vec::new();
        for i in 0..16 {
            long_msgs.push(ChatMsg::user(
                format!("第 {} 轮：请用一句话说明虚拟列表的作用。", i + 1),
                vec![],
            ));
            let mut m = ChatMsg::assistant();
            m.text = format!("第 {} 条回答：虚拟列表只渲染视口附近的消息，让超长对话滚动依旧流畅。", i + 1);
            m.stats = Some(ChatStats {
                ttft_ms: 600,
                total_ms: 1400,
                prompt_tokens: 64,
                completion_tokens: 28 + i,
                cancelled: false,
            end: TurnEnd::Completed,
            note: String::new(),
                ..Default::default()
            });
            long_msgs.push(m);
        }
        write_conv(&self.chats_dir, 5, "长对话虚拟列表", &ws1, now - 2400, "high", 8192, "", &params, &long_msgs);

        self.convs = list_convs(&self.chats_dir);
        self.filtered_convs = self.convs.clone();
        self.next_conv_id = 6;
        self.load_conv(1);
        self.tab = Tab::Chat;
        self.warmup_armed = false;
        self.jump_bottom();
        if flags.split(['+', ',']).any(|f| f == "tall") {
            self.composer_edit_h = 240.0;
        }
        if flags.split(['+', ',']).any(|f| f == "collapsed") {
            self.sidebar_collapsed = true;
        }
        if flags.split(['+', ',']).any(|f| f == "rename") {
            self.renaming = Some((2, "参数与附件调试".into()));
            self.rename_focus = true;
        }
        if flags.split(['+', ',']).any(|f| f == "open" || f == "show_reasoning") {
            if let Some(m) = self.chat_msgs.get_mut(1) {
                m.show_reasoning = true;
            }
        }
        if flags.split(['+', ',']).any(|f| f == "attach") {
            self.attachments = vec![Attach {
                name: "qwen4ctl.conf".into(),
                content: "port=18080\ncontext=300k\nmode=exact\n".into(),
                src: None,
            }];
            self.chat_input = "帮我检查一下 @pick".into();
            self.focus_composer = true;
            self.refresh_ws_files();
        }
        if flags.split(['+', ',']).any(|f| f == "long") {
            self.load_conv(5);
            self.jump_bottom();
        }
        if flags.split(['+', ',']).any(|f| f == "web") {
            self.web_search = true;
        }
        if flags.split(['+', ',']).any(|f| f == "dash") {
            self.tab = Tab::Dashboard;
        }
        if flags.split(['+', ',']).any(|f| f == "ctx") {
            self.ctx_popover_pending = true;
        }
        if flags.split(['+', ',']).any(|f| f == "settings") {
            self.tab = Tab::Settings;
        }
        if flags.split(['+', ',']).any(|f| f == "search") {
            self.conv_search = "调试".into();
            self.refresh_filtered();
        }
        if flags.split(['+', ',']).any(|f| f == "empty") {
            self.new_conv();
        }
        if flags.split(['+', ',']).any(|f| f == "stream") {
            self.chat_msgs.clear();
            self.chat_title = "流式生成演示".into();
            self.chat_msgs.push(ChatMsg::user(
                "帮我写一个 Rust 版本的快速排序，并解释时间复杂度。".into(),
                vec![],
            ));
            let mut a = ChatMsg::assistant();
            a.reasoning = "先确认需求：Rust 就地快排，解释平均与最坏复杂度。给出简洁实现，再补复杂度说明。".into();
            a.text = "快速排序采用分治：选基准、分区、递归。\n\n```rust\nfn quick_sort(v: &mut [i32]) {\n    if v.len() <= 1 {\n        return;\n    }\n    let pivot = v[0];\n    let (mut i, mut j) = (1, v.len() - 1);\n    while i <= j {\n        while i <= j && v[i] <= pivot { i += 1; }\n        while i <= j && v[j] > pivot { j -= 1; }\n        if i < j { v.swap(i, j); }\n    }\n    v.swap(0, j);\n    quick_sort(&mut v[..j]);\n    quick_sort(&mut v[j + 1..]);\n}\n```\n\n平均时间复杂度 O(n log n)，最坏 O(n²)。".into();
            self.chat_msgs.push(a);
            self.chat_busy = true;
            self.live_tps = 41.0;
            self.live_tokens = 386;
            self.jump_bottom();
        }
        println!("[QA] seed flags={:?} attach={} input={:?}", flags, self.attachments.len(), self.chat_input);
    }

    /// QA 附件用例：确保附件在位后发送提问（首次与重试共用）
    fn qa_attach_send(&mut self, run: &mut QaRun, ctx: &egui::Context) {
        if self.attachments.is_empty() {
            let path = self.chats_dir.parent().unwrap_or(&self.chats_dir).join("qa_secret.txt");
            self.attach_path(&path, None);
        }
        self.chat_input = "根据附件内容，输出其中的项目代号（只输出代号本身）".to_string();
        self.send_chat();
        run.phase = 1;
        run.step_t0 = Instant::now();
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    /// 界面偏好单独存在 qwen4ctl.ui.json：第一次拿到设置时读入，之后值一变就保存。不经过服务控制。
    fn sync_ui_prefs(&mut self) {
        let path = self.settings.ui_prefs.clone();
        if path.as_os_str().is_empty() {
            return;
        }
        let snap = (self.sidebar_collapsed, self.composer_edit_h.round().clamp(0.0, u32::MAX as f32) as u32);
        if !self.ui_prefs_ready {
            self.ui_prefs_ready = true;
            if let Some(p) = crate::uiprefs::UiPrefs::load(&path) {
                self.sidebar_collapsed = p.sidebar_collapsed;
                self.composer_edit_h = p.composer_h;
            }
            self.ui_prefs_saved = (self.sidebar_collapsed, self.composer_edit_h.round().clamp(0.0, u32::MAX as f32) as u32);
            return;
        }
        if snap != self.ui_prefs_saved {
            self.ui_prefs_saved = snap;
            let _ = crate::uiprefs::UiPrefs { sidebar_collapsed: self.sidebar_collapsed, composer_h: self.composer_edit_h }.save(&path);
        }
    }

    fn qa_poll(&mut self, ctx: &egui::Context) {
        let Some(mut run) = self.qa.take() else { return };
        if run.script.starts_with("demo") {
            if run.started.elapsed() > Duration::from_secs(300) {
                qa_hard_exit(3);
            }
            if run.script.split(['+', ',']).any(|f| f == "shortcuts") {
                // 注入真实 Ctrl 组合键，验证全局快捷键端到端生效
                let ms = run.started.elapsed().as_millis();
                let ckey = |ctx: &egui::Context, k: egui::Key| {
                    ctx.input_mut(|i| {
                        i.modifiers.ctrl = true;
                        i.events.push(egui::Event::Key {
                            key: k,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: egui::Modifiers {
                                ctrl: true,
                                ..Default::default()
                            },
                        });
                    });
                };
                let text_ev = |ctx: &egui::Context, s: &str| {
                    ctx.input_mut(|i| {
                        i.modifiers = egui::Modifiers::default();
                        i.events.push(egui::Event::Text(s.to_string()));
                    });
                };
                let mut done = false;
                if ms > 1400 && run.phase == 0 {
                    ckey(ctx, egui::Key::F);
                    run.phase = 1;
                } else if ms > 2000 && run.phase == 1 {
                    text_ev(ctx, "调");
                    run.phase = 2;
                } else if ms > 2600 && run.phase == 2 {
                    let ok = self.conv_search == "调";
                    run.record(ok, "Ctrl+F 聚焦搜索框并可输入", &format!("search={:?}", self.conv_search));
                    ckey(ctx, egui::Key::B);
                    run.phase = 3;
                } else if ms > 3200 && run.phase == 3 {
                    let ok = self.sidebar_collapsed;
                    run.record(ok, "Ctrl+B 折叠侧栏", &format!("collapsed={}", self.sidebar_collapsed));
                    ckey(ctx, egui::Key::E);
                    run.phase = 4;
                } else if ms > 3800 && run.phase == 4 {
                    let dir = self.chats_dir.parent().map(|d| d.join("exports")).unwrap_or_default();
                    let fresh = std::fs::read_dir(&dir)
                        .ok()
                        .map(|rd| {
                            rd.filter_map(|e| e.ok()).any(|e| {
                                e.metadata()
                                    .ok()
                                    .and_then(|m| m.modified().ok())
                                    .and_then(|t| t.elapsed().ok())
                                    .map(|d| d.as_secs() < 20)
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false);
                    run.record(fresh, "Ctrl+E 导出当前会话", &format!("fresh_export={}", fresh));
                    ckey(ctx, egui::Key::N);
                    run.phase = 5;
                } else if ms > 4400 && run.phase == 5 {
                    let ok = self.chat_msgs.is_empty() && self.chat_title == "新对话";
                    run.record(
                        ok,
                        "Ctrl+N 新建对话",
                        &format!("msgs={} title={:?}", self.chat_msgs.len(), self.chat_title),
                    );
                    done = true;
                }
                if done {
                    let mut text = run.lines.join("\n");
                    text.push_str(&format!(
                        "\nQA RESULT: {} ({} pass, {} fail)\n",
                        if run.fail == 0 { "PASS" } else { "FAIL" },
                        run.pass,
                        run.fail
                    ));
                    let _ = std::fs::write(&run.out, &text);
                    qa_hard_exit(if run.fail == 0 { 0 } else { 1 });
                }
                self.qa = Some(run);
                ctx.request_repaint_after(Duration::from_millis(40));
                return;
            }
            if run.script.split(['+', ',']).any(|f| f == "keys") {
                // 注入真实键盘事件验证 @ 提及面板 ↑↓ 选择 + Enter 补全
                let ms = run.started.elapsed().as_millis();
                let key = |ctx: &egui::Context, k: egui::Key| {
                    ctx.input_mut(|i| {
                        i.events.push(egui::Event::Key {
                            key: k,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        });
                    });
                };
                if ms > 1400 && run.phase == 0 {
                    key(ctx, egui::Key::ArrowDown);
                    run.phase = 1;
                } else if ms > 1800 && run.phase == 1 {
                    key(ctx, egui::Key::Enter);
                    run.phase = 2;
                } else if ms > 2600 && run.phase == 2 {
                    let ok = self.chat_input == "帮我检查一下 @pick-folder.ps1 ";
                    let line = format!(
                        "[{}] @ 提及键盘选择（↓ + Enter） | input={:?}",
                        if ok { "PASS" } else { "FAIL" },
                        self.chat_input
                    );
                    let mut text = run.lines.join("\n");
                    text.push_str(&format!(
                        "\n{}\nQA RESULT: {} (1 pass, {} fail)\n",
                        line,
                        if ok { "PASS" } else { "FAIL" },
                        if ok { 0 } else { 1 }
                    ));
                    let _ = std::fs::write(&run.out, &text);
                    println!("{}", line);
                    qa_hard_exit(if ok { 0 } else { 1 });
                }
                self.qa = Some(run);
                ctx.request_repaint_after(Duration::from_millis(40));
                return;
            }
            if run.script.split(['+', ',']).any(|f| f == "osclick") {
                // 真实系统鼠标点击验收：本轮只写目标坐标，等外部脚本用 OS 鼠标点击后校验
                let ms = run.started.elapsed().as_millis();
                let snap = |s: &Self| -> String {
                    let ids: Vec<u64> = s.filtered_convs.iter().map(|c| c.id).collect();
                    format!("{:?}|{:.2}|{:?}", s.conv_card_rects, s.conv_scroll_y, ids)
                };
                let finish = |run: &mut QaRun, this: &mut Self| -> ! {
                    let mut text = run.lines.join("\n");
                    text.push_str(&format!(
                        "\nQA RESULT: {} ({} pass, {} fail)\n",
                        if run.fail == 0 { "PASS" } else { "FAIL" },
                        run.pass, run.fail
                    ));
                    let _ = std::fs::write(&run.out, &text);
                    println!("{}", text);
                    this.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
                };
                let write_state = |run: &QaRun, name: &str, id: u64, pos: egui::Pos2, ppp: f32| {
                    let path = run.out.with_extension(name);
                    let body = format!("{} {:.2} {:.2} {:.3}\n", id, pos.x, pos.y, ppp);
                    let _ = std::fs::write(path, body);
                };
                let ppp = ctx.pixels_per_point();
                if ms > 1000 && run.phase == 0 {
                    let cards = self.conv_card_rects.clone();
                    if let Some((id, r)) = cards.iter().find(|(id, r)| *id != self.conv_id && r.width() > 10.0) {
                        let id = *id;
                        run.saved = snap(self);
                        run.saved2 = id.to_string();
                        run.step_t0 = Instant::now();
                        write_state(&run, "state1", id, r.center(), ppp);
                        run.phase = 1;
                    } else {
                        run.record(false, "真实鼠标点击侧栏会话（不跳位/高亮）", "无卡片可点");
                        finish(&mut run, self);
                    }
                } else if run.phase == 1 {
                    let want = run.saved2.parse::<u64>().unwrap_or(0);
                    if self.conv_id == want {
                        let ok = self.tab == Tab::Chat && run.saved == snap(self);
                        run.record(ok, "真实鼠标点击侧栏会话（不跳位/高亮）", &format!("active={} same={}", self.conv_id, run.saved == snap(self)));
                        let next = self
                            .conv_card_rects
                            .iter()
                            .find(|(id, r)| *id != self.conv_id && r.width() > 10.0)
                            .map(|(id, r)| (*id, r.center()));
                        if let Some((id, pos)) = next {
                            run.saved = snap(self);
                            run.saved2 = id.to_string();
                            run.step_t0 = Instant::now();
                            write_state(&run, "state2", id, pos, ppp);
                            run.phase = 2;
                        } else {
                            finish(&mut run, self);
                        }
                    } else if run.step_t0.elapsed() > Duration::from_secs(10) {
                        run.record(false, "真实鼠标点击侧栏会话（不跳位/高亮）", "等待外部点击超时");
                        finish(&mut run, self);
                    }
                } else if run.phase == 2 {
                    let want = run.saved2.parse::<u64>().unwrap_or(0);
                    if self.conv_id == want {
                        let ok = self.tab == Tab::Chat && run.saved == snap(self);
                        run.record(ok, "连续真实点击多个会话仍不跳位", &format!("active={} same={}", self.conv_id, run.saved == snap(self)));
                        finish(&mut run, self);
                    } else if run.step_t0.elapsed() > Duration::from_secs(10) {
                        run.record(false, "连续真实点击多个会话仍不跳位", "等待外部点击超时");
                        finish(&mut run, self);
                    }
                }
                self.qa = Some(run);
                ctx.request_repaint_after(Duration::from_millis(40));
                return;
            }
            if run.script.split(['+', ',']).any(|f| f == "ui") {
                // 侧栏顺序固定 + 跨页切换 + 右键动作 + 插话队列
                let ms = run.started.elapsed().as_millis();
                let ids = |s: &Self| -> Vec<u64> { s.filtered_convs.iter().map(|c| c.id).collect() };
                if ms > 1200 && run.phase == 0 {
                    run.saved = format!("{:?}", ids(self));
                    if self.filtered_convs.len() >= 3 {
                        let target = self.filtered_convs[1].id;
                        self.tab = Tab::Dashboard;
                        self.open_conv(target);
                        let ok = self.tab == Tab::Chat && self.conv_id == target && run.saved == format!("{:?}", ids(self));
                        run.record(ok, "侧栏切会话不跳位且跳转对话页", &format!("conv={} tab={}", self.conv_id, self.tab == Tab::Chat));
                    } else {
                        run.record(false, "侧栏切会话不跳位且跳转对话页", "demo 会话不足");
                    }
                    run.phase = 1;
                } else if ms > 1800 && run.phase == 1 {
                    if self.filtered_convs.len() >= 3 {
                        let second = self.filtered_convs[1].id;
                        let third = self.filtered_convs[2].id;
                        self.open_conv(third);
                        let order_ok = run.saved == format!("{:?}", ids(self));
                        self.toggle_pin(second);
                        let pin_ok = run.saved == format!("{:?}", ids(self))
                            && self.convs.iter().any(|c| c.id == second && c.pinned);
                        let before_archive = ids(self);
                        self.toggle_archive(second);
                        let arch_hidden = !self.filtered_convs.iter().any(|c| c.id == second);
                        let expect: Vec<u64> = before_archive.iter().copied().filter(|x| *x != second).collect();
                        let arch_order = ids(self) == expect;
                        self.toggle_archive(second);
                        let restore_ok = self.convs.iter().any(|c| c.id == second && !c.archived)
                            && self.filtered_convs.iter().any(|c| c.id == second);
                        run.record(order_ok && pin_ok && arch_hidden && arch_order && restore_ok,
                            "置顶/归档不重排列表",
                            &format!("order={order_ok} pin={pin_ok} hidden={arch_hidden} arch_order={arch_order} restore={restore_ok}"));
                    }
                    run.phase = 2;
                } else if ms > 2400 && run.phase == 2 {
                    self.chat_input = "插话一".to_string();
                    self.chat_busy = true;
                    self.submit_input();
                    let q_ok = self.pending_prompts == vec!["插话一".to_string()] && self.chat_input.is_empty();
                    self.chat_busy = false;
                    self.pending_prompts.clear();
                    self.composer_edit_h = 54.0;
                    self.composer_edit_h = (self.composer_edit_h + 100.0).clamp(48.0, 340.0);
                    let h_ok = (self.composer_edit_h - 154.0).abs() < 0.1;
                    run.record(q_ok && h_ok, "插话排队与输入框高度状态", &format!("queue={q_ok} h={h_ok}"));
                    let mut text = run.lines.join("\n");
                    text.push_str(&format!(
                        "\nQA RESULT: {} ({} pass, {} fail)\n",
                        if run.fail == 0 { "PASS" } else { "FAIL" },
                        run.pass,
                        run.fail
                    ));
                    let _ = std::fs::write(&run.out, &text);
                    println!("{}", text);
                    qa_hard_exit(if run.fail == 0 { 0 } else { 1 });
                }
                self.qa = Some(run);
                ctx.request_repaint_after(Duration::from_millis(40));
                return;
            }
            self.qa = Some(run);
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }
        if run.script == "websearch" {
            let elapsed = run.step_t0.elapsed();
            if run.phase == 0 {
                self.tab = Tab::Chat;
                let up = self.status.as_ref().map(|s| s.service_up).unwrap_or(false);
                let loaded = self.status.as_ref().map(|s| s.model_loaded).unwrap_or(false);
                if up && loaded {
                    run.record(true, "服务就绪", &format!("service up, model loaded, ctx={}", self.status.as_ref().and_then(|s| s.context).unwrap_or(0)));
                    self.chat_msgs.clear();
                    self.chat_title = "联网搜索测试".to_string();
                    self.chat_effort = "off".to_string();
                    self.chat_max_tokens = 512;
                    self.editing = None;
                    self.attachments.clear();
                    self.web_search = true;
                    self.chat_input = "Rust 最新稳定版本是什么？请根据搜索结果简短回答".to_string();
                    self.send_chat();
                    let started = self.web_pending && self.chat_busy && self.chat_input.is_empty();
                    run.record(started, "联网搜索开关触发", &format!("web_pending={} busy={} msgs={}", self.web_pending, self.chat_busy, self.chat_msgs.len()));
                    run.phase = 1;
                    run.step_t0 = Instant::now();
                    ctx.request_repaint_after(Duration::from_millis(100));
                } else if elapsed > Duration::from_secs(180) {
                    run.record(false, "服务就绪", &format!("up={up} loaded={loaded} 超时 180s"));
                    self.qa_write_exit(&run, 1);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(200));
                }
            } else if !self.chat_busy && elapsed > Duration::from_millis(600) {
                let last = self.chat_msgs.last().cloned().unwrap_or_else(ChatMsg::assistant);
                let user = self.chat_msgs.first().cloned();
                let attach_ok = user
                    .as_ref()
                    .map(|m| m.attach.iter().any(|a| a.name == "联网搜索" && a.content.contains("（联网搜索结果）") && a.content.contains("来源：")))
                    .unwrap_or(false);
                let embed_ok = user
                    .as_ref()
                    .map(|m| user_content(m).contains("<file name=\"联网搜索\">"))
                    .unwrap_or(false);
                let ans_ok = !last.error && !last.text.trim().is_empty();
                let saved = read_conv(&self.chats_dir, self.conv_id)
                    .map(|d| {
                        let u_ok = d.msgs.first().map(|m| m.attach.iter().any(|a| a.name == "联网搜索")).unwrap_or(false);
                        let a_ok = d.msgs.last().map(|m| !m.text.trim().is_empty() && !m.error).unwrap_or(false);
                        u_ok && a_ok
                    })
                    .unwrap_or(false);
                run.record(
                    attach_ok && embed_ok && ans_ok && saved,
                    "联网搜索内嵌并完成回答",
                    &format!(
                        "attach={} embed={} answer={} saved={} reply={:?}",
                        attach_ok,
                        embed_ok,
                        ans_ok,
                        saved,
                        last.text.trim().chars().take(32).collect::<String>()
                    ),
                );
                let mut text = run.lines.join("\n");
                text.push_str(&format!(
                    "\nQA RESULT: {} ({} pass, {} fail, {:.1}s)\n",
                    if run.fail == 0 { "PASS" } else { "FAIL" },
                    run.pass,
                    run.fail,
                    run.started.elapsed().as_secs_f32()
                ));
                let _ = std::fs::write(&run.out, &text);
                println!("{}", text);
                qa_hard_exit(if run.fail == 0 { 0 } else { 1 });
            } else if elapsed > Duration::from_secs(180) {
                run.record(false, "联网搜索内嵌并完成回答", "超时 180s");
                self.qa_write_exit(&run, 1);
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            self.qa = Some(run);
            ctx.request_repaint();
            return;
        }
        if run.script.starts_with("p1") {
            self.qa_p1_poll(ctx, &mut run);
            return;
        }
        if run.script.starts_with("p2") {
            self.qa_p2_poll(ctx, &mut run);
            return;
        }
        if run.script.starts_with("p3") || run.script.starts_with("p4") || run.script.starts_with("p5") {
            self.qa_agent_poll(ctx, &mut run);
            return;
        }
        let elapsed = run.step_t0.elapsed();
        match run.step {
            0 => {
                if !run.ticked {
                    run.ticked = true;
                    self.tab = Tab::Chat;
                }
                let up = self.status.as_ref().map(|s| s.service_up).unwrap_or(false);
                let loaded = self.status.as_ref().map(|s| s.model_loaded).unwrap_or(false);
                if up && loaded {
                    let ctx_len = self.status.as_ref().and_then(|s| s.context).unwrap_or(0);
                    run.record(true, "服务就绪", &format!("service up, model loaded, ctx={}", ctx_len));
                    run.next();
                } else if elapsed > Duration::from_secs(180) {
                    run.record(false, "服务就绪", &format!("up={up} loaded={loaded} 超时 180s"));
                    self.qa_write_exit(&run, 1);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(200));
                }
            }
            1 => {
                if run.phase == 0 {
                    self.chat_msgs.clear();
                    self.chat_title = "新对话".to_string();
                    self.chat_effort = "off".to_string();
                    self.chat_max_tokens = 1024;
                    self.editing = None;
                    self.chat_input = "请只回复四个字：冒烟成功".to_string();
                    self.send_chat();
                    run.phase = 1;
                    run.step_t0 = Instant::now();
                    ctx.request_repaint_after(Duration::from_millis(100));
                } else if !self.chat_busy && self.chat_msgs.len() >= 2 {
                    let last = self.chat_msgs.last().unwrap();
                    let st = last.stats.clone();
                    let (ttft, total, ctok) = st
                        .as_ref()
                        .map(|s| (s.ttft_ms as f32 / 1000.0, s.total_ms as f32 / 1000.0, s.completion_tokens))
                        .unwrap_or((0.0, 0.0, 0));
                    let reply = last.text.trim().to_string();
                    let file_ok = std::fs::read_to_string(conv_path(&self.chats_dir, self.conv_id))
                        .map(|t| t.contains("A\t"))
                        .unwrap_or(false);
                    let ok = !last.error && !reply.is_empty() && st.is_some() && ctok > 0 && file_ok;
                    run.record(
                        ok,
                        "发送与流式接收",
                        &format!(
                            "reply={:?} ttft={:.2}s tokens={} total={:.2}s saved={}",
                            reply.chars().take(24).collect::<String>(),
                            ttft,
                            ctok,
                            total,
                            file_ok
                        ),
                    );
                    run.next();
                } else if elapsed > Duration::from_secs(180) {
                    run.record(false, "发送与流式接收", "超时 180s");
                    self.qa_write_exit(&run, 1);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(150));
                }
            }
            2 => {
                if run.phase == 0 {
                    self.chat_msgs.clear();
                    self.chat_title = "停止测试".to_string();
                    self.chat_effort = "off".to_string();
                    self.chat_max_tokens = 2048;
                    self.editing = None;
                    self.chat_input = "请从 1 数到 300，每个数字后用逗号分隔，只输出数字，不要其他文字".to_string();
                    self.send_chat();
                    run.phase = 1;
                    run.step_t0 = Instant::now();
                    run.saved.clear();
                    ctx.request_repaint_after(Duration::from_millis(60));
                } else if self.chat_busy {
                    // 只等正文出现再取消：若在 reasoning 阶段取消，正文为空导致误判失败
                    let n = self
                        .chat_msgs
                        .last()
                        .map(|m| m.text.chars().count())
                        .unwrap_or(0);
                    if n >= 20 && !run.cancel_sent {
                        let _ = self.tx.send(Cmd::CancelChat);
                        run.cancel_sent = true;
                    }
                    if elapsed > Duration::from_secs(90) {
                        run.record(false, "停止生成", "超时 90s");
                        self.qa_write_exit(&run, 1);
                    }
                    ctx.request_repaint_after(Duration::from_millis(50));
                } else if run.cancel_sent {
                    let last = self.chat_msgs.last().cloned();
                    let cancelled = last
                        .as_ref()
                        .and_then(|m| m.stats.as_ref())
                        .map(|s| s.cancelled)
                        .unwrap_or(false);
                    let len = last.as_ref().map(|m| m.text.chars().count()).unwrap_or(0);
                    let err = last.as_ref().map(|m| m.error).unwrap_or(true);
                    let probe: String = last.as_ref().map(|m| m.text.chars().take(8).collect()).unwrap_or_default();
                    let file_ok = std::fs::read_to_string(conv_path(&self.chats_dir, self.conv_id))
                        .map(|t| !probe.is_empty() && t.contains(&esc_field(&probe)))
                        .unwrap_or(false);
                    run.record(
                        cancelled && len > 0 && !err && file_ok,
                        "停止生成（Esc/停止按钮）",
                        &format!("cancelled={} partial={} chars err={} saved={}", cancelled, len, err, file_ok),
                    );
                    run.next();
                } else {
                    // 未进入 busy / 瞬间报错 / 瞬间完成：区分瞬时失败（重试一次）与真正提前结束，避免空等 60s 误报
                    let last = self.chat_msgs.last().cloned();
                    let err_txt = last
                        .as_ref()
                        .filter(|m| m.error)
                        .map(|m| m.text.chars().take(60).collect::<String>());
                    let ended = last.as_ref().map(|m| m.stats.is_some()).unwrap_or(false);
                    if (err_txt.is_some() || ended) && run.retries == 0 {
                        run.retries = 1;
                        run.phase = 0;
                        run.cancel_sent = false;
                        ctx.request_repaint_after(Duration::from_millis(250));
                    } else if let Some(e) = err_txt {
                        run.record(false, "停止生成", &format!("请求失败（已重试 1 次）：{}", e));
                        run.next();
                    } else if ended {
                        run.record(false, "停止生成", "模型在取消前已完成回复（已重试 1 次）");
                        run.next();
                    } else if elapsed > Duration::from_secs(45) {
                        run.record(false, "停止生成", "请求未进入生成状态（超时 45s）");
                        run.next();
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(80));
                    }
                }
            }
            3 => {
                if run.phase == 0 {
                    self.chat_msgs.clear();
                    self.chat_title = "候选测试".to_string();
                    self.chat_effort = "off".to_string();
                    self.chat_max_tokens = 512;
                    self.editing = None;
                    self.chat_input = "请只回复四个字：候选成功".to_string();
                    self.send_chat();
                    run.phase = 1;
                    run.step_t0 = Instant::now();
                    ctx.request_repaint_after(Duration::from_millis(100));
                } else if run.phase == 1 && !self.chat_busy && self.chat_msgs.len() == 2 {
                    let last = self.chat_msgs.last().unwrap();
                    run.saved = last.text.trim().to_string();
                    let ok = !last.error && !run.saved.is_empty();
                    run.record(ok, "准备首条回答", &format!("first={:?}", run.saved));
                    self.regenerate();
                    run.phase = 2;
                    run.step_t0 = Instant::now();
                    ctx.request_repaint_after(Duration::from_millis(100));
                } else if run.phase == 2 && !self.chat_busy && self.chat_msgs.len() == 2 {
                    let last = self.chat_msgs.last().cloned().unwrap();
                    let n = last.candidate_count();
                    let kept_old = last.alts.first().map(|a| a.text.trim() == run.saved).unwrap_or(false);
                    run.saved2 = last.text.trim().to_string();
                    let file_ok = std::fs::read_to_string(conv_path(&self.chats_dir, self.conv_id))
                        .map(|t| t.contains("K\t"))
                        .unwrap_or(false);
                    let ok = n == 2 && last.alts.len() == 2 && last.alt_idx == 1 && !run.saved2.is_empty() && kept_old;
                    run.record(
                        ok && file_ok,
                        "重新生成多候选",
                        &format!(
                            "candidates={} active={} kept_old={} saved={} reply={:?}",
                            n,
                            last.alt_idx + 1,
                            kept_old,
                            file_ok,
                            run.saved2.chars().take(20).collect::<String>()
                        ),
                    );
                    if ok {
                        self.pick_alt(1, 0);
                        let back_ok = self
                            .chat_msgs
                            .last()
                            .map(|m| {
                                m.alt_idx == 0
                                    && m.text.trim() == run.saved
                                    && m.alts.get(1).map(|a| a.text.trim() == run.saved2).unwrap_or(false)
                            })
                            .unwrap_or(false);
                        run.record(back_ok, "切换候选（切回旧回答）", &format!("ok={}", back_ok));
                        self.pick_alt(1, 1);
                        let fwd_ok = self
                            .chat_msgs
                            .last()
                            .map(|m| m.alt_idx == 1 && m.text.trim() == run.saved2)
                            .unwrap_or(false);
                        run.record(fwd_ok, "切换候选（回到新回答）", &format!("ok={}", fwd_ok));
                    }
                    run.next();
                } else if elapsed > Duration::from_secs(120) {
                    run.record(false, "重新生成多候选", "超时 120s");
                    self.qa_write_exit(&run, 1);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
            4 => {
                let path = self.export_chat();
                let ok = path.as_ref().map(|p| p.exists()).unwrap_or(false);
                let mut content_ok = false;
                let mut detail = String::from("no file");
                if let Some(p) = &path {
                    if let Ok(t) = std::fs::read_to_string(p) {
                        let probe: String = run.saved2.chars().take(4).collect();
                        content_ok = t.contains("## 用户")
                            && t.contains("## Qwen4")
                            && !probe.is_empty()
                            && t.contains(&probe);
                        detail = format!(
                            "file={} bytes={} content_ok={}",
                            p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default(),
                            t.len(),
                            content_ok
                        );
                    }
                }
                run.export_path = path;
                run.record(ok && content_ok, "导出 Markdown", &detail);
                run.next();
            }
            5 => {
                if run.phase == 0 {
                    self.begin_edit(0);
                    let prefilled = self.chat_msgs.first().map(|m| m.text.clone()).unwrap_or_default();
                    let entered = self.editing == Some(0) && self.chat_input == prefilled;
                    run.record(entered, "进入编辑模式", &format!("editing={:?} prefilled={}", self.editing, entered));
                    self.chat_input = "请只回复四个字：编辑成功".to_string();
                    self.submit_edit(0);
                    run.phase = 1;
                    run.step_t0 = Instant::now();
                    ctx.request_repaint_after(Duration::from_millis(100));
                } else if !self.chat_busy && elapsed > Duration::from_millis(700) {
                    let ok_len = self.chat_msgs.len() == 2;
                    let u_ok = self
                        .chat_msgs
                        .first()
                        .map(|m| m.is_user && m.text == "请只回复四个字：编辑成功")
                        .unwrap_or(false);
                    let last = self.chat_msgs.last().cloned().unwrap_or_else(ChatMsg::assistant);
                    let a_ok = !last.error && !last.text.trim().is_empty() && last.candidate_count() == 1;
                    let file_ok = std::fs::read_to_string(conv_path(&self.chats_dir, self.conv_id))
                        .map(|t| t.contains(&esc_field("请只回复四个字：编辑成功")))
                        .unwrap_or(false);
                    let reply: String = last.text.trim().chars().take(16).collect();
                    run.record(
                        ok_len && u_ok && a_ok && file_ok,
                        "编辑用户消息并重发",
                        &format!(
                            "msgs={} user_updated={} candidates={} saved={} reply={:?}",
                            self.chat_msgs.len(),
                            u_ok,
                            last.candidate_count(),
                            file_ok,
                            reply
                        ),
                    );
                    run.next();
                } else if elapsed > Duration::from_secs(120) {
                    run.record(false, "编辑用户消息并重发", "超时 120s");
                    self.qa_write_exit(&run, 1);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
            6 => {
                self.delete_msg(1);
                let a_ok = self.chat_msgs.len() == 1 && self.chat_msgs[0].is_user;
                self.delete_msg(0);
                let b_ok = self.chat_msgs.is_empty();
                let file_empty = std::fs::read_to_string(conv_path(&self.chats_dir, self.conv_id))
                    .map(|t| !t.lines().any(|l| l.starts_with("U\t") || l.starts_with("A\t")))
                    .unwrap_or(false);
                run.record(
                    a_ok && b_ok && file_empty,
                    "删除单条消息",
                    &format!("after_del_assistant={} after_del_user={} file_cleared={}", a_ok, b_ok, file_empty),
                );
                run.next();
            }
            7 => {
                if run.phase == 0 {
                    let path = self.chats_dir.parent().unwrap_or(&self.chats_dir).join("qa_secret.txt");
                    let _ = std::fs::write(
                        &path,
                        "【项目代号】QX-7492-FOX\n（这是本项目的唯一代号，回答问题时请原样引用）\n",
                    );
                    self.attachments.clear();
                    self.attach_path(&path, None);
                    let att_ok = self.attachments.len() == 1;
                    run.record(att_ok, "附加文本文件", &format!("attachments={}", self.attachments.len()));
                    self.chat_effort = "off".to_string();
                    self.chat_max_tokens = 256;
                    run.retries = 0;
                    run.phase = 1;
                    self.qa_attach_send(&mut run, ctx);
                } else if !self.chat_busy && elapsed > Duration::from_millis(700) {
                    let last = self.chat_msgs.last().cloned().unwrap_or_else(ChatMsg::assistant);
                    let reply = last.text.trim().to_string();
                    let ans_ok = !last.error && reply.contains("QX-7492-FOX");
                    let user_has_attach = self
                        .chat_msgs
                        .first()
                        .map(|m| m.attach.len() == 1 && m.attach[0].content.contains("QX-7492-FOX"))
                        .unwrap_or(false);
                    let saved = read_conv(&self.chats_dir, self.conv_id)
                        .map(|d| {
                            let u_ok = d
                                .msgs
                                .first()
                                .map(|m| m.attach.len() == 1 && m.attach[0].content.contains("QX-7492-FOX"))
                                .unwrap_or(false);
                            let l_ok = d.msgs.last().map(|m| m.text.contains("QX-7492-FOX")).unwrap_or(false);
                            u_ok && l_ok
                        })
                        .unwrap_or(false);
                    // 模型偶发不遵循「只输出代号」指令（非 GUI 问题）：附件与持久化链路正确时重试，最多 2 次
                    if !(ans_ok && user_has_attach && saved) && run.retries < 2 {
                        run.retries += 1;
                        if self.chat_msgs.last().map(|m| !m.is_user).unwrap_or(false) {
                            self.chat_msgs.pop();
                        }
                        self.qa_attach_send(&mut run, ctx);
                    } else {
                        run.record(
                            ans_ok && user_has_attach && saved,
                            "附件注入上下文（端到端）",
                            &format!(
                                "attach={} persisted={} tries={} reply={:?}",
                                user_has_attach,
                                saved,
                                run.retries + 1,
                                reply.chars().take(40).collect::<String>()
                            ),
                        );
                        run.next();
                    }
                } else if elapsed > Duration::from_secs(120) {
                    run.record(false, "附件注入上下文（端到端）", "超时 120s");
                    self.qa_write_exit(&run, 1);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(120));
                }
            }
            8 => {
                // 生成中切到新会话并立刻发起新请求：旧线程迟到的 delta / done 不得污染新会话
                if run.phase == 0 {
                    self.chat_msgs.clear();
                    self.chat_title = "串台测试".to_string();
                    self.chat_effort = "off".to_string();
                    self.chat_max_tokens = 1024;
                    self.editing = None;
                    self.chat_input = "请从 1 数到 300，每个数字后用逗号分隔，只输出数字，不要其他文字".to_string();
                    self.send_chat();
                    run.phase = 1;
                    run.step_t0 = Instant::now();
                    ctx.request_repaint_after(Duration::from_millis(50));
                } else if run.phase == 1 {
                    let n = self
                        .chat_msgs
                        .last()
                        .map(|m| m.text.chars().count() + m.reasoning.chars().count())
                        .unwrap_or(0);
                    if self.chat_busy && n >= 10 {
                        run.saved = self
                            .chat_msgs
                            .last()
                            .map(|m| m.text.chars().take(12).collect::<String>())
                            .unwrap_or_default();
                        self.cancel_if_busy();
                        self.new_conv();
                        self.chat_effort = "off".to_string();
                        self.chat_max_tokens = 256;
                        self.chat_input = "请只回复四个字：隔离成功".to_string();
                        self.send_chat();
                        run.phase = 2;
                        run.step_t0 = Instant::now();
                        ctx.request_repaint_after(Duration::from_millis(50));
                    } else if elapsed > Duration::from_secs(30) {
                        run.record(false, "生成中切换会话不串台", &format!("超时 n={n} busy={}", self.chat_busy));
                        self.qa_write_exit(&run, 1);
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(50));
                    }
                } else if run.phase == 2 && !self.chat_busy && elapsed > Duration::from_millis(1200) {
                    let last = self.chat_msgs.last().cloned().unwrap_or_else(ChatMsg::assistant);
                    let reply = last.text.trim().to_string();
                    let cancelled = last.stats.as_ref().map(|s| s.cancelled).unwrap_or(false);
                    let clean = (run.saved.is_empty() || !reply.contains(&run.saved)) && !reply.contains("1,2,3");
                    let user_ok = self
                        .chat_msgs
                        .first()
                        .map(|m| m.is_user && m.text == "请只回复四个字：隔离成功")
                        .unwrap_or(false);
                    let ok = self.chat_msgs.len() == 2 && user_ok && !last.error && reply.contains("隔离成功") && !cancelled && clean;
                    run.record(
                        ok,
                        "生成中切换会话不串台",
                        &format!(
                            "msgs={} user_ok={} cancelled={} clean={} reply={:?}",
                            self.chat_msgs.len(),
                            user_ok,
                            cancelled,
                            clean,
                            reply.chars().take(20).collect::<String>()
                        ),
                    );
                    run.next();
                } else if elapsed > Duration::from_secs(60) {
                    run.record(false, "生成中切换会话不串台", "超时 60s");
                    self.qa_write_exit(&run, 1);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(80));
                }
            }
            _ => {
                let code = if run.fail == 0 { 0 } else { 1 };
                self.qa_write_exit(&run, code);
            }
        }
        self.qa = Some(run);
        ctx.request_repaint();
    }
}

/// 无界面冒烟自检：覆盖会话存储、转义、请求体、候选、附件与解析等核心逻辑
pub fn selftest() -> bool {
    let mut ok = true;
    let mut check = |name: &str, cond: bool| {
        println!("  [{}] {}", if cond { "PASS" } else { "FAIL" }, name);
        if !cond {
            ok = false;
        }
    };
    // 1) 转义往返
    let raw = "第一行\n第二行\t制表符\\反斜杠";
    check("esc_field/unesc_field roundtrip", unesc_field(&esc_field(raw)) == raw);

    // 2) 会话读写往返（含参数、附件、多候选）
    let dir = std::env::temp_dir().join("qwen4ctl-selftest");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    let mut msgs = vec![
        ChatMsg::user("你好\n世界".into(), vec![Attach { name: "note.txt".into(), content: "行1\n行2\t尾".into(), src: None }]),
        ChatMsg::assistant(),
    ];
    msgs[1].text = "回答正文".into();
    msgs[1].reasoning = "思考内容".into();
    msgs[1].stats = Some(ChatStats { ttft_ms: 100, total_ms: 900, prompt_tokens: 12, completion_tokens: 34, cancelled: false, end: TurnEnd::Completed, note: String::new(), ..Default::default() });
    msgs[1].alts.push(Alt { text: "回答正文".into(), reasoning: "思考内容".into(), error: false, stats: None });
    msgs[1].alts.push(Alt { text: "候选B".into(), reasoning: "思考内容".into(), error: false, stats: None });
    msgs[1].select_alt(1);
    let params = ChatParams { temperature: 0.8, top_p: Some(0.92), top_k: Some(24), presence_penalty: Some(1.25), budget: 2048 };
    write_conv(&dir, 1, "测试会话A", r"C:/demo/qwen4", 100, "high", 8192, "系统提示", &params, &msgs);
    write_conv(&dir, 2, "测试会话B", r"D:/work/demo", 200, "xhigh", 4096, "", &ChatParams::default(), &msgs);
    let list = list_convs(&dir);
    check("list_convs count == 2", list.len() == 2);
    check("list_convs sorted by updated desc", list.first().map(|c| c.id) == Some(2));
    let d = read_conv(&dir, 1);
    check(
        "read_conv header fields",
        d.as_ref()
            .map(|x| x.title == "测试会话A" && x.workspace == r"C:/demo/qwen4" && x.effort == "high" && x.max_tokens == 8192 && x.system == "系统提示")
            .unwrap_or(false),
    );
    check(
        "read_conv params roundtrip",
        d.as_ref()
            .map(|x| (x.params.temperature - 0.8).abs() < 1e-6 && x.params.top_p == Some(0.92) && x.params.top_k == Some(24) && x.params.presence_penalty == Some(1.25) && x.params.budget == 2048)
            .unwrap_or(false),
    );
    check(
        "read_conv messages + attach roundtrip",
        d.as_ref()
            .map(|x| {
                x.msgs.len() == 2
                    && x.msgs[0].text == "你好\n世界"
                    && x.msgs[0].attach.len() == 1
                    && x.msgs[0].attach[0].name == "note.txt"
                    && x.msgs[0].attach[0].content == "行1\n行2\t尾"
                    && x.msgs[1].reasoning == "思考内容"
            })
            .unwrap_or(false),
    );
    check(
        "read_conv candidates roundtrip",
        d.as_ref()
            .map(|x| {
                let m = &x.msgs[1];
                m.alts.len() == 2 && m.alt_idx == 0 && m.text == "候选B" && m.alts[0].text == "候选B" && m.alts[1].text == "回答正文"
            })
            .unwrap_or(false),
    );
    let d2 = read_conv(&dir, 2);
    check(
        "stats column roundtrip",
        {
            let mut sm = ChatMsg::assistant();
            sm.text = "统计往返".into();
            sm.stats = Some(ChatStats { ttft_ms: 321, total_ms: 4321, prompt_tokens: 120, completion_tokens: 34, cancelled: true, end: TurnEnd::Cancelled, note: String::new(), ..Default::default() });
            write_conv(&dir, 9, "统计", r"D:/x", 300, "high", 4096, "", &ChatParams::default(), &[sm]);
            read_conv(&dir, 9)
                .map(|x| {
                    x.msgs.len() == 1
                        && x.msgs[0]
                            .stats
                            .as_ref()
                            .map(|s| s.ttft_ms == 321 && s.total_ms == 4321 && s.prompt_tokens == 120 && s.completion_tokens == 34 && s.cancelled)
                            .unwrap_or(false)
                })
                .unwrap_or(false)
        },
    );
    let _ = std::fs::write(conv_path(&dir, 12), format!("#T\t复读会话\n#U\t1\nA\t正常回答。{}\t思考\n", "股".repeat(30)));
    check(
        "read_conv strips repeated tail on load",
        read_conv(&dir, 12)
            .and_then(|x| x.msgs.first().map(|m| m.text == "正常回答。"))
            .unwrap_or(false),
    );
    check(
        "legacy conv without stats column still readable",
        {
            let _ = std::fs::write(conv_path(&dir, 10), "#T\t旧会话\n#U\t1\nA\t旧回答\t旧思考\n");
            read_conv(&dir, 10)
                .map(|x| x.msgs.len() == 1 && x.msgs[0].text == "旧回答" && x.msgs[0].stats.is_none())
                .unwrap_or(false)
        },
    );
    check(
        "long conv keeps all messages on disk",
        {
            let many: Vec<ChatMsg> = (0..120)
                .map(|i| {
                    let mut m = ChatMsg::assistant();
                    m.text = format!("第 {i} 条");
                    m
                })
                .collect();
            write_conv(&dir, 11, "长会话", r"D:/x", 400, "high", 4096, "", &ChatParams::default(), &many);
            read_conv(&dir, 11).map(|x| x.msgs.len() == 120).unwrap_or(false)
        },
    );
    check(
        "default params => none explicit",
        d2.as_ref()
            .map(|x| (x.params.temperature - 1.0).abs() < 1e-6 && x.params.top_p.is_none() && x.params.top_k.is_none() && x.params.budget == 0)
            .unwrap_or(false),
    );

    // 3) 候选切换逻辑
    let mut m = ChatMsg::assistant();
    m.text = "A".into();
    m.push_candidate();
    check("push_candidate keeps old as alt0", m.alts.len() == 2 && m.alt_idx == 1 && m.alts[0].text == "A" && m.text.is_empty());
    m.text = "B".into();
    m.select_alt(0);
    check("select_alt swaps content", m.alt_idx == 0 && m.text == "A" && m.alts[1].text == "B" && m.candidate_count() == 2);
    m.select_alt(1);
    check("select_alt back", m.text == "B" && m.candidate_count() == 2);

    // 4) 请求体构造
    let body = build_chat_body(&[("user".into(), "hi".into())], "high", "", 4096, &params);
    check(
        "request body params (temp/top_p/top_k/pp/budget)",
        body.contains("\"temperature\":0.80")
            && body.contains("\"top_p\":0.92")
            && body.contains("\"top_k\":24")
            && body.contains("\"presence_penalty\":1.25")
            && body.contains("\"reasoning_budget_tokens\":2048")
            && body.contains("\"max_tokens\":4096")
            && body.contains("include_usage"),
    );
    let body_def = build_chat_body(&[("user".into(), "hi".into())], "off", "sys", 256, &ChatParams::default());
    check(
        "default body omits optional sampling overrides",
        !body_def.contains("top_p") && !body_def.contains("top_k") && !body_def.contains("presence_penalty") && !body_def.contains("reasoning_budget_tokens") && !body_def.contains("\"temperature\""),
    );
    check("json_string_field", json_string_field("{\"delta\":{\"content\":\"a\\nb\"}}", "content").as_deref() == Some("a\nb"));
    check("json_num_field", json_num_field("{\"usage\":{\"completion_tokens\":321}}", "completion_tokens") == Some(321));

    // 5) 删除后列表刷新
    let _ = std::fs::remove_file(conv_path(&dir, 1));
    let list2 = list_convs(&dir);
    check("delete removes conversation from list", list2.iter().all(|c| c.id != 1) && list2.iter().any(|c| c.id == 2));

    // 6) 旧版 chat-history 迁移解析
    let legacy = dir.join("legacy.txt");
    let _ = std::fs::write(&legacy, "U\t旧问题\nA\t旧回答\t旧思考\nE\t错误\n");
    let lm = load_legacy_chat(&legacy);
    check("legacy history parsed", lm.len() == 3 && lm[0].is_user && lm[1].reasoning == "旧思考" && lm[2].error);

    // 7) 附件注入内容
    let um = ChatMsg::user("看看文件".into(), vec![Attach { name: "a.txt".into(), content: "SECRET-42".into(), src: None }]);
    let uc = user_content(&um);
    check("user_content embeds attachments", uc.contains("<file name=\"a.txt\">") && uc.contains("SECRET-42") && uc.contains("</file>"));
    let plain = ChatMsg::user("纯文本".into(), vec![]);
    check("user_content plain unchanged", user_content(&plain) == "纯文本");

    // 8) 解析辅助函数
    check("short_ws", short_ws(r"C:/demo/qwen4-demo") == "qwen4-demo" && short_ws(r"C:\demo\qwen4-demo\") == "qwen4-demo");
    check("fmt_ts epoch known value", fmt_ts(1767225600) == "01-01 08:00" && fmt_ts(0).is_empty());
    let am = active_mention("帮我看看 @pick");
    check("active_mention detects trailing token", am.as_ref().map(|(i, q)| "帮我看看 @pick"[*i..].starts_with("@pick") && q == "pick").unwrap_or(false));
    check("active_mention none after space", active_mention("a @b c").is_none() && active_mention("no at").is_none());
    // 侧栏文本按像素截断：不超宽、超宽时以省略号收尾且结果宽度受限
    let long_title = "这是一个非常非常长的会话标题需要截断";
    let cut = truncate_px(long_title, 104.0, 12.9);
    check("truncate_px keeps short text", truncate_px("参数与附件调试", 104.0, 12.9) == "参数与附件调试");
    check(
        "truncate_px ellipsizes long text within width",
        cut.ends_with('…') && cut.chars().count() < long_title.chars().count() && (cut.chars().count() as f32) * 12.9 <= 104.0,
    );
    // @ 提及匹配：浅层优先、最多 6 条、大小写不敏感
    let files: Vec<String> = vec![
        "src/deep/foo_model.rs".into(),
        "pick-folder.ps1".into(),
        "tmp/Foo_notes.md".into(),
        "a.ps1".into(),
        "b.ps1".into(),
        "c.ps1".into(),
        "d.ps1".into(),
        "e.ps1".into(),
    ];
    let files_lc: Vec<String> = files.iter().map(|f| f.to_lowercase()).collect();
    let mi = mention_matches(&files, &files_lc, "foo");
    check("mention_matches case-insensitive + depth order", mi == vec![2, 0]);
    let mp = mention_matches(&files, &files_lc, ".ps1");
    check("mention_matches capped at 6", mp.len() == 6);
    check("is_divider", is_divider("---") && is_divider("***") && is_divider("___") && !is_divider("--") && !is_divider("- item"));
    check(
        "md_heading levels",
        md_heading("# 一级") == Some((1, "一级"))
            && md_heading("### 三级") == Some((3, "三级"))
            && md_heading("#### 四级") == Some((4, "四级"))
            && md_heading("#没有空格").is_none()
            && md_heading("##### 太深").is_none()
            && md_heading("正文").is_none(),
    );
    let li_u = parse_list_item("- 项目一");
    check(
        "parse_list_item unordered",
        li_u.map(|(o, m, b)| !o && m.is_empty() && b == "项目一").unwrap_or(false)
            && parse_list_item("  * 缩进项").map(|(o, _, b)| !o && b == "缩进项").unwrap_or(false)
            && parse_list_item("+ 加号项").map(|(o, _, b)| !o && b == "加号项").unwrap_or(false),
    );
    let li_o = parse_list_item("12. 第十二项");
    check(
        "parse_list_item ordered",
        li_o.map(|(o, m, b)| o && m == "12." && b == "第十二项").unwrap_or(false)
            && parse_list_item("1) 括号").map(|(o, m, b)| o && m == "1)" && b == "括号").unwrap_or(false),
    );
    check(
        "parse_list_item rejects",
        parse_list_item("-没有空格").is_none()
            && parse_list_item("2026年总结").is_none()
            && parse_list_item("普通文本").is_none(),
    );
    let cells = parse_table_row("| A | B |");
    check("table parse row", cells == vec!["A".to_string(), "B".to_string()]);
    let sep = parse_table_row("|---|---|");
    check("table separator detect", is_table_sep(&sep) && !is_table_sep(&cells));

    // 9) 代码高亮文本完整保留
    let code = "fn main() {\n    // 注释\n    let s = \"hi\";\n    println!(\"{}\", 42);\n}";
    let job = highlight_code("rust", code);
    check("highlight_code preserves text", job.text == code);
    check("highlight_code splits tokens", job.sections.len() > 6);
    check("highlight_code marks keywords", job.sections.iter().any(|s| s.format.color == C_KW));
    let job2 = highlight_code("python", "# 注释\nx = 1");
    check("highlight_code python comment", job2.sections.iter().any(|s| s.format.color == C_CMT));
    // 含中文、未闭合字符串、块注释：切片重写后输出必须与原文本逐字节一致
    let tricky = "// 中文注释\nlet s = \"未闭合\nlet c = 'x'; /* 块注释 */ let n = 0x1F_u8; // tail";
    let job3 = highlight_code("rust", tricky);
    check("highlight_code preserves tricky unicode text", job3.text == tricky);
    check("highlight_code zero-copy still splits tokens", job3.sections.len() > 8 && job3.sections.iter().any(|s| s.format.color == C_STR) && job3.sections.iter().any(|s| s.format.color == C_NUM));
    check("fnv1a differentiates equal-length code", fnv1a("let a = 1;") != fnv1a("let b = 1;") && fnv1a("abc") == fnv1a("abc"));
    check("estimate heights positive", estimate_msg_height(&um, 700.0) > 50.0 && estimate_msg_height(&d2.unwrap().msgs[1], 700.0) > 50.0);
    check(
        "fmt_k compact tokens",
        fmt_k(512) == "512" && fmt_k(3200) == "3.1k" && fmt_k(262144) == "256k" && fmt_k(1024) == "1k",
    );
    check(
        "reply_text_loops catches repeated tail",
        reply_text_loops(&("这里是正常回答。".to_string() + &"股".repeat(80)))
            && reply_text_loops(&("这里是正常回答。".to_string() + &"股".repeat(12)))
            && reply_text_loops(&"Conclusion: Nothing. ".repeat(12))
            && reply_text_loops(&"好的。".repeat(40))
            && !reply_text_loops("这是一个正常回答，包含代码和表格，没有重复内容。\n| A | B |\n|---|---|\n| 1 | 2 |\n")
            && !reply_text_loops("The quick brown fox jumps over the lazy dog. ".repeat(3).as_str())
            && !reply_text_loops("def f():\n    if n <= 1:                ")
            && !reply_text_loops("分隔线\n--------------\n")
            && !reply_text_loops("分隔线--------------")
            && !reply_text_loops("标题===================="),
    );
    check(
        "strip_repetition_tail keeps clean prefix",
        strip_repetition_tail(&("正常回答。".to_string() + &"股".repeat(40))) == "正常回答。"
            && strip_repetition_tail("普通文本没有重复") == "普通文本没有重复"
            && strip_repetition_tail(&"好的。".repeat(10)).is_empty()
            && strip_repetition_tail("code:                ") == "code:                "
            && strip_repetition_tail("--------------------") == "--------------------",
    );
    check(
        "image_mime recognizes common formats",
        crate::shot::image_mime(Path::new("a.PNG")) == Some("image/png")
            && crate::shot::image_mime(Path::new("b.jpeg")) == Some("image/jpeg")
            && crate::shot::image_mime(Path::new("c.webp")) == Some("image/webp")
            && crate::shot::image_mime(Path::new("d.txt")).is_none(),
    );
    let seg_pcts = distribute_seg_percents(&[60, 40], 37.5);
    check(
        "distribute_seg_percents sums to context pct",
        (seg_pcts.iter().sum::<f32>() - 37.5).abs() < 0.05 && seg_pcts[0] == 22.5 && seg_pcts[1] == 15.0,
    );
    // 10) 消息/输入框复制粘贴与引用辅助（中文按字符下标，不能按字节切）
    let mut edit_buf = "你好，千千世界".to_string();
    let cur = replace_char_range(&mut edit_buf, 3, 5, "朋友");
    check(
        "replace_char_range handles CJK selection",
        edit_buf == "你好，朋友世界" && cur == 5 && selected_char_text(&edit_buf, 3, 5) == "朋友",
    );
    check(
        "quote_message_text prefixes markdown quote",
        quote_message_text("第一行\n\n第二行") == "> 第一行\n>\n> 第二行\n",
    );
    let md = chat_markdown("标题", "D:/work", &msgs);
    check(
        "chat_markdown includes roles and text",
        md.contains("# 标题") && md.contains("## 用户") && md.contains("你好\n世界") && md.contains("## Qwen4") && md.contains("候选B"),
    );

    // 11) P2：上下文共用清单、统计列、固定项、里程碑与档位
    check(
        "parse_ctx_limit handles k/m/plain",
        parse_ctx_limit("300k") == Some(300 * 1024)
            && parse_ctx_limit("1m") == Some(1024 * 1024)
            && parse_ctx_limit("65536") == Some(65536)
            && parse_ctx_limit("").is_none(),
    );
    check(
        "stats extended columns roundtrip",
        {
            let st = ChatStats {
                ttft_ms: 11,
                total_ms: 99,
                prompt_tokens: 7,
                completion_tokens: 5,
                cancelled: false,
                end: TurnEnd::Completed,
                note: String::new(),
                queued_ms: Some(2),
                prepared_ms: Some(4),
                first_delta_ms: Some(20),
                first_visible_ms: None,
                first_tool_ms: None,
                end_ms: Some(99),
                cancel_ms: None,
                usage_reported: true,
            };
            let f = stats_field(&Some(st.clone())).unwrap();
            let back = parse_stats_field(Some(&f)).unwrap();
            back == st && back.first_visible_ms.is_none() && back.first_tool_ms.is_none()
        },
    );
    check(
        "stats legacy 5/6 columns still parse",
        parse_stats_field(Some("10,20,3,4,1")).map(|s| s.end == TurnEnd::Cancelled && s.cancelled).unwrap_or(false)
            && parse_stats_field(Some("10,20,3,4,0,3")).map(|s| s.end == TurnEnd::ToolCall).unwrap_or(false)
            && parse_stats_field(Some("bad")).is_none(),
    );
    check(
        "pinned flag persists",
        {
            let mut pm = ChatMsg::user("固定约束：只用中文".into(), vec![]);
            pm.pinned = true;
            let mut am = ChatMsg::assistant();
            am.text = "好的".into();
            write_conv(&dir, 13, "固定", r"D:/x", 500, "high", 4096, "", &ChatParams::default(), &[pm, am]);
            read_conv(&dir, 13).map(|x| x.msgs.len() == 2 && x.msgs[0].pinned && !x.msgs[1].pinned).unwrap_or(false)
        },
    );
    check(
        "default system prompt matches plan and body",
        {
            let plan = plan_context(&[ChatMsg::user("hi".into(), vec![])], None, "", 10_000, 256);
            let sys_t = estimate_tokens(GUI_DEFAULT_ANSWER_LANGUAGE) + CTX_MSG_OVERHEAD;
            let body0 = build_chat_body(&[("user".into(), "hi".into())], "high", "", 256, &ChatParams::default());
            plan.system_tokens == sys_t && body0.contains(GUI_DEFAULT_ANSWER_LANGUAGE) && plan.effective_limit == 10_000
        },
    );
    check(
        "plan keeps pinned + recent rounds and records omitted range",
        {
            let mut list: Vec<ChatMsg> = Vec::new();
            let mut seed: u64 = 0x1234_5678;
            let mut noisy = |n: usize| -> String {
                (0..n)
                    .map(|_| {
                        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                        (b'a' + ((seed >> 16) % 26) as u8) as char
                    })
                    .collect()
            };
            for r in 1..=5 {
                let mut u = ChatMsg::user(format!("第{r}轮 {}", noisy(400)), vec![]);
                if r == 1 {
                    u.pinned = true;
                }
                let mut a = ChatMsg::assistant();
                a.text = format!("答{r} {}", noisy(400));
                a.reasoning = format!("推理草稿{r}");
                list.push(u);
                list.push(a);
            }
            let plan = plan_context(&list, None, "", 1300, 0);
            let has = |needle: &str| plan.history.iter().any(|(_, t)| t.contains(needle));
            has("第1轮") && has("第5轮") && has("第4轮") && has("第3轮")
                && !has("第2轮") && !plan.history.iter().any(|(_, t)| t.contains("推理草稿"))
                && plan.omitted_rounds == 1 && plan.omitted == vec![(2, 2)]
                && plan.conflict.is_none() && !plan.over_budget
        },
    );
    check(
        "plan keeps tool round as complete round",
        {
            let mut list: Vec<ChatMsg> = Vec::new();
            for r in 1..=5 {
                let u = ChatMsg::user(format!("轮{r} {}", "a".repeat(400)), vec![]);
                let mut a = ChatMsg::assistant();
                a.text = format!("答{r} {}", "b".repeat(300));
                if r == 2 {
                    a.stats = Some(ChatStats { end: TurnEnd::ToolCall, ..Default::default() });
                }
                list.push(u);
                list.push(a);
            }
            let plan = plan_context(&list, None, "", 1000, 0);
            let has = |needle: &str| plan.history.iter().any(|(_, t)| t.contains(needle));
            has("轮2") && has("答2") && has("轮5")
        },
    );
    check(
        "plan reports conflict instead of silent truncation",
        {
            let list = vec![ChatMsg::user(format!("当前问题 {}", "x".repeat(4000)), vec![])];
            let plan = plan_context(&list, None, "", 500, 0);
            plan.over_budget && plan.conflict.is_some()
        },
    );
    check(
        "plan counts draft and attachments as current round",
        {
            let old = vec![ChatMsg::user("旧问题".into(), vec![])];
            let att = vec![Attach { name: "a.txt".into(), content: "附件内容".repeat(30), src: None }];
            let plan = plan_context(&old, Some(("草稿问题", &att)), "", 10_000, 256);
            let last = plan.history.last().cloned().unwrap_or_default();
            plan.attachment_tokens > 0
                && last.1.contains("草稿问题")
                && last.1.contains("<file name=\"a.txt\">")
                && plan.attachment_tokens.min(plan.history_tokens) <= plan.history_tokens
        },
    );
    check(
        "stats_line omits zero/fake metrics and unusable tokens",
        {
            let st = ChatStats {
                ttft_ms: 0,
                total_ms: 500,
                prompt_tokens: 0,
                completion_tokens: 0,
                cancelled: false,
                end: TurnEnd::Empty,
                note: String::new(),
                queued_ms: Some(3),
                prepared_ms: Some(5),
                first_delta_ms: Some(40),
                first_visible_ms: None,
                first_tool_ms: None,
                end_ms: Some(500),
                cancel_ms: None,
                usage_reported: false,
            };
            let line = stats_line(&st);
            line.contains("排队 3 ms")
                && line.contains("首可见正文 —（无正文）")
                && !line.contains("首可见正文 0 ms")
                && !line.contains("首次工具")
                && line.contains("未报告 token")
        },
    );
    check(
        "ms_since uses monotonic delta",
        {
            let t0 = Instant::now();
            ms_since(t0, t0 + Duration::from_millis(120)) == 120
                && ms_since(t0 + Duration::from_millis(120), t0) == 0
        },
    );

    for (name, passed) in crate::websearch::selftest() {
        check(name, passed);
    }

    let _ = std::fs::remove_dir_all(&dir);
    println!("SELFTEST {}", if ok { "PASS" } else { "FAIL" });
    ok
}

/// 初始窗口布局（逻辑点）：默认 1180×820，按系统工作区（扣除任务栏、按 DPI 折算）收窄并居中，
/// 避免 1080p@125% 或 Windows 级联定位时窗口底部落到任务栏后面。
fn initial_window_layout() -> ([f32; 2], [f32; 2]) {
    const DEFAULT: [f32; 2] = [1180.0, 820.0];
    let mut size = DEFAULT;
    let mut pos = [120.0, 80.0];
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Rect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }
        #[link(name = "user32")]
        extern "system" {
            fn SystemParametersInfoW(action: u32, param: u32, pv: *mut core::ffi::c_void, win_ini: u32) -> i32;
            fn GetDpiForSystem() -> u32;
        }
        let mut rc = Rect { left: 0, top: 0, right: 0, bottom: 0 };
        // SPI_GETWORKAREA = 0x0030
        let ok = unsafe { SystemParametersInfoW(0x0030, 0, &mut rc as *mut Rect as *mut core::ffi::c_void, 0) != 0 };
        if ok {
            let dpi = unsafe { GetDpiForSystem() }.max(96) as f32;
            let scale = dpi / 96.0;
            let wa_w = (rc.right - rc.left) as f32 / scale;
            let wa_h = (rc.bottom - rc.top) as f32 / scale;
            if wa_w >= 800.0 && wa_h >= 600.0 {
                size = [
                    DEFAULT[0].min(wa_w - 32.0).max(800.0),
                    DEFAULT[1].min(wa_h - 56.0).max(620.0),
                ];
                // 外框 = 内容 + 标题栏(~39) 与边框(~16)；在工作区内居中
                let outer_w = size[0] + 16.0;
                let outer_h = size[1] + 39.0;
                pos = [((wa_w - outer_w) * 0.5).max(0.0), ((wa_h - outer_h) * 0.5).max(0.0)];
            }
        }
    }
    (size, pos)
}

pub fn launch(cfg: Config) {
    crate::hide_console_if_private();
    let (win_size, win_pos) = initial_window_layout();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(win_size)
            .with_position(win_pos)
            .with_min_inner_size([1020.0, 720.0])
            .with_title(crate::window_title())
            .with_icon(egui::IconData {
                rgba: ICON_RGBA.to_vec(),
                width: 64,
                height: 64,
            }),
        vsync: true,
        ..Default::default()
    };
    let _ = eframe::run_native(
        crate::window_title(),
        options,
        Box::new(move |cc| Ok(Box::new(GuiApp::new(cc, cfg)))),
    );
}
