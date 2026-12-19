//! P1 验收用的 QA 场景（隔离候选 + 假模型）。脚本名以 p1 开头时 qa_poll 转到这里。
//! 场景只观察用户看得到的状态并记 PASS/FAIL：修复前先跑一遍留下失败证据，修复后再跑同一份。
//! 假模型由场景自己经控制端点编排（/__script、/__queue、/__reset、/__dribble），端口取自状态栏。
use super::*;

/// 一张空卡片（只在 QA 里当占位用）
fn empty_shot() -> ShotItem {
    ShotItem {
        id: 0,
        name: String::new(),
        path: String::new(),
        w: 0,
        h: 0,
        tex: None,
        ocr: None,
        ocr_pending: false,
        ocr_failed: None,
    }
}

/// 假模型把连接挂住多久（秒）
const HOLD: &str = r#"[["hold",30]]"#;
const QUICK: &str = r#"[["text","好的。"],["finish","stop"],["done"]]"#;
const WANT_JSON: &str = "\"你好，世界。第二段：中文多字节分片。\"";

impl QaRun {
    fn placeholder() -> QaRun {
        QaRun {
            script: String::new(),
            out: PathBuf::new(),
            lines: Vec::new(),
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
        }
    }
}

impl GuiApp {
    // ---- 通用工具 -----------------------------------------------------------------------
    pub(super) fn qa_ready(&self) -> bool {
        self.status.as_ref().map(|s| s.service_up && s.model_loaded).unwrap_or(false)
    }

    pub(super) fn qa_fake_http(&self, method: &str, path: &str, body: &str) -> Option<String> {
        let port = self.status.as_ref().map(|s| s.port).filter(|p| *p != 0)?;
        let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).ok()?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf).to_string();
        Some(text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or(text))
    }

    pub(super) fn qa_fake_post(&self, action: &str, body: &str) {
        let _ = self.qa_fake_http("POST", &format!("/__{action}"), body);
    }

    /// 假模型记录的每个请求（一段 JSON 文本）
    pub(super) fn qa_fake_records(&self) -> Vec<String> {
        match self.qa_fake_http("GET", "/__requests", "") {
            Some(t) => t.split("{\"path\": \"").skip(1).map(|s| s.to_string()).collect(),
            None => Vec::new(),
        }
    }

    /// 新用户消息以 prefix 开头的对话请求数
    pub(super) fn qa_sent(&self, prefix: &str) -> usize {
        let needle = format!("\"last_non_system_text\": \"{prefix}");
        self.qa_fake_records().iter().filter(|r| r.contains(&needle)).count()
    }

    /// 以 prefix 开头的那个请求里是否带了某段文字
    pub(super) fn qa_request_has(&self, prefix: &str, marker: &str) -> bool {
        let needle = format!("\"last_non_system_text\": \"{prefix}");
        self.qa_fake_records().iter().any(|r| r.contains(&needle) && r.contains(marker))
    }

    fn qa_fixture(&self, name: &str, content: &str) -> PathBuf {
        let p = self.chats_dir.parent().unwrap_or(&self.chats_dir).join(name);
        let _ = std::fs::write(&p, content);
        p
    }

    pub(super) fn qa_toast_text(&self) -> String {
        self.toast.as_ref().map(|t| t.0.clone()).unwrap_or_default()
    }

    pub(super) fn qa_toast_is_err(&self) -> bool {
        self.toast.as_ref().map(|t| t.1).unwrap_or(false)
    }

    pub(super) fn qa_last(&self) -> ChatMsg {
        self.chat_msgs.last().cloned().unwrap_or_else(ChatMsg::assistant)
    }

    pub(super) fn qa_end(&self) -> TurnEnd {
        self.qa_last().stats.as_ref().map(|s| s.end).unwrap_or(TurnEnd::Failed)
    }

    /// 假模型收到的请求里是否有任意一个带某段文字
    pub(super) fn qa_any_sent(&self, marker: &str) -> bool {
        self.qa_fake_records().iter().any(|r| r.contains(marker))
    }

    fn qa_att_names(&self) -> Vec<String> {
        self.attachments.iter().map(|a| a.name.clone()).collect()
    }

    pub(super) fn qa_hold(&mut self, ctx: &egui::Context, run: &mut QaRun, ms: u64) {
        let r = std::mem::replace(run, QaRun::placeholder());
        self.qa = Some(r);
        ctx.request_repaint_after(Duration::from_millis(ms));
    }

    pub(super) fn qa_timeout_exit(&mut self, run: &mut QaRun, what: &str, secs: u64) {
        run.record(false, what, &format!("超时 {secs}s"));
        self.qa_write_exit(run, 1);
    }

    /// 新开一轮干净的对话
    pub(super) fn qa_fresh(&mut self, title: &str) {
        self.tab = Tab::Chat;
        self.chat_msgs.clear();
        self.chat_title = title.to_string();
        self.chat_effort = "off".to_string();
        self.chat_max_tokens = 512;
        self.editing = None;
        self.attachments.clear();
    }

    pub(super) fn qa_p1_poll(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        if run.started.elapsed() > Duration::from_secs(300) {
            qa_hard_exit(3);
        }
        let mut parts = run.script.split(['+', ',']);
        let name = parts.next().unwrap_or("").to_string();
        let flags: Vec<String> = parts.map(|s| s.to_string()).collect();
        match name.as_str() {
            "p1queue" => self.qa_p1_queue(ctx, run, flags.iter().any(|f| f == "esc")),
            "p1empty" => self.qa_p1_empty(ctx, run),
            "p1tool" => self.qa_p1_tool(ctx, run),
            "p1trunc" => self.qa_p1_trunc(ctx, run),
            "p1stall" => self.qa_p1_stall(ctx, run),
            "p1draft" => self.qa_p1_draft(ctx, run),
            "p1late" => self.qa_p1_late(ctx, run),
            "p1images" => self.qa_p1_images(ctx, run),
            "p1attach" => self.qa_p1_attach(ctx, run),
            "p1stream" => self.qa_p1_stream(ctx, run),
            "p1keys" => self.qa_p1_keys(ctx, run),
            _ => {
                run.record(false, "未知 QA 脚本", &name);
                self.qa_write_exit(run, 1);
            }
        }
    }

    // ---- P1-06 / P1-07：排队与主动停止 ---------------------------------------------------
    fn qa_p1_queue(&mut self, ctx: &egui::Context, run: &mut QaRun, esc: bool) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-06] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                run.record(true, "[P1-06] 服务就绪", &format!("fake port {}", self.status.as_ref().map(|s| s.port).unwrap_or(0)));
                let b = self.qa_fixture("qa_b.txt", "ATT-B-MARK 附件 b 的合成内容\n");
                let _ = self.qa_fixture("qa_c.txt", "ATT-C-MARK 附件 c 的合成内容\n");
                run.saved2 = b.to_string_lossy().to_string();
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{HOLD}}}"));
                self.qa_fresh("排队测试");
                self.chat_input = "QA-A 第一问".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 60);
            }
            1 => {
                if self.chat_busy && self.qa_sent("QA-A") >= 1 {
                    let b = PathBuf::from(&run.saved2);
                    self.attach_path(&b, None);
                    self.chat_input = "QA-B 第二问".to_string();
                    self.submit_input();
                    let queued = self.pending_prompts == vec!["QA-B 第二问".to_string()]
                        && self.chat_input.is_empty()
                        && self.attachments.is_empty();
                    run.record(queued, "[P1-06] 生成中提交 B 进入队列", &format!("queue={:?} input={:?} att={:?}", self.pending_prompts, self.chat_input, self.qa_att_names()));
                    let c = self.chats_dir.parent().unwrap_or(&self.chats_dir).join("qa_c.txt");
                    self.attach_path(&c, None);
                    self.chat_input = "QA-C 未发送的草稿".to_string();
                    run.phase = 2;
                    run.step_t0 = Instant::now();
                } else if elapsed > Duration::from_secs(60) {
                    self.qa_timeout_exit(run, "[P1-06] 假模型收到 A", 60);
                }
                self.qa_hold(ctx, run, 40);
            }
            2 => {
                if elapsed >= Duration::from_millis(500) {
                    // 之后到达的请求都立刻正常回答：这样「被自动发出去的 B」不会把测试挂住
                    self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                    if esc {
                        self.esc_stop();
                    } else {
                        self.stop_generation();
                    }
                    run.phase = 3;
                    run.step_t0 = Instant::now();
                }
                self.qa_hold(ctx, run, 60);
            }
            3 => {
                if !self.chat_busy && elapsed >= Duration::from_millis(400) {
                    run.phase = 4;
                    run.step_t0 = Instant::now();
                } else if elapsed > Duration::from_secs(40) {
                    self.qa_timeout_exit(run, "[P1-07] 停止后本轮结束", 40);
                }
                self.qa_hold(ctx, run, 60);
            }
            4 => {
                // 观察窗口：停止之后的 1.5 秒里不允许自动发出任何请求
                if elapsed < Duration::from_millis(1500) {
                    return self.qa_hold(ctx, run, 100);
                }
                let how = if esc { "Esc" } else { "停止按钮" };
                let last = self.qa_last();
                let a_cancelled = last.stats.as_ref().map(|s| s.cancelled).unwrap_or(false) && !last.error;
                run.record(a_cancelled, &format!("[P1-07] {how}：当前生成被停止并标为已停止"), &format!("end={:?} error={}", self.qa_end(), last.error));
                let kept = self.pending_prompts == vec!["QA-B 第二问".to_string()];
                run.record(kept, &format!("[P1-07] {how}：停止后队列保留（B 没有丢）"), &format!("queue={:?} paused={}", self.pending_prompts, self.queue_paused));
                let auto = self.qa_sent("QA-B");
                run.record(auto == 0 && !self.chat_busy, &format!("[P1-07] {how}：停止后不自动发送下一条（队列暂停）"), &format!("sent_B={auto} busy={}", self.chat_busy));
                let draft_ok = self.chat_input == "QA-C 未发送的草稿" && self.qa_att_names() == vec!["qa_c.txt".to_string()];
                run.record(draft_ok, "[P1-06] 未发送的草稿 C 与附件 c 原样保留", &format!("input={:?} att={:?}", self.chat_input, self.qa_att_names()));
                run.phase = 5;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 50);
            }
            5 => {
                // 确认继续：只发一次，只带 b
                let how = if esc { "Esc" } else { "停止按钮" };
                if !self.queue_paused || self.pending_prompts.is_empty() {
                    // 队列没有被暂停（或已经空了）：没有东西可以「继续」
                    let once = self.qa_sent("QA-B") == 1;
                    run.record(false, &format!("[P1-07] {how}：点「继续」后只发送一次"), "没有可继续的队列");
                    run.record(once && !self.qa_request_has("QA-B", "ATT-C-MARK"), "[P1-06] B 只带自己的附件 b", &format!("sent_B={} has_c={}", self.qa_sent("QA-B"), self.qa_request_has("QA-B", "ATT-C-MARK")));
                    let draft_ok = self.chat_input == "QA-C 未发送的草稿" && self.qa_att_names() == vec!["qa_c.txt".to_string()];
                    run.record(draft_ok, "[P1-06] 发送 B 之后草稿 C 与附件 c 仍在", &format!("input={:?} att={:?}", self.chat_input, self.qa_att_names()));
                    self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
                }
                self.qa_p1_resume_and_check(ctx, run, "QA-B", "QA-B 第二问", "ATT-B-MARK", "ATT-C-MARK", "QA-C 未发送的草稿", "qa_c.txt", "[P1-07] 点「继续」后只发送一次", "[P1-06] B 只带自己的附件 b", "[P1-06] 发送 B 之后草稿 C 与附件 c 仍在");
            }
            6..=9 => self.qa_p1_resume_and_check(ctx, run, "QA-B", "QA-B 第二问", "ATT-B-MARK", "ATT-C-MARK", "QA-C 未发送的草稿", "qa_c.txt", "[P1-07] 点「继续」后只发送一次", "[P1-06] B 只带自己的附件 b", "[P1-06] 发送 B 之后草稿 C 与附件 c 仍在"),
            _ => self.qa_write_exit(run, 1),
        }
    }

    /// 「继续队列」之后核对：恰好一次、附件正确、草稿不动。queue_paused 与 resume_queue 见修复。
    fn qa_p1_resume_and_check(&mut self, ctx: &egui::Context, run: &mut QaRun, prefix: &str, text: &str, want: &str, not_want: &str, draft: &str, draft_att: &str, n_once: &str, n_att: &str, n_draft: &str) {
        if run.phase == 5 {
            self.resume_queue();
            run.phase = 6;
            run.step_t0 = Instant::now();
            return self.qa_hold(ctx, run, 60);
        }
        if self.chat_busy && run.phase == 6 {
            if run.step_t0.elapsed() > Duration::from_secs(60) {
                self.qa_timeout_exit(run, n_once, 60);
            }
            return self.qa_hold(ctx, run, 80);
        }
        if run.phase == 6 {
            run.phase = 7;
            run.step_t0 = Instant::now();
            return self.qa_hold(ctx, run, 1200);
        }
        let sent = self.qa_sent(prefix);
        run.record(sent == 1 && self.pending_prompts.is_empty(), n_once, &format!("sent={sent} queue={:?}", self.pending_prompts));
        run.record(self.qa_request_has(prefix, want) && !self.qa_request_has(prefix, not_want), n_att, &format!("has_want={} has_other={}", self.qa_request_has(prefix, want), self.qa_request_has(prefix, not_want)));
        let draft_ok = self.chat_input == draft
            && if draft_att.is_empty() { self.attachments.is_empty() } else { self.qa_att_names() == vec![draft_att.to_string()] };
        run.record(draft_ok, n_draft, &format!("input={:?} att={:?}", self.chat_input, self.qa_att_names()));
        let _ = text;
        self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
    }

    // ---- P1-17：键盘回归（注入真实 egui 键事件，不直接调用处理函数） ---------------------
    /// 一次完整的按键：按下 + 松开。界面代码读的是这一帧输入状态里的修饰键
    /// （egui 0.29 没有修饰键事件），所以连同修饰键一起设置；下一帧从真实输入重新开始。
    fn qa_key(&self, ctx: &egui::Context, key: egui::Key, mods: egui::Modifiers) {
        ctx.input_mut(|i| {
            i.modifiers = mods;
            i.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods,
            });
            i.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: mods,
            });
        });
    }

    fn qa_p1_keys(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        let wait = Duration::from_millis(450);
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-17] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("键盘回归");
                self.refresh_ws_files();
                self.focus_composer = true;
                self.chat_input = "帮我看一下 @pick".to_string();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 600);
            }
            1 => {
                if elapsed < Duration::from_millis(600) {
                    return self.qa_hold(ctx, run, 150);
                }
                let panel = self.composer_focused
                    && active_mention(&self.chat_input).is_some()
                    && !self.mention_matches.is_empty()
                    && self.mention_dismiss.is_empty();
                run.saved = if panel { "open" } else { "closed" }.to_string();
                self.qa_key(ctx, egui::Key::Escape, egui::Modifiers::NONE);
                run.phase = 2;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 500);
            }
            2 => {
                if elapsed < wait {
                    return self.qa_hold(ctx, run, 120);
                }
                let ok = run.saved == "open"
                    && !self.mention_dismiss.is_empty()
                    && self.chat_input == "帮我看一下 @pick"
                    && !self.chat_busy
                    && self.chat_msgs.is_empty();
                run.record(ok, "[P1-17] 空闲时 Esc 收起 @ 提及面板，输入不变、不发送", &format!("panel_before={} dismissed={} input={:?} busy={}", run.saved, !self.mention_dismiss.is_empty(), self.chat_input, self.chat_busy));
                self.chat_input = "QA-KEYS-L1".to_string();
                self.focus_composer = true;
                run.phase = 3;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 500);
            }
            3 => {
                if elapsed < wait {
                    return self.qa_hold(ctx, run, 120);
                }
                self.qa_key(ctx, egui::Key::Enter, egui::Modifiers::SHIFT);
                run.phase = 4;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 500);
            }
            4 => {
                if elapsed < wait {
                    return self.qa_hold(ctx, run, 120);
                }
                let text = self.chat_input.clone();
                run.record(text.contains('\n') && !self.chat_busy && self.chat_msgs.is_empty() && self.qa_fake_records().is_empty(), "[P1-17] Shift+Enter 换行，不发送", &format!("input={:?} busy={} requests={}", text, self.chat_busy, self.qa_fake_records().len()));
                run.phase = 5;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 300);
            }
            5 => {
                if elapsed < Duration::from_millis(300) {
                    return self.qa_hold(ctx, run, 100);
                }
                // 这一轮挂住，后面验证 Esc
                self.qa_fake_post("queue", &format!("{{\"script\":{HOLD}}}"));
                self.qa_key(ctx, egui::Key::Enter, egui::Modifiers::NONE);
                run.phase = 6;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 700);
            }
            6 => {
                if !self.chat_busy && elapsed < Duration::from_secs(8) {
                    return self.qa_hold(ctx, run, 100);
                }
                let sent = self.qa_any_sent("QA-KEYS-L1");
                run.record(sent && self.chat_busy && self.chat_input.is_empty(), "[P1-17] Enter 发送（换行后的内容一起发出）", &format!("sent={sent} busy={} input={:?}", self.chat_busy, self.chat_input));
                self.chat_input = "QA-KEYS-Q".to_string();
                self.submit_input();
                run.phase = 7;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 300);
            }
            7 => {
                if elapsed < Duration::from_millis(300) {
                    return self.qa_hold(ctx, run, 100);
                }
                self.qa_key(ctx, egui::Key::Escape, egui::Modifiers::NONE);
                run.phase = 8;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 600);
            }
            8 => {
                if elapsed < Duration::from_millis(600) {
                    return self.qa_hold(ctx, run, 120);
                }
                run.record(!self.chat_busy && self.qa_end() == TurnEnd::Cancelled && self.pending_prompts == vec!["QA-KEYS-Q".to_string()] && self.queue_paused, "[P1-17] 生成中按 Esc（键事件）：停止当前生成并暂停保留队列", &format!("busy={} end={:?} queue={:?} paused={}", self.chat_busy, self.qa_end(), self.pending_prompts, self.queue_paused));
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.resume_queue();
                run.phase = 9;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 600);
            }
            9 => {
                if self.chat_busy {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-17] Esc 之后「继续」只发送一次", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                if elapsed < Duration::from_millis(1200) {
                    return self.qa_hold(ctx, run, 120);
                }
                run.record(self.qa_sent("QA-KEYS-Q") == 1 && self.pending_prompts.is_empty(), "[P1-17] Esc 之后「继续」只发送一次", &format!("sent={} queue={:?}", self.qa_sent("QA-KEYS-Q"), self.pending_prompts));
                self.ctx_popover_pending = true;
                run.phase = 10;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 600);
            }
            10 => {
                if elapsed < Duration::from_millis(600) {
                    return self.qa_hold(ctx, run, 150);
                }
                run.saved = if self.ctx_popover { "open" } else { "closed" }.to_string();
                self.qa_fake_post("queue", &format!("{{\"script\":{HOLD}}}"));
                self.chat_input = "QA-KEYS-POP".to_string();
                self.send_chat();
                run.phase = 11;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 900);
            }
            11 => {
                if !self.chat_busy && elapsed < Duration::from_secs(8) {
                    return self.qa_hold(ctx, run, 100);
                }
                self.qa_key(ctx, egui::Key::Escape, egui::Modifiers::NONE);
                run.phase = 12;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 700);
            }
            12 => {
                if elapsed < Duration::from_millis(700) {
                    return self.qa_hold(ctx, run, 120);
                }
                let still = self.chat_busy && self.qa_end() != TurnEnd::Cancelled;
                run.record(run.saved == "open" && !self.ctx_popover && still, "[P1-17] 上下文气泡打开时 Esc 只收起气泡，不停止生成", &format!("popover_before={} popover_now={} still_busy={}", run.saved, self.ctx_popover, still));
                self.stop_generation();
                run.phase = 13;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 600);
            }
            13 => {
                if self.chat_busy {
                    if elapsed > Duration::from_secs(20) {
                        self.qa_timeout_exit(run, "[P1-17] 编辑状态 Esc 取消编辑（原行为保留）", 20);
                    }
                    return self.qa_hold(ctx, run, 100);
                }
                self.editing = Some(0);
                self.chat_input = "QA-KEYS-EDIT".to_string();
                run.phase = 14;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 400);
            }
            14 => {
                if elapsed < Duration::from_millis(400) {
                    return self.qa_hold(ctx, run, 100);
                }
                self.qa_key(ctx, egui::Key::Escape, egui::Modifiers::NONE);
                run.phase = 15;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 500);
            }
            15 => {
                if elapsed < wait {
                    return self.qa_hold(ctx, run, 120);
                }
                run.record(self.editing.is_none() && self.chat_input.is_empty(), "[P1-17] 编辑状态 Esc 取消编辑（原行为保留）", &format!("editing={:?} input={:?}", self.editing, self.chat_input));
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P1-13：空正文 -------------------------------------------------------------------
    fn qa_p1_empty(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-13] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fake_post("queue", r#"{"script":[["reason","只想不写"],["finish","stop"],["done"]]}"#);
                self.qa_fresh("空答测试");
                self.chat_input = "QA-EMPTY-1".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            1 | 2 => {
                let n = if run.phase == 1 { "QA-EMPTY-1" } else { "QA-EMPTY-2" };
                if self.chat_busy || self.qa_sent(n) == 0 {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-13] 本轮结束", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                if elapsed < Duration::from_millis(500) {
                    return self.qa_hold(ctx, run, 100);
                }
                let last = self.qa_last();
                if run.phase == 1 {
                    run.record(self.qa_end() == TurnEnd::Empty, "[P1-13] 只有思考没有正文：标为空回答而不是成功", &format!("end={:?} error={} text={:?}", self.qa_end(), last.error, last.text));
                    let q = self.chat_msgs.iter().rev().find(|m| m.is_user).map(|m| m.text == "QA-EMPTY-1").unwrap_or(false);
                    run.record(q, "[P1-13] 空回答后问题原样保留（可以直接重发）", "");
                    self.qa_fake_post("queue", r#"{"script":[["text","   \n\t"],["finish","stop"],["done"]]}"#);
                    self.chat_input = "QA-EMPTY-2".to_string();
                    self.send_chat();
                    run.phase = 2;
                    run.step_t0 = Instant::now();
                    self.qa_hold(ctx, run, 100);
                } else {
                    run.record(self.qa_end() == TurnEnd::Empty, "[P1-13] 全是空白的正文也算空回答", &format!("end={:?} text={:?}", self.qa_end(), last.text));
                    // 第三问先停 1.5 秒再回答：留出生成中的窗口去排队
                    self.qa_fake_post("queue", r#"{"script":[["sleep",1.5],["reason","想"],["finish","stop"],["done"]]}"#);
                    self.chat_input = "QA-EMPTY-3".to_string();
                    self.send_chat();
                    run.phase = 3;
                    run.step_t0 = Instant::now();
                    self.qa_hold(ctx, run, 100);
                }
            }
            3 => {
                if self.chat_busy && self.qa_sent("QA-EMPTY-3") >= 1 {
                    self.chat_input = "QA-EMPTY-Q".to_string();
                    self.submit_input();
                    run.phase = 4;
                    run.step_t0 = Instant::now();
                } else if elapsed > Duration::from_secs(60) {
                    self.qa_timeout_exit(run, "[P1-13] 第三问进入生成", 60);
                }
                self.qa_hold(ctx, run, 40);
            }
            4 => {
                if self.chat_busy || elapsed < Duration::from_millis(1200) {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-13] 空答后观察", 60);
                    }
                    return self.qa_hold(ctx, run, 100);
                }
                let sent = self.qa_sent("QA-EMPTY-Q");
                run.record(sent == 0 && self.pending_prompts == vec!["QA-EMPTY-Q".to_string()], "[P1-13] 空回答后队列暂停，不冒充成功继续发", &format!("sent_Q={sent} queue={:?} paused={}", self.pending_prompts, self.queue_paused));
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P1-14：工具调用空正文 -----------------------------------------------------------
    fn qa_p1_tool(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-14] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fake_post("queue", r#"{"script":[["tool",{"id":"call_1","name":"read_file","arguments":{"path":"data/answer.txt"}}],["finish","tool_calls"],["done"]]}"#);
                self.qa_fresh("工具调用测试");
                self.chat_input = "QA-TOOL-1".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            1 => {
                if self.chat_busy || self.qa_sent("QA-TOOL-1") == 0 {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-14] 本轮结束", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                if elapsed < Duration::from_millis(500) {
                    return self.qa_hold(ctx, run, 100);
                }
                let last = self.qa_last();
                run.record(self.qa_end() == TurnEnd::ToolCall, "[P1-14] 合法工具调用而正文为空：进入工具状态", &format!("end={:?} error={}", self.qa_end(), last.error));
                run.record(last.text.contains("read_file") && last.text.contains("data/answer.txt"), "[P1-14] 工具调用的名称与参数在界面上可见", &format!("text={:?}", last.text.chars().take(80).collect::<String>()));
                run.record(self.chat_msgs.len() == 2 && self.qa_sent("QA-TOOL-1") == 1, "[P1-14] 没有空答重试", &format!("msgs={} sent={}", self.chat_msgs.len(), self.qa_sent("QA-TOOL-1")));
                // 第二问先停 1.5 秒：留出生成中的窗口去排队
                self.qa_fake_post("queue", r#"{"script":[["sleep",1.5],["tool",{"id":"call_2","name":"list_dir","arguments":{}}],["finish","tool_calls"],["done"]]}"#);
                self.chat_input = "QA-TOOL-2".to_string();
                self.send_chat();
                run.phase = 2;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            2 => {
                if self.chat_busy && self.qa_sent("QA-TOOL-2") >= 1 {
                    self.chat_input = "QA-TOOL-Q".to_string();
                    self.submit_input();
                    run.phase = 3;
                    run.step_t0 = Instant::now();
                } else if elapsed > Duration::from_secs(60) {
                    self.qa_timeout_exit(run, "[P1-14] 第二问进入生成", 60);
                }
                self.qa_hold(ctx, run, 40);
            }
            3 => {
                if self.chat_busy || elapsed < Duration::from_millis(1200) {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-14] 工具调用后观察", 60);
                    }
                    return self.qa_hold(ctx, run, 100);
                }
                let sent = self.qa_sent("QA-TOOL-Q");
                run.record(sent == 0 && self.pending_prompts == vec!["QA-TOOL-Q".to_string()], "[P1-14] 工具调用不是最终回答：队列暂停", &format!("sent_Q={sent} queue={:?} paused={}", self.pending_prompts, self.queue_paused));
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P1-15：截断与断流 ---------------------------------------------------------------
    fn qa_p1_trunc(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        const CASES: [(&str, &str, TurnEnd, &str, bool); 7] = [
            ("QA-LEN", r#"[["text","这是半句"],["finish","length"],["done"]]"#, TurnEnd::Truncated, "这是半句", true),
            ("QA-EOF", r#"[["text","半句后断开"],["eof"]]"#, TurnEnd::Broken, "半句后断开", true),
            ("QA-BAD", r#"[["text","正文"],["bad","{not json"],["finish","stop"],["done"]]"#, TurnEnd::ParseError, "正文", true),
            ("QA-ERR", r#"[["error_frame",{"type":"server_error","message":"engine ended"}],["done"]]"#, TurnEnd::ServerError, "engine ended", false),
            ("QA-NOTERM", r#"[["text","没有结束状态"],["done"]]"#, TurnEnd::Broken, "没有结束状态", true),
            ("QA-HTTP", r#"[["text","写了一半"],["http",503,{"error":{"message":"busy"}}]]"#, TurnEnd::ServerError, "写了一半", true),
            ("QA-OK", r#"[["text","完整回答"],["finish","stop"],["done"]]"#, TurnEnd::Completed, "完整回答", true),
        ];
        let elapsed = run.step_t0.elapsed();
        let idx = (run.phase / 2) as usize;
        let starting = run.phase % 2 == 0;
        if idx >= CASES.len() {
            self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
        }
        let (prefix, script, want_end, want_text, keep_text) = CASES[idx];
        if starting {
            if !self.qa_ready() {
                if elapsed > Duration::from_secs(120) {
                    self.qa_timeout_exit(run, "[P1-15] 服务就绪", 120);
                }
                return self.qa_hold(ctx, run, 150);
            }
            if idx == 0 {
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("截断与断流测试");
            }
            self.qa_fake_post("queue", &format!("{{\"script\":{script}}}"));
            self.chat_input = prefix.to_string();
            self.send_chat();
            run.phase += 1;
            run.step_t0 = Instant::now();
            return self.qa_hold(ctx, run, 100);
        }
        if self.chat_busy || self.qa_sent(prefix) == 0 || elapsed < Duration::from_millis(400) {
            if elapsed > Duration::from_secs(60) {
                self.qa_timeout_exit(run, "[P1-15] 本轮结束", 60);
            }
            return self.qa_hold(ctx, run, 80);
        }
        let last = self.qa_last();
        let end = self.qa_end();
        let note = last.stats.as_ref().map(|s| s.note.clone()).unwrap_or_default();
        let text_ok = last.text.contains(want_text) || last.reasoning.contains(want_text) || note.contains(want_text);
        let _ = keep_text;
        let all = self.qa_fake_records();
        let went_to_history = all.iter().filter(|r| r.contains(&format!("\"last_non_system_text\": \"{prefix}"))).count();
        run.record(end == want_end, &format!("[P1-15] {prefix}：终态是 {want_end:?}"), &format!("end={end:?} error={}", last.error));
        run.record(text_ok, &format!("[P1-15] {prefix}：内容/原因保留在界面上"), &format!("text={:?} error_flag={}", last.text.chars().take(60).collect::<String>(), last.error));
        let _ = went_to_history;
        run.phase += 1;
        run.step_t0 = Instant::now();
        self.qa_hold(ctx, run, 60);
    }

    // ---- P1-16：无进展与迟到流 -----------------------------------------------------------
    fn qa_p1_stall(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-16] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fake_post("queue", r#"{"script":[["hold",8],["text","迟到的正文"],["finish","stop"],["done"]]}"#);
                self.qa_fresh("无进展测试");
                self.chat_input = "QA-STALL-1".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            1 => {
                if self.chat_busy || self.qa_sent("QA-STALL-1") == 0 {
                    if elapsed > Duration::from_secs(25) {
                        self.qa_timeout_exit(run, "[P1-16] 长静默结束", 25);
                    }
                    return self.qa_hold(ctx, run, 100);
                }
                if elapsed < Duration::from_millis(500) {
                    return self.qa_hold(ctx, run, 100);
                }
                let secs = elapsed.as_secs_f64();
                let last = self.qa_last();
                run.record(self.qa_end() == TurnEnd::TimedOut && (2.0..=6.5).contains(&secs), "[P1-16] 长时间没有新内容时按超时结束（约 3 秒）", &format!("end={:?} waited={secs:.1}s", self.qa_end()));
                run.record(!last.text.contains("迟到的正文"), "[P1-16] 超时之后迟到的正文不再写入本轮", &format!("text={:?}", last.text.chars().take(40).collect::<String>()));
                let note = last.stats.as_ref().map(|s| s.note.clone()).unwrap_or_default();
                run.record(last.text.contains("没有新内容") || note.contains("没有新内容"), "[P1-16] 超时原因在界面上说明", &format!("note={note:?}"));
                self.qa_fake_post("queue", r#"{"script":[["hold",8],["text","迟到的正文"],["finish","stop"],["done"]]}"#);
                self.chat_input = "QA-STALL-2".to_string();
                self.send_chat();
                run.phase = 2;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            2 => {
                if self.chat_busy && self.qa_sent("QA-STALL-2") >= 1 {
                    self.chat_input = "QA-STALL-Q".to_string();
                    self.submit_input();
                    run.saved = self.active_chat_seq.to_string();
                    run.phase = 3;
                    run.step_t0 = Instant::now();
                } else if elapsed > Duration::from_secs(30) {
                    self.qa_timeout_exit(run, "[P1-16] 第二问进入生成", 30);
                }
                self.qa_hold(ctx, run, 40);
            }
            3 => {
                if elapsed >= Duration::from_millis(1200) {
                    self.esc_stop();
                    self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                    run.phase = 4;
                    run.step_t0 = Instant::now();
                }
                self.qa_hold(ctx, run, 60);
            }
            4 => {
                if self.chat_busy || elapsed < Duration::from_millis(600) {
                    if elapsed > Duration::from_secs(20) {
                        self.qa_timeout_exit(run, "[P1-16] 取消后本轮结束", 20);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                let seq: u64 = run.saved.parse().unwrap_or(0);
                let last = self.qa_last();
                run.record(self.qa_end() == TurnEnd::Cancelled && self.qa_sent("QA-STALL-Q") == 0 && self.pending_prompts == vec!["QA-STALL-Q".to_string()], "[P1-16] 用户取消后队列暂停，保留待发内容", &format!("end={:?} sent_Q={} queue={:?} paused={}", self.qa_end(), self.qa_sent("QA-STALL-Q"), self.pending_prompts, self.queue_paused));
                // 取消之后服务端还在继续写：这一轮的迟到内容不能出现
                self.on_chat_delta(seq, "LATE-STREAM-A".to_string(), false);
                let after = self.qa_last();
                run.record(!after.text.contains("LATE-STREAM-A") && !after.text.contains("迟到的正文"), "[P1-16] 取消后迟到的流内容不写入", &format!("text={:?}", after.text.chars().take(40).collect::<String>()));
                let _ = last;
                run.phase = 5;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 50);
            }
            _ => self.qa_p1_resume_and_check(ctx, run, "QA-STALL-Q", "QA-STALL-Q", "QA-STALL-Q", "LATE-STREAM-A", "", "", "[P1-16] 继续：只发送一次", "[P1-16] 迟到内容不写回下一轮", "[P1-16] 继续后输入框为空"),
        }
    }

    // ---- P1-08 / P1-09：按会话保存草稿与图片 ---------------------------------------------
    fn qa_p1_draft(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-08] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("草稿测试");
                self.chat_input = "QA-SEED".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            1 => {
                if self.chat_busy || self.chat_msgs.len() < 2 {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-08] 首轮结束", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                let conv1 = self.conv_id;
                let d1 = self.qa_fixture("qa_d1.txt", "DRAFT-ONE 的附件\n");
                self.attach_path(&d1, None);
                self.chat_input = "草稿一".to_string();
                self.new_conv();
                let conv2 = self.conv_id;
                run.saved = format!("{conv1} {conv2}");
                run.record(self.chat_input.is_empty() && self.attachments.is_empty(), "[P1-08] 新会话不带上一个会话的草稿", &format!("input={:?} att={:?}", self.chat_input, self.qa_att_names()));
                self.chat_input = "草稿二".to_string();
                self.switch_conv(conv1);
                run.record(self.chat_input == "草稿一" && self.qa_att_names() == vec!["qa_d1.txt".to_string()], "[P1-08] 切回会话一时草稿文字与附件恢复", &format!("input={:?} att={:?}", self.chat_input, self.qa_att_names()));
                self.switch_conv(conv2);
                run.record(self.chat_input == "草稿二" && self.attachments.is_empty(), "[P1-08] 会话二的草稿没有被会话一的覆盖", &format!("input={:?} att={:?}", self.chat_input, self.qa_att_names()));
                // 图片卡片属于所在会话
                let img = PathBuf::from(&self.workspace).join("img_a.png");
                self.add_image(ctx, &img.to_string_lossy(), false);
                let added = self.shots.len() == 1;
                self.switch_conv(conv1);
                run.record(added && self.shots.is_empty(), "[P1-09] 图片卡片不带到别的会话", &format!("added={added} shots_in_conv1={}", self.shots.len()));
                self.switch_conv(conv2);
                run.record(self.shots.len() == 1, "[P1-09] 切回后图片卡片还在", &format!("shots_in_conv2={}", self.shots.len()));
                self.shots.clear();
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P1-08：迟到与重复的结束事件 -----------------------------------------------------
    fn qa_p1_late(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-08] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                // 每个请求先停 1 秒再回答：A、B 都有一段「生成中」的窗口
                self.qa_fake_post("script", r#"{"script":[["sleep",1.0],["text","好的。"],["finish","stop"],["done"]]}"#);
                self.qa_fresh("迟到事件测试");
                self.chat_input = "QA-LATE-A".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            1 => {
                if self.chat_busy && self.qa_sent("QA-LATE-A") >= 1 {
                    run.saved = self.active_chat_seq.to_string();
                    self.chat_input = "QA-LATE-B".to_string();
                    self.submit_input();
                    run.phase = 2;
                    run.step_t0 = Instant::now();
                } else if elapsed > Duration::from_secs(60) {
                    self.qa_timeout_exit(run, "[P1-08] A 进入生成", 60);
                }
                self.qa_hold(ctx, run, 40);
            }
            2 => {
                // A 正常完成 → 队列里的 B 自动发出（这是期望行为）。此时重复投递 A 的结束事件。
                if !(self.chat_busy && self.qa_sent("QA-LATE-B") >= 1) {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-08] B 自动发出", 60);
                    }
                    return self.qa_hold(ctx, run, 60);
                }
                let seq_a: u64 = run.saved.parse().unwrap_or(0);
                let seq_b = self.active_chat_seq;
                run.saved2 = seq_b.to_string();
                self.on_chat_done(seq_a, ChatStats::default());
                self.on_chat_delta(seq_a, "LATE-A-DELTA".to_string(), false);
                let last = self.qa_last();
                run.record(self.chat_busy && self.qa_sent("QA-LATE-B") == 1 && self.chat_msgs.len() == 4, "[P1-08] 重复的结束事件不会重复发送", &format!("busy={} sent_B={} msgs={}", self.chat_busy, self.qa_sent("QA-LATE-B"), self.chat_msgs.len()));
                run.record(!last.text.contains("LATE-A-DELTA"), "[P1-08] 旧一轮的迟到内容不写进新一轮", &format!("text={:?}", last.text.chars().take(40).collect::<String>()));
                run.phase = 3;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 60);
            }
            3 => {
                if self.chat_busy || elapsed < Duration::from_millis(800) {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-08] B 结束", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                let seq_b: u64 = run.saved2.parse().unwrap_or(0);
                self.on_chat_done(seq_b, ChatStats::default());
                run.record(!self.chat_busy && self.qa_sent("QA-LATE-B") == 1 && self.pending_prompts.is_empty(), "[P1-08] 空闲时重复的结束事件不触发任何发送", &format!("busy={} sent_B={} queue={:?}", self.chat_busy, self.qa_sent("QA-LATE-B"), self.pending_prompts));
                // 生成中切换会话：旧会话的队列与草稿不能串到新会话
                let conv1 = self.conv_id;
                run.saved = conv1.to_string();
                self.qa_fake_post("script", &format!("{{\"script\":{HOLD}}}"));
                self.chat_input = "QA-LATE-C".to_string();
                self.send_chat();
                run.phase = 4;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            4 => {
                if self.chat_busy && self.qa_sent("QA-LATE-C") >= 1 {
                    self.chat_input = "QA-LATE-D".to_string();
                    self.submit_input();
                    self.chat_input = "草稿X".to_string();
                    self.new_conv();
                    self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                    run.phase = 5;
                    run.step_t0 = Instant::now();
                } else if elapsed > Duration::from_secs(60) {
                    self.qa_timeout_exit(run, "[P1-08] C 进入生成", 60);
                }
                self.qa_hold(ctx, run, 40);
            }
            5 => {
                if elapsed < Duration::from_millis(1500) {
                    return self.qa_hold(ctx, run, 100);
                }
                run.record(!self.chat_busy && self.chat_msgs.is_empty(), "[P1-08] 切换会话后不再等待旧会话的结果", &format!("busy={} msgs={}", self.chat_busy, self.chat_msgs.len()));
                run.record(self.qa_sent("QA-LATE-D") == 0 && self.pending_prompts.is_empty(), "[P1-08] 旧会话的队列不会发到新会话", &format!("sent_D={} queue={:?}", self.qa_sent("QA-LATE-D"), self.pending_prompts));
                let conv1: u64 = run.saved.parse().unwrap_or(0);
                self.switch_conv(conv1);
                run.record(self.chat_input == "草稿X" && self.pending_prompts == vec!["QA-LATE-D".to_string()], "[P1-08] 切回原会话：草稿与它自己的队列恢复", &format!("input={:?} queue={:?} paused={}", self.chat_input, self.pending_prompts, self.queue_paused));
                run.phase = 6;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            6 => {
                if elapsed < Duration::from_millis(1500) {
                    return self.qa_hold(ctx, run, 100);
                }
                run.record(self.qa_sent("QA-LATE-D") == 0 && !self.chat_busy, "[P1-08] 等待上次结果期间不自动发送", &format!("sent_D={} busy={}", self.qa_sent("QA-LATE-D"), self.chat_busy));
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P1-09 / P1-10：图片归属、未就绪 -------------------------------------------------
    fn qa_p1_images(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        let ws = PathBuf::from(&self.workspace);
        match run.phase {
            0 => {
                if !self.qa_ready() || elapsed < Duration::from_millis(600) {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-09] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("图片测试");
                // 假识别：按图片文件内容决定文字，并让先加入的那张更晚返回（回调逆序）
                self.ocr_fn = Some(Arc::new(|p: &Path| -> OcrOutcome {
                    let bytes = std::fs::read(p).unwrap_or_default();
                    if bytes.len() == 73 {
                        thread::sleep(Duration::from_millis(700));
                        OcrOutcome::Text("OCR-TEXT-A".into())
                    } else if bytes.len() == 74 {
                        thread::sleep(Duration::from_millis(150));
                        OcrOutcome::Text("OCR-TEXT-B".into())
                    } else {
                        OcrOutcome::NoText
                    }
                }));
                let a = ws.join("img_a.png");
                let b = ws.join("img_b.png");
                self.add_image(ctx, &a.to_string_lossy(), false);
                self.add_image(ctx, &b.to_string_lossy(), false);
                run.record(self.shots.len() == 2, "[P1-09] 同一秒加入两张图片得到两张卡片", &format!("shots={}", self.shots.len()));
                let paths: Vec<String> = self.shots.iter().map(|s| s.path.clone()).collect();
                let distinct = paths.len() == 2 && paths[0] != paths[1] && paths.iter().all(|p| Path::new(p).exists());
                run.record(distinct, "[P1-09] 两张图片的文件路径不冲突、都还在磁盘上", &format!("{paths:?}"));
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 300);
            }
            1 => {
                if elapsed < Duration::from_millis(1600) {
                    return self.qa_hold(ctx, run, 150);
                }
                let mut ok = self.shots.len() == 2;
                let mut detail = String::new();
                for s in &self.shots {
                    let bytes = std::fs::read(&s.path).map(|b| b.len()).unwrap_or(0);
                    let want = if bytes == 73 { "OCR-TEXT-A" } else { "OCR-TEXT-B" };
                    let got = s.ocr.clone().unwrap_or_default();
                    detail.push_str(&format!("[{} bytes={} pending={} ocr={:?}] ", s.name, bytes, s.ocr_pending, got));
                    ok &= !s.ocr_pending && got == want;
                }
                run.record(ok, "[P1-09] 回调逆序时识别文字仍各归各的图片", &detail);
                // 删除卡片之后才到达的识别结果，不能把图片复活
                self.ocr_fn = Some(Arc::new(|_p: &Path| -> OcrOutcome {
                    thread::sleep(Duration::from_millis(1200));
                    OcrOutcome::Text("OCR-TEXT-LATE".into())
                }));
                let a = ws.join("img_a.png");
                self.add_image(ctx, &a.to_string_lossy(), false);
                let third = self.shots.len() == 3;
                self.shots.remove(self.shots.len().saturating_sub(1));
                run.saved = if third { "1" } else { "0" }.to_string();
                run.phase = 2;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 300);
            }
            2 => {
                if elapsed < Duration::from_millis(1700) {
                    return self.qa_hold(ctx, run, 150);
                }
                run.record(run.saved == "1" && self.shots.len() == 2, "[P1-10] 删除卡片后到达的识别结果不会复活图片", &format!("third_added={} shots_now={}", run.saved, self.shots.len()));
                // 无文字 vs 识别失败必须可区分
                self.ocr_fn = Some(Arc::new(|p: &Path| -> OcrOutcome {
                    thread::sleep(Duration::from_millis(200));
                    if std::fs::read(p).map(|b| b.len()).unwrap_or(0) == 73 {
                        OcrOutcome::Text("   ".into())
                    } else {
                        OcrOutcome::Failed("模拟的识别失败".into())
                    }
                }));
                let a = ws.join("img_a.png");
                let b = ws.join("img_b.png");
                self.shots.clear();
                self.add_image(ctx, &a.to_string_lossy(), false);
                self.add_image(ctx, &b.to_string_lossy(), false);
                run.phase = 3;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 300);
            }
            3 => {
                if elapsed < Duration::from_millis(900) {
                    return self.qa_hold(ctx, run, 150);
                }
                let (sa, sb) = (self.shots.first().cloned().unwrap_or_else(empty_shot), self.shots.get(1).cloned().unwrap_or_else(empty_shot));
                run.record(!sa.ocr_pending && sa.ocr_state_label() == "无文字", "[P1-10] 识别完成但没有文字：显示「无文字」", &format!("state={}", sa.ocr_state_label()));
                run.record(!sb.ocr_pending && sb.ocr_state_label() == "失败", "[P1-10] 识别失败：显示「失败」（与无文字可区分）", &format!("state={}", sb.ocr_state_label()));
                // 识别中发送：等待识别完成再发，附件里带上识别文字
                self.ocr_fn = Some(Arc::new(|p: &Path| -> OcrOutcome {
                    thread::sleep(Duration::from_millis(900));
                    if std::fs::read(p).map(|b| b.len()).unwrap_or(0) == 73 {
                        OcrOutcome::Text("OCR-WAIT-A".into())
                    } else {
                        OcrOutcome::Text("OCR-WAIT-B".into())
                    }
                }));
                self.shots.clear();
                self.chat_msgs.clear();
                self.add_image(ctx, &a_to_string(&ws), false);
                self.chat_input = "QA-IMG-SEND".to_string();
                self.send_chat();
                run.phase = 4;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            4 => {
                if elapsed < Duration::from_millis(350) {
                    let sent = self.qa_sent("QA-IMG-SEND");
                    run.saved2 = if sent == 0 { "waited" } else { "sent_while_pending" }.to_string();
                    return self.qa_hold(ctx, run, 60);
                }
                // 等识别完成后的那次发送真正到达假模型（最多 8 秒）
                if self.qa_sent("QA-IMG-SEND") == 0 && elapsed < Duration::from_secs(8) {
                    return self.qa_hold(ctx, run, 120);
                }
                let has_a = self.qa_request_has("QA-IMG-SEND", "OCR-WAIT-A");
                let no_text = self.qa_request_has("QA-IMG-SEND", "未识别出文字");
                run.record(run.saved2 == "waited", "[P1-10] 识别中发送：先等识别完成，不把识别中的图片当「未识别出文字」发出去", &format!("at_350ms={} ", run.saved2));
                run.record(has_a && !no_text, "[P1-10] 请求里带上这张图片的识别文字", &format!("has_ocr_text={has_a} sent_as_unrecognized={no_text}"));
                self.shots.clear();
                // 识别失败的卡片：点「重试识别」后拿到文字
                self.ocr_fn = Some(Arc::new(|_p: &Path| -> OcrOutcome {
                    thread::sleep(Duration::from_millis(250));
                    OcrOutcome::Failed("模拟的识别失败".into())
                }));
                let b = ws.join("img_b.png");
                self.add_image(ctx, &b.to_string_lossy(), false);
                run.phase = 5;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 300);
            }
            5 => {
                if elapsed < Duration::from_millis(700) {
                    return self.qa_hold(ctx, run, 120);
                }
                let s = self.shots.last().cloned().unwrap_or_else(empty_shot);
                run.record(!s.ocr_pending && s.ocr_state_label() == "失败", "[P1-10] 识别失败的卡片显示「失败」（重试的前置）", &format!("state={}", s.ocr_state_label()));
                self.ocr_fn = Some(Arc::new(|_p: &Path| -> OcrOutcome {
                    thread::sleep(Duration::from_millis(250));
                    OcrOutcome::Text("OCR-RETRY".into())
                }));
                if let Some(i) = self.shots.len().checked_sub(1) {
                    self.retry_ocr(i);
                }
                run.phase = 6;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 300);
            }
            6 => {
                if elapsed < Duration::from_millis(700) {
                    return self.qa_hold(ctx, run, 120);
                }
                let s = self.shots.last().cloned().unwrap_or_else(empty_shot);
                run.record(!s.ocr_pending && s.ocr.as_deref() == Some("OCR-RETRY"), "[P1-10] 重试识别：结果写回同一张卡片", &format!("state={} ocr={:?}", s.ocr_state_label(), s.ocr));
                // 识别中发送：先等；点「跳过识别，直接发送」后立刻发出并注明没有等待
                self.ocr_fn = Some(Arc::new(|_p: &Path| -> OcrOutcome {
                    thread::sleep(Duration::from_millis(3000));
                    OcrOutcome::Text("OCR-SLOW".into())
                }));
                self.shots.clear();
                self.chat_msgs.clear();
                let a = ws.join("img_a.png");
                self.add_image(ctx, &a.to_string_lossy(), false);
                self.chat_input = "QA-IMG-SKIP".to_string();
                let sent = self.send_chat();
                run.saved = if !sent && self.waiting_ocr.is_some() { "waiting" } else { "sent" }.to_string();
                self.skip_ocr_once = true; // 「跳过识别，直接发送」链接做的事
                self.send_pending_now();
                run.phase = 7;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 120);
            }
            7 => {
                if self.qa_sent("QA-IMG-SKIP") == 0 {
                    if elapsed > Duration::from_secs(8) {
                        self.qa_timeout_exit(run, "[P1-10] 跳过识别后的发送到达假模型", 8);
                    }
                    return self.qa_hold(ctx, run, 120);
                }
                let skipped = self.qa_request_has("QA-IMG-SKIP", "（图片，没有等待文字识别）");
                run.record(run.saved == "waiting" && skipped && self.shots.is_empty(), "[P1-10] 识别中发送后点「跳过识别」：立刻发送并注明没有等待识别", &format!("first={} skipped={skipped} shots={}", run.saved, self.shots.len()));
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P1-11：附件异常 -----------------------------------------------------------------
    fn qa_p1_attach(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-11] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("附件异常测试");
                // 二进制
                let bin = self.qa_fixture("qa_bin.dat", "a\0b\0c");
                self.toast = None;
                self.attach_path(&bin, None);
                run.record(self.attachments.is_empty() && self.qa_toast_is_err(), "[P1-11] 二进制文件：拒绝并提示", &format!("att={} toast={:?}", self.attachments.len(), self.qa_toast_text()));
                // 过大
                let big = self.qa_fixture("qa_big.txt", &"x".repeat(200 * 1024));
                self.toast = None;
                self.attach_path(&big, None);
                run.record(self.attachments.is_empty() && self.qa_toast_is_err(), "[P1-11] 超过 128KB：拒绝并提示", &format!("att={} toast={:?}", self.attachments.len(), self.qa_toast_text()));
                let _ = std::fs::remove_file(&big);
                // 同名不同目录
                let d1 = self.chats_dir.parent().unwrap_or(&self.chats_dir).join("qa_dir1");
                let d2 = self.chats_dir.parent().unwrap_or(&self.chats_dir).join("qa_dir2");
                let _ = std::fs::create_dir_all(&d1);
                let _ = std::fs::create_dir_all(&d2);
                let n1 = d1.join("notes.txt");
                let n2 = d2.join("notes.txt");
                let _ = std::fs::write(&n1, "NOTES-ONE\n");
                let _ = std::fs::write(&n2, "NOTES-TWO\n");
                self.toast = None;
                self.attach_path(&n1, None);
                self.toast = None;
                self.attach_path(&n2, None);
                let both = self.attachments.len() == 2 && self.attachments.iter().any(|a| a.content.contains("NOTES-ONE")) && self.attachments.iter().any(|a| a.content.contains("NOTES-TWO"));
                let told = self.qa_toast_is_err() || self.qa_toast_text().contains("notes.txt");
                run.record(both || (self.attachments.len() == 1 && self.qa_toast_is_err()), "[P1-11] 同名附件：两个都带上，或明确提示第二个没带（不静默忽略）", &format!("att={} toast={:?}", self.attachments.len(), self.qa_toast_text()));
                let _ = told;
                // 发送范围可见：卡片上显示什么就会发什么
                let shown: Vec<String> = self.attachments.iter().map(|a| a.name.clone()).collect();
                run.record(shown.len() == self.attachments.len(), "[P1-11] 待发附件列表与将要发送的内容一致", &format!("{shown:?}"));
                self.chat_input = "QA-ATTACH-1".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            1 => {
                if self.chat_busy || self.qa_sent("QA-ATTACH-1") == 0 || elapsed < Duration::from_millis(400) {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-11] 本轮结束", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                let one = self.qa_request_has("QA-ATTACH-1", "NOTES-ONE");
                let two = self.qa_request_has("QA-ATTACH-1", "NOTES-TWO");
                run.record(one && two, "[P1-11] 出站请求带上可见的全部附件", &format!("one={one} two={two}"));
                // 附加之后文件消失 / 被修改
                let gone = self.qa_fixture("qa_gone.txt", "GONE-FILE 内容\n");
                let changed = self.qa_fixture("qa_changed.txt", "CHANGED-FILE 原内容\n");
                self.attach_path(&gone, None);
                self.attach_path(&changed, None);
                let _ = std::fs::remove_file(&gone);
                let _ = std::fs::write(&changed, "CHANGED-FILE 改过以后的内容，比原来的长一些\n");
                self.toast = None;
                self.chat_input = "QA-ATTACH-2".to_string();
                self.send_chat();
                run.phase = 2;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            2 => {
                if self.chat_busy || self.qa_sent("QA-ATTACH-2") == 0 || elapsed < Duration::from_millis(500) {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-11] 第二轮结束", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                let sent_old = self.qa_request_has("QA-ATTACH-2", "GONE-FILE 内容");
                let told = self.qa_toast_text();
                run.record(sent_old && (told.contains("不存在") || told.contains("修改")), "[P1-11] 附件在附加之后消失或被修改：发送的是附加时的内容，并明确告知", &format!("sent_snapshot={sent_old} toast={told:?}"));
                // @一个不存在的文件：不能悄悄当作没这回事
                self.chat_input = "看看 @qa_missing_file.txt 怎么写".to_string();
                self.toast = None;
                self.send_chat();
                let t = self.qa_toast_text();
                run.record(t.contains("qa_missing_file.txt"), "[P1-11] @不存在的文件：明确提示没有附加", &format!("toast={t:?} sent={}", self.qa_sent("看看 @qa_missing_file.txt")));
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P1-12：正常流 -------------------------------------------------------------------
    fn qa_p1_stream(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        const WANT: &str = "你好，世界。第二段：中文多字节分片。";
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        self.qa_timeout_exit(run, "[P1-12] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("dribble", r#"{"n":3,"delay":0.004}"#);
                self.qa_fake_post("script", &format!("{{\"script\":[[\"text\",{WANT_JSON},1],[\"finish\",\"stop\"],[\"done\"]]}}"));
                self.qa_fresh("流式分片测试");
                self.chat_input = "QA-STREAM".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 100);
            }
            1 => {
                if self.chat_busy || self.qa_sent("QA-STREAM") == 0 || elapsed < Duration::from_millis(500) {
                    if elapsed > Duration::from_secs(60) {
                        self.qa_timeout_exit(run, "[P1-12] 本轮结束", 60);
                    }
                    return self.qa_hold(ctx, run, 100);
                }
                let last = self.qa_last();
                let shown_once = last.text == WANT;
                let saved = std::fs::read_to_string(conv_path(&self.chats_dir, self.conv_id)).map(|t| t.contains(&esc_field(WANT))).unwrap_or(false);
                let st = last.stats.clone().unwrap_or_default();
                run.record(shown_once, "[P1-12] 中文多字节分片：正文完整且只显示一次", &format!("text={:?}", last.text));
                run.record(saved, "[P1-12] 完整正文正确记入历史", "");
                run.record(st.end == TurnEnd::Completed && st.completion_tokens == WANT.chars().count() as u32 && st.prompt_tokens > 0 && st.ttft_ms <= st.total_ms, "[P1-12] 有效结束标记与 usage：终态为完成，token 取自 usage", &format!("end={:?} completion={} prompt={} ttft={} total={}", st.end, st.completion_tokens, st.prompt_tokens, st.ttft_ms, st.total_ms));
                self.qa_fake_post("dribble", r#"{"n":0}"#);
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }
}

fn a_to_string(ws: &Path) -> String {
    ws.join("img_a.png").to_string_lossy().to_string()
}
