//! P2 验收用的 QA 场景（隔离候选 + 假模型）。
//! 覆盖 P2-01…P2-07：出站历史保留/极小预算/冲突拒发/用量分列/摘要边界/计时里程碑/思考档字段。
use super::*;

const QUICK: &str = r#"[["text","好的。"],["finish","stop"],["done"]]"#;

fn p2_noisy(seed: &mut u64, n: usize) -> String {
    (0..n)
        .map(|_| {
            *seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            (b'a' + ((*seed >> 16) % 26) as u8) as char
        })
        .collect()
}

impl GuiApp {
    fn qa_p2_rec(&self, prefix: &str) -> String {
        let needle = format!("\"last_non_system_text\": \"{prefix}");
        self.qa_fake_records()
            .into_iter()
            .find(|r| r.contains(&needle))
            .unwrap_or_default()
    }

    pub(super) fn qa_p2_poll(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let name = run
            .script
            .split(['+', ','])
            .next()
            .unwrap_or("")
            .to_string();
        if name == "p2samples" {
            return self.qa_p2_samples(ctx, run);
        }
        if run.started.elapsed() > Duration::from_secs(300) {
            qa_hard_exit(3);
        }
        match name.as_str() {
            "p2hist" => self.qa_p2_hist(ctx, run),
            "p2small" => self.qa_p2_small(ctx, run),
            "p2timing" => self.qa_p2_timing(ctx, run),
            "p2effort" => self.qa_p2_effort(ctx, run),
            _ => {
                run.record(false, "未知 P2 QA 脚本", &name);
                self.qa_write_exit(run, 1);
            }
        }
    }

    // ---- P2-01 / P2-04：30 轮历史保留、空占位/推理不发送、本次估算与上次实测分列 ----------
    fn qa_p2_hist(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        const R1_MARK: &str = "P2-RAND-7F3A9C";
        const ATT_MARK: &str = "P2-ATTACH-X1Y2Z3";
        const ERR_MARK: &str = "ERR-PLACEHOLDER";
        const REASON_INIT: &str = "SECRET-REASONING-INIT";
        const REASON_LATE: &str = "SECRET-REASONING-HISTORY";
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 if run.step == 0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        return self.qa_timeout_exit(run, "[P2-01] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("P2-01 历史保留");
                self.chat_effort = "high".to_string();
                self.chat_max_tokens = 512;
                self.chat_msgs.clear();
                let u1 = ChatMsg::user(
                    format!("QA-P2-R1 第一轮随机代号 {R1_MARK}"),
                    vec![Attach {
                        name: "p2_round1.txt".into(),
                        content: format!("{ATT_MARK} 首轮附件内容"),
                        src: None,
                    }],
                );
                let mut a1 = ChatMsg::assistant();
                a1.text = "回答1 内容".into();
                a1.reasoning = REASON_INIT.into();
                a1.stats = Some(ChatStats { end: TurnEnd::Completed, ..Default::default() });
                let placeholder = ChatMsg::assistant();
                let mut err = ChatMsg::assistant();
                err.error = true;
                err.text = ERR_MARK.into();
                self.chat_msgs.push(u1);
                self.chat_msgs.push(a1);
                self.chat_msgs.push(placeholder);
                self.chat_msgs.push(err);
                for x in 2..=14 {
                    self.chat_msgs.push(ChatMsg::user(format!("QA-P2-R{x} 回合"), vec![]));
                    let mut a = ChatMsg::assistant();
                    a.text = format!("回答{x} 内容");
                    a.stats = Some(ChatStats { end: TurnEnd::Completed, ..Default::default() });
                    self.chat_msgs.push(a);
                }
                run.step = 15;
                run.phase = 0;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 80);
            }
            0 => {
                let r = run.step;
                self.chat_input = format!("QA-P2-R{r} 回合");
                let sent = self.send_chat();
                run.record(sent, &format!("[P2-01] 第{r}轮发出请求"), &format!("sent={sent}"));
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 80);
            }
            1 => {
                let r = run.step;
                let prefix = format!("QA-P2-R{r} 回合");
                if self.chat_busy || self.qa_sent(&prefix) == 0 || elapsed < Duration::from_millis(250) {
                    if elapsed > Duration::from_secs(60) {
                        return self.qa_timeout_exit(run, &format!("[P2-01] 第{r}轮结束"), 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                if r == 15 || r == 16 || r == 30 {
                    let rec = self.qa_p2_rec(&prefix);
                    let has_r1 = rec.contains(R1_MARK) && rec.contains(ATT_MARK);
                    let clean = !rec.contains(ERR_MARK) && !rec.contains(REASON_INIT) && !rec.contains(REASON_LATE);
                    run.record(
                        has_r1 && clean,
                        &format!("[P2-01] 第{r}轮出站体保留首轮标记与附件，不含空占位/错误/推理草稿"),
                        &format!("r1={has_r1} marker={} attach={} clean={clean}", rec.contains(R1_MARK), rec.contains(ATT_MARK)),
                    );
                    let prev_ok = rec.contains("QA-P2-R2 回合")
                        && (r != 30 || rec.contains("QA-P2-R29 回合"));
                    run.record(prev_ok, &format!("[P2-01] 第{r}轮出站体带前序轮次"), &format!("len={}", rec.len()));
                }
                if r == 15 {
                    // P2-04：草稿/附件增加估算；历史推理不进入估算也不发送
                    let base = self.ctx_plan();
                    self.chat_input = "草稿 DRAFT-EST 内容".into();
                    let p_draft = self.ctx_plan();
                    self.chat_input.clear();
                    run.record(
                        p_draft.estimated_send_total > base.estimated_send_total && p_draft.history_tokens > base.history_tokens,
                        "[P2-04] 未发送草稿计入本次预计发送",
                        &format!("base={} draft={}", base.estimated_send_total, p_draft.estimated_send_total),
                    );
                    self.attachments.push(Attach {
                        name: "draft_est.txt".into(),
                        content: "附件 EST-ATTACH 内容".repeat(20),
                        src: None,
                    });
                    let p_att = self.ctx_plan();
                    self.attachments.clear();
                    run.record(
                        p_att.attachment_tokens > base.attachment_tokens && p_att.estimated_send_total > base.estimated_send_total,
                        "[P2-04] 待发附件单列占用并计入本次预计发送",
                        &format!("att_base={} att_new={} total={}", base.attachment_tokens, p_att.attachment_tokens, p_att.estimated_send_total),
                    );
                    if let Some(last) = self.chat_msgs.last_mut() {
                        last.reasoning = REASON_LATE.to_string();
                    }
                    let p_reason = self.ctx_plan();
                    run.record(
                        p_reason.estimated_send_total == base.estimated_send_total && p_reason.attachment_tokens == base.attachment_tokens,
                        "[P2-04] 历史推理草稿不计入发送预算",
                        &format!("base={} with_reason={}", base.estimated_send_total, p_reason.estimated_send_total),
                    );
                    run.step = 16;
                    run.phase = 0;
                    run.step_t0 = Instant::now();
                    return self.qa_hold(ctx, run, 60);
                }
                if r == 16 {
                    for x in 17..=29 {
                        self.chat_msgs.push(ChatMsg::user(format!("QA-P2-R{x} 回合"), vec![]));
                        let mut a = ChatMsg::assistant();
                        a.text = format!("回答{x} 内容");
                        a.stats = Some(ChatStats { end: TurnEnd::Completed, ..Default::default() });
                        self.chat_msgs.push(a);
                    }
                    run.step = 30;
                    run.phase = 0;
                    run.step_t0 = Instant::now();
                    return self.qa_hold(ctx, run, 60);
                }
                if r == 30 {
                    let last = self.qa_last();
                    let st = last.stats.clone().unwrap_or_default();
                    let plan = self.ctx_plan();
                    let actual = plan.last_actual;
                    let actual_ok = actual
                        .map(|a| a.usage_reported && a.prompt_tokens == st.prompt_tokens as u64 && a.completion_tokens == st.completion_tokens as u64 && st.prompt_tokens > 0)
                        .unwrap_or(false);
                    run.record(
                        actual_ok,
                        "[P2-04] 上次实测用量取自服务端 usage 并与统计一致",
                        &format!("actual={:?} stats=({},{})", plan.last_actual.map(|a| (a.prompt_tokens, a.completion_tokens, a.usage_reported)), st.prompt_tokens, st.completion_tokens),
                    );
                    let lines = ctx_plan_lines(&plan).into_iter().map(|x| x.0).collect::<Vec<_>>().join("\n");
                    run.record(
                        lines.contains("本次预计发送：约") && lines.contains("上次实际用量：输入") && lines.contains("服务端 usage") && lines.contains("附件占用：约"),
                        "[P2-04] 气泡分列本次估算 / 上次实测 / 附件占用",
                        &lines.chars().take(300).collect::<String>(),
                    );
                    let no_reason = plan.history.iter().all(|(_, t)| !t.contains(REASON_INIT) && !t.contains(REASON_LATE));
                    run.record(no_reason, "[P2-01] 最终出站清单不含推理草稿", "");
                    run.record(plan.omitted.is_empty(), "[P2-01] 预算充足时 30 轮无省略", &format!("omitted={:?}", plan.omitted));
                    self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
                }
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P2-02 / P2-03 / P2-05：极小预算省略、摘要边界、预算冲突拒发 ---------------------
    fn qa_p2_small(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 if run.step == 0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        return self.qa_timeout_exit(run, "[P2-02] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("P2-02 极小预算");
                self.chat_effort = "high".to_string();
                self.chat_max_tokens = 256;
                self.settings.context = "4k".to_string();
                self.chat_msgs.clear();
                let mut seed: u64 = 0x2468_ACE1;
                let u1 = ChatMsg::user(
                    "P2S-U1 固定约束 RAND-SMALL".into(),
                    vec![Attach {
                        name: "small.txt".into(),
                        content: "SMALL-ATTACH-9Z 固定约束附件".into(),
                        src: None,
                    }],
                );
                let mut a1 = ChatMsg::assistant();
                a1.text = "P2S-A1 回答".into();
                a1.stats = Some(ChatStats { end: TurnEnd::Completed, ..Default::default() });
                let mut u1 = u1;
                u1.pinned = true;
                self.chat_msgs.push(u1);
                self.chat_msgs.push(a1);
                for r in 2..=11 {
                    let fill_a = p2_noisy(&mut seed, 800);
                    let fill_b = p2_noisy(&mut seed, 800);
                    let mut u = ChatMsg::user(format!("P2S-U{r} {fill_a}"), vec![]);
                    if r == 3 {
                        u.pinned = false;
                    }
                    let mut a = ChatMsg::assistant();
                    if r == 3 {
                        a.text = format!("P2S-A3-ToolCall {fill_b}");
                        a.stats = Some(ChatStats { end: TurnEnd::ToolCall, ..Default::default() });
                    } else {
                        a.text = format!("P2S-A{r} {fill_b}");
                        a.stats = Some(ChatStats { end: TurnEnd::Completed, ..Default::default() });
                    }
                    self.chat_msgs.push(u);
                    self.chat_msgs.push(a);
                }
                self.chat_input = "P2S-U12 当前问题".to_string();
                let before_len = self.chat_msgs.len();
                let plan = self.ctx_plan();
                let has = |needle: &str| plan.history.iter().any(|(_, t)| t.contains(needle));
                let pair_ok = (2..=11).all(|r| {
                    let u = has(&format!("P2S-U{r} "));
                    let a = has(&format!("P2S-A{r} ")) || (r == 3 && has("P2S-A3-ToolCall "));
                    u == a
                });
                run.record(
                    !plan.over_budget && plan.conflict.is_none() && !plan.omitted.is_empty(),
                    "[P2-02] 极小上限下自动省略完整旧轮次而非静默裁切",
                    &format!("budget={} limit={} omitted={:?} conflict={:?}", plan.budget_for_history, plan.effective_limit, plan.omitted, plan.conflict),
                );
                run.record(
                    has("P2S-U1 固定约束") && has("SMALL-ATTACH-9Z"),
                    "[P2-02] 固定约束轮与附件必留",
                    "",
                );
                run.record(
                    has("P2S-U3 ") && has("P2S-A3-ToolCall ") && has("P2S-U12 当前问题"),
                    "[P2-02] 工具调用完整轮与当前问题必留",
                    &format!("u3={} a3={} cur={}", has("P2S-U3 "), has("P2S-A3-ToolCall "), has("P2S-U12 当前问题")),
                );
                run.record(pair_ok, "[P2-02] 保留/省略都以完整轮次为单位", "");
                run.record(
                    plan.omitted.iter().any(|(a, b)| *a <= 2 && 2 <= *b),
                    "[P2-02] 第 2 轮被完整省略并记录范围",
                    &format!("omitted={:?}", plan.omitted),
                );
                let lines = ctx_plan_lines(&plan).into_iter().map(|x| x.0).collect::<Vec<_>>().join("\n");
                run.record(
                    lines.contains("已省略第") && lines.contains("共"),
                    "[P2-02] 显示省略了哪几轮及轮数",
                    &lines.chars().take(240).collect::<String>(),
                );
                run.record(
                    lines.contains("原记录仍在对话里可查看") && lines.contains("固定项已保留") && lines.contains("未实现自动摘要") && lines.contains("已固定保留：第1"),
                    "[P2-05] 摘要边界：原记录可查看、固定项保留、未实现自动摘要如实提示",
                    "",
                );
                run.record(
                    self.chat_msgs.len() == before_len && self.chat_msgs.iter().any(|m| m.text.contains("P2S-U2 ")),
                    "[P2-05] 省略不改动原对话记录",
                    &format!("msgs={} before={before_len}", self.chat_msgs.len()),
                );
                let sent = self.send_chat();
                run.record(sent, "[P2-02] 预算内可发送", &format!("sent={sent}"));
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 80);
            }
            1 => {
                let prefix = "P2S-U12 当前问题";
                if self.chat_busy || self.qa_sent(prefix) == 0 || elapsed < Duration::from_millis(250) {
                    if elapsed > Duration::from_secs(60) {
                        return self.qa_timeout_exit(run, "[P2-02] 本轮结束", 60);
                    }
                    return self.qa_hold(ctx, run, 80);
                }
                let rec = self.qa_p2_rec(prefix);
                let has = |m: &str| rec.contains(m);
                let kept = has("P2S-U1 固定约束") && has("SMALL-ATTACH-9Z") && has("P2S-U3 ") && has("P2S-A3-ToolCall ") && has("P2S-U12 当前问题");
                let cut2 = !has("P2S-U2 ") && !has("P2S-A2 ");
                run.record(
                    kept && cut2,
                    "[P2-02] 出站请求：固定/工具/当前保留，第 2 轮完整移除",
                    &format!("kept={kept} cut2={cut2}"),
                );
                // 记录行前部有 last_non_system_text 元数据，顺序只在 body/messages 内比较
                let body_start = rec.find("\"body\"").unwrap_or(0);
                let body = &rec[body_start..];
                let pos = |m: &str| body.find(m).unwrap_or(usize::MAX);
                let ordered = pos("P2S-U1 固定约束") < pos("P2S-A1 ")
                    && pos("P2S-A1 ") < pos("P2S-U3 ")
                    && pos("P2S-U3 ") < pos("P2S-A3-ToolCall ")
                    && pos("P2S-A3-ToolCall ") < pos("P2S-U12 当前问题");
                run.record(ordered, "[P2-02] 出站消息顺序与轮次一致", "");

                // P2-03：固定约束 + 附件已超上限 → 拒发、保留输入、无请求
                self.qa_fresh("P2-03 冲突");
                self.chat_effort = "high".to_string();
                self.chat_max_tokens = 256;
                self.settings.context = "4k".to_string();
                let mut u = ChatMsg::user(format!("P2C-PIN 固定约束 {}", "x".repeat(30_000)), vec![]);
                u.pinned = true;
                self.chat_msgs.push(u);
                let mut a = ChatMsg::assistant();
                a.text = "P2C-A 回答".into();
                a.stats = Some(ChatStats { end: TurnEnd::Completed, ..Default::default() });
                self.chat_msgs.push(a);
                self.chat_input = "P2C-当前问题".to_string();
                self.attachments.push(Attach {
                    name: "p2c.txt".into(),
                    content: "冲突附件内容".repeat(6000),
                    src: None,
                });
                self.qa_fake_post("reset", "{}");
                self.toast = None;
                let before = self.chat_msgs.len();
                let sent = self.send_chat();
                let plan = self.ctx_plan();
                let lines = ctx_plan_lines(&plan).into_iter().map(|x| x.0).collect::<Vec<_>>().join("\n");
                let toast = self.qa_toast_text();
                run.record(
                    plan.over_budget && plan.conflict.is_some(),
                    "[P2-03] 固定约束+附件超上限：plan 标出冲突",
                    &format!("over={} conflict={}", plan.over_budget, plan.conflict.is_some()),
                );
                run.record(
                    !sent && !self.chat_busy && self.chat_msgs.len() == before && self.chat_input == "P2C-当前问题" && self.attachments.len() == 1,
                    "[P2-03] 不静默裁切、不发送无效请求、保留输入与附件",
                    &format!("sent={sent} busy={} msgs={} input={:?} att={}", self.chat_busy, self.chat_msgs.len(), self.chat_input, self.attachments.len()),
                );
                run.record(
                    self.qa_toast_is_err() && toast.contains("无法发送") && lines.contains("请精简附件、取消固定或开启新会话") && lines.contains("⚠"),
                    "[P2-03] 明确提示用户选择精简附件/取消固定/摘要/开新会话",
                    &format!("toast={toast:?}"),
                );
                run.record(
                    self.qa_sent("P2C-当前问题") == 0,
                    "[P2-03] 冲突时模型端零请求",
                    &format!("sent={}", self.qa_sent("P2C-当前问题")),
                );
                self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P2-06：等待计时里程碑与无正文留空、分片不当 token ------------------------------
    fn qa_p2_timing(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        return self.qa_timeout_exit(run, "[P2-06] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fresh("P2-06 计时");
                self.chat_effort = "high".to_string();
                self.chat_max_tokens = 512;
                let script = r#"[["reason","只思考没有正文"],["finish","stop"],["done"]]"#;
                self.qa_fake_post("script", &format!("{{\"script\":{script}}}"));
                self.chat_input = "QA-P2-T-EMPTY".to_string();
                let sent = self.send_chat();
                run.record(sent, "[P2-06] 只有思考的请求已发送", "");
                run.step = 0;
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 80);
            }
            1 => {
                let prefixes = [
                    "QA-P2-T-EMPTY",
                    "QA-P2-T-OK",
                    "QA-P2-T-TOOL",
                    "QA-P2-T-CANCEL",
                ];
                let s = run.step;
                let prefix = prefixes[s as usize];
                // 取消子用例：先等正文片段到达再停止
                if s == 3 && run.saved != "cancel_clicked" {
                    if self.chat_busy && (self.qa_last().text.contains('这') || elapsed > Duration::from_millis(600)) {
                        self.toast = None;
                        self.stop_generation();
                        run.saved = "cancel_clicked".into();
                        run.step_t0 = Instant::now();
                    } else if elapsed > Duration::from_secs(30) {
                        return self.qa_timeout_exit(run, "[P2-06] 等首个正文", 30);
                    }
                    return self.qa_hold(ctx, run, 60);
                }
                if self.chat_busy || self.qa_sent(prefix) == 0 || elapsed < Duration::from_millis(200) {
                    if elapsed > Duration::from_secs(60) {
                        return self.qa_timeout_exit(run, &format!("[P2-06] {prefix} 结束"), 60);
                    }
                    return self.qa_hold(ctx, run, 60);
                }
                let last = self.qa_last();
                let st = last.stats.clone().unwrap_or_default();
                let line = stats_line(&st);
                match s {
                    0 => {
                        run.record(
                            st.end == TurnEnd::Empty && st.first_delta_ms.is_some() && st.first_visible_ms.is_none() && st.end_ms.is_some(),
                            "[P2-06] 只有思考无正文：首片段有值，首可见正文留空",
                            &format!("end={:?} delta={:?} visible={:?} end_ms={:?}", st.end, st.first_delta_ms, st.first_visible_ms, st.end_ms),
                        );
                        run.record(
                            line.contains("首可见正文 —（无正文）") && !line.contains("首可见正文 0 ms") && !line.contains("首次工具"),
                            "[P2-06] 无正文不填 0 或总耗时，未发生阶段不显示",
                            &line,
                        );
                        let script = r#"[["reason","先想"],["sleep",0.12],["text","ABCDEFGH",1],["usage",{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}],["finish","stop"],["done"]]"#;
                        self.qa_fake_post("script", &format!("{{\"script\":{script}}}"));
                        self.chat_input = "QA-P2-T-OK".to_string();
                        self.send_chat();
                        run.step = 1;
                        run.step_t0 = Instant::now();
                        return self.qa_hold(ctx, run, 100);
                    }
                    1 => {
                        let all = st.queued_ms.is_some()
                            && st.prepared_ms.is_some()
                            && st.first_delta_ms.is_some()
                            && st.first_visible_ms.is_some()
                            && st.end_ms.is_some();
                        let order = st.queued_ms.unwrap_or(0) <= st.prepared_ms.unwrap_or(0)
                            && st.prepared_ms.unwrap_or(0) <= st.first_delta_ms.unwrap_or(0)
                            && st.first_delta_ms.unwrap_or(0) <= st.first_visible_ms.unwrap_or(0)
                            && st.first_visible_ms.unwrap_or(0) <= st.end_ms.unwrap_or(0);
                        run.record(
                            st.end == TurnEnd::Completed && last.text == "ABCDEFGH" && all && order,
                            "[P2-06] 正常流：出队/准备/首片段/首可见正文/结束按单调时钟递增",
                            &format!("q={:?} p={:?} d={:?} v={:?} e={:?}", st.queued_ms, st.prepared_ms, st.first_delta_ms, st.first_visible_ms, st.end_ms),
                        );
                        run.record(
                            st.completion_tokens == 3 && st.prompt_tokens == 12 && st.usage_reported,
                            "[P2-06] token 只取服务端 usage（8 个分片不算 8 token）",
                            &format!("completion={} prompt={} reported={}", st.completion_tokens, st.prompt_tokens, st.usage_reported),
                        );
                        run.record(
                            st.first_tool_ms.is_none() && st.cancel_ms.is_none() && line.contains("服务端用量") && line.contains("首可见正文 ") && !line.contains("未报告"),
                            "[P2-06] 统计行显示真实 usage 与首可见正文",
                            &line,
                        );
                        let script = r#"[["text","准备调用工具"],["tool",{"id":"call_1","name":"read_file","arguments":"{}"}],["finish","tool_calls"],["done"]]"#;
                        self.qa_fake_post("script", &format!("{{\"script\":{script}}}"));
                        self.chat_input = "QA-P2-T-TOOL".to_string();
                        self.send_chat();
                        run.step = 2;
                        run.step_t0 = Instant::now();
                        return self.qa_hold(ctx, run, 100);
                    }
                    2 => {
                        let order = st.first_delta_ms.unwrap_or(u64::MAX) <= st.first_tool_ms.unwrap_or(0)
                            && st.first_tool_ms.unwrap_or(u64::MAX) <= st.end_ms.unwrap_or(0);
                        run.record(
                            st.end == TurnEnd::ToolCall && st.first_tool_ms.is_some() && st.first_visible_ms.is_some() && order && line.contains("首次工具"),
                            "[P2-06] 工具事件：首次工具时间独立记录",
                            &format!("end={:?} tool={:?} visible={:?} end_ms={:?}", st.end, st.first_tool_ms, st.first_visible_ms, st.end_ms),
                        );
                        let script = r#"[["text","这段内容会持续很久",1],["sleep",30],["done"]]"#;
                        self.qa_fake_post("script", &format!("{{\"script\":{script}}}"));
                        self.chat_input = "QA-P2-T-CANCEL".to_string();
                        self.send_chat();
                        run.step = 3;
                        run.saved.clear();
                        run.step_t0 = Instant::now();
                        return self.qa_hold(ctx, run, 100);
                    }
                    _ => {
                        let order = st.cancel_ms.unwrap_or(u64::MAX) <= st.end_ms.unwrap_or(0);
                        let hist_clean = self
                            .api_history()
                            .iter()
                            .all(|(r, t)| r != "assistant" || !t.contains("这段内容"));
                        run.record(
                            st.cancelled && st.end == TurnEnd::Cancelled && st.cancel_ms.is_some() && st.end_ms.is_some() && order && hist_clean,
                            "[P2-06] 取消生效时间单独记录，取消内容不进后续历史",
                            &format!("end={:?} cancel={:?} end_ms={:?} clean={hist_clean}", st.end, st.cancel_ms, st.end_ms),
                        );
                        self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
                    }
                }
            }
            _ => self.qa_write_exit(run, 1),
        }
    }

    // ---- P2-07：思考档 UI 选择 → 请求字段（High/XHigh 合并，off/none 归一到 high）--------
    fn qa_p2_effort(&mut self, ctx: &egui::Context, run: &mut QaRun) {
        let elapsed = run.step_t0.elapsed();
        match run.phase {
            0 => {
                if !self.qa_ready() {
                    if elapsed > Duration::from_secs(120) {
                        return self.qa_timeout_exit(run, "[P2-07] 服务就绪", 120);
                    }
                    return self.qa_hold(ctx, run, 150);
                }
                self.qa_fake_post("reset", "{}");
                self.qa_fake_post("script", &format!("{{\"script\":{QUICK}}}"));
                self.qa_fresh("P2-07 思考档");
                self.chat_effort = "high".to_string();
                self.chat_max_tokens = 512;
                self.chat_input = "QA-P2-E-HIGH".to_string();
                self.send_chat();
                run.phase = 1;
                run.step_t0 = Instant::now();
                self.qa_hold(ctx, run, 80);
            }
            1 | 2 | 3 => {
                let prefixes = ["QA-P2-E-HIGH", "QA-P2-E-XHIGH", "QA-P2-E-OFF"];
                let prefix = prefixes[(run.phase - 1) as usize];
                if self.chat_busy || self.qa_sent(prefix) == 0 || elapsed < Duration::from_millis(200) {
                    if elapsed > Duration::from_secs(60) {
                        return self.qa_timeout_exit(run, &format!("[P2-07] {prefix} 结束"), 60);
                    }
                    return self.qa_hold(ctx, run, 60);
                }
                let rec = self.qa_p2_rec(prefix);
                match run.phase {
                    1 => {
                        let has_high = rec.contains("\"reasoning_effort\": \"high\"");
                        run.record(
                            has_high,
                            "[P2-07] GUI High 档请求字段为 high",
                            &format!("field_high={has_high}"),
                        );
                        run.record(
                            norm_effort("off") == "high" && norm_effort("none") == "high" && norm_effort("low") == "high" && norm_effort("xhigh") == "xhigh",
                            "[P2-07] 档位归一：off/none/low 归 High，不宣称关闭思考；xhigh 保留",
                            "",
                        );
                        self.chat_effort = "xhigh".to_string();
                        self.chat_input = "QA-P2-E-XHIGH".to_string();
                        self.send_chat();
                        run.phase = 2;
                        run.step_t0 = Instant::now();
                        self.qa_hold(ctx, run, 80);
                    }
                    2 => {
                        let has_x = rec.contains("\"reasoning_effort\": \"xhigh\"");
                        run.record(has_x, "[P2-07] 旧配置 XHigh 仍按 xhigh 发送", &format!("field_xhigh={has_x}"));
                        self.chat_effort = "off".to_string();
                        self.chat_input = "QA-P2-E-OFF".to_string();
                        self.send_chat();
                        run.phase = 3;
                        run.step_t0 = Instant::now();
                        self.qa_hold(ctx, run, 80);
                    }
                    _ => {
                        let has_high = rec.contains("\"reasoning_effort\": \"high\"");
                        let no_off = !rec.contains("\"reasoning_effort\": \"off\"") && !rec.contains("\"reasoning_effort\": \"none\"");
                        run.record(
                            has_high && no_off,
                            "[P2-07] 旧 off/none 配置出站归一为 high，从不发送 off/none",
                            &format!("field_high={has_high} no_off={no_off}"),
                        );
                        self.qa_write_exit(run, if run.fail == 0 { 0 } else { 1 });
                    }
                }
            }
            _ => self.qa_write_exit(run, 1),
        }
    }
}
