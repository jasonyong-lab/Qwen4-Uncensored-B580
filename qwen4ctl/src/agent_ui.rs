//! P4/P5：只读分析与 Agent 会话的 GUI 状态机与绘制。
//!
//! 普通聊天路径在 gui.rs 中保持不变；这里只处理 `agent_mode != Chat` 的会话：
//! 显式项目校验、隔离 ACP 子进程、权限预览/批准/拒绝、单文件写入核对、固定测试与撤销。

use super::*;
use crate::agent::WriteState;

pub(super) fn default_permission(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Chat => "",
        AgentMode::ReadOnly => "readonly",
        AgentMode::Agent => "ask-edit",
    }
}

fn permission_text(mode: AgentMode, key: &str) -> String {
    match mode {
        AgentMode::Chat => "普通聊天（不启动 CLI）".into(),
        AgentMode::ReadOnly => "只读：允许 read/glob/grep；写入、终端、外部目录与敏感文件拒绝".into(),
        AgentMode::Agent => format!("受控写入（{key}）：单文件 edit 逐次授权；write、终端与外部目录拒绝"),
    }
}

fn agent_event_max_tools() -> u32 {
    std::env::var("QWEN4CTL_AGENT_MAX_TOOLS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|v| v.clamp(1, 100))
        .unwrap_or(12)
}

fn agent_event_max_secs() -> u64 {
    std::env::var("QWEN4CTL_AGENT_MAX_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.clamp(1, 600))
        .unwrap_or(120)
}

impl GuiApp {
    pub(super) fn agent_meta(&self) -> AgentMeta {
        AgentMeta {
            mode: self.agent_mode,
            session_id: self.agent_session_id.clone(),
            backend: self.agent_backend.clone(),
            model: self.agent_model.clone(),
            permission: self.agent_permission.clone(),
            last_status: self.agent_status.clone(),
        }
    }

    fn agent_record_rejected(&mut self, mut prop: WriteProposal, note: &str) {
        prop.state = WriteState::Rejected;
        prop.note = note.to_string();
        self.agent_writes.push(prop);
    }

    fn agent_clear_runtime(&mut self) {
        self.agent_ready = false;
        self.agent_starting = false;
        self.agent_busy = false;
        self.agent_pending_prompt = None;
        self.agent_pending_perm = None;
        self.agent_perm_deadline = None;
        self.agent_tools.clear();
        self.agent_error.clear();
        self.agent_usage.clear();
        self.agent_last_stop.clear();
        self.agent_turn_started = None;
        self.agent_test_confirm = false;
        self.agent_test_spec = None;
        self.agent_test_result = None;
    }

    /// 离开会话/新建时清理运行期状态（关闭 CLI、撤销未决授权、清空工具日志与写历史）。
    pub(super) fn agent_reset_runtime(&mut self) {
        let pending = self.agent_pending_perm.take();
        if let Some(mut h) = self.agent_handle.take() {
            if let Some(p) = &pending {
                h.permission(p.request_id.clone(), false);
            }
            if self.agent_busy {
                h.cancel(self.agent_run_id);
            }
            h.close();
        }
        if let Some(p) = pending {
            self.agent_record_rejected(p.proposal, "切换/离开会话：未决授权失效");
        }
        self.agent_writes.clear();
        self.agent_clear_runtime();
        self.agent_show_tools = false;
        self.agent_stream_reasoning = false;
    }

    /// 切换会话/新建时强制关闭旧 Agent 会话并让未决授权失效。
    pub(super) fn agent_abort(&mut self, note: &str) {
        let pending = self.agent_pending_perm.take();
        if let Some(mut h) = self.agent_handle.take() {
            if let Some(p) = &pending {
                h.permission(p.request_id.clone(), false);
            }
            if self.agent_busy {
                h.cancel(self.agent_run_id);
            }
            h.close();
        }
        if let Some(p) = pending {
            self.agent_record_rejected(p.proposal, note);
        }
        self.agent_ready = false;
        self.agent_starting = false;
        self.agent_busy = false;
        self.agent_pending_prompt = None;
        self.agent_perm_deadline = None;
        self.agent_turn_started = None;
        self.agent_last_stop = "aborted".into();
        self.agent_status = note.to_string();
    }

    /// 窗口关闭/退出：先在 GUI 侧撤销未决授权并取消任务，再关闭并回收子进程。
    pub(super) fn agent_shutdown_for_exit(&mut self) {
        let pending = self.agent_pending_perm.take();
        if let Some(mut h) = self.agent_handle.take() {
            if let Some(p) = &pending {
                h.permission(p.request_id.clone(), false);
            }
            if self.agent_busy {
                h.cancel(self.agent_run_id);
            }
            h.close();
        }
        if let Some(p) = pending {
            self.agent_record_rejected(p.proposal, "窗口关闭：未决授权失效");
        }
        if self.agent_mode != AgentMode::Chat {
            self.agent_ready = false;
            self.agent_starting = false;
            self.agent_busy = false;
            self.agent_perm_deadline = None;
            self.agent_status = "窗口关闭，会话已结束".into();
        }
    }

    pub(super) fn agent_set_mode(&mut self, mode: AgentMode) {
        if mode == self.agent_mode {
            return;
        }
        if self.agent_handle.is_some() || self.agent_pending_perm.is_some() || self.agent_busy || self.agent_starting {
            self.agent_abort("切换模式：旧会话已关闭，未决授权失效");
        }
        self.agent_mode = mode;
        self.agent_session_id.clear();
        self.agent_backend.clear();
        self.agent_permission = default_permission(mode).to_string();
        self.agent_init_note.clear();
        self.agent_error.clear();
        self.agent_usage.clear();
        self.agent_last_stop.clear();
        self.agent_tools.clear();
        self.agent_test_confirm = false;
        self.agent_test_spec = None;
        self.agent_test_result = None;
        if mode == AgentMode::Chat {
            self.agent_status.clear();
            self.agent_project.clear();
            self.agent_project_input.clear();
        } else if self.agent_project.is_empty() {
            self.agent_status = "请先显式选择有效项目".into();
        } else {
            self.agent_status = "项目已校验，未启动".into();
        }
        self.save_chat();
        self.toast(&format!("已切换到{}模式", mode.label()), false);
    }

    pub(super) fn agent_clear_project(&mut self) {
        if self.agent_handle.is_some() || self.agent_pending_perm.is_some() || self.agent_busy || self.agent_starting {
            self.agent_abort("清除项目：旧会话已关闭，未决授权失效");
        }
        self.agent_project.clear();
        self.agent_project_input.clear();
        self.agent_session_id.clear();
        self.agent_backend.clear();
        self.agent_tools.clear();
        self.agent_error.clear();
        self.agent_usage.clear();
        self.agent_last_stop.clear();
        self.agent_init_note.clear();
        self.agent_test_confirm = false;
        self.agent_test_spec = None;
        self.agent_test_result = None;
        self.agent_status = if self.agent_mode == AgentMode::Chat {
            String::new()
        } else {
            "请先显式选择有效项目".into()
        };
        self.save_chat();
    }

    /// 显式设置并校验项目。切换成功会关闭旧 CLI 并使未决授权失效；失败时保留原项目。
    pub(super) fn agent_set_project(&mut self, raw: &str) {
        let raw = raw.trim().trim_matches('"').to_string();
        if raw.is_empty() {
            self.agent_clear_project();
            return;
        }
        match agent::audit_project(Path::new(&raw)) {
            Ok(canon) => {
                let cstr = canon.to_string_lossy().to_string();
                let changed = self.agent_project != cstr;
                if changed
                    && (self.agent_handle.is_some()
                        || self.agent_pending_perm.is_some()
                        || self.agent_busy
                        || self.agent_starting)
                {
                    self.agent_abort("切换项目：旧会话已关闭，未决授权失效");
                }
                if changed {
                    self.agent_session_id.clear();
                    self.agent_backend.clear();
                    self.agent_tools.clear();
                    self.agent_error.clear();
                    self.agent_usage.clear();
                    self.agent_last_stop.clear();
                    self.agent_init_note.clear();
                    self.agent_test_confirm = false;
                    self.agent_test_spec = None;
                    self.agent_test_result = None;
                }
                self.agent_project = cstr.clone();
                self.agent_project_input = cstr;
                if self.agent_mode == AgentMode::Chat {
                    self.workspace = self.agent_project.clone();
                    self.refresh_ws_files();
                }
                self.agent_status = "项目已校验，未启动".into();
                self.save_chat();
                self.toast("已选择项目并通过校验", false);
            }
            Err(e) => {
                let msg = format!("项目校验未通过：{e}");
                self.agent_init_note = msg.clone();
                self.toast(&msg, true);
            }
        }
    }

    fn agent_fail_pending_prompt(&mut self, message: &str) {
        self.agent_pending_prompt = None;
        self.agent_busy = false;
        self.agent_starting = false;
        if let Some(last) = self.chat_msgs.last_mut() {
            if !last.is_user && last.text.trim().is_empty() {
                last.error = true;
                last.text = message.to_string();
                last.sync_alt();
                last.rev += 1;
            }
        }
        self.agent_error = message.to_string();
        self.agent_status = "发送失败".into();
        self.save_chat();
    }

    /// 启动独立 OpenCode CLI/ACP 子进程；仅使用隔离 home、专用假/本地凭据和显式项目。
    fn agent_spawn(&mut self) -> bool {
        if self.agent_mode == AgentMode::Chat {
            return false;
        }
        if self.agent_project.trim().is_empty() {
            self.agent_status = "请先显式选择有效项目".into();
            self.agent_error = self.agent_status.clone();
            return false;
        }
        let project = match agent::audit_project(Path::new(&self.agent_project)) {
            Ok(p) => p,
            Err(e) => {
                self.agent_error = format!("项目校验失败：{e}");
                self.agent_status = "项目校验失败，请重新选择".into();
                return false;
            }
        };
        self.agent_project = project.to_string_lossy().to_string();
        self.agent_project_input = self.agent_project.clone();
        let Some(bin) = agent::resolve_opencode_bin() else {
            self.agent_error = "未找到 OpenCode CLI；可用 QWEN4CTL_OPENCODE_BIN 指定绝对路径".into();
            self.agent_status = "CLI 未找到".into();
            return false;
        };
        let Some((port, key)) = self.status.as_ref().map(|s| (s.port, s.api_key.clone())) else {
            self.agent_error = "本地服务配置尚未就绪，无法连接本地模型".into();
            self.agent_status = "服务未就绪".into();
            return false;
        };
        if port == 0 {
            self.agent_error = "本地服务端口无效".into();
            self.agent_status = "服务未就绪".into();
            return false;
        }
        let base_url = format!("http://127.0.0.1:{port}/v1");
        if let Err(e) = agent::write_isolated_config(&self.agent_home_root, &base_url, &self.agent_model, self.agent_mode) {
            self.agent_error = format!("写入隔离配置失败：{e}");
            self.agent_status = "隔离配置失败".into();
            return false;
        }
        if let Some(mut old) = self.agent_handle.take() {
            old.close();
        }
        let cfg = agent::AgentConfig {
            bin: bin.clone(),
            home_root: self.agent_home_root.clone(),
            model: self.agent_model.clone(),
            max_tools: agent_event_max_tools(),
            max_secs: agent_event_max_secs(),
            extra_env: vec![(agent::AGENT_KEY_ENV.to_string(), key)],
        };
        let restore = if self.agent_session_id.trim().is_empty() {
            None
        } else {
            Some(self.agent_session_id.clone())
        };
        match AgentHandle::spawn(cfg, project, restore) {
            Ok(h) => {
                self.agent_handle = Some(h);
                self.agent_starting = true;
                self.agent_ready = false;
                self.agent_error.clear();
                self.agent_backend = bin.to_string_lossy().to_string();
                self.agent_status = "正在启动 OpenCode CLI…".into();
                self.agent_init_note.clear();
                true
            }
            Err(e) => {
                self.agent_error = format!("启动 OpenCode CLI 失败：{e}");
                self.agent_status = "CLI 启动失败".into();
                false
            }
        }
    }

    pub(super) fn agent_send(&mut self) -> bool {
        if self.agent_mode == AgentMode::Chat {
            return false;
        }
        let text = self.chat_input.trim().to_string();
        if text.is_empty() {
            return false;
        }
        if self.agent_busy || self.agent_starting {
            self.toast("当前 Agent 轮次尚未结束，请先停止或等待完成", true);
            return false;
        }
        if self.agent_project.trim().is_empty() {
            self.agent_status = "请先显式选择有效项目".into();
            self.toast("只读/Agent 必须显式选择有效项目，不会回落到部署目录", true);
            return false;
        }
        // 发送前复核项目：任何新出现的重解析点/未审配置都让本次发送失败，不静默继续
        match agent::audit_project(Path::new(&self.agent_project)) {
            Ok(p) if p.to_string_lossy() == self.agent_project.as_str() => {}
            Ok(p) => {
                self.agent_project = p.to_string_lossy().to_string();
                self.agent_project_input = self.agent_project.clone();
                self.agent_abort("项目解析结果发生变化：旧会话已关闭");
                self.agent_error = "项目路径在发送前发生变化，请重新确认项目".into();
                self.agent_status = "项目已变化，请重新选择".into();
                return false;
            }
            Err(e) => {
                self.agent_abort("项目复核失败：旧会话已关闭，未决授权失效");
                self.agent_error = format!("项目复核失败：{e}");
                self.agent_status = "项目复核失败，请重新选择".into();
                return false;
            }
        }
        if self.chat_title == "新对话" || self.chat_title.trim().is_empty() {
            let t: String = text.chars().take(18).collect::<String>().replace(['\n', '\r'], " ");
            self.chat_title = if t.trim().is_empty() { "新对话".to_string() } else { t.trim().to_string() };
        }
        self.chat_msgs.push(ChatMsg::user(text.clone(), vec![]));
        self.chat_msgs.push(ChatMsg::assistant());
        self.chat_input.clear();
        self.agent_error.clear();
        self.agent_last_stop.clear();
        self.agent_init_note.clear();
        self.agent_turn_started = Some(Instant::now());
        self.agent_run_id = self.agent_run_id.wrapping_add(1);
        let run_id = self.agent_run_id;
        self.jump_bottom();
        self.save_chat();
        if self.agent_handle.is_some() && self.agent_ready && !self.agent_starting {
            if let Some(h) = &self.agent_handle {
                h.prompt(run_id, text);
            }
            self.agent_busy = true;
            self.agent_status = "运行中…".into();
        } else {
            self.agent_pending_prompt = Some((run_id, text));
            if self.agent_spawn() {
                self.agent_status = "正在启动 CLI，准备发送…".into();
            } else {
                let msg = if self.agent_error.is_empty() { "无法启动 Agent 会话".into() } else { self.agent_error.clone() };
                self.agent_fail_pending_prompt(&msg);
            }
        }
        true
    }

    fn agent_stop_reject_note(&mut self, note: &str) {
        let pending = self.agent_pending_perm.take();
        if let Some(p) = pending {
            if let Some(h) = &self.agent_handle {
                h.permission(p.request_id.clone(), false);
            }
            self.agent_perm_deadline = None;
            self.agent_record_rejected(p.proposal, note);
        }
    }

    pub(super) fn agent_reject_pending(&mut self, note: &str) {
        let had = self.agent_pending_perm.is_some();
        self.agent_stop_reject_note(note);
        if had {
            self.agent_status = note.to_string();
        }
    }

    /// 停止按钮：先撤销未决授权，再发送 session/cancel；迟到事件按 run_id 忽略。
    pub(super) fn agent_stop(&mut self) {
        self.agent_stop_reject_note("用户停止：未决授权失效");
        if self.agent_busy {
            if let Some(h) = &self.agent_handle {
                h.cancel(self.agent_run_id);
            }
            self.agent_status = "正在停止…".into();
        } else if self.agent_pending_perm.is_none() {
            self.agent_status = if self.agent_ready { "空闲".into() } else { "未启动".into() };
        }
        self.agent_perm_deadline = None;
    }

    /// 批准前再次校验模式、轮次、项目、路径与基线哈希；任何变化都让授权失效并拒绝。
    pub(super) fn agent_approve_pending(&mut self) {
        let Some(p) = self.agent_pending_perm.clone() else { return };
        if self.agent_mode != AgentMode::Agent {
            self.agent_reject_pending("当前模式禁止写入，授权失效");
            return;
        }
        if !self.agent_busy || p.run_id != self.agent_run_id {
            self.agent_reject_pending("会话轮次已变化，授权失效");
            return;
        }
        let project_ok = agent::audit_project(Path::new(&self.agent_project))
            .map(|c| c == p.proposal.project)
            .unwrap_or(false);
        if !project_ok {
            self.agent_reject_pending("项目已变化，授权失效");
            return;
        }
        if let Err(e) = agent::verify_proposal_base(&p.proposal, self.agent_mode) {
            self.agent_reject_pending(&format!("批准前复核失败：{e}"));
            return;
        }
        let mut prop = p.proposal.clone();
        let backup_dir = self.agent_home_root.join("backups");
        if let Err(e) = agent::save_backup(&mut prop, &backup_dir) {
            self.agent_reject_pending(&format!("无法保存原始备份：{e}"));
            return;
        }
        let still = self
            .agent_pending_perm
            .as_ref()
            .map(|x| x.request_id == p.request_id && x.tool_call_id == p.tool_call_id && x.run_id == p.run_id)
            .unwrap_or(false);
        if !still {
            return;
        }
        self.agent_pending_perm = None;
        self.agent_perm_deadline = None;
        if let Some(h) = &self.agent_handle {
            h.permission(p.request_id.clone(), true);
        }
        self.agent_writes.push(prop);
        self.agent_status = "已批准单文件修改，等待 CLI 写入并核对…".into();
        self.save_chat();
    }

    fn agent_immediate_reject(&mut self, request_id: serde_json::Value, note: &str) {
        if let Some(h) = &self.agent_handle {
            h.permission(request_id, false);
        }
        self.agent_status = format!("已拒绝：{note}");
        self.agent_error = format!("权限请求已拒绝：{note}");
    }

    fn agent_on_permission(
        &mut self,
        run_id: u64,
        request_id: serde_json::Value,
        tool_call_id: String,
        tool_name: String,
        tool_kind: String,
        title: String,
        locations: Vec<String>,
        raw_input: Option<serde_json::Value>,
        diffs: Vec<agent::DiffPreview>,
    ) {
        if self.agent_pending_perm.is_some() {
            self.agent_reject_pending("新的权限请求到达，旧授权失效");
        }
        if !self.agent_busy || run_id != self.agent_run_id {
            self.agent_immediate_reject(request_id, "轮次已变化");
            return;
        }
        if self.agent_mode != AgentMode::Agent {
            self.agent_immediate_reject(request_id, "当前为只读/聊天模式，禁止写入");
            return;
        }
        if self.agent_project.trim().is_empty() {
            self.agent_immediate_reject(request_id, "尚未选择有效项目");
            return;
        }
        if !tool_name.eq_ignore_ascii_case("edit") {
            self.agent_immediate_reject(request_id, "首版仅支持 edit 单文件修改");
            return;
        }
        if diffs.is_empty() {
            self.agent_immediate_reject(request_id, "权限请求没有可审查的单文件差异");
            return;
        }
        let project = PathBuf::from(&self.agent_project);
        match agent::build_write_proposal(&project, &tool_name, &title, &diffs, &tool_call_id) {
            Ok(prop) => {
                self.agent_pending_perm = Some(AgentPendingPerm {
                    run_id,
                    request_id,
                    tool_call_id,
                    tool_name,
                    tool_kind,
                    title,
                    locations,
                    raw_input,
                    proposal: prop.clone(),
                    received_at: Instant::now(),
                });
                self.agent_perm_deadline = Some(Instant::now() + self.agent_perm_timeout);
                self.agent_status = format!("等待授权：{}（{}）", prop.rel, prop.intent);
                self.save_chat();
            }
            Err(e) => {
                self.agent_immediate_reject(request_id, &e);
            }
        }
    }

    fn agent_settle_open_writes(&mut self, tool_failed: bool) {
        let mut settled: Vec<String> = Vec::new();
        for w in self.agent_writes.iter_mut() {
            if w.state == WriteState::Pending {
                let st = agent::settle_write_after_tool(w, tool_failed);
                settled.push(format!("{}：{}", w.rel, st.label()));
            }
        }
        if !settled.is_empty() {
            self.agent_status = format!("写入核对：{}", settled.join("；"));
            self.save_chat();
        }
    }

    pub(super) fn agent_on_tool_update(&mut self, update: &agent::ToolUpdate) {
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        if let Some(t) = self.agent_tools.iter_mut().find(|t| t.id == update.id) {
            t.merge(update.clone(), now_ms);
        } else {
            let mut t = agent::ToolView { id: update.id.clone(), ..Default::default() };
            t.merge(update.clone(), now_ms);
            self.agent_tools.push(t);
        }
        if let Some(st) = update.status.as_deref() {
            if st == "completed" || st == "failed" {
                let failed = st == "failed";
                let mut settled: Option<String> = None;
                for w in self.agent_writes.iter_mut() {
                    if w.state == WriteState::Pending && w.tool_call_id == update.id {
                        let state = agent::settle_write_after_tool(w, failed);
                        settled = Some(format!("写入核对：{} · {}", state.label(), w.note));
                        break;
                    }
                }
                if let Some(note) = settled {
                    self.agent_status = note;
                    self.save_chat();
                }
            }
        }
    }

    fn agent_on_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Init { session_id, restored, reset_reason, agent_version: _, backend, model } => {
                self.agent_session_id = session_id;
                self.agent_backend = backend;
                self.agent_model = model;
                self.agent_ready = true;
                self.agent_starting = false;
                self.agent_error.clear();
                if let Some(r) = reset_reason {
                    self.agent_init_note = r;
                    self.agent_status = "已就绪（旧会话不可续接，已新建）".into();
                } else {
                    self.agent_init_note = if restored { "已恢复上次后端会话".into() } else { String::new() };
                    self.agent_status = if restored { "已就绪（已恢复后端会话）".into() } else { "已就绪".into() };
                }
                if let Some((run_id, text)) = self.agent_pending_prompt.take() {
                    if let Some(h) = &self.agent_handle {
                        h.prompt(run_id, text);
                    }
                    self.agent_busy = true;
                    self.agent_status = "运行中…".into();
                    self.agent_turn_started = Some(Instant::now());
                }
                self.save_chat();
            }
            AgentEvent::InitError(msg) => {
                self.agent_starting = false;
                self.agent_ready = false;
                self.agent_error = format!("CLI 初始化失败：{msg}");
                self.agent_status = "启动失败".into();
                if self.agent_pending_prompt.take().is_some() {
                    self.agent_fail_pending_prompt(&self.agent_error.clone());
                }
                if let Some(mut h) = self.agent_handle.take() {
                    h.close();
                }
                self.save_chat();
            }
            AgentEvent::TurnStarted { run_id } => {
                if run_id == self.agent_run_id {
                    self.agent_busy = true;
                    self.agent_status = "运行中…".into();
                    if self.agent_turn_started.is_none() {
                        self.agent_turn_started = Some(Instant::now());
                    }
                }
            }
            AgentEvent::Delta { run_id, text, reasoning } => {
                if run_id != self.agent_run_id {
                    return;
                }
                if let Some(last) = self.chat_msgs.last_mut() {
                    if !last.is_user {
                        if reasoning {
                            last.reasoning.push_str(&text);
                        } else {
                            last.text.push_str(&text);
                        }
                        last.rev += 1;
                    }
                }
            }
            AgentEvent::Tool { run_id, update } => {
                if run_id == self.agent_run_id {
                    self.agent_on_tool_update(&update);
                }
            }
            AgentEvent::PermissionRequest {
                run_id,
                request_id,
                tool_call_id,
                tool_name,
                tool_kind,
                title,
                locations,
                raw_input,
                diffs,
            } => {
                self.agent_on_permission(run_id, request_id, tool_call_id, tool_name, tool_kind, title, locations, raw_input, diffs);
            }
            AgentEvent::Usage { run_id, used, size, .. } => {
                if run_id == self.agent_run_id && size > 0 {
                    self.agent_usage = format!("上下文 {used}/{size} tokens");
                }
            }
            AgentEvent::TurnDone { run_id, stop_reason, input_tokens, output_tokens, total_tokens, duration_ms: _, limit_hit } => {
                if run_id != self.agent_run_id {
                    return;
                }
                self.agent_busy = false;
                self.agent_turn_started = None;
                if self.agent_pending_perm.is_some() {
                    self.agent_reject_pending("轮次结束：未决授权失效");
                }
                self.agent_settle_open_writes(false);
                self.agent_last_stop = stop_reason.clone();
                self.agent_usage = format!("输入 {input_tokens} / 输出 {output_tokens} / 合计 {total_tokens} tokens");
                let write_failed = self.agent_writes.iter().any(|w| w.state == WriteState::Failed);
                self.agent_status = if limit_hit || stop_reason == "limit_exceeded" {
                    "已停止：超过工具步数或时间上限，本轮取消".into()
                } else {
                    match stop_reason.as_str() {
                        "end_turn" => if write_failed { "完成：写入失败/文件未修改".into() } else { "完成".into() },
                        "cancelled" => "已取消".into(),
                        other => format!("已结束（{other}）"),
                    }
                };
                if let Some(last) = self.chat_msgs.last_mut() {
                    if !last.is_user {
                        let cancelled = stop_reason == "cancelled" || limit_hit;
                        last.stats = Some(ChatStats {
                            cancelled,
                            end: if cancelled { TurnEnd::Cancelled } else { TurnEnd::Completed },
                            prompt_tokens: input_tokens as u32,
                            completion_tokens: output_tokens as u32,
                            ..Default::default()
                        });
                        last.sync_alt();
                        last.rev += 1;
                    }
                }
                self.save_chat();
            }
            AgentEvent::TurnError { run_id, message } => {
                if run_id != 0 && run_id != self.agent_run_id {
                    return;
                }
                self.agent_busy = false;
                self.agent_turn_started = None;
                if self.agent_pending_perm.is_some() {
                    self.agent_reject_pending("轮次错误：未决授权失效");
                }
                self.agent_settle_open_writes(true);
                self.agent_error = message.clone();
                self.agent_status = "运行错误".into();
                if let Some(last) = self.chat_msgs.last_mut() {
                    if !last.is_user && last.text.trim().is_empty() {
                        last.error = true;
                        last.text = format!("Agent 运行错误：{message}");
                        last.sync_alt();
                        last.rev += 1;
                    }
                }
                self.save_chat();
            }
            AgentEvent::Exited { message } => {
                if let Some(mut h) = self.agent_handle.take() {
                    h.close();
                }
                self.agent_ready = false;
                self.agent_starting = false;
                self.agent_busy = false;
                self.agent_turn_started = None;
                if self.agent_pending_perm.is_some() {
                    self.agent_reject_pending("CLI 退出：未决授权失效");
                }
                self.agent_settle_open_writes(true);
                self.agent_status = format!("CLI 已退出（{message}）");
                self.save_chat();
            }
            AgentEvent::Warning { run_id, message } => {
                if run_id == self.agent_run_id {
                    self.agent_init_note = message;
                }
            }
        }
    }

    /// 每帧调用：消费 Agent 子进程事件、处理授权超时、必要时请求重绘。
    pub(super) fn agent_poll(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(h) = &self.agent_handle {
            while let Ok(ev) = h.ev_rx.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            self.agent_on_event(ev);
        }
        if let Some(dl) = self.agent_perm_deadline {
            if Instant::now() >= dl {
                self.agent_reject_pending("授权超时：未批准，授权失效");
            }
        }
        if self.agent_busy || self.agent_starting || self.agent_pending_perm.is_some() || self.agent_handle.is_some() {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }

    pub(super) fn agent_undo_write(&mut self, idx: usize) {
        if idx >= self.agent_writes.len() {
            return;
        }
        let result = agent::undo_write(&mut self.agent_writes[idx]);
        let rel = self.agent_writes[idx].rel.clone();
        let state_label = self.agent_writes[idx].state.label();
        let has_conflict = !self.agent_writes[idx].conflict_text.is_empty();
        match result {
            Ok(()) => {
                self.agent_status = format!("已撤销 {rel}：{state_label}");
                self.toast(&format!("已撤销对 {rel} 的写入并核对原始哈希"), false);
            }
            Err(e) => {
                self.agent_status = format!("撤销未执行（{rel}）：{e}");
                self.toast(&format!("{e}{}", if has_conflict { "（已保留原备份与当前版本两份）" } else { "" }), true);
            }
        }
        self.save_chat();
    }

    pub(super) fn agent_open_test_confirm(&mut self) {
        if self.agent_mode != AgentMode::Agent {
            self.toast("固定测试仅在 Agent 模式下可用", true);
            return;
        }
        if self.agent_project.trim().is_empty() {
            self.toast("请先显式选择有效项目", true);
            return;
        }
        match agent::build_fixed_test(Path::new(&self.agent_project)) {
            Ok(spec) => {
                self.agent_test_spec = Some(spec);
                self.agent_test_confirm = true;
                self.agent_test_result = None;
                self.agent_status = "等待确认固定测试".into();
            }
            Err(e) => {
                self.agent_test_confirm = false;
                self.agent_test_spec = None;
                self.toast(&format!("固定测试不可用：{e}"), true);
            }
        }
    }

    pub(super) fn agent_run_test(&mut self) {
        let Some(spec) = self.agent_test_spec.clone() else { return };
        self.agent_test_confirm = false;
        match agent::build_fixed_test(Path::new(&self.agent_project)) {
            Ok(fresh) if fresh.cwd == spec.cwd && fresh.program == spec.program && fresh.args == spec.args => {
                let res = agent::run_fixed_test(&fresh);
                self.agent_status = if res.ok {
                    "固定测试通过".into()
                } else if res.timed_out {
                    "固定测试超时，已终止".into()
                } else {
                    format!("固定测试未通过（退出码 {:?}）", res.exit_code)
                };
                self.agent_test_spec = Some(fresh);
                self.agent_test_result = Some(res);
                self.save_chat();
            }
            Ok(_) => {
                self.agent_status = "固定测试规格在确认前发生变化，已取消".into();
                self.agent_test_spec = None;
                self.toast("固定测试规格已变化，已取消", true);
            }
            Err(e) => {
                self.agent_status = format!("固定测试不可用：{e}");
                self.agent_test_spec = None;
                self.toast(&format!("固定测试不可用：{e}"), true);
            }
        }
    }

    pub(super) fn agent_test_cancel(&mut self) {
        self.agent_test_confirm = false;
        self.agent_test_spec = None;
        self.agent_status = "已取消固定测试授权".into();
    }

    /// 绘制只读分析 / Agent 会话页面（聊天模式不进入此函数）。
    pub(super) fn draw_agent(&mut self, ui: &mut egui::Ui, up: bool) {
        let full_w = ui.available_width();
        let col_w = full_w.min(900.0);
        let pad_x = ((full_w - col_w) / 2.0).max(0.0);

        let mode = self.agent_mode;
        let project = self.agent_project.clone();
        let mut project_input = self.agent_project_input.clone();
        let mut prompt_input = self.chat_input.clone();
        let status = self.agent_status.clone();
        let backend = self.agent_backend.clone();
        let model = self.agent_model.clone();
        let permission = self.agent_permission.clone();
        let init_note = self.agent_init_note.clone();
        let error = self.agent_error.clone();
        let usage = self.agent_usage.clone();
        let last_stop = self.agent_last_stop.clone();
        let ready = self.agent_ready;
        let starting = self.agent_starting;
        let busy = self.agent_busy;
        let show_tools = self.agent_show_tools;
        let tools = self.agent_tools.clone();
        let writes = self.agent_writes.clone();
        let msgs = self.chat_msgs.clone();
        let pending = self.agent_pending_perm.clone();
        let perm_left = self
            .agent_perm_deadline
            .map(|d| d.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0);
        let test_confirm = self.agent_test_confirm;
        let test_spec = self.agent_test_spec.clone();
        let test_result = self.agent_test_result.clone();
        let stream_reasoning = self.agent_stream_reasoning;
        let title = self.chat_title.clone();

        let mut act_pick = false;
        let mut act_use = false;
        let mut act_clear = false;
        let mut act_spawn = false;
        let mut act_send = false;
        let mut act_stop = false;
        let mut act_approve = false;
        let mut act_reject = false;
        let mut act_undo: Option<usize> = None;
        let mut act_toggle_tool: Option<usize> = None;
        let mut act_toggle_tools = false;
        let mut act_test_open = false;
        let mut act_test_run = false;
        let mut act_test_cancel = false;
        let mut act_chat = false;
        let mut act_copy: Option<String> = None;

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                if pad_x > 0.0 {
                    ui.add_space(pad_x);
                }
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    // 顶部：模式/项目/模型/权限/阶段
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("{} · {}", mode.label(), title)).size(18.0).color(TEXT).family(bold()));
                        ui.add_space(8.0);
                        let mode_col = match mode {
                            AgentMode::ReadOnly => ACCENT_HOVER,
                            AgentMode::Agent => WARN,
                            AgentMode::Chat => MUTED,
                        };
                        ui.label(RichText::new(format!("模式：{}", mode.label())).size(12.5).color(mode_col));
                        ui.label(RichText::new(format!("阶段：{status}")).size(12.5).color(TEXT2));
                        ui.label(RichText::new(format!("本地服务：{}", if up { "运行中" } else { "未运行" })).size(11.5).color(if up { MUTED } else { WARN }));
                        ui.add_space(6.0);
                        if paint_button(ui, "返回普通聊天", BtnKind::Ghost, true, 104.0, 24.0).clicked() {
                            act_chat = true;
                        }
                    });
                    ui.add_space(8.0);

                    // 项目卡片
                    egui::Frame::none()
                        .fill(PANEL)
                        .stroke(Stroke::new(1.0_f32, LINE))
                        .rounding(Rounding::same(10.0))
                        .inner_margin(Margin::symmetric(12.0, 10.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new("项目（只读/Agent 必须显式选择有效项目，不会回落到部署目录）").size(12.0).color(TEXT2));
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut project_input)
                                        .desired_width((col_w - 330.0).max(220.0))
                                        .hint_text("输入或粘贴项目绝对路径…")
                                        .text_color(TEXT)
                                        .font(FontId::new(12.5, FontFamily::Monospace)),
                                );
                                if paint_button(ui, "选择文件夹", BtnKind::Secondary, true, 88.0, 28.0).clicked() {
                                    act_pick = true;
                                }
                                if paint_button(ui, "使用此项目", BtnKind::Primary, true, 92.0, 28.0).clicked() {
                                    act_use = true;
                                }
                                if paint_button(ui, "清除项目", BtnKind::Ghost, true, 72.0, 28.0).clicked() {
                                    act_clear = true;
                                }
                            });
                            ui.add_space(4.0);
                            if project.is_empty() {
                                ui.label(RichText::new("当前：尚未选择有效项目（只读/Agent 发送已禁用）").size(12.0).color(WARN));
                            } else {
                                ui.label(RichText::new(format!("当前已校验项目：{project}")).size(12.0).color(OK));
                            }
                            if !init_note.is_empty() {
                                ui.label(RichText::new(&init_note).size(11.5).color(WARN));
                            }
                        });
                    ui.add_space(8.0);

                    // 元信息
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("本地模型：{model}")).size(12.0).color(TEXT2));
                        ui.label(RichText::new("·").size(12.0).color(DIM));
                        ui.label(RichText::new(format!("有效权限：{}", permission_text(mode, &permission))).size(12.0).color(TEXT2));
                        ui.label(RichText::new("·").size(12.0).color(DIM));
                        let backend_show = if backend.is_empty() { "未启动".to_string() } else { backend.clone() };
                        ui.label(RichText::new(format!("后端：{backend_show}")).size(12.0).color(MUTED));
                    });
                    if !self.agent_session_id.is_empty() {
                        ui.label(RichText::new(format!("后端会话 ID：{}", self.agent_session_id)).size(11.0).color(MUTED).family(FontFamily::Monospace));
                    }
                    if !usage.is_empty() || !last_stop.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "{}{}{}",
                                usage,
                                if !usage.is_empty() && !last_stop.is_empty() { " · " } else { "" },
                                if last_stop.is_empty() { String::new() } else { format!("终止原因：{last_stop}") }
                            ))
                            .size(11.5)
                            .color(MUTED),
                        );
                    }
                    if !error.is_empty() {
                        ui.add_space(4.0);
                        egui::Frame::none()
                            .fill(Color32::from_rgb(0x3A, 0x1F, 0x22))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(10.0, 7.0))
                            .show(ui, |ui| {
                                ui.label(RichText::new(&error).size(12.0).color(ERR));
                            });
                    }

                    // 待授权写入预览（批准前项目不变）
                    if let Some(p) = &pending {
                        ui.add_space(10.0);
                        egui::Frame::none()
                            .fill(Color32::from_rgb(0x33, 0x2C, 0x1C))
                            .stroke(Stroke::new(1.0_f32, WARN))
                            .rounding(Rounding::same(10.0))
                            .inner_margin(Margin::symmetric(12.0, 10.0))
                            .show(ui, |ui| {
                                ui.label(RichText::new("写入权限请求 · 尚未修改项目").size(13.5).color(WARN).family(bold()));
                                ui.label(RichText::new(format!("工具：{} {}（{}） · 意图：{}", p.tool_name, p.tool_kind, p.tool_call_id, p.proposal.intent)).size(12.0).color(TEXT2));
                                ui.label(RichText::new(format!("相对路径：{}", p.proposal.rel)).size(12.0).color(TEXT));
                                ui.label(RichText::new(format!("项目：{}", p.proposal.project.display())).size(11.5).color(MUTED));
                                ui.label(RichText::new(format!("修改前 SHA-256：{}", p.proposal.old_hash)).size(11.0).color(MUTED).family(FontFamily::Monospace));
                                ui.label(RichText::new(format!("预览后 SHA-256：{}", p.proposal.new_hash)).size(11.0).color(MUTED).family(FontFamily::Monospace));
                                ui.label(RichText::new("首版仅支持单文件修改；批准时复核路径、文件基线哈希与项目。拒绝/超时/取消/切换项目或模式/外部修改都会使授权失效。").size(11.5).color(TEXT2));
                                ui.add_space(4.0);
                                egui::Frame::none()
                                    .fill(BG)
                                    .rounding(Rounding::same(6.0))
                                    .inner_margin(Margin::symmetric(8.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.label(RichText::new(&p.proposal.diff_text).size(11.5).color(TEXT2).family(FontFamily::Monospace));
                                    });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if paint_button(ui, "批准此单文件修改", BtnKind::Primary, true, 150.0, 30.0).clicked() {
                                        act_approve = true;
                                    }
                                    ui.add_space(6.0);
                                    if paint_button(ui, "拒绝", BtnKind::Danger, true, 72.0, 30.0).clicked() {
                                        act_reject = true;
                                    }
                                    ui.add_space(8.0);
                                    ui.label(RichText::new(format!("剩余授权时间约 {perm_left}s")).size(11.5).color(MUTED));
                                });
                            });
                    }

                    // 固定测试独立授权
                    if mode == AgentMode::Agent {
                        ui.add_space(10.0);
                        egui::Frame::none()
                            .fill(PANEL)
                            .stroke(Stroke::new(1.0_f32, LINE))
                            .rounding(Rounding::same(10.0))
                            .inner_margin(Margin::symmetric(12.0, 9.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("固定本地测试（独立授权）").size(12.5).color(TEXT2));
                                    if paint_button(ui, "运行固定测试…", BtnKind::Secondary, !test_confirm, 124.0, 26.0).clicked() {
                                        act_test_open = true;
                                    }
                                    ui.label(RichText::new("仅带合成标记且冻结测试哈希一致的项目可用；不执行模型生成的命令").size(11.0).color(MUTED));
                                });
                                if test_confirm {
                                    if let Some(spec) = &test_spec {
                                        ui.add_space(5.0);
                                        ui.label(RichText::new("请确认本次独立授权的固定程序、参数、目录与超时：").size(12.0).color(WARN));
                                        ui.label(RichText::new(format!("命令：{}", spec.command_label)).size(11.5).color(TEXT2).family(FontFamily::Monospace));
                                        ui.label(RichText::new(format!("项目目录：{}", spec.cwd.display())).size(11.5).color(TEXT2).family(FontFamily::Monospace));
                                        ui.label(RichText::new(format!("超时：{} 秒；测试文件哈希已与冻结版本核对", spec.timeout_secs)).size(11.5).color(MUTED));
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            if paint_button(ui, "确认运行固定测试", BtnKind::Primary, true, 140.0, 28.0).clicked() {
                                                act_test_run = true;
                                            }
                                            ui.add_space(6.0);
                                            if paint_button(ui, "取消授权", BtnKind::Ghost, true, 84.0, 28.0).clicked() {
                                                act_test_cancel = true;
                                            }
                                        });
                                    }
                                }
                                if let Some(res) = &test_result {
                                    ui.add_space(5.0);
                                    let head = if res.ok {
                                        format!("固定测试通过（退出码 {:?}，{} ms）", res.exit_code, res.duration_ms)
                                    } else if res.timed_out {
                                        format!("固定测试超时，已终止（原超时 {}s）", agent::FIXED_TEST_TIMEOUT_SECS)
                                    } else {
                                        format!("固定测试未通过（退出码 {:?}，{} ms）{}", res.exit_code, res.duration_ms, if res.error.is_empty() { String::new() } else { format!(" · {}", res.error) })
                                    };
                                    ui.label(RichText::new(head).size(12.0).color(if res.ok { OK } else { ERR }));
                                    ui.label(RichText::new(format!("命令：{}", res.command)).size(11.0).color(MUTED).family(FontFamily::Monospace));
                                    if !res.stdout.trim().is_empty() {
                                        ui.label(RichText::new(format!("stdout：\n{}", res.stdout)).size(11.0).color(TEXT2).family(FontFamily::Monospace));
                                    }
                                    if !res.stderr.trim().is_empty() {
                                        ui.label(RichText::new(format!("stderr：\n{}", res.stderr)).size(11.0).color(ERR).family(FontFamily::Monospace));
                                    }
                                }
                            });
                    }

                    // 受控修改与撤销
                    if !writes.is_empty() {
                        ui.add_space(10.0);
                        ui.label(RichText::new(format!("受控修改与撤销（{}）", writes.len())).size(13.0).color(TEXT2).family(bold()));
                        for (i, w) in writes.iter().enumerate() {
                            ui.add_space(4.0);
                            egui::Frame::none()
                                .fill(PANEL)
                                .stroke(Stroke::new(1.0_f32, LINE))
                                .rounding(Rounding::same(8.0))
                                .inner_margin(Margin::symmetric(10.0, 7.0))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(RichText::new(format!("{} · {}", w.rel, w.state.label())).size(12.5).color(if w.state == WriteState::Conflict { ERR } else if w.state == WriteState::Applied { OK } else { TEXT2 }));
                                        ui.label(RichText::new(format!("意图：{}", w.intent)).size(11.5).color(MUTED));
                                    });
                                    ui.label(RichText::new(format!("修改前 {} → 预览 {}", w.old_hash, w.new_hash)).size(10.5).color(MUTED).family(FontFamily::Monospace));
                                    if let Some(p) = &w.post_hash {
                                        ui.label(RichText::new(format!("写入后实际哈希：{p}")).size(10.5).color(if w.state == WriteState::Conflict { ERR } else { MUTED }).family(FontFamily::Monospace));
                                    }
                                    if !w.note.is_empty() {
                                        ui.label(RichText::new(&w.note).size(11.5).color(TEXT2));
                                    }
                                    if let Some(b) = &w.backup_path {
                                        ui.label(RichText::new(format!("原始字节备份：{}", b.display())).size(10.5).color(MUTED).family(FontFamily::Monospace));
                                    }
                                    if w.state == WriteState::Conflict && !w.conflict_text.is_empty() {
                                        ui.label(RichText::new("冲突预览（原始备份版本 → 当前版本；两份均保留，撤销不会覆盖当前版本）：").size(11.5).color(WARN));
                                        ui.label(RichText::new(&w.conflict_text).size(11.0).color(TEXT2).family(FontFamily::Monospace));
                                    } else if !w.diff_text.is_empty() && w.state != WriteState::Undone {
                                        ui.label(RichText::new(&w.diff_text).size(11.0).color(MUTED).family(FontFamily::Monospace));
                                    }
                                    if w.state == WriteState::Applied || w.state == WriteState::Conflict {
                                        ui.add_space(3.0);
                                        if paint_button(ui, "撤销此写入（仅当哈希等于写入后版本）", BtnKind::Secondary, true, 250.0, 26.0).clicked() {
                                            act_undo = Some(i);
                                        }
                                    }
                                });
                        }
                    }

                    // 工具活动折叠区（与答案分开）
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let label = format!("{} 工具活动日志（{}）", if show_tools { "▼" } else { "▶" }, tools.len());
                        if paint_button(ui, &label, BtnKind::Ghost, true, 190.0, 26.0).clicked() {
                            act_toggle_tools = true;
                        }
                        ui.label(RichText::new("默认折叠；工具日志与模型答案分开显示").size(11.5).color(MUTED));
                    });
                    if show_tools {
                        if tools.is_empty() {
                            ui.label(RichText::new("暂无工具调用").size(11.5).color(MUTED));
                        }
                        for (i, t) in tools.iter().enumerate() {
                            ui.add_space(3.0);
                            egui::Frame::none()
                                .fill(PANEL2)
                                .rounding(Rounding::same(7.0))
                                .inner_margin(Margin::symmetric(8.0, 5.0))
                                .show(ui, |ui| {
                                    let head = format!("{} {}", if t.expanded { "▼" } else { "▶" }, t.summary());
                                    if ui.add(egui::Button::new(RichText::new(head).size(11.5).color(TEXT2)).frame(false)).clicked() {
                                        act_toggle_tool = Some(i);
                                    }
                                    if t.expanded {
                                        ui.label(RichText::new(format!("id={} name={} kind={} status={}", t.id, t.name, t.kind, t.status)).size(10.5).color(MUTED).family(FontFamily::Monospace));
                                        if !t.locations.is_empty() {
                                            ui.label(RichText::new(format!("位置：{}", t.locations.join(" ; "))).size(10.5).color(MUTED).family(FontFamily::Monospace));
                                        }
                                        if let Some(raw) = &t.raw_input {
                                            let s = serde_json::to_string(raw).unwrap_or_default();
                                            let cut: String = s.chars().take(500).collect();
                                            ui.label(RichText::new(format!("参数：{cut}")).size(10.5).color(TEXT2).family(FontFamily::Monospace));
                                        }
                                        if !t.content.is_empty() {
                                            ui.label(RichText::new(&t.content).size(11.0).color(TEXT2).family(FontFamily::Monospace));
                                        }
                                        if !t.error.is_empty() {
                                            ui.label(RichText::new(format!("错误：{}", t.error)).size(11.0).color(ERR).family(FontFamily::Monospace));
                                        }
                                    }
                                });
                        }
                    }

                    // 对话与答案
                    ui.add_space(10.0);
                    ui.label(RichText::new("对话与答案").size(13.0).color(TEXT2).family(bold()));
                    if msgs.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new("选择项目后输入问题；普通聊天不会启动 CLI。").size(12.0).color(MUTED));
                    }
                    for m in &msgs {
                        ui.add_space(6.0);
                        let (role, col) = if m.is_user {
                            ("用户", ACCENT_HOVER)
                        } else if m.error {
                            ("助手（错误）", ERR)
                        } else {
                            ("助手", OK)
                        };
                        egui::Frame::none()
                            .fill(if m.is_user { PANEL2 } else { PANEL })
                            .stroke(Stroke::new(1.0_f32, LINE))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(10.0, 7.0))
                            .show(ui, |ui| {
                                ui.label(RichText::new(role).size(11.0).color(col).family(bold()));
                                if stream_reasoning && !m.reasoning.is_empty() {
                                    ui.label(RichText::new(&m.reasoning).size(11.0).color(MUTED).family(FontFamily::Monospace));
                                }
                                let shown = if !m.is_user && m.text.trim().is_empty() { "…（等待模型输出）".to_string() } else { m.text.clone() };
                                ui.add(egui::Label::new(RichText::new(shown).size(13.0).color(TEXT)).wrap());
                                if !m.is_user && !m.text.trim().is_empty() {
                                    if ui.add(egui::Button::new(RichText::new("复制正文").size(11.0).color(MUTED)).frame(false)).clicked() {
                                        act_copy = Some(m.text.clone());
                                    }
                                }
                            });
                    }

                    // 输入区
                    ui.add_space(10.0);
                    egui::Frame::none()
                        .fill(PANEL)
                        .stroke(Stroke::new(1.0_f32, LINE))
                        .rounding(Rounding::same(10.0))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut prompt_input)
                                    .desired_rows(3)
                                    .desired_width(f32::INFINITY)
                                    .hint_text(if project.is_empty() { "请先显式选择有效项目…" } else { "输入问题（只读/Agent 使用本地模型与受控工具）…" })
                                    .text_color(TEXT),
                            );
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                let can_send = !project.is_empty() && !busy && !starting && !prompt_input.trim().is_empty();
                                let send_label = if mode == AgentMode::Agent { "发送（写入需逐次授权）" } else { "发送只读分析" };
                                if paint_button(ui, send_label, BtnKind::Primary, can_send, 172.0, 30.0).clicked() {
                                    act_send = true;
                                }
                                ui.add_space(6.0);
                                let can_stop = busy || pending.is_some();
                                if paint_button(ui, "停止", BtnKind::Danger, can_stop, 64.0, 30.0).clicked() {
                                    act_stop = true;
                                }
                                ui.add_space(6.0);
                                let can_spawn = !project.is_empty() && !ready && !starting && !busy;
                                if paint_button(ui, "启动会话", BtnKind::Secondary, can_spawn, 82.0, 30.0).clicked() {
                                    act_spawn = true;
                                }
                                ui.add_space(8.0);
                                let st = if starting {
                                    "CLI 启动中…"
                                } else if busy {
                                    "运行中…"
                                } else if ready {
                                    "已就绪"
                                } else {
                                    "未启动"
                                };
                                ui.label(RichText::new(st).size(11.5).color(MUTED));
                            });
                        });
                    ui.add_space(12.0);
                });
            });
        });

        // 应用本帧动作
        self.agent_project_input = project_input.clone();
        self.chat_input = prompt_input;
        if act_toggle_tools {
            self.agent_show_tools = !self.agent_show_tools;
        }
        if let Some(i) = act_toggle_tool {
            if let Some(t) = self.agent_tools.get_mut(i) {
                t.expanded = !t.expanded;
            }
        }
        if act_pick {
            let initial = if project.is_empty() { String::new() } else { project.clone() };
            if let Some(p) = pick_folder(&initial) {
                self.agent_set_project(&p);
            }
        }
        if act_use {
            let v = project_input.trim().to_string();
            self.agent_set_project(&v);
        }
        if act_clear {
            self.agent_clear_project();
        }
        if act_spawn {
            if self.agent_spawn() {
                self.toast("正在启动隔离 Agent 会话…", false);
            }
        }
        if act_approve {
            self.agent_approve_pending();
        }
        if act_reject {
            self.agent_reject_pending("用户拒绝：授权失效");
        }
        if act_send {
            self.agent_send();
        }
        if act_stop {
            self.agent_stop();
        }
        if act_test_open {
            self.agent_open_test_confirm();
        }
        if act_test_run {
            self.agent_run_test();
        }
        if act_test_cancel {
            self.agent_test_cancel();
        }
        if let Some(i) = act_undo {
            self.agent_undo_write(i);
        }
        if let Some(text) = act_copy {
            ui.ctx().copy_text(text);
            self.toast("已复制到剪贴板", false);
        }
        if act_chat {
            self.agent_set_mode(AgentMode::Chat);
        }
    }
}
