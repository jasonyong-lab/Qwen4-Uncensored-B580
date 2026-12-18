//! qwen4ctl —— 本地 Qwen4 大模型服务管理器（纯 Rust 原生 GUI + CLI）
//!
//! 功能：原生桌面窗口（默认）/ start / stop / restart / status / logs / config / autostart / shortcut
//! 适配：Windows + Strata SYCL 本地服务（start-qwen4-sycl-server.ps1，公开版默认端口 18080）

mod gui;
mod monitor;
mod recovery;
mod shot;
mod websearch;

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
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
}

impl Config {
    fn default_with_conf(conf_path: PathBuf) -> Self {
        Config {
            port: 18080,
            api_key: String::new(),
            start_script: install_dir().join(r"strata\start-qwen4-sycl-server.ps1"),
            context: "300k".to_string(),
            mode: "exact".to_string(),
            effort: "high".to_string(),
            idle_unload_s: 300,
            vram_reserve_mib: 768,
            auto_vram: true,
            expert_cache: 0,
            log_file: install_dir().join(r"logs\qwen4ctl-server.log"),
            pid_file: install_dir().join(r"logs\qwen4ctl.pid"),
            conf_path,
        }
    }
}

#[cfg(windows)]
mod win_process;

fn install_dir() -> PathBuf {
    std::env::current_exe().expect("missing executable path").parent().unwrap().to_owned()
}

fn find_conf() -> PathBuf {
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
    let conf_path = find_conf();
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

fn http_get_models(cfg: &Config) -> Result<(u16, String), String> {
    let addr = format!("127.0.0.1:{}", cfg.port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        cfg.port, cfg.api_key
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
    match http_get_models(cfg) {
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

/// 找到监听在 cfg.port 的进程 PID
fn port_pid(cfg: &Config) -> Option<u32> {
    let out = run_quiet("netstat", &["-ano", "-p", "tcp"])?;
    let suffix = format!(":{}", cfg.port);
    for line in out.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.len() >= 5 && t[0].eq_ignore_ascii_case("TCP") && t[1].ends_with(&suffix) {
            let listening = t[3].to_ascii_uppercase().contains("LISTEN")
                || t[2].ends_with(":0");
            if listening {
                if let Ok(pid) = t[4].parse::<u32>() {
                    return Some(pid);
                }
            }
        }
    }
    None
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

fn cmd_start(cfg: &Config, context: Option<String>, mode: Option<String>, silent: bool) -> bool {
    cmd_start_inner(cfg, context, mode, silent, None)
}

pub(crate) fn cmd_start_cancellable(cfg: &Config, cancel: &AtomicBool) -> bool {
    cmd_start_inner(cfg, None, None, true, Some(cancel))
}

fn cmd_start_inner(
    cfg: &Config,
    context: Option<String>,
    mode: Option<String>,
    silent: bool,
    cancel: Option<&AtomicBool>,
) -> bool {
    let cancelled = || cancel.map_or(false, |c| c.load(Ordering::SeqCst));
    if matches!(health(cfg), Health::Up { .. }) {
        if !silent {
            println!("服务已在运行（端口 {}）。", cfg.port);
        }
        return true;
    }
    if cancelled() {
        return false;
    }
    if port_pid(cfg).is_some() {
        if !silent {
            eprintln!("端口 {} 仍有残留监听进程，拒绝启动第二个实例。", cfg.port);
        }
        return false;
    }
    let ctx = context.unwrap_or_else(|| cfg.context.clone());
    let md = mode.unwrap_or_else(|| cfg.mode.clone());

    if cfg.api_key.is_empty() { eprintln!("Run setup.ps1 first"); return false; }
    if !cfg.start_script.exists() {
        eprintln!("找不到启动脚本：{}", cfg.start_script.display());
        return false;
    }
    if let Some(dir) = cfg.log_file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Some(dir) = cfg.pid_file.parent() {
        let _ = fs::create_dir_all(dir);
    }

    let out_file = match OpenOptions::new().create(true).append(true).open(&cfg.log_file) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("无法打开日志文件 {}: {e}", cfg.log_file.display());
            return false;
        }
    };
    let err_file = match OpenOptions::new().create(true).append(true).open(&cfg.log_file) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("无法打开日志文件 {}: {e}", cfg.log_file.display());
            return false;
        }
    };

    if !silent {
        println!("启动服务：-Context {ctx} -Mode {md} （端口 {}）...", cfg.port);
    }

    let idle = cfg.idle_unload_s.to_string();
    let mut cmd = Command::new("pwsh");
    cmd.env("QWEN4_LOCAL_KEY", &cfg.api_key).args(["-NoLogo", "-NoProfile", "-ExecutionPolicy",
        "Bypass",
        "-File",
        &cfg.start_script.to_string_lossy(),
        "-Port", &cfg.port.to_string(), "-Context",
        &ctx,
        "-Mode",
        &md,
        "-IdleUnloadSec",
        &idle,
        "-VramReserve",
        &cfg.vram_reserve_mib.to_string(),
        "-AutoVram",
        if cfg.auto_vram { "1" } else { "0" },
    ]);
    let cache_override = cfg.expert_cache.to_string();
    if cfg.expert_cache > 0 {
        cmd.args(["-ExpertCache", &cache_override]);
    }
    cmd.stdin(Stdio::null())
    .stdout(Stdio::from(out_file))
    .stderr(Stdio::from(err_file));
    hidden(&mut cmd);

    match cmd.spawn() {
        Ok(mut child) => {
            let _ = fs::write(&cfg.pid_file, format!("{}\n", child.id()));
            let t0 = Instant::now();
            let mut up = false;
            while t0.elapsed() < Duration::from_secs(60) {
                if cancelled() {
                    // 手动停止优先：取消启动时清理刚拉起的子进程
                    kill_pid_tree(child.id());
                    let _ = child.wait();
                    let _ = cmd_stop(cfg, true);
                    return false;
                }
                thread::sleep(Duration::from_millis(500));
                if matches!(health(cfg), Health::Up { .. }) {
                    up = true;
                    break;
                }
            }
            if up {
                if !silent {
                    println!("服务已启动（{} 秒就绪，后台 PID {}）。", t0.elapsed().as_secs(), child.id());
                    println!("提示：模型在首次请求时才加载；空闲 {} 秒后自动释放内存/显存。", 300);
                }
                true
            } else {
                if !silent {
                    eprintln!("等待服务就绪超时，请查看日志：{}", cfg.log_file.display());
                }
                false
            }
        }
        Err(e) => {
            eprintln!("启动失败：{e}");
            false
        }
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
    // 紧跟在 "content":" 后的第一个字符就是结束引号时，正文为空字符串。
    let content_ok = body
        .split("\"content\":\"")
        .nth(1)
        .map(|s| !s.is_empty() && !s.starts_with('"'))
        .unwrap_or(false);
    status_ok && body.contains("\"choices\"") && content_ok
}

fn cmd_stop(cfg: &Config, silent: bool) -> bool {
    let mut killed = false;
    // Refuse unrelated listeners and stale pid files. Only stop this launcher tree.
    if let Ok(text) = fs::read_to_string(&cfg.pid_file) {
        if let Ok(pid) = text.trim().parse::<u32>() {
            let mut verify = Command::new("powershell.exe");
            verify.env("Q4_SCRIPT", &cfg.start_script).args(["-NoProfile", "-NonInteractive", "-Command",
                &format!(r#"$p=Get-CimInstance Win32_Process -Filter 'ProcessId={pid}'; if ($p.Name -ne 'pwsh.exe' -or !$p.CommandLine -or !$p.CommandLine.Contains($env:Q4_SCRIPT)) {{exit 1}}; exit 0"#)]);
            hidden(&mut verify);
            if verify.status().map(|s|s.success()).unwrap_or(false) {
                kill_pid_tree(pid);
                killed = true;
                let _ = fs::remove_file(&cfg.pid_file);
            }
        }
    }
    // 等待端口释放
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(8) {
        if port_pid(cfg).is_none() && matches!(health(cfg), Health::Down(_)) {
            break;
        }
        thread::sleep(Duration::from_millis(300));
    }
    let down = port_pid(cfg).is_none() && matches!(health(cfg), Health::Down(_));
    if !silent {
        if down && (killed || matches!(health(cfg), Health::Down(_))) {
            println!("服务已停止。");
        } else if down {
            println!("未找到正在运行的服务（端口 {} 无监听）。", cfg.port);
        } else {
            println!("停止失败：端口 {} 仍有进程或服务可访问。", cfg.port);
        }
    }
    down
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

    match autostart_value() {
        Some(v) => println!("开机自启 : 已安装 -> {v}"),
        None => println!("开机自启 : 未安装（执行 qwen4ctl autostart install 安装）"),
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
    println!("  api_key     = [hidden]");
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
            cmd_start(cfg, None, None, true);
            let ok = matches!(health(cfg), Health::Up { .. });
            let msg = if ok { "服务已启动" } else { "启动超时，请查看日志" };
            (
                200,
                json_ct,
                format!("{{\"ok\":{},\"message\":\"{}\"}}", ok, msg),
            )
        }
        ("POST", "/api/stop") => {
            cmd_stop(cfg, true);
            (
                200,
                json_ct,
                "{\"ok\":true,\"message\":\"服务已停止\"}".to_string(),
            )
        }
        ("POST", "/api/restart") => {
            cmd_stop(cfg, true);
            cmd_start(cfg, None, None, true);
            let ok = matches!(health(cfg), Health::Up { .. });
            let msg = if ok { "服务已重启" } else { "重启超时，请查看日志" };
            (
                200,
                json_ct,
                format!("{{\"ok\":{},\"message\":\"{}\"}}", ok, msg),
            )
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
    for l in head.split("\r\n") {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                clen = v.trim().parse().unwrap_or(0);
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

    let (code, ctype, resp) = route(method, path, query, &body, &cfg);
    let reason = match code {
        200 => "OK",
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

/// 在 D 盘桌面创建带 Qwen 图标的快捷方式
fn cmd_shortcut() {
    let exe = env::current_exe().unwrap_or_else(|_| install_dir().join(r"qwen4ctl.exe"));
    let exe_dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| install_dir());
    let ico = exe_dir.join("qwen4ctl.ico");
    let desktop = PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default()).join("Desktop");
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
  qwen4ctl start [--context 256k] [--mode exact] [--silent]
                                    启动服务（默认读取 qwen4ctl.conf）
  qwen4ctl stop                     停止服务（结束监听进程树 + 引擎）
  qwen4ctl restart                  重启服务
  qwen4ctl status                   查看运行状态 / 模型加载状态 / 内存 / 自启
  qwen4ctl logs [--lines N] [--follow]
                                    查看日志（默认最后 40 行；--follow 实时跟踪）
  qwen4ctl config                   查看当前配置
  qwen4ctl autostart <install|remove|status>
                                    管理开机自启（HKCU Run，无需管理员）

配置文件: exe 同目录 qwen4ctl.conf
"#
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let cfg = load_config();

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
            cmd_start(
                &cfg,
                get_flag("--context"),
                get_flag("--mode"),
                has_flag("--silent"),
            );
        }
        Some("stop") => {
            cmd_stop(&cfg, false);
        }
        Some("restart") => {
            if cmd_stop(&cfg, false) {
                cmd_start(&cfg, get_flag("--context"), get_flag("--mode"), false);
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
}
