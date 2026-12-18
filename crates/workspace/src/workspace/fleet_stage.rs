//! Fleet の舞台。配置とタブの選択だけを持ち、会話・PTY の所有権は Session に残す。
use crate::workspace::*;
use super::fleet_view::pane_space;
use agent_panel::{NextButton, TurnActionPress, TurnActions, TurnActionsPlace};

/// 「次へ」の操作（[`NextButton::action`]）。見出しと会話の最後のボタンが同じ語で呼ぶ。
const NEXT_CHECK_CONFLICTS: &str = "check_conflicts";
const NEXT_INTEGRATE: &str = "integrate";
const NEXT_RESOLVE_CONFLICTS: &str = "resolve_conflicts";
const NEXT_MERGE_BASE: &str = "merge_base";

impl Workspace {
    pub(super) fn stage_cards(&self) -> Vec<(usize, FleetPane)> {
        let active = self.active_slot().map(|slot| slot.task_space.id.clone());
        let mut spaces = Vec::new();
        if self.chrome.stage_columns > 1 {
            spaces.extend(self.chrome.stage_pinned.iter().cloned());
        }
        if let Some(active) = active {
            if !spaces.contains(&active) { spaces.push(active); }
        }
        let limit = self.chrome.stage_columns.min(((self.chrome.stage_width / 428.) as usize).max(1));
        spaces.into_iter().filter_map(|space| {
            let session = self.session_index_for_space(&space)?;
            let slot = &self.project_sessions.projects[session];
            if Some(slot.repository_key()) != self.active_repository_key() || slot.task_space.phase == TaskPhase::Archived { return None; }
            self.chrome.fleet_cells.iter().enumerate()
                .find(|(_, pane)| pane_space(pane) == &space)
                .map(|(index, _)| (index, FleetPane::Task { space }))
        }).take(limit).collect()
    }

    /// Fleet に居る間、Agent パネルは自前のスレッドタブ行を畳む（ペインバーのスレッドタブと二重にしない）。
    /// **毎 render で呼ぶ**（`Workspace::render`）。Fleet の出入りと panel の増減は入口が複数あり、
    /// 呼び出し側に配ると必ずどれかを取りこぼす。状態が変わらなければ即 return する。
    pub(crate) fn sync_embedded_panels(&mut self, cx: &mut Context<Self>) {
        let state = (
            self.chrome.fleet_mode,
            self.project_sessions.sessions.iter().map(|session| session.fleet_agents.len()).sum(),
        );
        if self.chrome.embedded_synced == Some(state) {
            return;
        }
        self.chrome.embedded_synced = Some(state);
        let panels: Vec<_> = self.project_sessions.sessions.iter().flat_map(|session| session.fleet_agents.iter().cloned()).collect();
        for panel in panels {
            panel.update(cx, |panel, cx| panel.set_embedded(state.0, cx));
        }
    }

    /// 舞台の列数トグル（▯ / ▯▯ / ▯▯▯）。専用の行は持たず、系譜ヘッダの右に同居する（縦の面積を舞台へ返す）。
    pub(super) fn render_stage_columns(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut group = div().flex_none().flex().items_center().gap(px(2.));
        for columns in 1..=3usize {
            let on = self.chrome.stage_columns == columns;
            group = group.child(div().id(("stage-layout", columns)).flex_none().h(px(20.)).px(px(7.)).flex().items_center().rounded(px(5.))
                .text_size(px(10.)).text_color(if on { self.theme.fg0 } else { self.theme.fg2 })
                .when(on, |element| element.bg(self.theme.bg3))
                .hover(|style| style.bg(self.theme.bg2))
                .cursor_pointer().child(SharedString::from("▯".repeat(columns)))
                .tooltip(Tooltip::text(i18n::t!("fleet.stage_columns", "count" => columns), self.theme.clone()))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                    this.chrome.stage_columns = columns;
                    this.save_state(cx);
                    cx.notify();
                })));
        }
        group.into_any_element()
    }

    pub(super) fn toggle_stage_pin(&mut self, space: SpaceId, cx: &mut Context<Self>) {
        if let Some(index) = self.chrome.stage_pinned.iter().position(|current| current == &space) {
            self.chrome.stage_pinned.remove(index);
        } else {
            // もう無い Task のピン（消した・よそで消えた）は枠を取らない。
            let known: Vec<SpaceId> = self.chrome.stage_pinned.iter().filter(|pinned| self.session_index_for_space(pinned).is_some()).cloned().collect();
            self.chrome.stage_pinned = known;
            if self.chrome.stage_pinned.len() == 3 { self.chrome.stage_pinned.remove(0); }
            self.chrome.stage_pinned.push(space);
            self.chrome.stage_columns = self.chrome.stage_pinned.len().max(2);
        }
        // ピンは窓セッションに残す（再起動を越える・O21）。
        self.save_state(cx);
        cx.notify();
    }

    /// カード 1 枚の幅が「会話 | サイドペイン」の分割に足りるか。足りなければサイドペインは全面に出す。
    pub(super) fn stage_card_is_wide(&self) -> bool {
        self.stage_card_width() >= 900.
    }

    /// 開いているサイドペイン（変更 / ターミナル / ファイル）。`stage_tabs` が会話を指していれば無し。
    pub(super) fn stage_side(&self, space: &SpaceId) -> Option<FleetPane> {
        match self.chrome.stage_tabs.get(space) {
            Some(pane) => (!matches!(pane, FleetPane::Agent { .. } | FleetPane::Task { .. })).then(|| pane.clone()),
            // ブリッジ（統合先のカード）は、まだ何も選んでいなければ編隊図を開いておく — Fleet の家に入ったら編隊が見える。
            None => self.session_index_for_space(space)
                .filter(|index| self.is_bridge(*index))
                .map(|_| FleetPane::Formation { space: space.clone() }),
        }
    }

    /// ブリッジの編隊図を開く / 閉じる（系譜ヘッダの ⚑ 編隊・⌘⇧G）。ブリッジに居なければまずそこへ行く。
    pub(crate) fn toggle_formation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.fleet_repository_key() else { return; };
        let Some(index) = self.integration_slot_for(&key) else { return; };
        let space = self.project_sessions.projects[index].task_space.id.clone();
        let on_bridge = self.project_sessions.active == index;
        let open = matches!(self.stage_side(&space), Some(FleetPane::Formation { .. }));
        if on_bridge && open {
            self.set_stage_side(index, None, cx);
            return;
        }
        self.seed_fleet_cells(cx);
        self.switch_project(index, window, cx);
        self.set_stage_side(index, Some(FleetPane::Formation { space }), cx);
    }

    /// ブリッジ（Captain の住む統合先のカード）か。統合先扱いの slot が同じリポジトリに複数あっても、メインの
    /// 作業ツリーの 1 枚だけ（サイドバー・＋ Task・Captain と同じ `integration_slot_for`・O21）。
    pub(super) fn is_bridge(&self, session_index: usize) -> bool {
        self.project_sessions.projects.get(session_index).is_some_and(|slot| {
            self.integration_slot_for(slot.repository_key()) == Some(session_index)
        })
    }

    /// カードの会話ペインに出す panel。サイドペインを開いても操作先（`agent_panel`）のまま動かさない。
    pub(super) fn conversation_panel(&self, session_index: usize) -> Entity<AgentPanel> {
        let session = &self.project_sessions.sessions[session_index];
        if let Some(FleetPane::Agent { panel, .. }) = self.chrome.stage_tabs.get(&self.project_sessions.projects[session_index].task_space.id) {
            return panel.clone();
        }
        if session.fleet_agents.contains(&session.agent_panel) { session.agent_panel.clone() } else { session.fleet_agents[0].clone() }
    }

    pub(super) fn set_stage_side(&mut self, session_index: usize, side: Option<FleetPane>, cx: &mut Context<Self>) {
        // 「変更」= 変更レビュー（O6・Task の base が既定の比較）。基準と読み込みは開く時に渡す（描画中に git を叩かない）。
        if matches!(side, Some(FleetPane::Diff { .. })) {
            self.activate_review(session_index, cx);
        }
        let space = self.project_sessions.projects[session_index].task_space.id.clone();
        let pane = side.unwrap_or_else(|| FleetPane::Agent { space: space.clone(), panel: self.conversation_panel(session_index) });
        self.chrome.stage_tabs.insert(space, pane);
        cx.notify();
    }

    /// `+N −M` の 2 チップ（増 = ok / 減 = err。git の語彙なので色は状態ではなく diff の符号）。差分なし・未取得は空。
    pub(super) fn shortstat_chips(&self, shortstat: Option<(usize, usize)>) -> Vec<gpui::AnyElement> {
        let Some((added, deleted)) = shortstat.filter(|stat| *stat != (0, 0)) else { return Vec::new(); };
        vec![
            div().flex_none().text_size(px(10.)).text_color(self.theme.ok).child(SharedString::from(format!("+{added}"))).into_any_element(),
            div().flex_none().text_size(px(10.)).text_color(self.theme.err).child(SharedString::from(format!("−{deleted}"))).into_any_element(),
        ]
    }

    /// スレッドタブの ×。閉じた結果 panel が空になったら、会話ペインを残っている会話へ移す
    /// （＋で足した panel は一覧からも外す。先頭の panel は Task の初期パネルとして残す）。
    pub(super) fn close_task_thread(&mut self, session_index: usize, panel: &Entity<AgentPanel>, thread: usize, cx: &mut Context<Self>) {
        panel.update(cx, |panel, cx| panel.close_thread(thread, cx));
        if panel.read(cx).statuses().is_empty() {
            let space = self.project_sessions.projects[session_index].task_space.id.clone();
            let session = &mut self.project_sessions.sessions[session_index];
            if session.fleet_agents.first() != Some(panel) {
                session.fleet_agents.retain(|candidate| candidate != panel);
                self.chrome.fleet_cells.retain(|pane| !matches!(pane, FleetPane::Agent { panel: candidate, .. } if candidate == panel));
            }
            let session = &mut self.project_sessions.sessions[session_index];
            if let Some(next) = session.fleet_agents.iter().find(|candidate| !candidate.read(cx).statuses().is_empty()).cloned() {
                session.agent_panel = next.clone();
                if matches!(self.chrome.stage_tabs.get(&space), Some(FleetPane::Agent { .. })) {
                    self.chrome.stage_tabs.insert(space.clone(), FleetPane::Agent { space, panel: next });
                }
            }
        }
        cx.notify();
    }

    fn task_shells(&self, space: &SpaceId) -> Vec<FleetPane> {
        self.chrome.fleet_cells.iter().filter(|pane| matches!(pane, FleetPane::Shell { space: owner, .. } if owner == space)).cloned().collect()
    }

    /// スレッドタブ 1 枚（色付きの ● + 名前・選択は上線 2px）。
    /// 状態の面・線・動きと太字は Editor のタブと同じ（UI-SPEC §8「確認待ち」）。
    pub(super) fn thread_tab(&self, id: impl Into<gpui::ElementId>, state_id: String, status: &agent_panel::AgentStatus, selected: bool, animate: bool) -> gpui::Stateful<gpui::Div> {
        let (color, activity) = (status.color, status.activity);
        let attention = agent_panel::wants_attention(activity);
        div().id(id).relative().overflow_hidden().flex_none().flex().items_center().gap(px(6.)).px(px(10.)).h_full().border_t_2()
            .border_color(if selected { color } else { gpui::transparent_black() })
            .when(selected, |element| element.bg(self.theme.bg1))
            .text_size(px(11.))
            .text_color(if selected || attention { self.theme.fg0 } else if activity == agent_panel::ThreadActivity::Idle { self.theme.fg2 } else { self.theme.fg1 })
            .when(attention, |element| element.font_weight(FontWeight::BOLD))
            .cursor_pointer()
            .children(agent_panel::thread_state_layers(state_id, &self.theme, color, activity, status.just_finished, agent_panel::StateEdge::Top, animate))
            .child(div().flex_none().size(px(7.)).rounded_full().bg(color))
            .child(status.name.clone())
    }

    /// サイドペインのトグル（タブではなくセグメント。押すと会話の横に開き、もう一度で閉じる）。
    pub(super) fn side_toggle(&self, id: impl Into<gpui::ElementId>, label: SharedString, count: Option<usize>, open: bool) -> gpui::Stateful<gpui::Div> {
        div().id(id).flex_none().flex().items_center().gap(px(5.)).h(px(20.)).px(px(9.)).rounded(px(5.))
            .text_size(px(11.)).text_color(if open { self.theme.fg0 } else { self.theme.fg1 })
            .when(open, |element| element.bg(self.theme.bg2).border_1().border_color(self.theme.border))
            .hover(|style| style.bg(self.theme.bg2))
            .cursor_pointer()
            .tooltip(Tooltip::text(i18n::t!("fleet.side_tip"), self.theme.clone()))
            .child(label)
            .when_some(count.filter(|count| *count > 0), |element, count| {
                element.child(div().text_size(px(10.)).text_color(self.theme.fg2).child(SharedString::from(count.to_string())))
            })
    }

    /// サイドペインの見出し（名前 + 補足 + 右端 ×）。`extras` は名前の直後に並べる（ターミナルの通番チップなど）。
    /// 高さは会話の列のスレッドタブ行と同じ 30px（分割した時に 2 つの列の頭が揃う）。
    pub(super) fn side_header(&self, id: impl Into<gpui::ElementId>, title: SharedString, extras: Vec<gpui::AnyElement>, detail: Option<SharedString>,
        close: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static, cx: &mut Context<Self>) -> gpui::Div {
        div().flex_none().flex().items_center().gap(px(6.)).h(px(30.)).pl(px(12.)).pr(px(6.)).border_b_1().border_color(self.theme.border)
            .child(div().flex_none().text_size(px(11.)).text_color(self.theme.fg0).child(title))
            .children(extras)
            .when_some(detail, |element, detail| element.child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_size(px(10.)).text_color(self.theme.fg2).child(detail)))
            .child(div().id(id).flex_none().ml_auto().size(px(20.)).flex().items_center().justify_center().rounded(px(4.))
                .text_size(px(12.)).text_color(self.theme.fg2).hover(|style| style.bg(self.theme.bg2)).cursor_pointer().child("×")
                .tooltip(Tooltip::text(i18n::t!("fleet.side_close"), self.theme.clone()))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| close(this, window, cx))))
    }

    /// スレッドタブ行: 会話の列の頭に置く、スレッド（AI との会話）だけのタブ + ＋（会話を足す）（FLEET-V2 §3.5）。
    /// 「誰と話すか」と「何を横に置くか」は別の軸なので、変更 / ターミナル / ファイルはここに並べない（Task 見出しの
    /// `render_side_toggles`）。狭いカードでサイドペインが全面に出ている間は、会話の列ごと隠れる。
    pub(super) fn render_thread_tabs(&self, session_index: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let session = &self.project_sessions.sessions[session_index];
        let space = self.project_sessions.projects[session_index].task_space.id.clone();
        let wide = self.stage_card_is_wide();
        let side = self.stage_side(&space);
        let conversation = self.conversation_panel(session_index);
        let mut bar = div().id(("task-tabs", session_index)).flex_none().flex().overflow_x_scroll().items_center().h(px(30.)).px(px(6.))
            .border_b_1().border_color(self.theme.border);
        let mut tab_index = 0usize;
        let thread_total: usize = session.fleet_agents.iter().map(|panel| panel.read(cx).statuses().len()).sum();
        // ブリッジ（統合先）: Captain は「main に住むスレッド」なので、スレッドタブの先頭に ⚑ で座らせる。
        // 未任命なら同じ位置が任命の入口になる（押すと会話ペインに任命の面が出る）。
        let bridge = self.is_bridge(session_index);
        let captain_agent = settings::get(cx).captain_agent.clone();
        let appointing = bridge && self.chrome.captain_appointing && captain_agent.is_none();
        // ⚑ タブが表すスレッド。席を先に、無ければ名前で見分ける（押した時の `ensure_captain_thread` と同じ）。
        let captain_thread = (bridge && captain_agent.is_some())
            .then(|| captain::captain_thread_index(session.fleet_agents[0].read(cx)))
            .flatten();
        if bridge {
            let main_panel = session.fleet_agents[0].clone();
            let selected = (wide || side.is_none()) && match (&captain_agent, captain_thread) {
                (Some(_), Some(thread)) => main_panel == conversation && main_panel.read(cx).active_thread() == thread,
                _ => appointing,
            };
            let label: SharedString = if captain_agent.is_some() { i18n::t!("captain.title").into() } else { i18n::t!("captain.appoint_tab").into() };
            bar = bar.child(div().id(("task-tab-captain", session_index)).debug_selector(|| "task-tab-captain".to_string()).flex_none().flex().items_center().gap(px(6.)).px(px(10.)).h_full().border_t_2()
                .border_color(if selected { self.accent() } else { gpui::transparent_black() })
                .when(selected, |element| element.bg(self.theme.bg1))
                .text_size(px(11.)).text_color(if selected { self.theme.fg0 } else { self.theme.fg1 })
                .cursor_pointer()
                .child(div().when(selected, |flag| flag.debug_selector(|| "task-tab-captain-selected".to_string()))
                    .flex_none().text_color(if captain_agent.is_some() { self.accent() } else { self.theme.fg2 }).child("⚑"))
                .child(label)
                .tooltip(Tooltip::text(i18n::t!("captain.tab_tip", "key" => keymap_core::keystroke_label("cmd-0")), self.theme.clone()))
                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.focus_captain(&FocusCaptain, window, cx))));
        }
        for panel in &session.fleet_agents {
            for (thread, status) in panel.read(cx).statuses().into_iter().enumerate() {
                // 任命中の Captain スレッドは上の ⚑ タブが表す（二重に並べない）。
                if panel == &session.fleet_agents[0] && captain_thread == Some(thread) { continue; }
                // 狭いカードでサイドペインが全面に出ている間は、どのスレッドも「選択中」に見せない（押すと会話へ戻る）。
                let selected = !appointing && panel == &conversation && panel.read(cx).active_thread() == thread && (wide || side.is_none());
                let panel = panel.clone();
                // × は選択中のタブだけ・最後の 1 本には出さない（Task から会話が無くならない）。閉じ方は既存の `close_thread` 1 本。
                let close = (selected && thread_total > 1).then(|| {
                    let panel = panel.clone();
                    div().id(("task-tab-close", session_index * 10000 + tab_index)).flex_none().size(px(16.)).flex().items_center().justify_center().rounded(px(4.))
                        .text_size(px(11.)).text_color(self.theme.fg2).hover(|style| style.bg(self.theme.bg2)).cursor_pointer().child("×")
                        .tooltip(Tooltip::text(i18n::t!("fleet.tab_close_thread", "key" => keymap_core::keystroke_label("cmd-shift-t")), self.theme.clone()))
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_task_thread(session_index, &panel, thread, cx);
                        }))
                });
                bar = bar.child(self.thread_tab(("task-tab", session_index * 10000 + tab_index), format!("task-tab-state-{}", status.thread_id), &status, selected, self.window_active && !cx.reduce_motion())
                    .debug_selector(move || format!("task-tab-thread-{thread}"))
                    .children(close)
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                        this.switch_project(session_index, window, cx);
                        this.chrome.captain_appointing = false;
                        panel.update(cx, |panel, cx| panel.focus_thread(thread, cx));
                        this.project_sessions.sessions[session_index].agent_panel = panel.clone();
                        let space = this.project_sessions.projects[session_index].task_space.id.clone();
                        if !this.stage_card_is_wide() || this.stage_side(&space).is_none() {
                            this.chrome.stage_tabs.insert(space.clone(), FleetPane::Agent { space, panel: panel.clone() });
                        }
                        cx.notify();
                    })));
                tab_index += 1;
            }
        }
        bar = bar.child(div().id(("task-tab-add", session_index)).flex_none().px(px(8.)).h_full().flex().items_center()
            .text_size(px(12.)).text_color(self.theme.fg2).hover(|style| style.text_color(self.theme.fg0)).cursor_pointer().child("＋")
            .tooltip(Tooltip::text(i18n::t!("fleet.tab_add_thread"), self.theme.clone()))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                this.switch_project(session_index, window, cx);
                this.add_fleet_agent(cx);
            })));
        bar.into_any_element()
    }

    /// サイドペインのトグル（Task 見出しの右・FLEET-V2 §3.5）。変更 / ターミナル / ファイルは Task（worktree）の持ち物で、
    /// 会話の相手ではないので、スレッドタブ行とは別の段に置く。ブリッジは先頭に編隊図と采配ログ。
    pub(super) fn render_side_toggles(&self, session_index: usize, cx: &mut Context<Self>) -> gpui::Div {
        let session = &self.project_sessions.sessions[session_index];
        let space = self.project_sessions.projects[session_index].task_space.id.clone();
        let side = self.stage_side(&space);
        let bridge = self.is_bridge(session_index);
        let shells = self.task_shells(&space).len();
        // 先頭の縦線で、左の Task の状態・次へと分ける（押すと開く面の塊だと読める）。
        let mut toggles = div().flex_none().flex().items_center().gap(px(2.))
            .child(div().flex_none().w(px(1.)).h(px(12.)).mr(px(4.)).bg(self.theme.border));
        if bridge {
            toggles = toggles.child(self.side_toggle(("task-side-formation", session_index), i18n::t!("fleet.formation").into(), None, matches!(side, Some(FleetPane::Formation { .. })))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                    this.switch_project(session_index, window, cx);
                    let space = this.project_sessions.projects[session_index].task_space.id.clone();
                    let open = matches!(this.stage_side(&space), Some(FleetPane::Formation { .. }));
                    this.set_stage_side(session_index, (!open).then_some(FleetPane::Formation { space }), cx);
                })));
            toggles = toggles.child(self.side_toggle(("task-side-captain-log", session_index), i18n::t!("captain.log").into(), Some(self.captain_log_count()), matches!(side, Some(FleetPane::CaptainLog { .. })))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                    this.switch_project(session_index, window, cx);
                    let space = this.project_sessions.projects[session_index].task_space.id.clone();
                    let open = matches!(this.stage_side(&space), Some(FleetPane::CaptainLog { .. }));
                    this.set_stage_side(session_index, (!open).then_some(FleetPane::CaptainLog { space }), cx);
                })));
            let repository = self.project_sessions.projects[session_index].repository_key().to_string();
            let deferred = self.open_review_backlog(&repository).len();
            toggles = toggles.child(self.side_toggle(("task-side-backlog", session_index), i18n::t!("fleet.backlog_toggle").into(), Some(deferred), matches!(side, Some(FleetPane::Backlog { .. })))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                    this.switch_project(session_index, window, cx);
                    let space = this.project_sessions.projects[session_index].task_space.id.clone();
                    let open = matches!(this.stage_side(&space), Some(FleetPane::Backlog { .. }));
                    if !open {
                        this.refresh_review_backlog(&repository);
                    }
                    this.set_stage_side(session_index, (!open).then_some(FleetPane::Backlog { space }), cx);
                })));
        }
        toggles = toggles.child(self.side_toggle(("task-side-diff", session_index), i18n::t!("fleet.tab_diff").into(), None, matches!(side, Some(FleetPane::Diff { .. })))
            .children(self.shortstat_chips(session.repository.shortstat()))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                this.switch_project(session_index, window, cx);
                let space = this.project_sessions.projects[session_index].task_space.id.clone();
                if matches!(this.stage_side(&space), Some(FleetPane::Diff { .. })) { this.set_stage_side(session_index, None, cx); return; }
                this.refresh_git_status_for(session_index, cx);
                this.set_stage_side(session_index, Some(FleetPane::Diff { space }), cx);
            })));
        toggles = toggles.child(self.side_toggle(("task-side-terminal", session_index), i18n::t!("fleet.tab_terminal").into(), Some(shells), matches!(side, Some(FleetPane::Shell { .. })))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                this.switch_project(session_index, window, cx);
                let space = this.project_sessions.projects[session_index].task_space.id.clone();
                if matches!(this.stage_side(&space), Some(FleetPane::Shell { .. })) { this.set_stage_side(session_index, None, cx); return; }
                // 1 本も無ければここで作る（「端末を足す」を先に探させない）。
                match this.task_shells(&space).into_iter().next() {
                    Some(shell) => this.set_stage_side(session_index, Some(shell), cx),
                    None => this.add_terminal_to_selected_task(cx),
                }
            })));
        toggles = toggles.child(self.side_toggle(("task-side-files", session_index), i18n::t!("fleet.tab_files").into(), None, matches!(side, Some(FleetPane::Editor { .. })))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                this.switch_project(session_index, window, cx);
                let space = this.project_sessions.projects[session_index].task_space.id.clone();
                let open = matches!(this.stage_side(&space), Some(FleetPane::Editor { .. }));
                this.set_stage_side(session_index, (!open).then_some(FleetPane::Editor { space }), cx);
            })));
        toggles
    }

    /// サイドペイン本体（見出し + 中身）。ターミナルの追加は見出しの通番チップの ＋ から。
    pub(super) fn render_side_pane(&self, session_index: usize, side: FleetPane, cx: &mut Context<Self>) -> gpui::AnyElement {
        let session = &self.project_sessions.sessions[session_index];
        let slot = &self.project_sessions.projects[session_index];
        let space = slot.task_space.id.clone();
        let mut extras: Vec<gpui::AnyElement> = Vec::new();
        let (title, detail, body): (SharedString, Option<SharedString>, gpui::AnyElement) = match &side {
            FleetPane::Shell { id, .. } => {
                for (number, shell) in self.task_shells(&space).into_iter().enumerate() {
                    let current = shell == side;
                    extras.push(div().id(("task-shell", session_index * 100 + number)).flex_none().min_w(px(18.)).h(px(18.)).px(px(5.)).flex().items_center().justify_center().rounded(px(4.))
                        .text_size(px(10.)).text_color(if current { self.theme.fg0 } else { self.theme.fg2 }).when(current, |element| element.bg(self.theme.bg2))
                        .cursor_pointer().child(SharedString::from((number + 1).to_string()))
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_stage_side(session_index, Some(shell.clone()), cx)))
                        .into_any_element());
                }
                extras.push(div().id(("task-shell-add", session_index)).flex_none().size(px(18.)).flex().items_center().justify_center().rounded(px(4.))
                    .text_size(px(11.)).text_color(self.theme.fg2).hover(|style| style.bg(self.theme.bg2)).cursor_pointer().child("＋")
                    .tooltip(Tooltip::text(i18n::t!("fleet.tab_add_terminal"), self.theme.clone()))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                        this.switch_project(session_index, window, cx);
                        this.add_terminal_to_selected_task(cx);
                    })).into_any_element());
                let body = session.terminal_dock.read(cx).session(*id)
                    .map(|terminal| terminal.cached(StyleRefinement::default().size_full()).into_any_element())
                    .unwrap_or_else(|| div().into_any_element());
                (i18n::t!("fleet.tab_terminal").into(), Some(format!("⎇ {}", slot.branch.as_deref().unwrap_or("")).into()), body)
            }
            FleetPane::Terminal { .. } => (i18n::t!("fleet.tab_terminal").into(), None,
                session.terminal_dock.clone().cached(StyleRefinement::default().flex().flex_col().size_full()).into_any_element()),
            FleetPane::Tests { .. } => (i18n::t!("fleet.tab_terminal").into(), None,
                session.tests_dock.clone().cached(StyleRefinement::default().flex().flex_col().size_full()).into_any_element()),
            FleetPane::Editor { .. } => (i18n::t!("fleet.tab_files").into(), Some(i18n::t!("fleet.files_hint").into()), self.render_stage_files(session_index, cx)),
            FleetPane::Formation { .. } => {
                extras = self.render_graph_view_chips(cx);
                let tasks = self.project_sessions.projects.iter()
                    .filter(|candidate| candidate.repository_key() == slot.repository_key() && !candidate.task_space.is_integration() && candidate.task_space.phase != TaskPhase::Archived)
                    .count();
                (i18n::t!("fleet.formation").into(), Some(i18n::t!("fleet.tasks_count", "n" => tasks).into()),
                    div().id(("stage-formation", session_index)).size_full().overflow_y_scroll().child(self.render_formation(cx)).into_any_element())
            }
            FleetPane::CaptainLog { .. } => (i18n::t!("captain.log").into(), Some(i18n::t!("captain.human_gate").into()), self.render_captain_log()),
            FleetPane::Backlog { .. } => (i18n::t!("fleet.backlog_title").into(), Some(i18n::t!("fleet.backlog_detail").into()), self.render_review_backlog(session_index, cx)),
            // 中身は変更レビュー（O6・左にファイルの木・行コメント O7）。Fleet から出ずに diff を読み、注記を
            // 隣の会話へ送れる。件数と `+N −M` はレビューの見出しが出す（追跡外も数える）ので、ペインの見出しは
            // 名前と × だけにする（二重に・違う数で出さない）。レビューの無い session だけファイルの一覧に落とす。
            _ => match session.review.clone() {
                Some(review) => (i18n::t!("fleet.tab_diff").into(), None,
                    review.cached(StyleRefinement::default().size_full()).into_any_element()),
                None => {
                    extras.extend(self.shortstat_chips(session.repository.shortstat()));
                    let files = session.repository.task_files.len();
                    (i18n::t!("fleet.tab_diff").into(), Some(i18n::t!("fleet.diff_files", "count" => files).into()),
                        self.render_stage_changes(session_index, cx))
                }
            },
        };
        div().size_full().flex().flex_col()
            .child(self.side_header(("task-side-close", session_index), title, extras, detail, move |this, _, cx| this.set_stage_side(session_index, None, cx), cx))
            .child(div().flex_1().min_h_0().overflow_hidden().child(body))
            .into_any_element()
    }

    /// カード 1 枚の幅（概算）。分割の可否とサイドペインのドラッグ量の換算に使う。
    pub(super) fn stage_card_width(&self) -> f32 {
        let cards = self.stage_cards().len().max(1) as f32;
        (self.chrome.stage_width - 20. - 8. * (cards - 1.)) / cards
    }

    /// カード本体 = 会話 | 境（ドラッグで幅を変える）| サイドペイン。幅が足りなければサイドペインだけを全面に出す。
    pub(super) fn render_card_body(&self, id: impl Into<gpui::ElementId>, conversation: gpui::AnyElement, side: Option<gpui::AnyElement>, cx: &mut Context<Self>) -> gpui::AnyElement {
        match side {
            None => conversation,
            Some(side) if self.stage_card_is_wide() => div().size_full().flex()
                .child(div().flex_1().min_w_0().h_full().child(conversation))
                .child(div().id(id).flex_none().w(px(RESIZE_HANDLE_WIDTH)).h_full().border_l_1().border_color(self.theme.border)
                    .cursor(CursorStyle::ResizeLeftRight).hover(|style| style.bg(self.theme.border))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.chrome.resizing_side = Some((this.chrome.side_pane_ratio, this.stage_card_width()));
                        this.chrome.resize_start_x = f32::from(event.position.x);
                        cx.notify();
                    })))
                .child(div().flex_none().w(gpui::relative(self.chrome.side_pane_ratio)).h_full().child(side))
                .into_any_element(),
            Some(side) => side,
        }
    }

    pub(super) fn render_lineage_strip(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut strip = div().id("lineage-strip").h_full().flex().items_center().gap(px(12.)).overflow_x_scroll();
        for (index, slot) in self.project_sessions.projects.iter().enumerate() {
            if Some(slot.repository_key()) != self.active_repository_key() || slot.task_space.phase == TaskPhase::Archived { continue; }
            strip = strip.child(div().id(("lineage-task", index)).flex_none().text_size(px(10.)).text_color(slot.color).cursor_pointer()
                .child(SharedString::from(format!("{} {}", if slot.task_space.is_integration() { "━" } else if slot.task_space.phase == TaskPhase::Integrated { "╰━" } else { "┬━" }, slot.task_space.title)))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| { this.switch_project(index, window, cx); })));
        }
        strip.into_any_element()
    }
}

impl Workspace {
    /// 変更ペインの予備: この Task が base から変えたファイルの一覧（状態の 1 文字 + パス + `+N −M`）。
    /// 押すとそのファイルの diff（Task の base と比べる・O1）を Editor に開く。ふだんの変更ペインは変更レビュー
    /// （O6）で、これはレビューを持たない session の時だけ出す。
    /// `GitPanel` の Entity は描画を持たない（本体は `render_git_panel` が active session だけを描く）ので、
    /// カードごとの一覧はここで組む — F2 以来「変更」の中身が空だった原因（2026-09-20）。
    pub(super) fn render_stage_changes(&self, session: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let root = self.project_sessions.projects[session].worktree.root().to_path_buf();
        let base = self.project_sessions.projects[session].task_space.diff_base();
        let files = &self.project_sessions.sessions[session].repository.task_files;
        if files.is_empty() {
            return div().size_full().flex().items_center().justify_center().text_size(px(12.)).text_color(self.theme.fg2)
                .child(SharedString::from(i18n::t!("fleet.diff_empty"))).into_any_element();
        }
        let mut list = div().id(("stage-changes", session)).size_full().overflow_y_scroll().py(px(4.));
        for (index, file) in files.iter().enumerate() {
            let path = file.path.clone();
            let base = base.clone();
            let relative = path.strip_prefix(&root).unwrap_or(&path);
            let name = relative.file_name().unwrap_or_default().to_string_lossy().to_string();
            let folder = relative.parent().map(|parent| parent.to_string_lossy().to_string()).filter(|parent| !parent.is_empty());
            let tint = Self::git_tint(&self.theme, file.kind);
            list = list.child(div().id(("stage-change", session * 100000 + index)).flex().items_center().gap(px(7.)).px(px(12.)).h(px(24.))
                .text_size(px(12.)).hover(|style| style.bg(self.theme.bg2)).cursor_pointer()
                .child(div().flex_none().w(px(10.)).text_size(px(10.5)).text_color(tint).child(Self::git_letter(file.kind)))
                .child(div().flex_none().text_color(self.theme.fg0).child(SharedString::from(name)))
                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_size(px(10.5)).text_color(self.theme.fg2)
                    .when_some(folder, |element, folder| element.child(SharedString::from(folder))))
                .children(self.shortstat_chips(Some((file.added, file.deleted))))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                    this.switch_project(session, window, cx);
                    this.chrome.fleet_mode = false;
                    this.open_diff_tab_for(path.clone(), None, base.clone(), window, cx);
                })));
        }
        list.into_any_element()
    }

    /// ファイルペイン: worktree のツリー。行 = ▸/▾ + 名前 + 右端に git の 1 文字（エクスプローラと同じ語彙）。
    /// ファイルを押すと Editor へ出る（Fleet 内にエディタは持たない）。
    pub(super) fn render_stage_files(&self, session: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let slot = &self.project_sessions.projects[session];
        let status = &self.project_sessions.sessions[session].repository.status;
        let mut tree = div().id(("stage-files", session)).size_full().overflow_y_scroll().py(px(4.));
        for (index, row) in slot.explorer.rows.iter().enumerate() {
            let path = row.path.clone();
            let directory = row.is_dir;
            let label = path.file_name().unwrap_or_default().to_string_lossy().to_string();
            let change = status.get(&path).copied();
            let glyph = if !directory { "" } else if row.is_expanded { "▾" } else { "▸" };
            tree = tree.child(div().id(("stage-file", session * 100000 + index)).flex().items_center().gap(px(5.))
                .pl(px(10. + row.depth as f32 * 12.)).pr(px(10.)).h(px(22.)).text_size(px(12.))
                .text_color(change.map_or(if directory { self.theme.fg1 } else { self.theme.fg0 }, |change| Self::git_tint(&self.theme, change)))
                .hover(|style| style.bg(self.theme.bg2)).cursor_pointer()
                .child(div().flex_none().w(px(10.)).text_size(px(9.)).text_color(self.theme.fg2).child(glyph))
                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(SharedString::from(label)))
                .when_some(change, |element, change| element.child(div().flex_none().text_size(px(10.)).child(Self::git_letter(change))))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                    this.switch_project(session, window, cx);
                    if directory { this.toggle_dir(path.clone(), cx); } else {
                        this.chrome.fleet_mode = false;
                        this.open_file(path.clone(), window, cx);
                    }
                })));
        }
        tree.into_any_element()
    }
}

impl Workspace {
    /// review_ready / merge_ready の Task のボタン（AI Review・指摘・次へ）の今の内容。見出しと会話の最後が
    /// 同じ物を描き、押した時もこれと突き合わせる。統合先とほかの phase は `None`。
    /// `thread_id` は出す会話（見出しでは使わない）。
    pub(super) fn task_turn_actions(&self, index: usize, thread_id: SharedString) -> Option<TurnActions> {
        let slot = self.project_sessions.projects.get(index)?;
        if slot.task_space.is_integration() { return None; }
        let space = &slot.task_space.id;
        let phase = slot.task_space.phase;
        let (label, action) = match phase {
            TaskPhase::ReviewReady => ("fleet.next_check_conflicts", NEXT_CHECK_CONFLICTS),
            // 統合の下見で競合した Task の「次へ」は、エージェントに直させる（O19）。
            TaskPhase::MergeReady if self.task_conflicts(space).is_some() => ("fleet.next_resolve", NEXT_RESOLVE_CONFLICTS),
            TaskPhase::MergeReady => ("control.integrate", NEXT_INTEGRATE),
            // 衝突を確かめて衝突した Task は、統合先を Task のブランチへ取り込む（`merge_base_into_task`）。
            TaskPhase::ChangesRequested if self.task_conflicts(space).is_some() => ("fleet.next_merge_base", NEXT_MERGE_BASE),
            _ => return None,
        };
        Some(TurnActions {
            thread_id,
            target: SharedString::from(space.0.clone()),
            review: self.ai_review_button(space, phase),
            next: NextButton {
                label: i18n::t!(label).into(),
                action,
                // 下見とマージは Task ごとに 1 本（`task_conflict_checks`）。
                busy: matches!(action, NEXT_CHECK_CONFLICTS | NEXT_MERGE_BASE) && self.chrome.task_conflict_checks.contains(space),
            },
        })
    }

    /// 上のボタンを押した（見出し・会話の最後）。描いた後に状態が変わっていたら（二度押し・phase が進んだ）何もしない —
    /// 「衝突を確かめる」の二度押しが、同じ場所に出た「統合」を押したことにならないように操作の語も突き合わせる。
    pub(crate) fn press_turn_action(&mut self, space: SpaceId, press: TurnActionPress, cx: &mut Context<Self>) {
        let Some(current) = self.session_index_for_space(&space)
            .and_then(|index| self.task_turn_actions(index, SharedString::default())) else { return; };
        match press {
            TurnActionPress::StartReview if !current.review.running => self.start_ai_review(space, cx),
            TurnActionPress::ReviewMenu(position) => self.open_ai_review_popover(space, position, cx),
            TurnActionPress::OpenFindings if current.review.findings.is_some() => self.open_ai_review_thread(space, cx),
            TurnActionPress::Next(action) if action == current.next.action && !current.next.busy => match action {
                NEXT_INTEGRATE => self.integrate_task(space, cx),
                NEXT_RESOLVE_CONFLICTS => self.ask_task_to_resolve_conflicts(space, cx),
                NEXT_MERGE_BASE => self.merge_base_into_task(space, cx),
                _ => self.check_task_conflicts(space, cx),
            },
            _ => {}
        }
    }

    /// 会話の最後のボタンが今の状態と食い違うパネルと、渡す内容。Task の担当の会話（席に座っていない・レビュー担当で
    /// ない、選択中のスレッド）にだけ渡す。作業中・承認待ち・質問待ちで隠すのはパネル側（`turn_actions.rs`）。
    fn stale_turn_actions(&self, cx: &App) -> Vec<(Entity<AgentPanel>, Option<TurnActions>)> {
        self.project_sessions.sessions.iter().enumerate()
            .flat_map(|(index, session)| session.fleet_agents.iter().map(move |panel| (index, panel)))
            .filter_map(|(index, panel)| {
                let read = panel.read(cx);
                let thread = read.active_thread();
                let actions = super::ai_review::is_owner_thread(read, thread)
                    .then(|| read.thread_id(thread))
                    .flatten()
                    .and_then(|thread_id| self.task_turn_actions(index, thread_id));
                (read.turn_actions() != actions.as_ref()).then(|| (panel.clone(), actions))
            })
            .collect()
    }

    /// 会話の最後のボタンを今の状態に合わせる。**毎 render で呼ぶ**（見出しが描き直される時に必ず一緒に変わる）。
    /// パネルの描画はキャッシュされ、描いている最中の `notify` はこのフレームにも次のフレームにも効かないので、
    /// 違いがある時だけ描き終えてから渡す（同じなら何も予約しない）。
    pub(crate) fn sync_turn_actions(&self, window: &Window, cx: &mut Context<Self>) {
        if self.stale_turn_actions(cx).is_empty() { return; }
        let workspace = cx.entity().downgrade();
        window.defer(cx, move |_, cx| {
            // Err = 描いた直後に窓が閉じた（渡す先が無い）。
            workspace.update(cx, |workspace, cx| {
                for (panel, actions) in workspace.stale_turn_actions(cx) {
                    panel.update(cx, |panel, cx| panel.set_turn_actions(actions, cx));
                }
            }).ok();
        });
    }

    pub(super) fn render_task_header(&self, cell: usize, space: &SpaceId, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(index) = self.session_index_for_space(space) else { return div().into_any_element(); };
        let slot = &self.project_sessions.projects[index];
        let phase = slot.task_space.phase;
        // 質問だけで止まっている Task の「次へ」は許可ではなく、質問のスレッドを開いて答える（O12）。
        let question_only =
            phase == TaskPhase::Blocked && self.question_only_thread(index, cx).is_some();
        // ブリッジ（統合先）は Task の phase を持たない — 役割（統合先 · 保護）を出す。
        let (phase_key, action_key) = if slot.task_space.is_integration() { ("fleet.integration_row", "fleet.next_check_conflicts") } else { match phase {
            TaskPhase::Blocked if question_only => ("fleet.phase_blocked", "fleet.next_answer"),
            TaskPhase::Blocked => ("fleet.phase_blocked", "fleet.next_allow"),
            TaskPhase::Failed | TaskPhase::ChangesRequested => ("fleet.phase_failed", "fleet.next_fix"),
            // 次へは下の `task_turn_actions`（会話の最後のボタンと同じ物）が描く。
            TaskPhase::ReviewReady | TaskPhase::MergeReady => ("fleet.phase_review", "fleet.next_check_conflicts"),
            TaskPhase::Integrating | TaskPhase::Integrated => ("fleet.phase_integrated", "fleet.cleanup_tip"),
            _ => ("fleet.phase_working", "fleet.next_check_conflicts"),
        } };
        let renaming = self.chrome.task_renaming.as_ref().filter(|rename| rename.index == index && rename.site == RenameSite::Cell).map(|rename| rename.editor.clone());
        let title = if let Some(editor) = renaming { div().h(px(22.)).child(editor).into_any_element() } else {
            div().id(("task-title", index)).overflow_hidden().whitespace_nowrap().text_size(px(12.)).text_color(self.theme.fg0).child(slot.task_space.title.clone())
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if event.click_count == 2 { this.start_task_rename(index, RenameSite::Cell, window, cx); }
                })).into_any_element()
        };
        // 右側（AI Review・次へ・サイドペインのトグル・⤢ ⋯）は 1 つの塊。狭いカード（2〜3 列）で入りきらなければ塊ごと
        // 2 行目の右へ折り返し、それでも入らなければ塊の中で右寄せのまま折り返す（はみ出さない）。題名は読める幅を残して
        // 縮み、ブランチ名は省略で縮む。
        let focused_task = index == self.project_sessions.active && !slot.task_space.is_integration();
        // review_ready / merge_ready は次へ（衝突を確かめる / 統合）の左に `AI Review │ ▾`（+ 指摘があれば 指摘 N 件 · 開く）を
        // 並べる（FLEET-V2 §4.5）。integrated 以降は出さない。オレンジの強調は Self::ai_review_emphasized。
        // 会話の最後にも同じボタンが出る（`sync_turn_actions`）。
        let turn_buttons = focused_task.then(|| self.task_turn_actions(index, SharedString::default())).flatten().map(|buttons| {
            let space = space.clone();
            let workspace = cx.entity().downgrade();
            buttons.render(TurnActionsPlace::Header, index, &self.theme, move |press, _, cx| {
                // Err = 押した直後に窓が閉じた。
                workspace.update(cx, |this, cx| this.press_turn_action(space.clone(), press, cx)).ok();
            })
        });
        let plain_next = focused_task && turn_buttons.is_none();
        let actions = div().ml_auto().min_w_0().max_w_full().flex().flex_wrap().justify_end().items_center().gap(px(7.))
            .children(turn_buttons)
            .when(plain_next, |actions| actions.child(
                div().id(("task-next", index)).cursor_pointer().whitespace_nowrap().text_size(px(10.)).text_color(self.theme.fg1).child(SharedString::from(i18n::t!(action_key)))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        let space = this.project_sessions.projects[index].task_space.id.clone();
                        match phase {
                            TaskPhase::Integrated | TaskPhase::Integrating => this.open_fleet_cell_menu(cell, event.position, cx),
                            TaskPhase::Failed | TaskPhase::ChangesRequested => {
                                let panel = this.project_sessions.sessions[index].agent_panel.clone();
                                panel.update(cx, |panel, cx| panel.focus_composer(window, cx));
                            }
                            TaskPhase::Blocked => {
                                let pending = this.project_sessions.sessions[index].agent_statuses(cx).into_iter().find_map(|(panel, thread, _)| {
                                    let card = panel.read(cx).permission_card(thread)?;
                                    let option = card.options.iter().find(|(_, kind, _)| *kind == agent_panel::AgentPermissionKind::Allow)?.0;
                                    Some((panel, thread, option))
                                });
                                if let Some((panel, thread, option)) = pending {
                                    panel.update(cx, |panel, cx| panel.respond_permission(thread, option, cx));
                                    this.transition_task_space(index, TaskPhase::Working, "permission_resolved", None, cx);
                                } else if let Some((panel, thread)) = this.question_only_thread(index, cx) {
                                    this.project_sessions.sessions[index].agent_panel = panel.clone();
                                    panel.update(cx, |panel, cx| panel.focus_thread(thread, cx));
                                }
                            },
                            _ => this.check_task_conflicts(space, cx),
                        }
                    }))))
            .child(self.render_side_toggles(index, cx))
            .child(div().id(("task-expand", index)).cursor_pointer().text_color(self.theme.fg2).child("⤢")
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                    this.chrome.stage_columns = 1; this.switch_project(index, window, cx); cx.notify();
                })))
            .child(div().id(("task-menu", index)).cursor_pointer().text_color(self.theme.fg2).child("⋯")
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, _, cx| this.open_fleet_cell_menu(cell, event.position, cx))));
        div().flex_none().flex().flex_wrap().items_center().gap(px(7.)).px(px(10.)).py(px(6.)).border_b_1().border_color(self.theme.border)
            .child(div().size(px(7.)).rounded_full().bg(slot.color))
            .child(div().flex_1().min_w(px(72.)).child(title))
            .child(div().min_w_0().flex_shrink(1.).overflow_hidden().text_ellipsis().whitespace_nowrap().text_size(px(10.)).text_color(self.theme.fg2)
                .child(SharedString::from(format!("⎇ {}", slot.branch.as_deref().unwrap_or("")))))
            .child(div().flex_none().text_size(px(9.)).text_color(self.theme.fg2).child(SharedString::from(i18n::t!(phase_key))))
            .child(actions)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECK: TurnActionPress = TurnActionPress::Next(NEXT_CHECK_CONFLICTS);

    /// main と、衝突しない変更をコミットした Task の worktree `count` 本を Fleet に並べた窓。
    struct Stage {
        base: PathBuf,
        repo: PathBuf,
        storage: storage::Storage,
        workspace: Entity<Workspace>,
        /// Task（レールの並び順）と、その会話のパネル。
        tasks: Vec<(SpaceId, Entity<AgentPanel>)>,
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = child_process::command("git")
            .current_dir(dir)
            .args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "core.autocrlf=false"])
            .args(args)
            .output()
            .expect("git を起動できる");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn stage<'a>(label: &str, count: usize, cx: &'a mut gpui::TestAppContext) -> (Stage, &'a mut gpui::VisualTestContext) {
        let base = std::env::temp_dir().join(format!("necoder_turn_actions_{label}_{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();
        std::fs::create_dir_all(base.join("repo")).expect("作業フォルダを作れる");
        let base = paths::canonicalize(&base).expect("正規化できる");
        let repo = base.join("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        // 統合は necoder が git を起動する（-c を渡せない）ので、名前はリポジトリに書いておく。
        git(&repo, &["config", "user.email", "t@t"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("base.txt"), "base\n").expect("書ける");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let mut roots = vec![repo.clone()];
        for index in 0..count {
            let root = base.join("repo-worktrees").join(format!("t{index}"));
            git(&repo, &["worktree", "add", "-q", "-b", &format!("task/t{index}"), root.to_str().expect("パス")]);
            std::fs::write(root.join(format!("t{index}.txt")), "task\n").expect("書ける");
            git(&root, &["add", "-A"]);
            git(&root, &["commit", "-qm", "task"]);
            roots.push(root);
        }
        let settings_path = base.join("settings.json");
        std::fs::write(&settings_path, r#"{"onboarded":true,"agent_prewarm":false}"#).expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let storage = storage::Storage::open(&base.join("necoder.db")).expect("台帳を開ける");
        let persistence = crate::persistence::WindowPersistence {
            storage: Some(storage.clone()),
            window_id: Some(label.to_string()),
        };
        let (workspace, cx) = cx.add_window_view(|_, cx| Workspace::new(roots, Theme::dark(), Some(persistence), cx));
        cx.simulate_resize(gpui::size(px(1900.), px(1000.)));
        cx.run_until_parked();
        let tasks = workspace.update_in(cx, |workspace, window, cx| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
            workspace.chrome.fleet_mode = true;
            workspace.seed_fleet_cells(cx);
            let spaces: Vec<(usize, SpaceId)> = workspace.project_sessions.projects.iter().enumerate()
                .filter(|(_, slot)| !slot.task_space.is_integration())
                .map(|(index, slot)| (index, slot.task_space.id.clone()))
                .collect();
            assert_eq!(spaces.len(), count);
            workspace.chrome.stage_pinned = spaces.iter().map(|(_, space)| space.clone()).collect();
            workspace.chrome.stage_columns = count;
            workspace.switch_project(spaces[0].0, window, cx);
            spaces.into_iter().map(|(index, space)| {
                let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
                panel.update(cx, |panel, cx| {
                    let thread = if panel.thread_count() == 0 { panel.new_thread_index(cx) } else { panel.active_thread() };
                    panel.debug_push_agent_reply(thread, "できました", cx);
                });
                (space, panel)
            }).collect()
        });
        (Stage { base, repo, storage, workspace, tasks }, cx)
    }

    impl Stage {
        fn set_phase(&self, task: usize, phase: TaskPhase, cx: &mut gpui::VisualTestContext) {
            self.workspace.update(cx, |workspace, cx| {
                let index = workspace.session_index_for_space(&self.tasks[task].0).expect("Task");
                workspace.project_sessions.projects[index].task_space.phase = phase;
                cx.notify();
            });
        }

        fn phase(&self, task: usize, cx: &mut gpui::VisualTestContext) -> TaskPhase {
            self.workspace.read_with(cx, |workspace, _| {
                let index = workspace.session_index_for_space(&self.tasks[task].0).expect("Task");
                workspace.project_sessions.projects[index].task_space.phase
            })
        }

        /// Task の会話の最後に出ているボタン（AI Review の文言, 次への操作）。
        fn shown(&self, task: usize, cx: &mut gpui::VisualTestContext) -> Option<(bool, &'static str)> {
            cx.run_until_parked();
            self.tasks[task].1.read_with(cx, |panel, _| {
                panel.visible_turn_actions().map(|actions| (actions.review.emphasized, actions.next.action))
            })
        }

        /// 会話の最後のボタンの位置（描かれていなければ `None`）。描き直しは足さない — 状態の変化だけで描かれること。
        fn button(&self, task: usize, part: &str, cx: &mut gpui::VisualTestContext) -> Option<gpui::Bounds<gpui::Pixels>> {
            cx.run_until_parked();
            let key = self.tasks[task].1.entity_id().as_u64();
            cx.debug_bounds(Box::leak(format!("turn-conversation-{part}-{key}").into_boxed_str()))
        }

        fn events(&self, task: usize, text: &str) -> usize {
            self.storage.load_task_events(&self.tasks[task].0 .0).expect("台帳を読める").iter()
                .filter(|event| event.payload.contains(text)).count()
        }
    }

    /// review_ready と merge_ready の担当の会話にだけ出る。ほかの phase・レビュー担当・Captain・統合先には出ない。
    #[gpui::test]
    fn the_conversation_offers_the_next_step_only_to_the_task_owner(cx: &mut gpui::TestAppContext) {
        let (stage, cx) = stage("where", 1, cx);
        for phase in [
            TaskPhase::Planned, TaskPhase::Working, TaskPhase::Blocked, TaskPhase::Failed, TaskPhase::ChangesRequested,
            TaskPhase::Integrating, TaskPhase::Integrated,
        ] {
            stage.set_phase(0, phase, cx);
            assert_eq!(stage.shown(0, cx), None, "{phase:?}");
            assert!(stage.button(0, "next", cx).is_none(), "{phase:?}");
        }
        stage.set_phase(0, TaskPhase::ReviewReady, cx);
        assert_eq!(stage.shown(0, cx), Some((true, NEXT_CHECK_CONFLICTS)));
        assert!(stage.button(0, "review", cx).is_some() && stage.button(0, "next", cx).is_some(), "phase が変わればすぐ描かれる");
        stage.set_phase(0, TaskPhase::MergeReady, cx);
        assert_eq!(stage.shown(0, cx), Some((true, NEXT_INTEGRATE)));
        assert!(stage.button(0, "review", cx).is_some() && stage.button(0, "next", cx).is_some());

        // 統合の下見で競合した: 見出しの「次へ」と同じく、担当に直させる。
        let (space, panel) = stage.tasks[0].clone();
        stage.workspace.update(cx, |workspace, cx| {
            workspace.chrome.task_conflicts.insert(space.clone(), vec!["a.rs".into()]);
            cx.notify();
        });
        assert_eq!(stage.shown(0, cx), Some((true, NEXT_RESOLVE_CONFLICTS)));
        stage.workspace.update(cx, |workspace, _| { workspace.chrome.task_conflicts.clear(); });

        // AI Review の状態を映す（見出しと同じ `ai_review_button`）。
        for (state, running, findings) in [
            (Some(super::super::ai_review::AiReviewState::Running), true, false),
            (Some(super::super::ai_review::AiReviewState::Findings("- a\n- b\nVERDICT: CHANGES".into())), false, true),
            (None, false, false),
        ] {
            stage.workspace.update(cx, |workspace, cx| {
                match state {
                    Some(state) => workspace.chrome.ai_reviews.insert(space.clone(), state),
                    None => workspace.chrome.ai_reviews.remove(&space),
                };
                cx.notify();
            });
            assert_eq!(stage.button(0, "findings", cx).is_some(), findings);
            panel.read_with(cx, |panel, _| {
                let review = &panel.visible_turn_actions().expect("ボタン").review;
                assert_eq!((review.running, review.findings.is_some()), (running, findings));
            });
        }

        // レビュー担当の会話（席が無くても名前で見分ける）には出ない。担当へ戻ればまた出る。
        let owner = panel.read_with(cx, |panel, _| panel.active_thread());
        panel.update(cx, |panel, cx| {
            let name = super::super::ai_review::reviewer_thread_name("Codex", "");
            let reviewer = panel.ensure_named_thread_quietly(&name, &[], "Codex", cx);
            panel.debug_push_agent_reply(reviewer, "VERDICT: LGTM", cx);
            panel.focus_thread(reviewer, cx);
        });
        assert_eq!(stage.shown(0, cx), None, "レビュー担当");
        panel.update(cx, |panel, cx| panel.focus_thread(owner, cx));
        assert!(stage.shown(0, cx).is_some());

        // 統合先（Captain もここに座る）は、phase が何であっても出ない。
        let bridge = stage.workspace.update_in(cx, |workspace, window, cx| {
            let key = workspace.active_repository_key().expect("リポジトリ").to_string();
            let index = workspace.integration_slot_for(&key).expect("統合先");
            workspace.project_sessions.projects[index].task_space.phase = TaskPhase::ReviewReady;
            workspace.switch_project(index, window, cx);
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            panel.update(cx, |panel, cx| {
                let thread = panel.ensure_named_thread_quietly("Captain", &[], "Claude Code", cx);
                panel.debug_push_agent_reply(thread, "采配", cx);
                panel.focus_thread(thread, cx);
            });
            cx.notify();
            panel
        });
        cx.run_until_parked();
        assert!(bridge.read_with(cx, |panel, _| panel.turn_actions().is_none()), "統合先・Captain");
        std::fs::remove_dir_all(&stage.base).ok();
    }

    /// カードを 2 枚並べて、フォーカスの無い方の会話のボタンを押す: その Task だけが進む。確かめると会話のボタンも
    /// 「統合」に変わり、そこから統合できる。▾ は窓の下の端でも中に収まる。
    #[gpui::test]
    fn a_button_acts_on_the_task_of_its_own_card(cx: &mut gpui::TestAppContext) {
        let (stage, cx) = stage("cards", 2, cx);
        stage.set_phase(0, TaskPhase::ReviewReady, cx);
        stage.set_phase(1, TaskPhase::ReviewReady, cx);
        let (first, second) = (stage.button(0, "next", cx).expect("1 枚目"), stage.button(1, "next", cx).expect("2 枚目"));
        assert!(first.right() < second.left(), "並んだカードにそれぞれ出る: {first:?} {second:?}");

        let menu = stage.button(1, "review-menu", cx).expect("▾");
        cx.simulate_click(menu.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let popover = cx.debug_bounds("ai-review-popover").expect("設定が開く");
        assert!(popover.bottom() <= px(1000.) && popover.top() >= px(0.), "窓の中: {popover:?}");
        stage.workspace.update(cx, |workspace, cx| workspace.close_ai_review_popover(cx));

        let second = stage.button(1, "next", cx).expect("2 枚目");
        cx.simulate_click(second.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!((stage.phase(0, cx), stage.phase(1, cx)), (TaskPhase::ReviewReady, TaskPhase::MergeReady));
        assert_eq!(stage.shown(0, cx), Some((true, NEXT_CHECK_CONFLICTS)));
        assert_eq!(stage.shown(1, cx), Some((true, NEXT_INTEGRATE)), "確かめた後は統合に変わる");

        let integrate = stage.button(1, "next", cx).expect("統合");
        cx.simulate_click(integrate.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!((stage.phase(0, cx), stage.phase(1, cx)), (TaskPhase::ReviewReady, TaskPhase::Integrated));
        assert_eq!(stage.shown(1, cx), None, "統合したら消える");
        assert!(stage.repo.join("t1.txt").exists() && !stage.repo.join("t0.txt").exists(), "押した Task だけが入る");

        // 見出しのボタンも同じ入口。
        stage.workspace.update_in(cx, |workspace, window, cx| {
            let index = workspace.session_index_for_space(&stage.tasks[0].0).expect("Task");
            workspace.switch_project(index, window, cx);
        });
        cx.run_until_parked();
        let index = stage.workspace.read_with(cx, |workspace, _| workspace.session_index_for_space(&stage.tasks[0].0).expect("Task"));
        let header = cx.debug_bounds(Box::leak(format!("turn-header-next-{index}").into_boxed_str())).expect("見出しの次へ");
        cx.simulate_click(header.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(stage.phase(0, cx), TaskPhase::MergeReady);
        assert_eq!(stage.shown(0, cx), Some((true, NEXT_INTEGRATE)));
        std::fs::remove_dir_all(&stage.base).ok();
    }

    /// 二度押し: 下見もレビューも 1 回だけ始まる。描いた時と操作が変わっていれば押さなかったことにする
    /// （「衝突を確かめる」の遅い 2 回目が「統合」にならない）。
    #[gpui::test]
    fn pressing_twice_starts_only_once(cx: &mut gpui::TestAppContext) {
        let (stage, cx) = stage("twice", 1, cx);
        let space = stage.tasks[0].0.clone();
        stage.set_phase(0, TaskPhase::ReviewReady, cx);
        cx.run_until_parked();
        stage.workspace.update(cx, |workspace, cx| {
            workspace.press_turn_action(space.clone(), CHECK, cx);
            assert!(workspace.chrome.task_conflict_checks.contains(&space));
            workspace.press_turn_action(space.clone(), CHECK, cx);
            // 要対応カードのボタンなど、直に呼ぶ入口でも重ならない。
            workspace.check_task_conflicts(space.clone(), cx);
        });
        cx.run_until_parked();
        // 台帳は別スレッドで書くので、書かれるまで待つ。
        for _ in 0..200 {
            if stage.events(0, "merge_preview_clean") > 0 { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(stage.events(0, "merge_preview_clean"), 1);
        assert_eq!(stage.phase(0, cx), TaskPhase::MergeReady);
        stage.workspace.update(cx, |workspace, cx| {
            assert!(workspace.chrome.task_conflict_checks.is_empty(), "終わったらまた押せる");
            workspace.press_turn_action(space.clone(), CHECK, cx);
        });
        cx.run_until_parked();
        assert_eq!(stage.phase(0, cx), TaskPhase::MergeReady, "遅れた 2 回目は捨てる");
        assert!(!stage.repo.join("t0.txt").exists(), "統合していない");

        // 差分の無い Task にして（レビュー担当のエージェントを起こさない）、AI Review を二度押す。
        git(&stage.repo, &["merge", "-q", "--ff-only", "task/t0"]);
        stage.workspace.update(cx, |workspace, cx| {
            let toasts = workspace.notifications.toasts.len();
            workspace.press_turn_action(space.clone(), TurnActionPress::StartReview, cx);
            workspace.press_turn_action(space.clone(), TurnActionPress::StartReview, cx);
            assert_eq!(
                workspace.chrome.ai_reviews.get(&space),
                Some(&super::super::ai_review::AiReviewState::Preparing)
            );
            assert_eq!(workspace.notifications.toasts.len(), toasts, "2 回目は何も起こさない");
        });
        cx.run_until_parked();
        std::fs::remove_dir_all(&stage.base).ok();
    }

    /// 1 回目の下見が終わって同じ場所が「統合」に描き直された後に、二度押しの 2 回目が届いても統合しない。
    /// 会話の最後・見出し・左の要対応カードのどれでも。
    #[gpui::test]
    fn the_second_press_of_a_double_click_never_integrates(cx: &mut gpui::TestAppContext) {
        let (stage, cx) = stage("double", 1, cx);
        let index = stage.workspace.read_with(cx, |workspace, _| workspace.session_index_for_space(&stage.tasks[0].0).expect("Task"));
        let press = |position: gpui::Point<gpui::Pixels>, click_count: usize, cx: &mut gpui::VisualTestContext| {
            cx.simulate_event(MouseDownEvent { position, click_count, button: MouseButton::Left, ..Default::default() });
            cx.simulate_event(gpui::MouseUpEvent { position, click_count, button: MouseButton::Left, ..Default::default() });
            cx.run_until_parked();
        };
        for place in ["会話", "見出し", "要対応"] {
            stage.set_phase(0, TaskPhase::ReviewReady, cx);
            // 要対応カードは左の列が Task 一覧の時だけ描かれる。
            stage.workspace.update(cx, |workspace, cx| {
                workspace.chrome.show_herd = place == "要対応";
                cx.notify();
            });
            let button = |cx: &mut gpui::VisualTestContext| {
                cx.run_until_parked();
                match place {
                    "見出し" => cx.debug_bounds(Box::leak(format!("turn-header-next-{index}").into_boxed_str())).expect("見出し"),
                    // 描かれているのは phase に応じたどちらか 1 つ。
                    "要対応" if stage.phase(0, cx) == TaskPhase::MergeReady => cx.debug_bounds("control-integrate-0").expect("要対応の統合"),
                    "要対応" => cx.debug_bounds("control-radar-0").expect("要対応の衝突を確かめる"),
                    _ => stage.button(0, "next", cx).expect("会話"),
                }
            };
            let check = button(cx);
            // 文言の幅が変わっても重なる側の端（見出しは右寄せ・ほかは左寄せ）。
            let position = point(if place == "見出し" { check.right() - px(3.) } else { check.left() + px(3.) }, check.center().y);
            press(position, 1, cx);
            assert_eq!(stage.phase(0, cx), TaskPhase::MergeReady);
            assert_eq!(stage.shown(0, cx), Some((true, NEXT_INTEGRATE)));
            assert!(button(cx).contains(&position), "2 回目は「統合」の上に落ちる");
            press(position, 2, cx);
            assert_eq!(stage.phase(0, cx), TaskPhase::MergeReady, "{place}");
            assert!(!stage.repo.join("t0.txt").exists(), "統合していない");
        }
        std::fs::remove_dir_all(&stage.base).ok();
    }

    /// 統合している間にレールを並べ替えても・Task を外しても、成功も失敗も統合した Task にだけ付く
    /// （統合先の HEAD も統合先にだけ付く）。
    #[gpui::test]
    fn an_integration_result_follows_its_task_when_the_rail_changes(cx: &mut gpui::TestAppContext) {
        let (stage, cx) = stage("moved", 2, cx);
        let start = |task: usize, cx: &mut gpui::VisualTestContext| {
            stage.set_phase(task, TaskPhase::MergeReady, cx);
            stage.workspace.update(cx, |workspace, cx| workspace.integrate_task(stage.tasks[task].0.clone(), cx));
            assert_eq!(stage.phase(task, cx), TaskPhase::Integrating);
        };
        let heads = |cx: &mut gpui::VisualTestContext| stage.workspace.read_with(cx, |workspace, _| {
            workspace.project_sessions.projects.iter()
                .map(|slot| (slot.task_space.id.clone(), slot.task_space.head_oid.clone()))
                .collect::<std::collections::HashMap<_, _>>()
        });
        let move_integration = |from: usize, to: usize, cx: &mut gpui::VisualTestContext| {
            stage.workspace.update(cx, |workspace, cx| {
                assert!(workspace.project_sessions.projects[from].task_space.is_integration());
                workspace.move_project_slot(from, to, cx);
            });
        };
        let integration = stage.workspace.read_with(cx, |workspace, _| workspace.project_sessions.projects[0].task_space.id.clone());
        stage.set_phase(1, TaskPhase::ReviewReady, cx);

        // 失敗（統合先の手元のファイルで断る）。統合先を末尾へ動かすと、Task の番号が 1 つずつずれる。
        std::fs::write(stage.repo.join("t0.txt"), "local\n").expect("書ける");
        start(0, cx);
        move_integration(0, 2, cx);
        cx.run_until_parked();
        assert_eq!((stage.phase(0, cx), stage.phase(1, cx)), (TaskPhase::MergeReady, TaskPhase::ReviewReady), "失敗");
        std::fs::remove_file(stage.repo.join("t0.txt")).expect("消せる");

        // 成功。
        start(0, cx);
        let before = heads(cx);
        move_integration(2, 0, cx);
        cx.run_until_parked();
        assert_eq!((stage.phase(0, cx), stage.phase(1, cx)), (TaskPhase::Integrated, TaskPhase::ReviewReady), "成功");
        let after = heads(cx);
        let merged = git(&stage.repo, &["rev-parse", "HEAD"]);
        assert_eq!(after[&integration].as_deref(), Some(merged.trim()));
        assert_eq!(after[&stage.tasks[1].0], before[&stage.tasks[1].0], "別の Task の HEAD は変わらない");

        // 統合中の Task をレールから外す: 同じ番号に詰めて来た Task には付かず、統合先の HEAD は進む。
        std::fs::write(stage.base.join("repo-worktrees/t0/more.txt"), "more\n").expect("書ける");
        git(&stage.base.join("repo-worktrees/t0"), &["add", "-A"]);
        git(&stage.base.join("repo-worktrees/t0"), &["commit", "-qm", "more"]);
        start(0, cx);
        stage.workspace.update_in(cx, |workspace, window, cx| {
            let index = workspace.session_index_for_space(&stage.tasks[0].0).expect("Task");
            workspace.remove_project_slot(index, window, cx);
            assert_eq!(workspace.session_index_for_space(&stage.tasks[1].0), Some(index));
        });
        cx.run_until_parked();
        assert!(stage.repo.join("more.txt").exists(), "統合そのものは終わる");
        assert_eq!(stage.phase(1, cx), TaskPhase::ReviewReady, "外した Task の結果は残った Task に付かない");
        let merged = git(&stage.repo, &["rev-parse", "HEAD"]);
        assert_eq!(heads(cx)[&integration].as_deref(), Some(merged.trim()));
        std::fs::remove_dir_all(&stage.base).ok();
    }

    /// 下見の途中で担当のターンが始まったら、結果で phase を動かさない（ターンが下見より先に終わっていても、
    /// AI Review の結果を渡しただけで世代が進まないターンでも）。やり直せば進む。
    #[gpui::test]
    fn a_check_result_is_dropped_when_the_task_moved_on(cx: &mut gpui::TestAppContext) {
        let (stage, cx) = stage("stale", 1, cx);
        let (space, panel) = stage.tasks[0].clone();
        for (handoff, ended) in [(false, false), (false, true), (true, false)] {
            stage.set_phase(0, TaskPhase::ReviewReady, cx);
            cx.run_until_parked();
            stage.workspace.update(cx, |workspace, cx| {
                workspace.press_turn_action(space.clone(), CHECK, cx);
                if handoff { workspace.chrome.ai_review_handoff_turns.insert(space.clone()); }
                let started = agent_panel::PanelEvent::TurnStarted { thread: "Task".into(), color: gpui::black() };
                workspace.on_panel_event(panel.clone(), &started, cx);
                let index = workspace.session_index_for_space(&space).expect("Task");
                assert_eq!(workspace.project_sessions.projects[index].task_space.phase, TaskPhase::Working);
                if ended { workspace.project_sessions.projects[index].task_space.phase = TaskPhase::ReviewReady; }
            });
            cx.run_until_parked();
            let expected = if ended { TaskPhase::ReviewReady } else { TaskPhase::Working };
            assert_eq!(stage.phase(0, cx), expected, "handoff {handoff} / ended {ended}");
            assert!(stage.workspace.read_with(cx, |workspace, _| workspace.chrome.task_conflict_checks.is_empty()));
        }
        stage.set_phase(0, TaskPhase::ReviewReady, cx);
        stage.workspace.update(cx, |workspace, cx| workspace.press_turn_action(space.clone(), CHECK, cx));
        cx.run_until_parked();
        assert_eq!(stage.phase(0, cx), TaskPhase::MergeReady);
        std::fs::remove_dir_all(&stage.base).ok();
    }
}
