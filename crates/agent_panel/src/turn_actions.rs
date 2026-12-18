//! turn_actions — **会話の最後に出すボタン**（読み終えた場所で次の操作を選ぶ・FLEET-V2 §4.3）。
//!
//! パネルは Task も AI Review も知らない。何を出すか（[`TurnActions`]）は workspace が渡し、押したことは
//! [`PanelEvent::TurnActionPressed`] で返す。どの Task の物かは workspace が付けた `target` をそのまま返す。
//!
//! - 出すのは `thread_id` のスレッドを表示していて、そのスレッドが人の手番で止まっている時だけ
//!   （作業中・承認待ち・質問待ちの判定はパネルが自分で持つ＝workspace の更新を待たずに消える）
//! - 仮想リストの**末尾の 1 項目**として描く。`Thread::entries` には入れないので、会話の記録・コピー・検索・
//!   エージェントへ送る文には出ない
//! - Task カードの見出しも同じ [`TurnActions::render`] で描く（見た目と状態が食い違わない）

use super::*;

/// AI Review の split button の面（オレンジ・UI-SPEC §1.3）。両テーマ共通。
const REVIEW_FACE: u32 = 0xf0a24b;
/// 押した側の hover の面（明るいオレンジ）。
const REVIEW_FACE_HOVER: u32 = 0xf6b973;
/// 押している間の面（少し濃いオレンジ）。
const REVIEW_FACE_ACTIVE: u32 = 0xe08e35;
/// 枠と左右の区切り（濃いオレンジ）。
const REVIEW_EDGE: u32 = 0xc27a2c;
/// オレンジの面の上の文字と ▾（濃い茶。面との比 8:1 前後）。
const REVIEW_INK: u32 = 0x1f1a14;

/// 会話の最後（と Task カードの見出し）に出すボタンの内容。文言は workspace が訳した物。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnActions {
    /// 出すスレッドの永続 id（Task の担当）。
    pub thread_id: SharedString,
    /// どの Task の物か（押した時にそのまま返す・パネルは中身を見ない）。
    pub target: SharedString,
    pub review: ReviewButton,
    pub next: NextButton,
}

/// `AI Review │ ▾` と、その Task の何回目か（「N 回目」）と、指摘がある時の「指摘 N 件 · 開く」。
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewButton {
    pub label: SharedString,
    /// 走っている（左側は押せない・面を薄める）。
    pub running: bool,
    /// オレンジの面で目立たせる。
    pub emphasized: bool,
    /// ▾ のツールチップ。
    pub menu_tip: SharedString,
    /// 「N 回目」= その Task で終わった AI Review の回数（無ければ出さない・押せない）。
    pub round: Option<SharedString>,
    /// 「指摘 N 件 · 開く」（無ければ出さない）。
    pub findings: Option<SharedString>,
}

/// 「次へ」（衝突を確かめる / 統合 / 競合の解消を依頼）。
#[derive(Debug, Clone, PartialEq)]
pub struct NextButton {
    pub label: SharedString,
    /// どの操作か（workspace の語・押した時にそのまま返す）。
    pub action: &'static str,
    /// 前に押した操作がまだ終わっていない（押せない）。
    pub busy: bool,
}

/// 押したボタン。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TurnActionPress {
    /// `AI Review` の左側。
    StartReview,
    /// ▾（設定を開く・押した場所）。
    ReviewMenu(gpui::Point<Pixels>),
    /// 「指摘 N 件 · 開く」。
    OpenFindings,
    /// 「次へ」。値は描いた時の [`NextButton::action`]（押した時に変わっていれば workspace が捨てる）。
    Next(&'static str),
}

/// ボタンを出す場所。大きさだけが違う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnActionsPlace {
    /// Task カードの見出し（高さ 18・10px。「次へ」は文字だけ）。
    Header,
    /// 会話の最後（高さ 26・12px。「次へ」も枠つきのボタン）。
    Conversation,
}

type PressHandler = Rc<dyn Fn(TurnActionPress, &mut Window, &mut App)>;

impl TurnActions {
    /// ボタンの並び。`key` は描く場所ごとに一意な番号（見出し = session の番号・会話 = パネルの Entity の番号）。
    pub fn render(
        &self,
        place: TurnActionsPlace,
        key: usize,
        theme: &Theme,
        on_press: impl Fn(TurnActionPress, &mut Window, &mut App) + 'static,
    ) -> gpui::AnyElement {
        let on_press: PressHandler = Rc::new(on_press);
        let conversation = place == TurnActionsPlace::Conversation;
        let next = self.render_next(place, key, theme, on_press.clone());
        div()
            .flex()
            .items_center()
            // 会話の幅は狭くもなる（Editor の右のドック・2〜3 列のカード）ので、入りきらなければ折り返す。
            // 見出し（狭いカード）も同じで、右寄せのまま折り返す（UI-SPEC の Task カード）。
            .min_w_0()
            .flex_wrap()
            .map(|row| {
                if conversation {
                    row.w_full().gap(px(8.))
                } else {
                    row.max_w_full().justify_end().gap(px(7.))
                }
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    // AI Review・N 回目・指摘の塊も、狭ければ塊の中で折り返す（見出しは右寄せ）。
                    .min_w_0()
                    .flex_wrap()
                    .when(!conversation, |group| group.justify_end())
                    .gap(px(if conversation { 8. } else { 6. }))
                    .child(self.render_review(place, key, theme, on_press.clone()))
                    .children(self.render_round(place, key, theme))
                    .children(self.render_findings(place, key, theme, on_press)),
            )
            .child(next)
            .into_any_element()
    }

    /// `AI Review │ ▾`。オレンジの面で目立たせるのは `emphasized` の時だけで、ほかはテーマの枠・面・文字。
    /// 走っている間は面を薄め、文字はテーマの fg1 に戻す（押せないことが分かるように）。
    fn render_review(
        &self,
        place: TurnActionsPlace,
        key: usize,
        theme: &Theme,
        on_press: PressHandler,
    ) -> gpui::AnyElement {
        let conversation = place == TurnActionsPlace::Conversation;
        let running = self.review.running;
        let (face, face_hover, face_active, edge, ink) = if self.review.emphasized {
            (
                theme_core::color_from_hex(REVIEW_FACE),
                theme_core::color_from_hex(REVIEW_FACE_HOVER),
                theme_core::color_from_hex(REVIEW_FACE_ACTIVE),
                theme_core::color_from_hex(REVIEW_EDGE),
                theme_core::color_from_hex(REVIEW_INK),
            )
        } else {
            (theme.bg1, theme.bg2, theme.bg3, theme.border, theme.fg0)
        };
        let (split_face, split_ink) = if running {
            (face.opacity(0.35), theme.fg1)
        } else {
            (face, ink)
        };
        let start = on_press.clone();
        div()
            .id(("ai-review-split", key))
            .flex_none()
            .flex()
            .items_center()
            .h(px(if conversation { 26. } else { 18. }))
            .border_1()
            .border_color(edge)
            .rounded(px(if conversation { 5. } else { 4. }))
            .overflow_hidden()
            .bg(split_face)
            .text_size(px(if conversation { 12. } else { 10. }))
            .child(
                div()
                    .id(("ai-review-start", key))
                    .debug_selector(move || selector(place, "review", key))
                    .h_full()
                    .px(px(if conversation { 10. } else { 6. }))
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .text_color(split_ink)
                    .child(self.review.label.clone())
                    .when(!running, |button| {
                        button
                            .cursor_pointer()
                            .hover(move |style| style.bg(face_hover))
                            .active(move |style| style.bg(face_active))
                            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                cx.stop_propagation();
                                start(TurnActionPress::StartReview, window, cx);
                            })
                    }),
            )
            .child(div().flex_none().w(px(1.)).h_full().bg(edge))
            .child(
                div()
                    .id(("ai-review-menu", key))
                    .debug_selector(move || selector(place, "review-menu", key))
                    .h_full()
                    .px(px(if conversation { 8. } else { 5. }))
                    .flex()
                    .items_center()
                    .text_color(split_ink)
                    .cursor_pointer()
                    .hover(move |style| style.bg(face_hover).text_color(ink))
                    .active(move |style| style.bg(face_active).text_color(ink))
                    .tooltip(Tooltip::text(self.review.menu_tip.clone(), theme.clone()))
                    .child("▾")
                    .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        on_press(TurnActionPress::ReviewMenu(event.position), window, cx);
                    }),
            )
            .into_any_element()
    }

    /// 「N 回目」（fg2・押せない）。指摘の前に置く — 往復の何回目の指摘かが並びで読める。
    fn render_round(
        &self,
        place: TurnActionsPlace,
        key: usize,
        theme: &Theme,
    ) -> Option<gpui::AnyElement> {
        let label = self.review.round.clone()?;
        let conversation = place == TurnActionsPlace::Conversation;
        Some(
            div()
                .debug_selector(move || selector(place, "round", key))
                .flex_none()
                .when(conversation, |text| text.h(px(26.)).flex().items_center())
                .whitespace_nowrap()
                .text_size(px(if conversation { 12. } else { 10. }))
                .text_color(theme.fg2)
                .child(label)
                .into_any_element(),
        )
    }

    fn render_findings(
        &self,
        place: TurnActionsPlace,
        key: usize,
        theme: &Theme,
        on_press: PressHandler,
    ) -> Option<gpui::AnyElement> {
        let label = self.review.findings.clone()?;
        let hover = theme.fg0;
        Some(
            div()
                .id(("ai-review-open", key))
                .debug_selector(move || selector(place, "findings", key))
                .flex_none()
                // 会話では隣のボタンと同じ高さまで押せる（文字の高さだけだと狙いにくい）。
                .when(place == TurnActionsPlace::Conversation, |link| {
                    link.h(px(26.)).flex().items_center()
                })
                .whitespace_nowrap()
                .text_size(px(if place == TurnActionsPlace::Conversation {
                    12.
                } else {
                    10.
                }))
                .text_color(theme.fg1)
                .cursor_pointer()
                .hover(move |style| style.text_color(hover))
                .child(label)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_press(TurnActionPress::OpenFindings, window, cx);
                })
                .into_any_element(),
        )
    }

    fn render_next(
        &self,
        place: TurnActionsPlace,
        key: usize,
        theme: &Theme,
        on_press: PressHandler,
    ) -> gpui::AnyElement {
        let conversation = place == TurnActionsPlace::Conversation;
        let action = self.next.action;
        let (hover_face, active_face) = (theme.bg2, theme.bg3);
        div()
            .id(("task-next-action", key))
            .debug_selector(move || selector(place, "next", key))
            .flex_none()
            .whitespace_nowrap()
            .text_size(px(if conversation { 12. } else { 10. }))
            .text_color(if self.next.busy { theme.fg2 } else { theme.fg1 })
            .when(conversation, |button| {
                button
                    .h(px(26.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(px(5.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.bg1)
            })
            .child(self.next.label.clone())
            .when(!self.next.busy, |button| {
                button
                    .cursor_pointer()
                    .when(conversation, |button| {
                        button
                            .hover(move |style| style.bg(hover_face))
                            .active(move |style| style.bg(active_face))
                    })
                    .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        // 続けて押した 2 回目は数えない。1 回目の「衝突を確かめる」がすぐ終わると、同じ場所が
                        // 「統合」に描き直されていて、二度押しだけで main へ統合してしまう。
                        if event.click_count > 1 {
                            return;
                        }
                        on_press(TurnActionPress::Next(action), window, cx);
                    })
            })
            .into_any_element()
    }
}

/// 試験が位置を引く名前（`turn-header-next-1` / `turn-conversation-review-<Entity の番号>`）。
fn selector(place: TurnActionsPlace, part: &str, key: usize) -> String {
    let place = match place {
        TurnActionsPlace::Header => "header",
        TurnActionsPlace::Conversation => "conversation",
    };
    format!("turn-{place}-{part}-{key}")
}

impl AgentPanel {
    /// 会話の最後に出すボタンを差し替える（workspace が状態の変わるたびに呼ぶ）。同じなら何もしない。
    pub fn set_turn_actions(&mut self, actions: Option<TurnActions>, cx: &mut Context<Self>) {
        if self.turn_actions == actions {
            return;
        }
        self.turn_actions = actions;
        // 会話の描画は `cached` なので、知らせないと前のボタンが残る。
        cx.notify();
    }

    /// いま渡されているボタン（出ているとは限らない → [`Self::visible_turn_actions`]）。
    pub fn turn_actions(&self) -> Option<&TurnActions> {
        self.turn_actions.as_ref()
    }

    /// いま会話の最後に出るボタン。担当のスレッドを表示していて、本文があり、そのスレッドが作業中でも
    /// 承認待ち・質問待ちでもない時だけ。
    pub fn visible_turn_actions(&self) -> Option<&TurnActions> {
        let actions = self.turn_actions.as_ref()?;
        let thread = self.threads.get(self.active)?;
        let resting = matches!(
            thread.activity(),
            ThreadActivity::Idle | ThreadActivity::Done { .. }
        );
        (!self.chat_mode
            && resting
            && !thread.entries.is_empty()
            && thread.id == actions.thread_id.as_ref())
        .then_some(actions)
    }

    /// 仮想リストの末尾の項目として描くボタンの行。
    pub(crate) fn render_turn_actions(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let actions = self.visible_turn_actions()?;
        let target = actions.target.clone();
        let panel = cx.entity().downgrade();
        let row = actions.render(
            TurnActionsPlace::Conversation,
            // 会話を並べた時も要素の id が重ならないように、パネルごとの番号にする。
            cx.entity_id().as_u64() as usize,
            &self.theme,
            move |press, _window, cx| {
                let target = target.clone();
                // Err = 押した直後にパネルが無くなった（返す先が無い）。
                panel
                    .update(cx, |_, cx| {
                        cx.emit(PanelEvent::TurnActionPressed { target, press })
                    })
                    .ok();
            },
        );
        Some(
            div()
                .debug_selector(|| "turn-actions".to_string())
                .w_full()
                // 右下に浮く「前の指示へ」「最新へ」のボタンに重ならない幅を空ける。
                .pl(px(12.))
                .pr(px(84.))
                .pt(px(2.))
                .pb(px(16.))
                .child(row)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions(panel: &AgentPanel, next: &str) -> TurnActions {
        TurnActions {
            thread_id: panel.thread_id(panel.active).expect("スレッド"),
            target: "task-a".into(),
            review: ReviewButton {
                label: "AI Review".into(),
                running: false,
                emphasized: true,
                menu_tip: "設定".into(),
                round: None,
                findings: None,
            },
            next: NextButton {
                label: next.to_string().into(),
                action: "check",
                busy: false,
            },
        }
    }

    /// 止まっている会話（本文 `count` 件）のパネル。
    fn resting_panel<'a>(
        label: &str,
        count: usize,
        cx: &'a mut gpui::TestAppContext,
    ) -> (PathBuf, Entity<AgentPanel>, &'a mut gpui::VisualTestContext) {
        let path = std::env::temp_dir().join(format!(
            "necoder_turn_actions_{label}_{}_{}.json",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::write(&path, r#"{"onboarded":true,"agent_prewarm":false}"#).expect("設定を書ける");
        cx.update(|cx| settings::init(Some(path.clone()), None, cx));
        let (panel, cx) = cx.add_window_view(|_window, cx| {
            let mut panel = AgentPanel::new(Theme::dark(), cx);
            let active = panel.active;
            panel.threads[active].entries = (0..count)
                .map(|index| Entry::Agent(format!("本文 {index}\n\n二段落目です。").into()))
                .collect();
            panel.reset_transcript_list(true);
            panel
        });
        cx.simulate_resize(gpui::size(px(600.), px(700.)));
        cx.run_until_parked();
        (path, panel, cx)
    }

    fn bounds(
        panel: &Entity<AgentPanel>,
        part: &str,
        cx: &mut gpui::VisualTestContext,
    ) -> Option<Bounds<Pixels>> {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let key = panel.entity_id().as_u64() as usize;
        let name = selector(TurnActionsPlace::Conversation, part, key);
        cx.debug_bounds(Box::leak(name.into_boxed_str()))
    }

    /// 出るのは担当のスレッドが止まっている時だけ。作業中・承認待ち・質問待ち・ほかのスレッド・Chat・空の会話では出ない。
    #[gpui::test]
    fn buttons_show_only_while_the_owner_rests(cx: &mut gpui::TestAppContext) {
        let (path, panel, cx) = resting_panel("states", 2, cx);
        assert!(bounds(&panel, "next", cx).is_none(), "渡されていなければ出ない");
        panel.update(cx, |panel, cx| {
            let actions = actions(panel, "衝突を確かめる");
            panel.set_turn_actions(Some(actions), cx);
        });
        assert!(bounds(&panel, "review", cx).is_some() && bounds(&panel, "next", cx).is_some());

        // 作業中（「考え中」の行と同じ場所・件数が同じまま入れ替わる）→ 止まるとまた出る。
        for (state, label) in [(0, "作業中"), (1, "承認待ち"), (2, "質問待ち")] {
            let waiting = panel.update(cx, |panel, cx| {
                match state {
                    0 => {
                        let active = panel.active;
                        panel.threads[active].running = true;
                        cx.notify();
                        None
                    }
                    1 => Some(panel.debug_request_permission("rm -rf", cx)),
                    _ => {
                        panel.debug_ask_question(cx);
                        None
                    }
                }
            });
            assert!(bounds(&panel, "next", cx).is_none(), "{label}");
            panel.update(cx, |panel, cx| {
                let active = panel.active;
                let thread = &mut panel.threads[active];
                thread.running = false;
                thread.pending_permission = None;
                thread.pending_elicitation = None;
                cx.notify();
            });
            drop(waiting);
            assert!(bounds(&panel, "next", cx).is_some(), "{label} の後");
        }

        // ほかのスレッドを表示している間は出ない。
        let (owner, other) =
            panel.update(cx, |panel, cx| (panel.active, panel.new_thread_index(cx)));
        panel.update(cx, |panel, cx| {
            panel.debug_push_agent_reply(other, "別の会話", cx);
            panel.focus_thread(other, cx);
        });
        assert!(bounds(&panel, "next", cx).is_none());
        panel.update(cx, |panel, cx| panel.focus_thread(owner, cx));
        assert!(bounds(&panel, "next", cx).is_some());

        panel.update(cx, |panel, _| {
            panel.chat_mode = true;
            assert!(panel.visible_turn_actions().is_none(), "Chat");
            panel.chat_mode = false;
            let active = panel.active;
            panel.threads[active].entries.clear();
            assert!(panel.visible_turn_actions().is_none(), "空の会話");
        });
        let _ = std::fs::remove_file(path);
    }

    /// 押すと、渡された `target` と操作の語をそのまま返す。走っている / 確かめている間は押せない。中身が変わると
    /// すぐ描き直す（指摘が出る）。
    #[gpui::test]
    fn a_press_returns_the_target_and_busy_buttons_do_nothing(cx: &mut gpui::TestAppContext) {
        let (path, panel, cx) = resting_panel("press", 2, cx);
        let pressed = Rc::new(RefCell::new(Vec::new()));
        let log = pressed.clone();
        cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &PanelEvent, _| {
                if let PanelEvent::TurnActionPressed { target, press } = event {
                    log.borrow_mut().push((target.to_string(), *press));
                }
            })
            .detach();
        });
        panel.update(cx, |panel, cx| {
            let actions = actions(panel, "衝突を確かめる");
            panel.set_turn_actions(Some(actions), cx);
        });
        for part in ["review", "next"] {
            let button = bounds(&panel, part, cx).expect("ボタン");
            cx.simulate_click(button.center(), gpui::Modifiers::none());
        }
        assert_eq!(
            *pressed.borrow(),
            [
                ("task-a".to_string(), TurnActionPress::StartReview),
                ("task-a".to_string(), TurnActionPress::Next("check")),
            ]
        );
        assert!(bounds(&panel, "findings", cx).is_none());
        panel.update(cx, |panel, cx| {
            let mut actions = actions(panel, "衝突を確かめる");
            actions.review.running = true;
            actions.review.findings = Some("指摘 2 件 · 開く".into());
            actions.next.busy = true;
            panel.set_turn_actions(Some(actions), cx);
        });
        pressed.borrow_mut().clear();
        for part in ["review", "next", "findings"] {
            let button = bounds(&panel, part, cx).expect("ボタン");
            cx.simulate_click(button.center(), gpui::Modifiers::none());
        }
        assert_eq!(
            *pressed.borrow(),
            [("task-a".to_string(), TurnActionPress::OpenFindings)]
        );
        let _ = std::fs::remove_file(path);
    }

    /// 末尾を見ていれば、ボタンが出ても下へ付いていく。過去の文を読んでいれば、出ても・変わっても・消えても動かない。
    #[gpui::test]
    fn buttons_keep_the_tail_and_never_move_a_reader(cx: &mut gpui::TestAppContext) {
        let (path, panel, cx) = resting_panel("scroll", 30, cx);
        let set = |panel: &Entity<AgentPanel>, next: Option<&str>, cx: &mut gpui::VisualTestContext| {
            panel.update(cx, |panel, cx| {
                let actions = next.map(|next| actions(panel, next));
                panel.set_turn_actions(actions, cx);
            });
        };
        set(&panel, Some("衝突を確かめる"), cx);
        let button = bounds(&panel, "next", cx).expect("末尾を見ている時はすぐ見える");
        let viewport = panel.read_with(cx, |panel, _| panel.transcript_list.viewport_bounds());
        assert!(
            button.top() >= viewport.top() && button.bottom() <= viewport.bottom(),
            "{button:?} は {viewport:?} の中"
        );

        // 過去へ遡る。
        cx.simulate_event(gpui::ScrollEvent {
            position: viewport.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(900.))),
            ..Default::default()
        });
        let top = |panel: &Entity<AgentPanel>, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            panel.read_with(cx, |panel, _| {
                let top = panel.transcript_list.logical_scroll_top();
                (top.item_ix, top.offset_in_item)
            })
        };
        let reading = top(&panel, cx);
        assert!(reading.0 < 29, "遡れている: {reading:?}");
        for next in [None, Some("衝突を確かめる"), Some("統合"), None, Some("統合")] {
            set(&panel, next, cx);
            assert_eq!(top(&panel, cx), reading, "{next:?}");
        }
        let _ = std::fs::remove_file(path);
    }

    /// 会話の記録・検索・コピーに入らない。検索は件数も移動も前と同じ。
    #[gpui::test]
    fn buttons_are_not_part_of_the_transcript(cx: &mut gpui::TestAppContext) {
        let (path, panel, cx) = resting_panel("record", 3, cx);
        let before = panel.read_with(cx, |panel, _| panel.transcript_lines(panel.active, 99).len());
        panel.update(cx, |panel, cx| {
            let actions = actions(panel, "衝突を確かめる");
            panel.set_turn_actions(Some(actions), cx);
        });
        assert!(bounds(&panel, "next", cx).is_some());
        panel.update_in(cx, |panel, window, cx| {
            assert_eq!(panel.threads[panel.active].entries.len(), 3);
            assert_eq!(panel.transcript_lines(panel.active, 99).len(), before);
            assert!(panel
                .transcript_regions
                .borrow()
                .iter()
                .all(|region| !region.text.contains("衝突を確かめる")));
            panel.debug_find_in_transcript("衝突を確かめる", window, cx);
            assert_eq!(panel.transcript_search.as_ref().expect("検索").total, 0);
            panel.debug_find_in_transcript("本文", window, cx);
            assert_eq!(
                panel.transcript_search.as_ref().expect("検索").entries,
                [0, 1, 2]
            );
            panel.step_transcript_match(-1, cx);
            assert_eq!(panel.transcript_search.as_ref().expect("検索").current, 2);
        });
        assert!(bounds(&panel, "next", cx).is_some());
        let _ = std::fs::remove_file(path);
    }

    /// カードの見出しの置き方（`fleet_stage.rs` の `render_task_header` の右側の塊と同じ）で、幅 `width` の中に描く。
    struct HeaderProbe {
        actions: TurnActions,
        width: f32,
    }

    impl Render for HeaderProbe {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(self.width)).flex().child(
                div()
                    .ml_auto()
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .items_center()
                    .child(self.actions.render(
                        TurnActionsPlace::Header,
                        1,
                        &Theme::dark(),
                        |_, _, _| {},
                    )),
            )
        }
    }

    /// 見出しでも、回数と指摘のある塊が狭いカードの幅に収まる（右寄せのまま折り返す）。
    #[gpui::test]
    fn header_buttons_wrap_inside_a_narrow_card(cx: &mut gpui::TestAppContext) {
        let (path, panel, cx) = resting_panel("header", 1, cx);
        let mut header = panel.read_with(cx, |panel, _| actions(panel, "Have the agent fix conflicts"));
        header.review.round = Some("Round 12".into());
        header.review.findings = Some("12 finding(s) · Open".into());
        // 200 = どのボタン 1 つよりは広く、AI Review・回数・指摘の塊のままでは入らない幅。
        for width in [400., 200.] {
            let (_probe, cx) = cx.add_window_view(|_, _| HeaderProbe {
                actions: header.clone(),
                width,
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            for part in ["review", "review-menu", "round", "findings", "next"] {
                let name = selector(TurnActionsPlace::Header, part, 1);
                let button = cx
                    .debug_bounds(Box::leak(name.into_boxed_str()))
                    .expect("ボタン");
                assert!(
                    button.left() >= px(0.) && button.right() <= px(width),
                    "見出しの {part} が幅 {width} からはみ出す: {button:?}"
                );
            }
        }
        let _ = std::fs::remove_file(path);
    }

    /// 狭い幅では折り返して、どのボタンもパネルの中に収まる。「N 回目」は ▾ の右・指摘の前に並ぶ。
    #[gpui::test]
    fn buttons_wrap_inside_a_narrow_panel(cx: &mut gpui::TestAppContext) {
        let (path, panel, cx) = resting_panel("narrow", 2, cx);
        panel.update(cx, |panel, cx| {
            let mut actions = actions(panel, "Have the agent fix conflicts");
            actions.review.round = Some("Round 12".into());
            actions.review.findings = Some("12 finding(s) · Open".into());
            panel.set_turn_actions(Some(actions), cx);
        });
        let wide = bounds(&panel, "next", cx).expect("次へ");
        let menu = bounds(&panel, "review-menu", cx).expect("▾");
        let round = bounds(&panel, "round", cx).expect("N 回目");
        let findings = bounds(&panel, "findings", cx).expect("指摘");
        assert!(
            menu.right() <= round.left() && round.right() <= findings.left(),
            "▾ → N 回目 → 指摘 の順: {menu:?} {round:?} {findings:?}"
        );
        for width in [600., 400., 320.] {
            cx.simulate_resize(gpui::size(px(width), px(700.)));
            for part in ["review", "review-menu", "round", "findings", "next"] {
                let button = bounds(&panel, part, cx).expect("ボタン");
                assert!(
                    button.left() >= px(0.) && button.right() <= px(width),
                    "{part} が幅 {width} からはみ出す: {button:?}"
                );
            }
        }
        let narrow = bounds(&panel, "next", cx).expect("次へ");
        let review = bounds(&panel, "review", cx).expect("AI Review");
        assert!(narrow.top() > review.bottom(), "折り返す（{wide:?} → {narrow:?}）");
        let _ = std::fs::remove_file(path);
    }
}
