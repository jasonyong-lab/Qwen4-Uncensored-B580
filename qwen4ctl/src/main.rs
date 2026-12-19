//! qwen4ctl —— 本地 Qwen4 大模型服务管理器（纯 Rust 原生 GUI + CLI）
//!
//! 功能：原生桌面窗口（默认）/ start / stop / restart / status / logs / config / autostart / shortcut
//! 适配：Windows + Strata SYCL 本地服务（start-qwen4-sycl-server.ps1，默认端口 18080）

mod agent;
mod gui;
mod monitor;
mod preflight;
mod real_relay;
mod recovery;
mod shot;
mod uiprefs;
mod websearch;

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const AUTOSTART_NAME: &str = "Qwen4Ctl";
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

// ---------------------------------------------------------------------------
// 配置
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Config {
    port: u16,
    api_key: String,
    start_script: PathBuf,
    context: String,
    mode: String,
    effort: String,
    idle_unload_s: u32,
    vram_reserve_mib: u32,
    auto_vram: bool,
    /// 0 = 按上下文档位自动；>0 = 运行时降档后固定的 expert-cache 上限
    expert_cache: u32,
    log_file: PathBuf,
    pid_file: PathBuf,
    conf_path: PathBuf,
    /// 隔离候选模式的 home 目录；None = 与原程序相同的行为
    home: Option<PathBuf>,
}

/// 隔离候选模式：设置了 QWEN4CTL_ISOLATED_HOME（一个可写目录）时启用。
/// 只认 `<home>\qwen4ctl.conf`，不读正式配置；不管理正式服务（start/stop/restart/autostart/shortcut/web 一律拒绝）；
/// 日志、pid、会话、工作区、截图都落在 home 内；默认服务端口 18080 一律拒绝；不联网（网页搜索、VLM OCR 关闭）。
static ISOLATED_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();

pub(crate) fn isolated_home() -> Option<&'static Path> {
    ISOLATED_HOME
        .get_or_init(|| {
            let raw = env::var_os("QWEN4CTL_ISOLATED_HOME")?;
            if raw.is_empty() {
                return None;
            }
            std::path::absolute(PathBuf::from(raw)).ok()
        })
        .as_deref()
}

pub(crate) fn isolated_enabled() -> bool {
    isolated_home().is_some()
}

/// 受审的真模型路径（P3 受控真测用）：必须先处于隔离模式，再显式设置 QWEN4CTL_ISOLATED_REAL_MODEL=1。
/// 这时密钥只在候选进程内存里，由只听回环的转发层补进发往本机服务的请求（见 real_relay 模块）。
pub(crate) fn real_model_relay_enabled() -> bool {
    isolated_enabled() && env::var("QWEN4CTL_ISOLATED_REAL_MODEL").map(|v| v == "1").unwrap_or(false)
}

/// 新会话的默认工作区：原程序用部署根目录，隔离候选用 `<home>\workspace`
pub(crate) fn default_workspace() -> String {
    match isolated_home() {
        Some(h) => h.join("workspace").to_string_lossy().to_string(),
        None => install_dir().to_string_lossy().to_string(),
    }
}

pub(crate) fn install_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// 窗口标题：隔离候选必须与正式窗口可区分（深色标题栏按标题找窗口）
pub(crate) fn window_title() -> &'static str {
    if isolated_enabled() {
        "Qwen4 本地模型服务 · 隔离候选"
    } else {
        "Qwen4 本地模型服务"
    }
}

fn path_within(home: &Path, p: &Path) -> bool {
    fn norm(p: &Path) -> PathBuf {
        let a = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        let s = a.to_string_lossy();
        match s.strip_prefix(r"\\?\") {
            Some(rest) if !rest.starts_with(r"UNC\") => PathBuf::from(rest),
            _ => a,
        }
    }
    let h = norm(home);
    let p = norm(p);
    let hs: Vec<String> = h.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    let ps: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    ps.len() >= hs.len() && ps.iter().zip(hs.iter()).all(|(a, b)| a == b)
}

/// 隔离模式下配置必须满足的边界；返回违规说明（不含密钥）。非隔离模式恒为空。
pub(crate) fn isolation_errors(cfg: &Config) -> Vec<String> {
    let Some(home) = cfg.home.as_deref() else {
        return Vec::new();
    };
    let mut errs = Vec::new();
    if cfg.port == 18080 {
        errs.push("端口 18080 是默认服务端口，隔离候选拒绝使用".to_string());
    }
    if cfg.port == 0 {
        errs.push(format!("隔离模式必须在 {} 里指定 port（动态回环端口）", home.join("qwen4ctl.conf").display()));
    }
    for (name, p) in [
        ("conf_path", &cfg.conf_path),
        ("log_file", &cfg.log_file),
        ("pid_file", &cfg.pid_file),
        ("start_script", &cfg.start_script),
    ] {
        if !path_within(home, p) {
            errs.push(format!("{name} 不在隔离 home 内：{}", p.display()));
        }
    }
    errs
}

/// 隔离模式下的配置不合规时的统一出口（命令行入口用）
fn isolation_refuse(cfg: &Config) {
    let errs = isolation_errors(cfg);
    eprintln!("隔离候选拒绝启动（QWEN4CTL_ISOLATED_HOME={}）：", isolated_home().map(|p| p.display().to_string()).unwrap_or_default());
    for e in errs {
        eprintln!("  - {e}");
    }
    std::process::exit(78);
}

impl Config {
    fn default_with_conf(conf_path: PathBuf) -> Self {
        let home = isolated_home().map(|p| p.to_path_buf());
        let (start_script, log_file, pid_file) = match &home {
            // 隔离模式不管理服务：脚本指向 home 内一个不存在的路径，启动入口会拒绝
            Some(h) => (
                h.join("disabled").join("start.ps1"),
                h.join("logs").join("server.log"),
                h.join("logs").join("qwen4ctl.pid"),
            ),
            None => (
                install_dir().join(r"strata\start-qwen4-sycl-server.ps1"),
                install_dir().join(r"logs\qwen4ctl-server.log"),
                install_dir().join(r"logs\qwen4ctl.pid"),
            ),
        };
        Config {
            port: if home.is_some() { 0 } else { 18080 },
            // 隔离模式使用明显占位值；正式模式由 setup.ps1 写入随机本地密钥。
            api_key: if home.is_some() { "sk-dummy-isolated-not-a-key" } else { "" }.to_string(),
            start_script,
            context: "300k".to_string(),
            mode: preflight::KNOWN_MODES[0].to_string(),
            effort: "high".to_string(),
            idle_unload_s: 300,
            vram_reserve_mib: 768,
            auto_vram: true,
            expert_cache: 0,
            log_file,
            pid_file,
            conf_path,
            home,
        }
    }
}

fn find_conf() -> PathBuf {
    // 隔离模式只认 home 里的配置，不看环境变量、exe 同目录和正式路径
    if let Some(home) = isolated_home() {
        return home.join("qwen4ctl.conf");
    }
    if let Ok(p) = env::var("QWEN4CTL_CONF") {
        let p = PathBuf::from(p);
        if p.exists() {
            return p;
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("qwen4ctl.conf");
            if p.exists() {
                return p;
            }
        }
    }
    let p = install_dir().join(r"qwen4ctl.conf");
    if p.exists() {
        return p;
    }
    p
}

fn load_config() -> Config {
    load_config_from(find_conf())
}

/// 受审真模型路径专用：只在进程内读取正式配置里的密钥，不写入隔离配置/日志/命令行或输出。
fn load_real_model_key() -> Result<String, String> {
    let conf = env::var_os("QWEN4CTL_REAL_MODEL_CONF")
        .map(PathBuf::from)
        .unwrap_or_else(|| install_dir().join("qwen4ctl.conf"));
    if !conf.is_file() {
        return Err("未找到正式 qwen4ctl.conf，真模型转发层拒绝启动".into());
    }
    let c = load_config_from(conf);
    if c.api_key.trim().is_empty() {
        return Err("正式配置未提供 api_key，真模型转发层拒绝启动".into());
    }
    Ok(c.api_key)
}

fn load_config_from(conf_path: PathBuf) -> Config {
    let mut cfg = Config::default_with_conf(conf_path.clone());
    if let Ok(text) = fs::read_to_string(&conf_path) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().trim_matches('"').to_string();
            match k.as_str() {
                "port" => {
                    if let Ok(p) = v.parse() {
                        cfg.port = p;
                    }
                }
                "api_key" => cfg.api_key = v,
                "start_script" => cfg.start_script = PathBuf::from(v),
                "context" => cfg.context = v,
                "mode" => cfg.mode = v,
                "effort" => cfg.effort = v,
                "idle_unload_s" => {
                    if let Ok(n) = v.parse::<u32>() {
                        cfg.idle_unload_s = n.max(30);
                    }
                }
                "vram_reserve_mib" => {
                    if let Ok(n) = v.parse::<u32>() {
                        cfg.vram_reserve_mib = n.max(256);
                    }
                }
                "auto_vram" => cfg.auto_vram = !matches!(v.as_str(), "0" | "false" | "off"),
                "expert_cache" => {
                    if let Ok(n) = v.parse::<u32>() {
                        cfg.expert_cache = n;
                    }
                }
                "log_file" => cfg.log_file = PathBuf::from(v),
                "pid_file" => cfg.pid_file = PathBuf::from(v),
                _ => {}
            }
        }
    }
    cfg
}

/// 把当前设置原子写入 qwen4ctl.conf（供 GUI / 命令行共用）。
/// 先写同目录临时文件并读回校验，保留上一份备份后再替换；失败不改旧文件。
pub fn save_conf(cfg: &Config) -> std::io::Result<()> {
    let bad = |name: &str| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("配置字段 {name} 不能包含换行"),
        )
    };
    let has_newline = |v: &str| v.chars().any(|c| c == '\r' || c == '\n');
    if has_newline(&cfg.api_key) {
        return Err(bad("api_key"));
    }
    for (name, v) in [("context", &cfg.context), ("mode", &cfg.mode), ("effort", &cfg.effort)] {
        if has_newline(v) {
            return Err(bad(name));
        }
    }
    for (name, p) in [
        ("start_script", &cfg.start_script),
        ("log_file", &cfg.log_file),
        ("pid_file", &cfg.pid_file),
    ] {
        if has_newline(&p.to_string_lossy()) {
            return Err(bad(name));
        }
    }
    let s = format!(
        "# qwen4ctl 配置文件（GUI/CLI 共用，修改后立即生效）\nport={}\napi_key={}\nstart_script={}\ncontext={}\nmode={}\neffort={}\nidle_unload_s={}\nvram_reserve_mib={}\nauto_vram={}\nexpert_cache={}\nlog_file={}\npid_file={}\n",
        cfg.port,
        cfg.api_key,
        cfg.start_script.display(),
        cfg.context,
        cfg.mode,
        cfg.effort,
        cfg.idle_unload_s,
        cfg.vram_reserve_mib,
        if cfg.auto_vram { 1 } else { 0 },
        cfg.expert_cache,
        cfg.log_file.display(),
        cfg.pid_file.display()
    );
    let tmp = cfg.conf_path.with_extension("conf.tmp");
    fs::write(&tmp, s.as_bytes())?;
    let readback = fs::read_to_string(&tmp)?;
    if readback != s {
        let _ = fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "config readback mismatch",
        ));
    }
    if cfg.conf_path.exists() {
        let _ = fs::copy(&cfg.conf_path, cfg.conf_path.with_extension("conf.bak"));
    }
    if let Err(e) = fs::rename(&tmp, &cfg.conf_path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// 修改 strata-qwen4-serve.json 中的默认思考档位（reasoning_effort），返回是否成功
pub fn set_default_effort(cfg: &Config, effort: &str) -> bool {
    let Some(dir) = cfg.start_script.parent() else { return false };
    let p = dir.join("strata-qwen4-serve.json");
    let Ok(text) = fs::read_to_string(&p) else { return false };
    let Some(idx) = text.find("\"reasoning_effort\"") else { return false };
    let rest = &text[idx..];
    let Some(colon) = rest.find(':') else { return false };
    let after = &rest[colon + 1..];
    let Some(q1) = after.find('"') else { return false };
    let after1 = &after[q1 + 1..];
    let Some(q2) = after1.find('"') else { return false };
    let new_text = format!(
        "{}{}{}{}",
        &text[..idx + colon + 1],
        &after[..q1 + 1],
        effort,
        &after1[q2..]
    );
    fs::write(&p, new_text).is_ok()
}

fn active_arg(text: &str, flag: &str) -> Option<u32> {
    let needle = format!("\"{flag}\"");
    let idx = text.find(&needle)?;
    let rest = &text[idx + needle.len()..];
    let q1 = rest.find('"')?;
    let after = &rest[q1 + 1..];
    let q2 = after.find('"')?;
    after[..q2].parse::<u32>().ok()
}

/// 从启动脚本生成的运行副本读取实际生效的上下文档位与 expert-cache。
/// 缺失或无法识别时返回 None（未知），不用请求配置或 3280 兜底。
pub fn current_run_state(cfg: &Config) -> Option<(String, u32)> {
    let dir = cfg.start_script.parent()?;
    let text = fs::read_to_string(dir.join("strata-qwen4-serve.active.json")).ok()?;
    let cache = active_arg(&text, "--expert-cache")?;
    let max_ctx = active_arg(&text, "--max-context")?;
    let ctx = match max_ctx {
        4096 => "4k",
        65536 => "64k",
        131072 => "128k",
        204800 => "200k",
        262144 => "256k",
        307200 => "300k",
        524288 => "512k",
        1048576 => "1m",
        _ => return None,
    };
    Some((ctx.to_string(), cache))
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------


fn hidden(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_quiet(program: &str, args: &[&str]) -> Option<String> {
    let mut c = Command::new(program);
    c.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hidden(&mut c);
    let out = c.output().ok()?;
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    Some(s)
}

// ---------------------------------------------------------------------------
// HTTP 健康检查（手写最小 HTTP/1.1 客户端，无需外部 crate）
// ---------------------------------------------------------------------------

enum Health {
    Up { loaded: bool, context: Option<u64> },
    Down(String),
}

fn http_get_models(cfg: &Config, key: Option<&str>) -> Result<(u16, String), String> {
    let addr = format!("127.0.0.1:{}", cfg.port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let auth = match key {
        Some(k) => format!("Authorization: Bearer {k}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{auth}Connection: close\r\n\r\n",
        cfg.port
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送请求失败: {e}"))?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取响应失败: {e}"))?;
    let text = String::from_utf8_lossy(&buf).to_string();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "无法解析 HTTP 响应".to_string())?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

fn health(cfg: &Config) -> Health {
    // 先不带密钥探一次：本服务对没有密钥的请求回 401。端口被别的程序占着时回的不是 401，
    // 这时不再把密钥发过去（HTTP 200 本来也不能证明端口上是谁）。
    match http_get_models(cfg, None) {
        Ok((401, _)) => {}
        Ok((code, _)) => {
            return Health::Down(format!("端口 {} 上的服务对无密钥请求回 HTTP {code}，不是本服务（未发送密钥）", cfg.port))
        }
        Err(e) => return Health::Down(e),
    }
    match http_get_models(cfg, Some(&cfg.api_key)) {
        Ok((200, body)) => {
            let loaded = body.contains("\"loaded\"") && !body.contains("\"unloaded\"");
            let context = extract_num(&body, "\"context_length\"");
            Health::Up { loaded, context }
        }
        Ok((code, _)) => Health::Down(format!("HTTP {code}")),
        Err(e) => Health::Down(e),
    }
}

fn extract_num(body: &str, key: &str) -> Option<u64> {
    let i = body.find(key)?;
    let rest = &body[i + key.len()..];
    let digits: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

// ---------------------------------------------------------------------------
// 进程 / 端口探测
// ---------------------------------------------------------------------------

/// 监听在 port 上的全部 PID（去重，保持出现顺序）
fn listeners_on(port: u16) -> Vec<u32> {
    let Some(out) = run_quiet("netstat", &["-ano", "-p", "tcp"]) else { return Vec::new() };
    let suffix = format!(":{port}");
    let mut v: Vec<u32> = Vec::new();
    for line in out.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.len() >= 5 && t[0].eq_ignore_ascii_case("TCP") && t[1].ends_with(&suffix) {
            let listening = t[3].to_ascii_uppercase().contains("LISTEN") || t[2].ends_with(":0");
            if listening {
                if let Ok(pid) = t[4].parse::<u32>() {
                    if !v.contains(&pid) {
                        v.push(pid);
                    }
                }
            }
        }
    }
    v
}

/// 监听在 cfg.port 的第一个 PID（显示用）
fn port_pid(cfg: &Config) -> Option<u32> {
    listeners_on(cfg.port).first().copied()
}

/// 只查这些 PID 及其父进程链（不枚举全机进程，不读无关进程的命令行）。
/// 输出设为 UTF-8：否则中文用户目录会被代码页弄坏，路径比对会失败。
fn procs_chain(seeds: &[u32]) -> Vec<preflight::ProcInfo> {
    let list = seeds.iter().filter(|p| **p != 0).map(|p| p.to_string()).collect::<Vec<_>>().join(",");
    if list.is_empty() {
        return Vec::new();
    }
    let ps = format!(
        r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8; $ids=[System.Collections.ArrayList]@({list}); $seen=@{{}}; for ($i=0; $i -lt $ids.Count -and $i -lt 16; $i++) {{ $id=$ids[$i]; if ($id -eq 0 -or $seen.ContainsKey($id)) {{ continue }}; $seen[$id]=1; $p=Get-CimInstance Win32_Process -Filter "ProcessId=$id"; if ($p) {{ $t=[DateTimeOffset]::new($p.CreationDate.ToUniversalTime()).ToUnixTimeSeconds(); "{{0}}`t{{1}}`t{{2}}`t{{3}}`t{{4}}" -f $p.ProcessId,$p.ParentProcessId,$p.ExecutablePath,$t,($p.CommandLine -replace "[\r\n\t]"," "); if ($p.ParentProcessId) {{ [void]$ids.Add($p.ParentProcessId) }} }} }}"#
    );
    let Some(out) = run_quiet("powershell", &["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps]) else {
        return Vec::new();
    };
    let mut v = Vec::new();
    for line in out.lines() {
        let f: Vec<&str> = line.splitn(5, '\t').collect();
        if f.len() < 5 {
            continue;
        }
        let Ok(pid) = f[0].trim().parse::<u32>() else { continue };
        v.push(preflight::ProcInfo {
            pid,
            parent: f[1].trim().parse().unwrap_or(0),
            image: f[2].trim().to_lowercase(),
            cmdline: f[4].trim().to_string(),
            created_unix: f[3].trim().parse().unwrap_or(0),
        });
    }
    v
}

fn pid_file_fact(path: &Path) -> Option<(u32, u64)> {
    let pid = fs::read_to_string(path).ok()?.trim().parse().ok()?;
    let mtime = fs::metadata(path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some((pid, mtime))
}

fn conf_dir_writable(cfg: &Config) -> bool {
    let probe = cfg.conf_path.with_extension("conf.bak.probe");
    let ok = fs::write(&probe, b"probe").is_ok();
    let _ = fs::remove_file(&probe);
    ok && !probe.exists()
}

/// 前置检查需要的事实。健康检查只对确认是本服务的监听者做（见 health）。
fn collect_facts(cfg: &Config) -> preflight::Facts {
    let listeners = listeners_on(cfg.port);
    let pid_file = pid_file_fact(&cfg.pid_file);
    let mut seeds = listeners.clone();
    if let Some((p, _)) = pid_file {
        seeds.push(p);
    }
    let procs = procs_chain(&seeds);
    let script_text = fs::read_to_string(&cfg.start_script).ok();
    let mut f = preflight::Facts {
        port: cfg.port,
        listeners: listeners.clone(),
        procs: procs.clone(),
        pid_file,
        http_up: false,
        script: preflight::script_fact(&cfg.start_script),
        entry: preflight::EntryFact::default(),
        conf_backup_writable: conf_dir_writable(cfg),
    };
    let chain: Vec<preflight::ProcInfo> = listeners
        .first()
        .map(|p| preflight::chain(&f, *p).into_iter().cloned().collect())
        .unwrap_or_default();
    f.entry = preflight::entry_fact(
        script_text.as_deref(),
        &cfg.start_script,
        &chain,
        |l, p| preflight::file_identity(l, p),
        |l, t| preflight::loader_target(l, t),
    );
    let ours = listeners.iter().any(|p| preflight::classify(&f, *p, &cfg.start_script).0 == preflight::Ownership::Ours);
    f.http_up = ours && matches!(health(cfg), Health::Up { .. });
    f
}

/// tasklist 查询某个镜像名的 (pid, 内存) 列表
fn tasklist(image: &str) -> Vec<(u32, String)> {
    let mut res = Vec::new();
    let filter = format!("IMAGENAME eq {image}");
    if let Some(out) = run_quiet("tasklist", &["/FI", &filter, "/FO", "CSV", "/NH"]) {
        for line in out.lines() {
            let line = line.trim();
            if !line.starts_with('"') {
                continue;
            }
            let cols: Vec<&str> = line.split("\",\"").collect();
            if cols.len() >= 5 {
                let name = cols[0].trim_matches('"');
                if name.eq_ignore_ascii_case(image) {
                    let pid = cols[1].parse::<u32>().unwrap_or(0);
                    let mem = cols[4].trim_matches('"').trim().to_string();
                    res.push((pid, mem));
                }
            }
        }
    }
    res
}

fn kill_pid_tree(pid: u32) {
    let pid_s = pid.to_string();
    let _ = run_quiet("taskkill", &["/PID", &pid_s, "/T", "/F"]);
}

// ---------------------------------------------------------------------------
// 命令实现
// ---------------------------------------------------------------------------

fn values_of(cfg: &Config) -> preflight::Values {
    preflight::Values { context: cfg.context.clone(), mode: cfg.mode.clone(), idle_unload_s: cfg.idle_unload_s }
}

fn intent_of(cfg: &Config, action: preflight::Action, context: Option<String>, mode: Option<String>) -> preflight::Intent {
    preflight::Intent {
        action,
        host: preflight::LOOPBACK.to_string(),
        port: cfg.port,
        context: context.unwrap_or_else(|| cfg.context.clone()),
        mode: mode.unwrap_or_else(|| cfg.mode.clone()),
        idle_unload_s: cfg.idle_unload_s,
        vram_reserve_mib: cfg.vram_reserve_mib,
        auto_vram: cfg.auto_vram,
        expert_cache: cfg.expert_cache,
    }
}

/// 隔离沙箱：隔离候选 + QWEN4CTL_ISOLATED_SERVICE=1。只为在 home 内的夹具服务上实测启停，
/// 启动脚本必须在隔离 home 里（isolation_errors），可结束的 PID 只有隔离 pid 文件里的那一个。
fn service_sandbox() -> bool {
    isolated_enabled() && env::var("QWEN4CTL_ISOLATED_SERVICE").map(|v| v == "1").unwrap_or(false)
}

fn service_allowed(cfg: &Config) -> bool {
    !isolated_enabled() || (service_sandbox() && isolation_errors(cfg).is_empty())
}

fn cmd_start(cfg: &Config, context: Option<String>, mode: Option<String>, silent: bool) -> bool {
    service_run(cfg, preflight::Action::Start, context, mode, silent)
}

fn cmd_restart(cfg: &Config, context: Option<String>, mode: Option<String>, silent: bool) -> bool {
    service_run(cfg, preflight::Action::Restart, context, mode, silent)
}

/// 后台恢复流程里的启动（可被手动操作取消）；与命令行走同一套预检
pub(crate) fn cmd_start_cancellable(cfg: &Config, cancel: &AtomicBool) -> bool {
    if !service_allowed(cfg) {
        return false;
    }
    let mut io = real_io(cfg, Some(cancel));
    preflight::run(&intent_of(cfg, preflight::Action::Start, None, None), &values_of(cfg), &cfg.start_script, &mut io).ok
}

fn cmd_stop(cfg: &Config, silent: bool) -> bool {
    service_run(cfg, preflight::Action::Stop, None, None, silent)
}

fn service_run(cfg: &Config, action: preflight::Action, context: Option<String>, mode: Option<String>, silent: bool) -> bool {
    if !service_allowed(cfg) {
        if !silent {
            eprintln!("隔离候选不管理服务，已拒绝{}。", action.label());
        }
        return false;
    }
    let mut io = real_io(cfg, None);
    let r = preflight::run(&intent_of(cfg, action, context, mode), &values_of(cfg), &cfg.start_script, &mut io);
    if !silent {
        print_report(&r);
    }
    r.ok
}

fn print_report(r: &preflight::Report) {
    for s in &r.steps {
        println!("[{}] {}：{}", if s.ok { "ok" } else { "失败" }, s.name, s.detail);
    }
    println!("原值：{}", r.original.show());
    println!("{}", r.actual_state());
    if !r.ok {
        eprintln!("{}", r.summary());
    }
}

/// 只结束已核实归属的进程树。执行前再核对创建时间：PID 已被复用就不动它。
/// 隔离沙箱里只允许结束隔离 pid 文件记录的那一个 PID。永不按镜像名结束进程。
fn stop_trees(roots: &[(u32, u64)], cfg: &Config) -> bool {
    if isolated_enabled() {
        let allowed_pid = pid_file_fact(&cfg.pid_file).map(|(p, _)| p);
        if roots.iter().any(|(pid, _)| Some(*pid) != allowed_pid) {
            eprintln!("隔离沙箱只允许结束 pid 文件记录的进程，已拒绝结束 {:?}", roots.iter().map(|(p, _)| *p).collect::<Vec<_>>());
            return false;
        }
    }
    let ids: Vec<u32> = roots.iter().map(|(p, _)| *p).collect();
    let now = procs_chain(&ids);
    for (pid, created) in roots {
        match now.iter().find(|p| p.pid == *pid) {
            Some(p) if *created == 0 || p.created_unix == *created => {
                kill_pid_tree(*pid);
            }
            Some(p) => {
                let name = p.image.rsplit(|c| c == '\\' || c == '/').next().unwrap_or("");
                eprintln!("PID {pid} 已被别的进程复用（{name}），未结束");
            }
            None => {}
        }
    }
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(8) && !listeners_on(cfg.port).is_empty() {
        thread::sleep(Duration::from_millis(300));
    }
    let free = listeners_on(cfg.port).is_empty();
    if free {
        let _ = fs::remove_file(&cfg.pid_file);
    }
    free
}

/// 按计划启动：参数就是计划里的那一份。没就绪（或被取消）时只清理自己刚拉起的这一棵树。
fn launch_plan(plan: &preflight::Plan, cfg: &Config, cancel: Option<&AtomicBool>) -> bool {
    // 子进程若提前退出，立刻失败并清理 pid 文件，不空等 60 秒。
    // 超时/取消才结束整棵进程树；已退出的子进程只等回收，避免误杀复用 PID。
    if let Some(dir) = cfg.log_file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Some(dir) = cfg.pid_file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let out_file = match OpenOptions::new().create(true).append(true).open(&cfg.log_file) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let err_file = match OpenOptions::new().create(true).append(true).open(&cfg.log_file) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut cmd = Command::new("powershell");
    cmd.args(&plan.args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    hidden(&mut cmd);
    let Ok(mut child) = cmd.spawn() else { return false };
    let _ = fs::write(&cfg.pid_file, format!("{}\n", child.id()));
    let t0 = Instant::now();
    let mut up = false;
    let mut exited_early = false;
    while t0.elapsed() < Duration::from_secs(60) {
        if cancel.map_or(false, |c| c.load(Ordering::SeqCst)) {
            break;
        }
        if matches!(health(cfg), Health::Up { .. }) {
            up = true;
            break;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            exited_early = true;
            break;
        }
        thread::sleep(Duration::from_millis(300));
    }
    if !up {
        if !exited_early {
            kill_pid_tree(child.id());
        }
        let _ = child.wait();
        let _ = fs::remove_file(&cfg.pid_file);
    }
    up
}

/// 真实的 IO：给 preflight::run 用。判断与顺序都在 preflight.rs，这里只做动作。
pub(crate) fn real_io<'a>(cfg: &Config, cancel: Option<&'a AtomicBool>) -> preflight::ServiceIo<'a> {
    let (c1, c2, c3, c4, c5, c6, c7) = (cfg.clone(), cfg.clone(), cfg.clone(), cfg.clone(), cfg.clone(), cfg.clone(), cfg.clone());
    preflight::ServiceIo {
        facts: Box::new(move || collect_facts(&c1)),
        write_backup: Box::new(move || match fs::read(&c2.conf_path) {
            Ok(b) => fs::write(c2.conf_path.with_extension("conf.bak"), b).is_ok(),
            Err(_) => false,
        }),
        save_conf: Box::new(move |i: &preflight::Intent| {
            let mut c = c3.clone();
            c.context = i.context.clone();
            c.mode = i.mode.clone();
            c.idle_unload_s = i.idle_unload_s;
            save_conf(&c).is_ok()
        }),
        stop_trees: Box::new(move |roots: &[(u32, u64)]| stop_trees(roots, &c4)),
        launch: Box::new(move |plan: &preflight::Plan| launch_plan(plan, &c5, cancel)),
        verify: Box::new(move || matches!(health(&c6), Health::Up { .. })),
        disk_values: Box::new(move || {
            let c = load_config_from(c7.conf_path.clone());
            preflight::Values { context: c.context, mode: c.mode, idle_unload_s: c.idle_unload_s }
        }),
    }
}

/// 真实短生成验证：/v1/models 返回 200 只说明 HTTP 存活，懒加载下仍需请求触发加载并拿到正文。
pub fn verify_generation(cfg: &Config, cancel: Option<&AtomicBool>) -> bool {
    let cancelled = || cancel.map_or(false, |c| c.load(Ordering::SeqCst));
    let addr = format!("127.0.0.1:{}", cfg.port);
    let Ok(mut stream) = TcpStream::connect(&addr) else { return false };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let body = "{\"model\":\"Qwen4-35B-A3B\",\"messages\":[{\"role\":\"user\",\"content\":\"只回复 OK\"}],\"reasoning_effort\":\"off\",\"max_tokens\":8,\"stream\":false}";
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
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if cancelled() || Instant::now() >= deadline {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                continue;
            }
            Err(_) => break,
        }
    }
    if cancelled() {
        return false;
    }
    let text = String::from_utf8_lossy(&buf);
    let status_ok = text.starts_with("HTTP/1.1 200") || text.starts_with("HTTP/1.0 200");
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    // 解析 message.content；允许冒号/空格等 JSON 空白（Python json.dumps 默认带空格）。
    // 紧跟在开头引号后就是结束引号时，正文为空字符串。
    let content_ok = body
        .find("\"message\"")
        .and_then(|mi| {
            let m = &body[mi + "\"message\"".len()..];
            let key = "\"content\"";
            let mut pos = 0;
            while let Some(off) = m[pos..].find(key) {
                let k = pos + off;
                let after_key = &m[k + key.len()..];
                let Some(after_colon) = after_key.trim_start().strip_prefix(':') else {
                    pos = k + key.len();
                    continue;
                };
                let Some(s) = after_colon.trim_start().strip_prefix('"') else {
                    pos = k + key.len();
                    continue;
                };
                let bytes = s.as_bytes();
                let mut i = 0;
                let mut esc = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if esc {
                        esc = false;
                    } else if b == b'\\' {
                        esc = true;
                    } else if b == b'"' {
                        return Some(i > 0);
                    }
                    i += 1;
                }
                return Some(false);
            }
            None
        })
        .unwrap_or(false);
    status_ok && body.contains("\"choices\"") && content_ok
}

fn print_status(cfg: &Config) {
    println!("========== Qwen4 本地服务状态 ==========");
    println!("配置档位 : Context={}  Mode={}  Port={}", cfg.context, cfg.mode, cfg.port);
    println!("启动脚本 : {}", cfg.start_script.display());
    println!("日志文件 : {}", cfg.log_file.display());

    let pid = port_pid(cfg);
    match health(cfg) {
        Health::Up { loaded, context } => {
            println!("服务状态 : 运行中 (HTTP 200)");
            if let Some(ctx) = context {
                println!("上下文   : {} tokens", ctx);
            }
            println!(
                "模型状态 : {}",
                if loaded { "已加载（占用显存/内存）" } else { "未加载（空闲已卸载，下次请求自动加载）" }
            );
            if let Some(p) = pid {
                println!("监听进程 : PID {}（端口 {}）", p, cfg.port);
            }
        }
        Health::Down(reason) => {
            println!("服务状态 : 未运行（端口 {} 无响应：{}）", cfg.port, reason);
        }
    }

    let strata = tasklist("strata.exe");
    if strata.is_empty() {
        println!("引擎进程 : strata.exe 未运行（不占显存/内存）");
    } else {
        for (p, mem) in &strata {
            println!("引擎进程 : strata.exe PID {}  内存 {}", p, mem);
        }
    }
    if let Some(p) = pid {
        for (tp, mem) in tasklist("python.exe") {
            if tp == p {
                println!("服务进程 : python.exe PID {}  内存 {}", tp, mem);
            }
        }
    }

    let isolated = isolated_enabled();
    if !isolated {
        match autostart_value() {
            Some(v) => println!("开机自启 : 已安装 -> {v}"),
            None => println!("开机自启 : 未安装（执行 qwen4ctl autostart install 安装）"),
        }
    } else {
        println!("开机自启 : 隔离候选不管理");
    }
    println!("========================================");
}

fn cmd_logs(cfg: &Config, lines: usize, follow: bool) {
    if !cfg.log_file.exists() {
        println!("日志文件不存在：{}", cfg.log_file.display());
        return;
    }
    let text = read_tail(&cfg.log_file, 256 * 1024);
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines);
    for l in &all[start..] {
        println!("{l}");
    }
    if !follow {
        return;
    }
    println!("---- 正在跟踪日志（Ctrl+C 退出）----");
    let mut pos = fs::metadata(&cfg.log_file).map(|m| m.len()).unwrap_or(0);
    loop {
        thread::sleep(Duration::from_millis(500));
        let len = fs::metadata(&cfg.log_file).map(|m| m.len()).unwrap_or(pos);
        if len > pos {
            if let Ok(mut f) = File::open(&cfg.log_file) {
                if f.seek(SeekFrom::Start(pos)).is_ok() {
                    let mut buf = String::new();
                    if f.read_to_string(&mut buf).is_ok() {
                        print!("{buf}");
                        let _ = std::io::stdout().flush();
                    }
                }
            }
            pos = len;
        } else if len < pos {
            pos = len; // 日志被截断
        }
    }
}

fn read_tail(path: &PathBuf, max_bytes: u64) -> String {
    let Ok(mut f) = File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

fn cmd_config(cfg: &Config) {
    println!("配置文件 : {}", cfg.conf_path.display());
    println!("  port        = {}", cfg.port);
    println!("  api_key     = {}", cfg.api_key);
    println!("  start_script= {}", cfg.start_script.display());
    println!("  context     = {}", cfg.context);
    println!("  mode        = {}", cfg.mode);
    println!("  log_file    = {}", cfg.log_file.display());
    println!("  pid_file    = {}", cfg.pid_file.display());
    println!("启动脚本存在: {}", cfg.start_script.exists());
    let active = cfg
        .start_script
        .parent()
        .map(|d| d.join("strata-qwen4-serve.active.json"))
        .unwrap_or_default();
    if active.exists() {
        println!("生效配置   : {}（由启动脚本每次生成）", active.display());
    }
}

// ---------------------------------------------------------------------------
// 开机自启（HKCU Run，无需管理员权限）
// ---------------------------------------------------------------------------

fn exe_cmdline() -> String {
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("qwen4ctl.exe"));
    format!("\"{}\" start --silent", exe.display())
}

fn ps_reg_path() -> String {
    RUN_KEY.replacen("HKCU\\", "HKCU:\\", 1)
}

#[cfg(windows)]
mod runkey {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;
    type Hkey = *mut c_void;
    const HKEY_CURRENT_USER: Hkey = 0xFFFF_FFFF_8000_0001usize as Hkey;
    const SUBKEY: &str = r"Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RRF_RT_REG_SZ: u32 = 2;
    const REG_SZ: u32 = 1;
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(hkey: Hkey, lp_sub_key: *const u16, lp_value: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, cb_data: *mut u32) -> i32;
        fn RegSetKeyValueW(hkey: Hkey, lp_sub_key: *const u16, lp_value: *const u16, kind: u32, data: *const c_void, cb_data: u32) -> i32;
        fn RegDeleteKeyValueW(hkey: Hkey, lp_sub_key: *const u16, lp_value: *const u16) -> i32;
    }
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    pub fn get(name: &str) -> Option<String> {
        let sub = wide(SUBKEY);
        let val = wide(name);
        let mut bytes: u32 = 0;
        let rc = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, sub.as_ptr(), val.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut bytes)
        };
        if rc != 0 || bytes == 0 {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize + 1) / 2];
        let mut cb = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, sub.as_ptr(), val.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut c_void, &mut cb)
        };
        if rc != 0 {
            return None;
        }
        let len = ((cb as usize) / 2).min(buf.len());
        let s = std::ffi::OsString::from_wide(&buf[..len])
            .to_string_lossy()
            .trim_end_matches('\0')
            .to_string();
        if s.trim().is_empty() { None } else { Some(s) }
    }
    pub fn set(name: &str, value: &str) -> bool {
        let sub = wide(SUBKEY);
        let val = wide(name);
        let mut data = wide(value);
        let cb = (data.len() * 2) as u32;
        let rc = unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, sub.as_ptr(), val.as_ptr(), REG_SZ, data.as_mut_ptr() as *const c_void, cb)
        };
        rc == 0
    }
    pub fn delete(name: &str) -> bool {
        let sub = wide(SUBKEY);
        let val = wide(name);
        let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, sub.as_ptr(), val.as_ptr()) };
        rc == 0 || rc == 2
    }
}

fn autostart_value() -> Option<String> {
    #[cfg(windows)]
    {
        runkey::get(AUTOSTART_NAME)
    }
    #[cfg(not(windows))]
    {
        let script = format!(
            "=(Get-ItemProperty -Path '{}' -Name '{}' -ErrorAction SilentlyContinue).{}; if(){{Write-Output }}",
            ps_reg_path(),
            AUTOSTART_NAME,
            AUTOSTART_NAME
        );
        let out = run_quiet("powershell", &["-NoProfile", "-Command", &script])?;
        let v = out.trim().to_string();
        if v.is_empty() { None } else { Some(v) }
    }
}

/// 写入/移除开机自启（直接读写注册表，无 PowerShell 子进程，毫秒级）；返回是否成功
pub fn autostart_set(install: bool) -> bool {
    // 隔离候选不写注册表（开机自启是正式环境的状态）
    if isolated_enabled() {
        let _ = install;
        return false;
    }
    #[cfg(windows)]
    let ok = if install {
        runkey::set(AUTOSTART_NAME, &exe_cmdline())
    } else {
        runkey::delete(AUTOSTART_NAME)
    };
    #[cfg(not(windows))]
    let ok = {
        if install {
            let val = exe_cmdline();
            let esc = val.replace('\'', "''");
            let script = format!(
                "Set-ItemProperty -Path '{}' -Name '{}' -Value '{}' -Type String",
                ps_reg_path(),
                AUTOSTART_NAME,
                esc
            );
            run_quiet("powershell", &["-NoProfile", "-Command", &script]).is_some()
        } else {
            let script = format!(
                "Remove-ItemProperty -Path '{}' -Name '{}' -ErrorAction SilentlyContinue",
                ps_reg_path(),
                AUTOSTART_NAME
            );
            run_quiet("powershell", &["-NoProfile", "-Command", &script]).is_some()
        }
    };
    invalidate_autostart_cache();
    if !ok {
        return false;
    }
    if install {
        autostart_value().is_some()
    } else {
        autostart_value().is_none()
    }
}

fn cmd_autostart(action: &str) {
    // 隔离候选不读、不写开机自启注册表项
    if isolated_enabled() {
        eprintln!("隔离候选不管理开机自启，已拒绝：{action}");
        return;
    }
    match action {
        "install" => {
            if autostart_set(true) {
                println!("已安装开机自启（当前用户登录时自动启动服务）：");
                println!("  {}\\{} = {}", ps_reg_path(), AUTOSTART_NAME, exe_cmdline());
            } else {
                eprintln!("安装失败（请检查 PowerShell 是否可用）。");
            }
        }
        "remove" => {
            let _ = autostart_set(false);
            println!("已移除开机自启。");
        }
        "status" => match autostart_value() {
            Some(v) => println!("开机自启：已安装 -> {v}"),
            None => println!("开机自启：未安装"),
        },
        _ => println!("用法：qwen4ctl autostart <install|remove|status>"),
    }
}

// ---------------------------------------------------------------------------
// Web 控制台（内置 HTTP 服务，零外部依赖）
// ---------------------------------------------------------------------------

const UI_HTML: &str = include_str!("ui.html");

static AUTO_CACHE: OnceLock<Mutex<Option<(Instant, Option<String>)>>> = OnceLock::new();

fn invalidate_autostart_cache() {
    if let Some(m) = AUTO_CACHE.get() {
        if let Ok(mut g) = m.lock() {
            *g = None;
        }
    }
}

/// 300 秒缓存，避免 GUI 状态轮询频繁启动 PowerShell 查询注册表（程序内修改自启时会主动失效缓存）
fn autostart_cached() -> Option<String> {
    let m = AUTO_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = m.lock() {
        if let Some((t, v)) = &*g {
            if t.elapsed().as_secs() < 300 {
                return v.clone();
            }
        }
    }
    let v = autostart_value();
    if let Ok(mut g) = m.lock() {
        *g = Some((Instant::now(), v.clone()));
    }
    v
}

fn jesc(s: &str) -> String {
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

fn status_json(cfg: &Config) -> String {
    let h = health(cfg);
    let (up, loaded, context) = match &h {
        Health::Up { loaded, context } => (true, *loaded, *context),
        Health::Down(_) => (false, false, None),
    };
    let pid = port_pid(cfg);
    let strata = tasklist("strata.exe");
    let svc_mem = match pid {
        Some(p) => tasklist("python.exe")
            .into_iter()
            .find(|(tp, _)| *tp == p)
            .map(|(_, m)| m),
        None => None,
    };
    let auto = autostart_cached();
    let strata_json: Vec<String> = strata
        .iter()
        .map(|(p, m)| format!("{{\"pid\":{},\"mem\":\"{}\"}}", p, jesc(m)))
        .collect();
    format!(
        "{{\"service_up\":{},\"model_loaded\":{},\"context\":{},\"pid\":{},\"strata\":[{}],\"service_mem\":\"{}\",\"autostart\":{},\"config\":{{\"port\":{},\"context\":\"{}\",\"mode\":\"{}\",\"start_script\":\"{}\",\"log_file\":\"{}\"}}}}",
        up,
        loaded,
        context.map(|c| c.to_string()).unwrap_or_else(|| "null".to_string()),
        pid.map(|p| p.to_string()).unwrap_or_else(|| "null".to_string()),
        strata_json.join(","),
        jesc(svc_mem.as_deref().unwrap_or("")),
        auto.as_ref()
            .map(|a| format!("\"{}\"", jesc(a)))
            .unwrap_or_else(|| "null".to_string()),
        cfg.port,
        jesc(&cfg.context),
        jesc(&cfg.mode),
        jesc(&cfg.start_script.to_string_lossy()),
        jesc(&cfg.log_file.to_string_lossy()),
    )
}

fn logs_json(cfg: &Config, n: usize) -> String {
    let text = read_tail(&cfg.log_file, 512 * 1024);
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(n);
    let items: Vec<String> = all[start..]
        .iter()
        .map(|l| format!("\"{}\"", jesc(l)))
        .collect();
    format!("{{\"lines\":[{}]}}", items.join(","))
}

fn route(method: &str, path: &str, query: &str, body: &str, cfg: &Config) -> (u16, &'static str, String) {
    let json_ct = "application/json; charset=utf-8";
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => (200, "text/html; charset=utf-8", UI_HTML.to_string()),
        ("GET", "/api/status") => (200, json_ct, status_json(cfg)),
        ("GET", "/api/logs") => {
            let n = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("lines="))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(200)
                .min(1000);
            (200, json_ct, logs_json(cfg, n))
        }
        ("POST", "/api/start") => {
            let mut io = real_io(cfg, None);
            let r = preflight::run(&intent_of(cfg, preflight::Action::Start, None, None), &values_of(cfg), &cfg.start_script, &mut io);
            (200, json_ct, format!("{{\"ok\":{},\"message\":\"{}\"}}", r.ok, jesc(&r.summary())))
        }
        ("POST", "/api/stop") => {
            let mut io = real_io(cfg, None);
            let r = preflight::run(&intent_of(cfg, preflight::Action::Stop, None, None), &values_of(cfg), &cfg.start_script, &mut io);
            (200, json_ct, format!("{{\"ok\":{},\"message\":\"{}\"}}", r.ok, jesc(&r.summary())))
        }
        ("POST", "/api/restart") => {
            let mut io = real_io(cfg, None);
            let r = preflight::run(&intent_of(cfg, preflight::Action::Restart, None, None), &values_of(cfg), &cfg.start_script, &mut io);
            (200, json_ct, format!("{{\"ok\":{},\"message\":\"{}\"}}", r.ok, jesc(&r.summary())))
        }
        ("POST", "/api/autostart") => {
            let act = if body.contains("remove") { "remove" } else { "install" };
            cmd_autostart(act);
            invalidate_autostart_cache();
            let msg = if act == "install" { "已开启开机自启" } else { "已关闭开机自启" };
            (
                200,
                json_ct,
                format!("{{\"ok\":true,\"message\":\"{}\"}}", msg),
            )
        }
        _ => (
            404,
            json_ct,
            "{\"ok\":false,\"message\":\"not found\"}".to_string(),
        ),
    }
}

fn is_local_host_header(v: &str) -> bool {
    let h = v.trim();
    if h == "::1" {
        return true;
    }
    let host = if let Some(rest) = h.strip_prefix('[') {
        let Some((inner, after)) = rest.split_once(']') else { return false };
        if !after.is_empty() {
            let Some(port) = after.strip_prefix(':') else { return false };
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
        }
        inner
    } else if let Some((name, port)) = h.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        name
    } else {
        h
    };
    matches!(host.to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost" | "::1")
}

fn is_local_origin_header(v: &str) -> bool {
    let v = v.trim();
    let Some(rest) = v.strip_prefix("http://").or_else(|| v.strip_prefix("https://")) else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty() && is_local_host_header(authority)
}

fn web_post_allowed(host: Option<&str>, origin: Option<&str>) -> bool {
    host.map_or(false, is_local_host_header) && origin.map_or(true, is_local_origin_header)
}

fn handle_http(mut stream: TcpStream, cfg: Config) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut data: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => break None,
            Ok(n) => {
                data.extend_from_slice(&tmp[..n]);
                if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
                if data.len() > 2 * 1024 * 1024 {
                    break None;
                }
            }
            Err(_) => break None,
        }
    };
    let Some(hdr_end) = header_end else { return };
    let head = String::from_utf8_lossy(&data[..hdr_end]).to_string();
    let mut clen = 0usize;
    let mut host_header: Option<String> = None;
    let mut origin_header: Option<String> = None;
    for l in head.split("\r\n") {
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim();
            if k.eq_ignore_ascii_case("content-length") {
                clen = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("host") {
                host_header = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("origin") {
                origin_header = Some(v.trim().to_string());
            }
        }
    }
    while data.len() < hdr_end + clen {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let body = if clen > 0 && data.len() > hdr_end {
        String::from_utf8_lossy(&data[hdr_end..(hdr_end + clen).min(data.len())]).to_string()
    } else {
        String::new()
    };
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");

    let (code, ctype, resp) = if method.eq_ignore_ascii_case("POST")
        && path.starts_with("/api/")
        && !web_post_allowed(host_header.as_deref(), origin_header.as_deref())
    {
        (
            403,
            "application/json; charset=utf-8",
            "{\"ok\":false,\"message\":\"forbidden\"}".to_string(),
        )
    } else {
        route(method, path, query, &body, &cfg)
    };
    let reason = match code {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        resp.as_bytes().len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn open_browser(url: &str) {
    let script = format!("Start-Process '{}'", url);
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hidden(&mut c);
    let _ = c.spawn();
}

/// 优先用 Edge 的 --app 模式打开：独立窗口、无地址栏/标签页，看起来就是一个桌面应用
fn open_ui_window(url: &str) {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    let app_arg = format!("--app={url}");
    for exe in candidates {
        if std::path::Path::new(exe).exists() {
            let mut c = Command::new(exe);
            c.args([app_arg.as_str(), "--window-size=1320,940"]);
            c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            hidden(&mut c);
            if c.spawn().is_ok() {
                return;
            }
        }
    }
    open_browser(url);
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetConsoleProcessList(lpdwProcessList: *mut u32, dwProcessCount: u32) -> u32;
    fn GetConsoleWindow() -> *mut core::ffi::c_void;
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn ShowWindow(hwnd: *mut core::ffi::c_void, n_cmd: i32) -> i32;
}

/// 判断控制台是否只属于本进程（即用户双击 exe 启动，而不是从终端里运行）
#[cfg(windows)]
fn console_is_private() -> bool {
    let mut list = [0u32; 4];
    let n = unsafe { GetConsoleProcessList(list.as_mut_ptr(), 4) };
    n == 1
}

/// 双击启动 GUI 时隐藏黑框控制台窗口（保留 stdout/stderr 句柄，避免 println 失败）
#[cfg(windows)]
pub fn hide_console_if_private() {
    if console_is_private() {
        unsafe {
            let h = GetConsoleWindow();
            if !h.is_null() {
                ShowWindow(h, 0);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn hide_console_if_private() {}

/// 兼容旧调用：隐藏控制台窗口
#[cfg(windows)]
fn detach_console() {
    hide_console_if_private();
}

fn cmd_web(cfg: &Config, open: bool, port: Option<u16>) {
    // 隔离候选不起内置网页控制台（会开浏览器窗口、占固定端口）
    if isolated_enabled() {
        let _ = (cfg, open, port);
        eprintln!("隔离候选不提供网页控制台。");
        return;
    }
    let start_port = port.unwrap_or(8090);
    let mut bound = None;
    for p in start_port..start_port.saturating_add(20) {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", p)) {
            bound = Some((l, p));
            break;
        }
    }
    let Some((listener, port)) = bound else {
        eprintln!("无法绑定本地端口（{start_port}~{}）", start_port + 19);
        return;
    };
    let url = format!("http://127.0.0.1:{port}/");
    // 双击 exe（无参数）启动时：隐藏黑框控制台，只保留独立应用窗口
    if open {
        #[cfg(windows)]
        if console_is_private() {
            detach_console();
        }
        open_ui_window(&url);
    } else {
        println!("Qwen4 控制台已启动：{url}");
        println!("（关闭本窗口或 Ctrl+C 只退出控制台，不会停止模型服务）");
    }
    for stream in listener.incoming() {
        if let Ok(s) = stream {
            let c = cfg.clone();
            thread::spawn(move || handle_http(s, c));
        }
    }
}

// ---------------------------------------------------------------------------
// 交互式菜单
// ---------------------------------------------------------------------------

fn interactive(cfg: &Config) {
    loop {
        println!();
        print_status(cfg);
        println!("  1) 启动服务      2) 停止服务      3) 重启服务");
        println!("  4) 查看日志      5) 查看配置      6) 开机自启 install/remove");
        println!("  0) 退出");
        print!("请选择: ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() || line.trim().is_empty() {
            // EOF（比如双击无输入）直接退出
            break;
        }
        match line.trim() {
            "1" => {
                cmd_start(cfg, None, None, false);
            }
            "2" => {
                cmd_stop(cfg, false);
            }
            "3" => {
                if cmd_stop(cfg, false) {
                    cmd_start(cfg, None, None, false);
                }
            }
            "4" => cmd_logs(cfg, 40, false),
            "5" => cmd_config(cfg),
            "6" => {
                print!("输入 install / remove / status: ");
                let _ = std::io::stdout().flush();
                let mut a = String::new();
                let _ = std::io::stdin().read_line(&mut a);
                cmd_autostart(a.trim());
            }
            "0" | "q" | "Q" => break,
            _ => println!("无效选择。"),
        }
    }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 在桌面创建带 Qwen 图标的快捷方式
fn cmd_shortcut() {
    // 隔离候选不在桌面创建快捷方式
    if isolated_enabled() {
        eprintln!("隔离候选不创建桌面快捷方式。");
        return;
    }
    let exe = env::current_exe().unwrap_or_else(|_| install_dir().join("qwen4ctl.exe"));
    let exe_dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(install_dir);
    let ico = exe_dir.join("qwen4ctl.ico");
    let desktop = env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| exe_dir.clone())
        .join("Desktop");
    if !desktop.exists() {
        eprintln!("找不到桌面目录：{}", desktop.display());
        return;
    }
    let lnk = desktop.join("Qwen4 控制台.lnk");
    let q = |s: &str| s.replace('\'', "''");
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; $s = $ws.CreateShortcut('{lnk}'); $s.TargetPath = '{exe}'; $s.WorkingDirectory = '{dir}'; $s.IconLocation = '{ico},0'; $s.Description = 'Qwen4 本地模型服务管理'; $s.Save()",
        lnk = q(&lnk.to_string_lossy()),
        exe = q(&exe.to_string_lossy()),
        dir = q(&exe_dir.to_string_lossy()),
        ico = q(&ico.to_string_lossy()),
    );
    let _ = run_quiet("powershell", &["-NoProfile", "-Command", &script]);
    if lnk.exists() {
        println!("已创建桌面快捷方式：{}", lnk.display());
    } else {
        eprintln!("创建快捷方式失败（请确认 PowerShell 可用）。");
    }
}

/// 隔离自检：只报告模式与边界，不打印密钥。供带守卫的测试脚本在启动候选前调用。
/// 退出码：0 = 合规；78 = 隔离配置违规。
fn isolated_check(cfg: &Config) {
    let iso = isolated_home().is_some();
    let home = isolated_home().map(|p| p.display().to_string());
    let errs = isolation_errors(cfg);
    let mut writable = false;
    if let Some(h) = isolated_home() {
        let probe = h.join(format!(".isolated-probe-{}", std::process::id()));
        writable = fs::write(&probe, b"probe").is_ok() && fs::read(&probe).map(|b| b == b"probe").unwrap_or(false);
        let _ = fs::remove_file(&probe);
        writable &= !probe.exists();
    }
    println!("isolated={}", if iso { 1 } else { 0 });
    println!("home={}", home.unwrap_or_default());
    println!("home_exists_and_writable={writable}");
    println!("conf={}", cfg.conf_path.display());
    println!("port={}", cfg.port);
    println!("log_file={}", cfg.log_file.display());
    println!("pid_file={}", cfg.pid_file.display());
    println!("start_script={}", cfg.start_script.display());
    println!("start_script_exists={}", cfg.start_script.exists());
    println!("workspace={}", default_workspace());
    println!("window_title={}", window_title());
    println!("production_port_refused={}", iso);
    println!("service_control_disabled={}", iso && !service_sandbox());
    println!("service_sandbox={}", service_sandbox());
    println!("autostart_disabled={}", iso);
    println!("network_disabled={}", iso);
    println!("real_model_relay={}", crate::real_model_relay_enabled());
    println!("violations={}", errs.len());
    for e in &errs {
        println!("violation={e}");
    }
    if iso && (!writable || !errs.is_empty()) {
        std::process::exit(78);
    }
}

fn usage() {
    println!(
        r#"qwen4ctl —— 本地 Qwen4 大模型服务管理器

用法:
  qwen4ctl                          打开原生桌面控制窗口（纯 Rust GUI，默认）
  qwen4ctl shot --mode <full|region|window> --out <png> [--delay ms] [--restore hwnd]
                                    截图（供 GUI 截图按钮调用；region/window 会弹出选择覆盖层）
  qwen4ctl shortcut                 在 D 盘桌面创建「Qwen4 控制台」快捷方式
  qwen4ctl web [--port 8090] [--no-open]
                                    启动内置网页控制台（可选，默认不再使用）
  qwen4ctl menu                     命令行交互菜单（旧版）
  qwen4ctl start [--context 256k] [--mode balanced] [--silent]
                                    启动服务（默认读取 qwen4ctl.conf）
  qwen4ctl stop                     停止服务（结束监听进程树 + 引擎）
  qwen4ctl restart                  重启服务
  qwen4ctl status                   查看运行状态 / 模型加载状态 / 内存 / 自启
  qwen4ctl logs [--lines N] [--follow]
                                    查看日志（默认最后 40 行；--follow 实时跟踪）
  qwen4ctl config                   查看当前配置
  qwen4ctl autostart <install|remove|status>
                                    管理开机自启（HKCU Run，无需管理员）

配置文件: 默认 exe 同目录 qwen4ctl.conf（可用 QWEN4CTL_CONF 覆盖）
"#
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut cfg = load_config();
    if isolated_enabled() {
        let first = args.get(1).map(|s| s.as_str());
        // isolated-check 自己报告违规；其余命令违规即退出
        if !matches!(first, Some("isolated-check") | Some("help") | Some("-h") | Some("--help")) && !isolation_errors(&cfg).is_empty() {
            isolation_refuse(&cfg);
        }
        // 管理正式服务的命令在隔离模式整体拒绝（函数内部还有同样的防线，供 GUI 路径使用）。
        // 例外：显式打开隔离沙箱（QWEN4CTL_ISOLATED_SERVICE=1）时，start/stop/restart 只对 home 内的夹具服务生效。
        if let Some(cmd) = first {
            let service_cmd = matches!(cmd, "start" | "stop" | "restart");
            if (service_cmd && !service_sandbox()) || matches!(cmd, "autostart" | "shortcut" | "web") {
                eprintln!("隔离候选不管理正式服务，已拒绝命令：{cmd}");
                std::process::exit(78);
            }
        }
    }

    // 受审真模型路径：隔离候选内启动只听回环的转发层，真实密钥只留在本进程内存。
    if real_model_relay_enabled() {
        let key = match load_real_model_key() {
            Ok(k) => k,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(78);
            }
        };
        let home = isolated_home().map(|p| p.to_path_buf()).unwrap_or_default();
        let _ = fs::create_dir_all(home.join("logs"));
        let info = match real_relay::start(key, home.join("logs").join("real-relay.jsonl")) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(78);
            }
        };
        cfg.port = info.port;
        cfg.api_key = info.token;
    }

    let get_flag = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let has_flag = |name: &str| args.iter().any(|a| a == name);

    match args.get(1).map(|s| s.as_str()) {
        None => gui::launch(cfg),
        Some("shot") => {
            let mode = get_flag("--mode").unwrap_or_else(|| "region".to_string());
            let out = get_flag("--out").unwrap_or_else(|| "shot.png".to_string());
            let delay = get_flag("--delay").and_then(|v| v.parse::<u64>().ok()).unwrap_or(350);
            let restore = get_flag("--restore").and_then(|v| v.parse::<isize>().ok()).unwrap_or(0);
            let code = shot::run_cli(&mode, std::path::Path::new(&out), delay, restore);
            std::process::exit(code);
        }
        Some("ocr") => {
            let path = get_flag("--path").unwrap_or_default();
            match shot::ocr(std::path::Path::new(&path)) {
                Some(t) => println!("{t}"),
                None => {
                    eprintln!("（未识别出文字或 OCR 不可用）");
                    std::process::exit(1);
                }
            }
        }
        Some("websearch") => {
            let q = args.get(2..).map(|a| a.join(" ")).unwrap_or_default();
            let cancel = std::sync::atomic::AtomicBool::new(false);
            match websearch::search(&q, &cancel) {
                Ok(text) => println!("{text}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Some("monitor") => {
            let m = monitor::Monitor::new();
            let s = m.sample();
            if has_flag("--json") {
                println!("{{\"ram_total_mib\":{},\"ram_available_mib\":{},\"vram_total_mib\":{},\"vram_used_mib\":{},\"commit_limit_mib\":{},\"commit_available_mib\":{}}}",
                    s.ram_total_mb,s.ram_avail_mb,s.vram_total_mb,s.vram_used_mb,s.commit_total_mb,s.commit_avail_mb);
                return;
            }
            println!(
                "VRAM {}/{} MiB (free {}) | RAM {}/{} MiB (avail {}) | load {}%",
                s.vram_used_mb,
                s.vram_total_mb,
                s.vram_free_mb(),
                s.ram_total_mb.saturating_sub(s.ram_avail_mb),
                s.ram_total_mb,
                s.ram_avail_mb,
                s.mem_load
            );
        }
        Some("shortcut") => cmd_shortcut(),
        Some("selftest") => {
            if !gui::selftest() {
                std::process::exit(1);
            }
        }
        Some("web") => cmd_web(
            &cfg,
            !has_flag("--no-open"),
            get_flag("--port").and_then(|v| v.parse().ok()),
        ),
        Some("menu") => interactive(&cfg),
        Some("start") => {
            // 启停命令失败时退出码为 1（原来总是 0），脚本调用方才能知道结果
            if !cmd_start(&cfg, get_flag("--context"), get_flag("--mode"), has_flag("--silent")) {
                std::process::exit(1);
            }
        }
        Some("stop") => {
            if !cmd_stop(&cfg, false) {
                std::process::exit(1);
            }
        }
        Some("restart") => {
            if !cmd_restart(&cfg, get_flag("--context"), get_flag("--mode"), false) {
                std::process::exit(1);
            }
        }
        Some("status") => print_status(&cfg),
        Some("logs") => {
            let lines = get_flag("--lines")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(40);
            cmd_logs(&cfg, lines, has_flag("--follow"));
        }
        Some("config") => cmd_config(&cfg),
        Some("isolated-check") => isolated_check(&cfg),
        Some("autostart") => cmd_autostart(args.get(2).map(|s| s.as_str()).unwrap_or("status")),
        Some("help") | Some("-h") | Some("--help") => usage(),
        Some(other) => {
            eprintln!("未知命令: {other}\n");
            usage();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("qwen4ctl-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn save_conf_is_atomic_and_keeps_backup() {
        let dir = temp_dir("conf");
        let mut cfg = Config::default_with_conf(dir.join("qwen4ctl.conf"));
        cfg.context = "300k".into();
        save_conf(&cfg).unwrap();
        let old = fs::read_to_string(&cfg.conf_path).unwrap();
        assert!(old.contains("context=300k"));
        cfg.context = "128k".into();
        cfg.expert_cache = 2600;
        save_conf(&cfg).unwrap();
        let now = fs::read_to_string(&cfg.conf_path).unwrap();
        assert!(now.contains("context=128k") && now.contains("expert_cache=2600"));
        assert_eq!(fs::read_to_string(cfg.conf_path.with_extension("conf.bak")).unwrap(), old);
        assert!(!cfg.conf_path.with_extension("conf.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_conf_failure_leaves_old_file_untouched() {
        let dir = temp_dir("conf-fail");
        let mut cfg = Config::default_with_conf(dir.join("qwen4ctl.conf"));
        cfg.context = "300k".into();
        save_conf(&cfg).unwrap();
        let old = fs::read_to_string(&cfg.conf_path).unwrap();
        // 用目录占住临时文件路径，使写入失败；原配置文件必须保持原样。
        fs::create_dir(cfg.conf_path.with_extension("conf.tmp")).unwrap();
        cfg.context = "64k".into();
        assert!(save_conf(&cfg).is_err());
        assert_eq!(fs::read_to_string(&cfg.conf_path).unwrap(), old);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_conf_rejects_newline_injection() {
        let dir = temp_dir("conf-newline");
        let base = Config::default_with_conf(dir.join("qwen4ctl.conf"));
        save_conf(&base).unwrap();
        let old = fs::read_to_string(&base.conf_path).unwrap();
        let mut bad = base.clone();
        bad.api_key = "sk-dummy\nport=1".into();
        assert!(save_conf(&bad).is_err());
        bad = base.clone();
        bad.context = "300k\r\nport=1".into();
        assert!(save_conf(&bad).is_err());
        bad = base.clone();
        bad.mode = "exact\nport=1".into();
        assert!(save_conf(&bad).is_err());
        bad = base.clone();
        bad.effort = "high\nport=1".into();
        assert!(save_conf(&bad).is_err());
        bad = base.clone();
        bad.start_script = PathBuf::from("a\nb.ps1");
        assert!(save_conf(&bad).is_err());
        bad = base.clone();
        bad.log_file = PathBuf::from("logs\r\nserver.log");
        assert!(save_conf(&bad).is_err());
        bad = base.clone();
        bad.pid_file = PathBuf::from("logs/pid\n.txt");
        assert!(save_conf(&bad).is_err());
        assert_eq!(fs::read_to_string(&base.conf_path).unwrap(), old);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_http_post_guard_requires_local_host_and_origin() {
        assert!(web_post_allowed(Some("127.0.0.1:8090"), None));
        assert!(web_post_allowed(Some("localhost"), Some("http://localhost:8090")));
        assert!(web_post_allowed(Some("[::1]:8090"), Some("http://127.0.0.1:8090")));
        assert!(!web_post_allowed(None, None));
        assert!(!web_post_allowed(Some("evil.example"), None));
        assert!(!web_post_allowed(Some("127.0.0.1.evil"), None));
        assert!(!web_post_allowed(Some("localhost:80x"), None));
        assert!(!web_post_allowed(Some("127.0.0.1:8090"), Some("http://evil.example")));
        assert!(!web_post_allowed(Some("127.0.0.1:8090"), Some("null")));
    }

    fn http_post_status(cfg: Config, req: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            if let Ok((s, _)) = listener.accept() {
                handle_http(s, cfg);
            }
        });
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = client.read_to_string(&mut out);
        handle.join().unwrap();
        out
    }

    #[test]
    fn web_console_post_api_returns_403_for_foreign_requests() {
        let cfg = Config::default_with_conf(PathBuf::from("test.conf"));
        let base = "POST /api/unknown HTTP/1.1\r\nContent-Length: 0\r\nConnection: close\r\n";
        let foreign_host = http_post_status(cfg.clone(), &format!("{base}Host: evil.example\r\n\r\n"));
        assert!(foreign_host.starts_with("HTTP/1.1 403"), "{foreign_host}");
        let foreign_origin = http_post_status(
            cfg.clone(),
            &format!("{base}Host: 127.0.0.1:8090\r\nOrigin: http://evil.example\r\n\r\n"),
        );
        assert!(foreign_origin.starts_with("HTTP/1.1 403"), "{foreign_origin}");
        let local = http_post_status(
            cfg,
            &format!("{base}Host: 127.0.0.1:8090\r\nOrigin: http://127.0.0.1:8090\r\n\r\n"),
        );
        assert!(local.starts_with("HTTP/1.1 404"), "{local}");
    }

    #[test]
    fn current_run_state_reads_args_and_rejects_missing() {
        let dir = temp_dir("run-state");
        let start = dir.join("start.ps1");
        fs::write(&start, "").unwrap();
        let mut cfg = Config::default_with_conf(dir.join("qwen4ctl.conf"));
        cfg.start_script = start.clone();
        assert_eq!(current_run_state(&cfg), None);
        let active = r#"{"args":["--max-context","307200","--expert-cache","3684"]}"#;
        fs::write(dir.join("strata-qwen4-serve.active.json"), active).unwrap();
        assert_eq!(current_run_state(&cfg), Some(("300k".to_string(), 3684)));
        fs::write(dir.join("strata-qwen4-serve.active.json"), r#"{"args":["--max-context","999999"]}"#).unwrap();
        assert_eq!(current_run_state(&cfg), None);
        let _ = fs::remove_dir_all(&dir);
    }

    fn serve_once(resp: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(resp.as_bytes());
            }
        });
        port
    }

    fn cfg_for_port(port: u16) -> Config {
        let mut cfg = Config::default_with_conf(PathBuf::from("test.conf"));
        cfg.port = port;
        cfg
    }

    #[test]
    fn verify_generation_rejects_http_200_with_empty_content() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":""}}]}"#;
        let resp: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        );
        let port = serve_once(resp);
        assert!(!verify_generation(&cfg_for_port(port), None));
    }

    #[test]
    fn verify_generation_accepts_nonempty_content() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"OK"}}]}"#;
        let resp: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        );
        let port = serve_once(resp);
        assert!(verify_generation(&cfg_for_port(port), None));
    }

    #[test]
    fn verify_generation_accepts_json_whitespace() {
        let body = r#"{"choices": [{"message": {"role": "assistant", "content" : "OK"}}]}"#;
        let resp: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        );
        let port = serve_once(resp);
        assert!(verify_generation(&cfg_for_port(port), None));
    }
}

/// 隔离模式的边界检查（纯函数，不读真实配置、不联网）。
#[cfg(test)]
mod isolated_tests {
    use super::*;

    fn iso_cfg(home: &Path, port: u16) -> Config {
        Config {
            port,
            api_key: "sk-dummy-isolated-not-a-key".to_string(),
            start_script: home.join("disabled").join("start.ps1"),
            context: "256k".to_string(),
            mode: preflight::KNOWN_MODES[0].to_string(),
            effort: "high".to_string(),
            idle_unload_s: 300,
            vram_reserve_mib: 768,
            auto_vram: true,
            expert_cache: 0,
            log_file: home.join("logs").join("server.log"),
            pid_file: home.join("logs").join("qwen4ctl.pid"),
            conf_path: home.join("qwen4ctl.conf"),
            home: Some(home.to_path_buf()),
        }
    }

    #[test]
    fn path_within_handles_case_prefix_and_parent_escape() {
        let home = Path::new(r"D:\wb\home");
        assert!(path_within(home, Path::new(r"D:\wb\home\qwen4ctl.conf")));
        assert!(path_within(home, Path::new(r"d:\WB\HOME\logs\server.log")), "Windows 路径不区分大小写");
        assert!(!path_within(home, Path::new(r"D:\wb\home2\qwen4ctl.conf")), "同名前缀的兄弟目录不算在内");
        assert!(!path_within(home, Path::new(r"D:\wb\home\..\qwen4ctl.conf")), ".. 逃出 home 必须被识别");
        assert!(!path_within(home, Path::new(r"D:\other\qwen4ctl.conf")));
        assert!(path_within(home, home), "路径约定：home 本身或它的下层都算在内");
        assert!(path_within(home, Path::new(r"D:\wb\HOME")), "只差大小写的同一目录算在内");
    }

    #[test]
    fn isolated_config_refuses_production_port_and_missing_port() {
        let home = Path::new(r"D:\wb\home");
        let errs = isolation_errors(&iso_cfg(home, 18080));
        assert!(errs.iter().any(|e| e.contains("18080")), "{errs:?}");
        let errs = isolation_errors(&iso_cfg(home, 0));
        assert!(errs.iter().any(|e| e.contains("port")), "{errs:?}");
        let errs = isolation_errors(&iso_cfg(home, 51234));
        assert!(errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn isolated_config_refuses_paths_outside_home() {
        let home = Path::new(r"D:\wb\home");
        let mut cfg = iso_cfg(home, 51234);
        cfg.log_file = PathBuf::from(r"D:\other\logs\qwen4ctl-server.log");
        cfg.start_script = PathBuf::from(r"D:\other\strata\start-qwen4-sycl-server.ps1");
        let errs = isolation_errors(&cfg);
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(errs.iter().any(|e| e.starts_with("log_file")), "{errs:?}");
        assert!(errs.iter().any(|e| e.starts_with("start_script")), "{errs:?}");
    }

    #[test]
    fn non_isolated_config_has_no_isolation_errors() {
        // 原程序的行为不变：没有 home 就不做隔离检查
        let mut cfg = Config::default_with_conf(PathBuf::from("x.conf"));
        cfg.home = None;
        cfg.port = 18080;
        cfg.log_file = PathBuf::from(r"D:\other\logs\qwen4ctl-server.log");
        assert!(isolation_errors(&cfg).is_empty());
    }
}
