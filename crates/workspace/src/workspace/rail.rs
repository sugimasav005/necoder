use crate::workspace::rail_view::RAIL_SLOT_GAP;
use crate::workspace::*;

impl Workspace {
    // ── 擬似 tear-off（M13）: レール項目を窓の外へドラッグ&ドロップ → その位置に新窓 ──
    //
    // 本物の tear-off（ドラッグ中に窓がついてくる Chrome 式）は gpui にクロスウィンドウ
    // ドラッグが無く fork 級のため不採用。押下したウィンドウはドラッグ中もマウスを
    // キャプチャし続ける = 枠外で離した mouse-up はこの窓に届く、を利用する。

    /// root の on_mouse_move。閾値（24px）を超えたら「意図あるドラッグ」に昇格。
    pub(crate) fn on_rail_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if let Some((_, start, moved)) = &mut self.chrome.rail_drag {
            if !*moved {
                let dx = f32::from(event.position.x - start.x).abs();
                let dy = f32::from(event.position.y - start.y).abs();
                if dx > 24.0 || dy > 24.0 {
                    *moved = true;
                }
            }
        }
    }

    /// root の on_mouse_up。ドラッグ済み + ビューポート外で離した → tear-off。
    pub(crate) fn on_rail_drag_end(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((index, _start, moved)) = self.chrome.rail_drag.take() else {
            return;
        };
        let viewport = window.viewport_size();
        let outside = event.position.x < px(0.)
            || event.position.y < px(0.)
            || event.position.x > viewport.width
            || event.position.y > viewport.height;
        if moved && outside {
            self.tear_off_rail_item(index, event.position, window, cx);
        }
    }

    /// 該当プロジェクトをドロップ位置の新窓で開き、レールから外す（最後の 1 個なら外さない）。
    pub(crate) fn tear_off_rail_item(
        &mut self,
        index: usize,
        release: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.project_sessions.projects.get(index) else {
            return;
        };
        let path = slot.worktree.root().to_path_buf();
        let host = slot.worktree.host().clone();
        // スクリーン座標 = 窓の origin + 窓内座標（新窓の titlebar が掴んだ位置に来るよう少し戻す）。
        let frame = window.bounds();
        let origin = point(
            frame.origin.x + release.x - px(80.),
            frame.origin.y + release.y - px(20.),
        );
        // remote は既に開いている root なので「復元」と同じ信頼経路で新窓を組む
        // （`Worktree::with_host` の往復を新窓の UI スレッドで払わない）。
        let source = if host.is_remote() {
            ProjectSource::restored(host, path)
        } else {
            ProjectSource::new(host, path)
        };
        self.open_source_as_window_at(source, Some(origin), cx);
        if self.project_sessions.projects.len() > 1 {
            self.remove_project_slot(index, window, cx);
        }
    }

    // ── ドラッグ並べ替え: レールの枠を掴んで別の枠の上で離すと、その枠の上か下へ入る ──

    /// 枠 `index` の `on_drag_move`。ドラッグ中のマウス移動ごとに**全部の枠**へ届く（gpui は乗っているか
    /// を見ない）。自分の枠の縦の範囲を覚え、ポインタの**縦位置だけ**から落とす位置を判定し直して
    /// `rail_drop` に書く（`rail_drop_point`・横は見ない）。窓の外なら外す。変わった時だけ描き直す。
    pub(crate) fn on_rail_slot_drag_move(
        &mut self,
        index: usize,
        position: Point<gpui::Pixels>,
        bounds: Bounds<gpui::Pixels>,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let top = f32::from(bounds.top());
        let bottom = f32::from(bounds.bottom());
        let slots = &mut self.chrome.rail_drop_slots;
        match slots.iter_mut().find(|(slot, _, _)| *slot == index) {
            Some(slot) => *slot = (index, top, bottom),
            None => slots.push((index, top, bottom)),
        }
        let inside_window = position.x >= px(0.)
            && position.y >= px(0.)
            && position.x <= viewport.width
            && position.y <= viewport.height;
        let next = if inside_window {
            rail_drop_point(
                &self.chrome.rail_drop_slots,
                f32::from(position.y),
                RAIL_SLOT_GAP,
            )
        } else {
            None
        };
        if self.chrome.rail_drop != next {
            self.chrome.rail_drop = next;
            cx.notify();
        }
    }

    /// 窓の中で離した（root の on_drop）。最後のマウス移動ではなく**離した座標**で、キャレットと同じ
    /// 判定（`rail_drop_point`）をし直して挿入先を決める。順番が変わらない位置は、レールに見えている
    /// 並びで判定して何もしない（`rail_visible_drop_target`）。gpui の on_drop は伝播を止めるので、
    /// 同じ root の `on_rail_drag_end` が先か後かに頼らず、ドラッグ追跡もここで終える。
    pub(crate) fn drop_rail_project(
        &mut self,
        from: usize,
        release: Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.chrome.rail_drag = None;
        self.chrome.rail_drop = None;
        let slots = std::mem::take(&mut self.chrome.rail_drop_slots);
        cx.notify();
        let Some((target, after)) = rail_drop_point(&slots, f32::from(release.y), RAIL_SLOT_GAP)
        else {
            return;
        };
        if let Some(to) = rail_visible_drop_target(&self.rail_slots(), from, target, after) {
            self.move_project_slot(from, to, cx);
        }
    }

    /// `projects` の `from` を抜いて `to` へ差し込む（`to` は差し込んだ後の添字＝落とした枠の位置）。
    /// `projects` と `sessions` は同じ添字で並ぶので一緒に動かし、アクティブは**同じ枠を指したまま**
    /// 添字だけ付け替える（動かしたのがアクティブでもそうでなくても、見ている物は変わらない）。
    /// 色は枠（slot）が持っているので一緒に動く＝並べ替えで色は変わらない。並びは窓セッションに
    /// 書く（再起動の復元と同じ保存先）。
    pub(crate) fn move_project_slot(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let count = self.project_sessions.projects.len();
        if from == to
            || from >= count
            || to >= count
            || self.project_sessions.sessions.len() != count
        {
            return;
        }
        // 添字で対象を覚えている浮き物は、同じ枠を指すよう付け替える（メニューは閉じる）。
        self.overlays.rail_menu = None;
        self.overlays.color_picker = None;
        if let Some(renaming) = self.chrome.task_renaming.as_mut() {
            renaming.index = index_after_move(renaming.index, from, to);
        }
        let slot = self.project_sessions.projects.remove(from);
        self.project_sessions.projects.insert(to, slot);
        let session = self.project_sessions.sessions.remove(from);
        self.project_sessions.sessions.insert(to, session);
        self.project_sessions.active = index_after_move(self.project_sessions.active, from, to);
        // 統合先が複数ある時の「最初の 1 つ」は並びで決まる（Captain の席の予約を付け直す）。
        self.sync_captain_seat_claims(cx);
        self.save_state(cx);
        cx.notify();
    }

    pub(crate) fn apply_project_color(
        &mut self,
        project_index: usize,
        color: Hsla,
        hex: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_color_picker(window, cx);
        let Some(slot) = self.project_sessions.projects.get_mut(project_index) else {
            return;
        };
        slot.color = color;
        // ローカルは `.necoder/settings.json` へも書く（リポジトリ共有・チーム寄り）。リモートは
        // `.necoder` がリモート側にあり使えない。どちらも下でローカル DB に焼く（再起動・再接続で復元）。
        if !slot.worktree.is_remote() {
            slot.identity_color = Some(color);
            let settings_path = slot.worktree.root().join(".necoder/settings.json");
            let result = settings_core::persist_user_value(
                &settings_path,
                "color",
                serde_json::Value::String(hex.to_string()),
            );
            if let Err(error) = &result {
                eprintln!(".necoder への色の保存に失敗: {error:#}");
            }
            self.report_settings_save(result, cx);
        }
        self.persist_project_color(project_index);
        // 端末の検索欄の枠・キャレットも同じ色（そのプロジェクトの端末だけ）。
        if let Some(session) = self.project_sessions.sessions.get(project_index) {
            for dock in [session.terminal_dock.clone(), session.tests_dock.clone()] {
                dock.update(cx, |dock, cx| dock.set_accent(color, cx));
            }
        }
        // アクティブなら全ペイン（タブ + 分割）のキャレット等アクセントへ波及。
        // レール/タブは render 時に slot.color を読むので notify で追従する（明示波及が要るのはキャレットだけ）。
        if project_index == self.project_sessions.active {
            let editors: Vec<Entity<EditorView>> = self
                .tabs
                .iter()
                .filter_map(|tab| tab.editor().cloned())
                .chain(self.split_editor.clone())
                .chain(std::iter::once(self.git_panel.read(cx).message.clone()))
                .collect();
            for editor in editors {
                editor.update(cx, |view, cx| view.set_accent(color, cx));
            }
        }
        cx.notify();
    }

    /// 色ピッカーを開く（右クリック位置 or キーボード起動時のアンカー位置）。hex 入力へフォーカス。
    pub(crate) fn open_color_picker(
        &mut self,
        project_index: usize,
        position: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.overlays.color_picker = Some(ColorPickerState {
            project_index,
            position,
            hex: String::new(),
            focus,
        });
        cx.notify();
    }

    /// 色ピッカーを閉じ、フォーカスをアクティブエディタへ戻す（rename と同型）。
    pub(crate) fn close_color_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlays.color_picker.take().is_some() {
            if let Some(editor) = self.active_editor() {
                let handle = editor.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
            cx.notify();
        }
    }

    /// ⌘K⌘C / コマンドパレットからアクティブプロジェクトの色ピッカーを開く。
    /// マウス位置が無いので、アクティブなレール項目の位置（pt_2 8px + index*38）にアンカーする。
    pub(crate) fn open_project_color(
        &mut self,
        _: &ProjectColor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let anchor = gpui::point(
            px(RAIL_WIDTH),
            px(8. + self.project_sessions.active as f32 * 38. + 4.),
        );
        self.open_color_picker(self.project_sessions.active, anchor, window, cx);
    }

    /// 色ピッカーの hex 入力キー処理（rename と同型 + 16 進フィルタ）。
    pub(crate) fn on_color_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "escape" => self.close_color_picker(window, cx),
            "enter" => {
                let Some(state) = self.overlays.color_picker.as_ref() else {
                    return;
                };
                let project_index = state.project_index;
                let candidate = format!("#{}", state.hex);
                // 6 桁揃ったときだけ適用（parse_hex_color が len==6 を要求）。未完・不正は無視。
                if let Some(color) = parse_hex_color(&candidate) {
                    self.apply_project_color(project_index, color, &candidate, window, cx);
                }
            }
            "backspace" => {
                if let Some(state) = self.overlays.color_picker.as_mut() {
                    state.hex.pop();
                    cx.notify();
                }
            }
            _ => {
                let modifiers = event.keystroke.modifiers;
                if modifiers.platform || modifiers.control || modifiers.function {
                    return;
                }
                let Some(text) = &event.keystroke.key_char else {
                    return;
                };
                if let Some(state) = self.overlays.color_picker.as_mut() {
                    // 16 進 6 桁まで（`#` はラベルで出すので取り込まない）。
                    for ch in text.chars().filter(|ch| ch.is_ascii_hexdigit()) {
                        if state.hex.len() >= 6 {
                            break;
                        }
                        state.hex.push(ch);
                    }
                    cx.notify();
                }
            }
        }
    }

    /// 色ピッカー（識別用の厳選スウォッチ + 任意 hex 入力・M12-11 / Peacock 拡張）。
    pub(crate) fn render_color_picker(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let state = self.overlays.color_picker.as_ref()?;
        let project_index = state.project_index;
        let position = state.position;
        let theme = self.theme.clone();
        // 対象プロジェクトの現在色を hex 入力のキャレット色に使う（文脈のヒント）。
        let anchor_color = self
            .project_sessions
            .projects
            .get(project_index)
            .map(|slot| slot.color)
            .unwrap_or_else(|| self.accent());
        let hex_display: SharedString = SharedString::from(state.hex.clone());
        let hex_empty = state.hex.is_empty();
        Some(
            div()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_color_picker(window, cx)),
                )
                .child(
                    div()
                        .absolute()
                        .left(position.x + px(8.))
                        .top(position.y)
                        .w(px(168.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .p(px(8.))
                        .bg(theme.bg2)
                        .border_1()
                        .border_color(theme.border)
                        .rounded(px(8.))
                        .shadow(vec![gpui::BoxShadow::new(
                            px(0.),
                            px(6.),
                            gpui::hsla(0., 0., 0., 0.4),
                        )
                        .blur_radius(px(16.))])
                        .track_focus(&state.focus)
                        .on_key_down(cx.listener(Self::on_color_key_down))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(div().flex().flex_wrap().gap(px(6.)).children(
                            theme_core::IDENTITY_PALETTE_HEXES.iter().enumerate().map(
                                |(swatch_index, &value)| {
                                    let hex = format!("#{value:06x}");
                                    let color = parse_hex_color(&hex)
                                        .unwrap_or_else(|| project_color(swatch_index));
                                    div()
                                        .id(("color-swatch", swatch_index))
                                        .size(px(22.))
                                        .rounded(px(6.))
                                        .bg(color)
                                        .cursor_pointer()
                                        .hover(|style| style.border_2().border_color(gpui::white()))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, window, cx| {
                                                this.apply_project_color(
                                                    project_index,
                                                    color,
                                                    &hex,
                                                    window,
                                                    cx,
                                                )
                                            }),
                                        )
                                },
                            ),
                        ))
                        .child(
                            // 任意 hex 入力行（許可リスト外の色も許すエスケープハッチ・UI-SPEC §1.2）。
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .h(px(24.))
                                .px(px(6.))
                                .bg(theme.bg1)
                                .border_1()
                                .border_color(theme.border)
                                .rounded(px(6.))
                                .text_size(px(12.))
                                .text_color(theme.fg0)
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(theme.fg2)
                                        .child(SharedString::from("#")),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .when(hex_empty, |element| element.text_color(theme.fg2))
                                        .child(if hex_empty {
                                            SharedString::from(i18n::t!("color.hex_placeholder"))
                                        } else {
                                            hex_display
                                        }),
                                )
                                .child(div().flex_none().w(px(1.5)).h(px(12.)).bg(anchor_color)),
                        ),
                )
                .into_any_element(),
        )
    }

    /// レール項目の右クリックメニュー（M10-2）。色スウォッチ + 新規窓 / レールから外す /
    /// （worktree タブなら）worktree・ブランチ削除。破壊的操作は二段確認。
    /// レールのメニューから文字をコピーする（パス・ブランチ名・O21）。閉じて、何を写したかを出す。
    pub(crate) fn copy_from_rail_menu(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.close_rail_menu(cx);
        let color = self.accent();
        self.push_toast(i18n::t!("rail.copied", "text" => text).into(), color, cx);
    }

    pub(crate) fn render_rail_menu(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let menu = self.overlays.rail_menu.as_ref()?;
        let index = menu.project_index;
        let position = menu.position;
        let theme = self.theme.clone();
        let slot = self.project_sessions.projects.get(index)?;
        let is_worktree = slot.worktree_branch.is_some();
        let slot_root = slot.worktree.root().to_path_buf();
        let branch = slot.branch.clone().or_else(|| slot.worktree_branch.clone());
        // Task（統合先でない・ブランチがある）なら、そこから子の Task を切れる（O21・A07）。
        let can_branch_task = !slot.task_space.is_integration() && branch.is_some();
        let (bg2, bg3, border, fg0, fg1, fg2, err) = (
            theme.bg2,
            theme.bg3,
            theme.border,
            theme.fg0,
            theme.fg1,
            theme.fg2,
            theme.err,
        );

        // 通常のメニュー行（アイコン + ラベル）。danger=true は削除系（hover で赤・armed で確認文言）。
        let make_row = move |row_id: &'static str,
                             icon: &'static str,
                             label: SharedString,
                             danger: bool,
                             armed: bool| {
            let base = if armed { err } else { fg1 };
            div()
                .id(row_id)
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(5.))
                .text_size(px(12.))
                .text_color(base)
                .cursor_pointer()
                .hover(move |style| {
                    if danger {
                        style.bg(bg3).text_color(err)
                    } else {
                        style.bg(bg3).text_color(fg0)
                    }
                })
                .child(
                    div()
                        .w(px(14.))
                        .flex_none()
                        .text_color(if armed { err } else { fg2 })
                        .child(icon),
                )
                .child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(label),
                )
        };

        let mut menu_box = div()
            .absolute()
            .left(position.x + px(8.))
            .top(position.y)
            .w(px(228.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .p(px(4.))
            .bg(bg2)
            .border_1()
            .border_color(border)
            .rounded(px(8.))
            .shadow(vec![gpui::BoxShadow::new(
                px(0.),
                px(6.),
                gpui::hsla(0., 0., 0., 0.4),
            )
            .blur_radius(px(16.))])
            // メニュー内クリックは背後の backdrop へ伝えない（閉じ・誤爆防止）。
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            // 色スウォッチ列（速い色変更。許可リスト外の hex は「その他の色…」へ）。
            .child(div().flex().flex_wrap().gap(px(5.)).p(px(4.)).children(
                theme_core::IDENTITY_PALETTE_HEXES.iter().enumerate().map(
                    |(swatch_index, &value)| {
                        let hex = format!("#{value:06x}");
                        let color =
                            parse_hex_color(&hex).unwrap_or_else(|| project_color(swatch_index));
                        div()
                            .id(("rail-swatch", swatch_index))
                            .size(px(20.))
                            .rounded(px(6.))
                            .bg(color)
                            .cursor_pointer()
                            .hover(|style| style.border_2().border_color(gpui::white()))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    this.apply_project_color(index, color, &hex, window, cx);
                                    this.close_rail_menu(cx);
                                }),
                            )
                    },
                ),
            ))
            // 「その他の色…」= hex 入力つきフル色ピッカーへ（エスケープハッチ）。
            .child(
                make_row(
                    "rail-more-colors",
                    "🎨",
                    SharedString::from(i18n::t!("rail.menu_more_colors")),
                    false,
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.close_rail_menu(cx);
                        this.open_color_picker(index, position, window, cx);
                    }),
                ),
            )
            .child(div().h(px(1.)).bg(border).my(px(2.)))
            // 新しいウィンドウで開く（旧・既定挙動を明示操作に格下げ）。
            .child({
                let path = slot_root.clone();
                make_row(
                    "rail-new-window",
                    "⧉",
                    SharedString::from(i18n::t!("rail.menu_new_window")),
                    false,
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _window, cx| {
                        this.close_rail_menu(cx);
                        this.open_folder_as_window(path.clone(), cx);
                    }),
                )
            })
            // 詳細（O21・A12）: ブランチ・起点・場所・作った時・スレッド・最後の依頼を 1 枚で。
            .child(
                make_row(
                    "rail-details",
                    "ⓘ",
                    SharedString::from(i18n::t!("rail.menu_details")),
                    false,
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _window, cx| this.show_task_details(index, cx)),
                ),
            )
            // この Task から新しい Task（O21・A07）: 起点にこの Task のブランチを入れて ＋ Task を開く。
            // 作った Task はサイドバーでこの Task の下に出る。
            .when(can_branch_task, |menu| {
                menu.child(
                    make_row(
                        "rail-new-child-task",
                        "↳",
                        SharedString::from(i18n::t!("rail.menu_new_child_task")),
                        false,
                        false,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.close_rail_menu(cx);
                            this.open_new_task_from(index, window, cx);
                        }),
                    ),
                )
            })
            // パス・ブランチ名のコピー（O21・Task を端末や別の道具へ持っていく）。
            .child({
                let text = slot_root.display().to_string();
                make_row(
                    "rail-copy-path",
                    "📋",
                    SharedString::from(i18n::t!("rail.menu_copy_path")),
                    false,
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _window, cx| {
                        this.copy_from_rail_menu(text.clone(), cx);
                    }),
                )
            })
            .when_some(branch, |menu, branch| {
                menu.child(
                    make_row(
                        "rail-copy-branch",
                        "⎇",
                        SharedString::from(i18n::t!("rail.menu_copy_branch")),
                        false,
                        false,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _window, cx| {
                            this.copy_from_rail_menu(branch.clone(), cx);
                        }),
                    ),
                )
            })
            .child(div().h(px(1.)).bg(border).my(px(2.)))
            // レールから外す（安全＝ディスク無傷。表示だけ消す）。
            .child(
                make_row(
                    "rail-remove",
                    "✕",
                    SharedString::from(i18n::t!("rail.menu_remove")),
                    false,
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.remove_project_slot(index, window, cx)
                    }),
                ),
            );

        // worktree タブだけ: worktree 削除 / worktree ごとブランチ削除。
        // 確認は**「何を失うか」を数えて見せるダイアログ**へ一本化した（2026-07-27）。
        // 旧: 同じ行をもう一度押させる二段確認 — 意味のある情報を何も足さないので廃止。
        if is_worktree {
            menu_box = menu_box.child(
                make_row(
                    "rail-remove-worktree",
                    "🗂",
                    SharedString::from(i18n::t!("rail.menu_remove_worktree")),
                    true,
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.request_worktree_delete(index, false, window, cx);
                    }),
                ),
            );
            menu_box = menu_box.child(
                make_row(
                    "rail-delete-branch",
                    "🗑",
                    SharedString::from(i18n::t!("rail.menu_delete_branch")),
                    true,
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.request_worktree_delete(index, true, window, cx);
                    }),
                ),
            );
        }

        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _window, cx| this.close_rail_menu(cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _window, cx| this.close_rail_menu(cx)),
                )
                .child(menu_box)
                .into_any_element(),
        )
    }

    // ── Agent パネル連携（トースト・色リンク・生中継・M12-3/4/5） ──
}

#[cfg(test)]
mod tests {
    use super::*;

    /// レールの枠のドラッグ並べ替え（本人要望・2026-12-01）: 掴んだ枠を別の枠の上で離すとそこへ移る。
    /// アクティブは同じプロジェクトを指したまま（動かしたのがアクティブでも、そうでなくても）。
    /// 2px 未満の微動はクリック（切替）のまま・右クリックはメニュー。色は並べ替えで変わらず、
    /// 並びは窓セッションに残って、次に組み立てた窓も同じ順で同じ色になる。
    #[gpui::test]
    fn dragging_a_rail_slot_reorders_and_survives_restart(cx: &mut gpui::TestAppContext) {
        const SLOTS: [&str; 3] = ["rail-project-0", "rail-project-1", "rail-project-2"];
        let root =
            std::env::temp_dir().join(format!("necoder_rail_reorder_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).expect("作業フォルダを作れる");
        let root = paths::canonicalize(&root).expect("正規化できる");
        let projects: Vec<PathBuf> = ["alpha", "beta", "gamma"]
            .iter()
            .map(|name| root.join(name))
            .collect();
        for project in &projects {
            std::fs::create_dir_all(project).expect("作業フォルダを作れる");
        }
        let settings_path = root.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let storage = storage::Storage::open(&root.join("necoder.db")).expect("DB を開ける");
        let persistence = WindowPersistence {
            storage: Some(storage.clone()),
            window_id: Some("rail-reorder".to_string()),
        };
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(projects.clone(), Theme::dark(), Some(persistence), cx)
        });
        let silence = |workspace: &mut Workspace| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
        };
        workspace.update_in(cx, |workspace, window, cx| {
            silence(workspace);
            workspace.switch_project(1, window, cx); // beta をアクティブに
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        };
        // (並び, アクティブの名前, 名前ごとの色)
        let state = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _cx| {
                let sessions = &workspace.project_sessions;
                let names: Vec<String> = sessions
                    .projects
                    .iter()
                    .map(|slot| slot.name.to_string())
                    .collect();
                let colors: HashMap<String, Hsla> = sessions
                    .projects
                    .iter()
                    .map(|slot| (slot.name.to_string(), slot.color))
                    .collect();
                let active = names[sessions.active].clone();
                (names, active, colors)
            })
        };
        let center = |selector: &'static str, cx: &mut gpui::VisualTestContext| {
            cx.debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} がレールに描かれている"))
                .center()
        };
        let none = gpui::Modifiers::none;
        // 掴んだ枠から、途中の枠を通って、落とす枠の上半分（`after = false`）か下半分の高さで離す。
        // `aside` は横へずらす量（縦位置だけで決まる＝レールの外で離しても同じ所へ入る）。
        let drag_aside = |from: &'static str,
                          to: &'static str,
                          after: bool,
                          aside: f32,
                          cx: &mut gpui::VisualTestContext| {
            draw(cx);
            let start = center(from, cx);
            let target = center(to, cx);
            let end = gpui::point(
                target.x + px(aside),
                target.y + px(if after { 7. } else { -7. }),
            );
            cx.simulate_mouse_down(start, MouseButton::Left, none());
            draw(cx);
            let middle = gpui::point(start.x, (start.y + end.y) / 2.);
            cx.simulate_mouse_move(middle, MouseButton::Left, none());
            draw(cx);
            cx.simulate_mouse_move(end, MouseButton::Left, none());
            draw(cx);
            cx.simulate_mouse_up(end, MouseButton::Left, none());
            draw(cx);
        };
        let drag = |from: &'static str,
                    to: &'static str,
                    after: bool,
                    cx: &mut gpui::VisualTestContext| {
            drag_aside(from, to, after, 0., cx);
        };

        let (before, active, colors_before) = state(cx);
        assert_eq!(before, ["alpha", "beta", "gamma"]);
        assert_eq!(active, "beta");

        // 2px 未満の微動はドラッグにしない＝クリックで切り替わる。並びは変わらない。
        draw(cx);
        let gamma = center(SLOTS[2], cx);
        cx.simulate_mouse_down(gamma, MouseButton::Left, none());
        draw(cx);
        let jiggled = gpui::point(gamma.x + px(1.), gamma.y + px(1.));
        cx.simulate_mouse_move(jiggled, MouseButton::Left, none());
        draw(cx);
        cx.simulate_mouse_up(jiggled, MouseButton::Left, none());
        draw(cx);
        let (order, active, _) = state(cx);
        assert_eq!(order, ["alpha", "beta", "gamma"], "微動は並べ替えない");
        assert_eq!(active, "gamma", "微動はクリック＝切替");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.switch_project(1, window, cx); // beta へ戻す
        });

        // アクティブでない alpha を gamma の位置へ。アクティブ（beta）は変わらない。
        drag(SLOTS[0], SLOTS[2], true, cx);
        let (order, active, _) = state(cx);
        assert_eq!(
            order,
            ["beta", "gamma", "alpha"],
            "下半分＝その枠の下へ入る"
        );
        assert_eq!(active, "beta", "掴んだだけでは切り替わらない");

        // アクティブの beta（いま 0 番）を gamma の位置へ。アクティブのまま添字だけ付いてくる。
        drag(SLOTS[0], SLOTS[1], true, cx);
        let (order, active, colors_after) = state(cx);
        assert_eq!(order, ["gamma", "beta", "alpha"]);
        assert_eq!(active, "beta", "動かしたアクティブはアクティブのまま");
        for (name, color) in &colors_before {
            assert_eq!(
                colors_after.get(name),
                Some(color),
                "{name} の色が並べ替えで変わった"
            );
        }

        // 自分の直上の枠の下半分＝順番が変わらない位置は何もしない。
        drag(SLOTS[2], SLOTS[1], true, cx);
        assert_eq!(state(cx).0, ["gamma", "beta", "alpha"], "隣への no-op");
        // 上半分＝その枠の上へ入る（alpha を gamma の上＝先頭へ）。アイコンから右へ 200px 外した
        // 所（エディタの上）で離しても縦位置で決まる。末尾の枠の下半分で元へ戻す。
        drag_aside(SLOTS[2], SLOTS[0], false, 200., cx);
        assert_eq!(
            state(cx).0,
            ["alpha", "gamma", "beta"],
            "上半分＝その枠の上へ入る"
        );
        drag(SLOTS[0], SLOTS[2], true, cx);
        let (order, active, _) = state(cx);
        assert_eq!(order, ["gamma", "beta", "alpha"], "末尾へ戻る");
        assert_eq!(active, "beta");

        // 離した座標で決まる: 最後の移動は gamma の上半分でも、移動なしに下半分で離せば gamma の下へ入る。
        draw(cx);
        let start = center(SLOTS[2], cx);
        let gamma = center(SLOTS[0], cx);
        let upper = gpui::point(gamma.x, gamma.y - px(7.));
        let lower = gpui::point(gamma.x, gamma.y + px(7.));
        cx.simulate_mouse_down(start, MouseButton::Left, none());
        draw(cx);
        // 最初の移動でドラッグに昇格し、次の移動から枠が位置を受け取る（`drag` と同じ 2 段）。
        let middle = gpui::point(start.x, (start.y + upper.y) / 2.);
        cx.simulate_mouse_move(middle, MouseButton::Left, none());
        draw(cx);
        cx.simulate_mouse_move(upper, MouseButton::Left, none());
        draw(cx);
        let caret = workspace.read_with(cx, |workspace, _cx| workspace.chrome.rail_drop);
        assert_eq!(
            caret.map(|(_, after)| after),
            Some(false),
            "上半分ではキャレットは上"
        );
        cx.simulate_mouse_up(lower, MouseButton::Left, none());
        draw(cx);
        assert_eq!(
            state(cx).0,
            ["gamma", "alpha", "beta"],
            "最後の移動の側ではなく離した側へ入る"
        );
        drag(SLOTS[1], SLOTS[2], true, cx);
        let (order, active, _) = state(cx);
        assert_eq!(order, ["gamma", "beta", "alpha"]);
        assert_eq!(active, "beta");

        // 右クリックはメニュー（切り替えない・並べ替えない）。
        let alpha = center(SLOTS[2], cx);
        cx.simulate_mouse_down(alpha, MouseButton::Right, none());
        cx.simulate_mouse_up(alpha, MouseButton::Right, none());
        draw(cx);
        let menu = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .overlays
                .rail_menu
                .as_ref()
                .map(|menu| menu.project_index)
        });
        assert_eq!(menu, Some(2), "右クリックした枠のメニュー");
        let (order, active, _) = state(cx);
        assert_eq!(order, ["gamma", "beta", "alpha"]);
        assert_eq!(active, "beta");

        // 並びは窓セッションに書かれている（再起動の復元と同じ保存先）。
        cx.run_until_parked();
        let rows = storage
            .claim_window_sessions()
            .expect("窓セッションを読める");
        assert_eq!(rows.len(), 1, "窓セッションは 1 行");
        let (saved, saved_active) =
            crate::persistence::decode_window_session(&rows[0].1).expect("復元できる");
        let saved_roots: Vec<PathBuf> = saved.iter().map(|project| project.root.clone()).collect();
        assert_eq!(
            saved_roots,
            vec![
                projects[2].clone(),
                projects[1].clone(),
                projects[0].clone()
            ],
            "保存された並びが新しい順"
        );
        assert_eq!(saved_active, 1, "保存されたアクティブも beta");
        workspace.update_in(cx, |workspace, _window, _cx| silence(workspace));

        // 再起動 = 保存された並びで窓を組み立て直す。同じ順・同じ色で開く。
        let restored_persistence = WindowPersistence {
            storage: Some(storage.clone()),
            window_id: None,
        };
        let (restored, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(saved_roots, Theme::dark(), Some(restored_persistence), cx)
        });
        let (names, colors) = restored.update_in(cx, |workspace, _window, _cx| {
            silence(workspace);
            let names: Vec<String> = workspace
                .project_sessions
                .projects
                .iter()
                .map(|slot| slot.name.to_string())
                .collect();
            let colors: HashMap<String, Hsla> = workspace
                .project_sessions
                .projects
                .iter()
                .map(|slot| (slot.name.to_string(), slot.color))
                .collect();
            (names, colors)
        });
        assert_eq!(names, ["gamma", "beta", "alpha"], "再起動しても順が残る");
        for (name, color) in &colors_before {
            assert_eq!(
                colors.get(name),
                Some(color),
                "{name} の色が再起動で変わった"
            );
        }
        drop(storage);
        std::fs::remove_dir_all(&root).ok();
    }

    /// レールのメニューの「パスをコピー」「ブランチ名をコピー」（O21）: 写して、閉じて、何を写したかを出す。
    #[gpui::test]
    fn copying_from_the_rail_menu_fills_the_clipboard(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("necoder_rail_copy_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("作業フォルダを作れる");
        let settings_path = root.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(vec![project.clone()], Theme::dark(), None, cx)
        });
        workspace.update_in(cx, |workspace, _window, cx| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
            workspace.open_rail_menu(0, gpui::point(px(10.), px(10.)), cx);
            workspace.copy_from_rail_menu(project.display().to_string(), cx);
            assert!(workspace.overlays.rail_menu.is_none(), "写したら閉じる");
            let toast = workspace
                .notifications
                .toasts
                .last()
                .map(|toast| toast.text.to_string())
                .unwrap_or_default();
            assert!(
                toast.contains(&project.display().to_string()),
                "何を写したかを出す: {toast}"
            );
        });
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(project.display().to_string().as_str())
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// ⌘O で選んでいる行の行き先は、レールの枠が光る（本人要望・2026-10-01）: 開いている間だけ・
    /// 絞り込みと ↑↓ に付いてくる・背景で worktree の行が届いても選んでいた物から動かない・
    /// worktree の行はその下に並ぶプロジェクトの枠・Task の行は同じリポジトリの統合先の枠。
    #[gpui::test]
    fn the_rail_lights_the_project_chosen_in_the_switcher(cx: &mut gpui::TestAppContext) {
        let root =
            std::env::temp_dir().join(format!("necoder_rail_switcher_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let projects: Vec<PathBuf> = ["alpha", "beta", "gamma"]
            .iter()
            .map(|name| root.join(name))
            .collect();
        for project in &projects {
            std::fs::create_dir_all(project).expect("作業フォルダを作れる");
        }
        let settings_path = root.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| {
            settings::init(Some(settings_path), None, cx);
            // ↑↓・esc は入力欄（Editor 文脈）の束で届く（本番と同じ既定 keymap）。
            let bindings = keymap_core::load_bindings(keymap_core::DEFAULT_KEYMAP_JSON, cx)
                .expect("既定 keymap がロードできる");
            cx.bind_keys(bindings);
        });
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(projects.clone(), Theme::dark(), None, cx)
        });
        let lit = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| workspace.switcher_rail_slots(cx))
        };
        let set_query = |query: &str, cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let picker = workspace.overlays.picker.clone().expect("⌘O が開いている");
                picker.update(cx, |picker, cx| picker.set_query(query, cx));
            })
        };
        workspace.update_in(cx, |workspace, _window, _cx| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
        });
        assert!(lit(cx).is_empty(), "⌘O を開くまでは光らない");

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_project_switcher(&ProjectSwitcher, window, cx)
        });
        cx.run_until_parked(); // 背景の worktree 集め（git ではないので 0 行）まで流す
        assert_eq!(lit(cx), vec![0], "開いた時は先頭の候補");
        cx.simulate_keystrokes("down");
        assert_eq!(lit(cx), vec![1], "↓ に付いてくる");

        // 背景で worktree の行が alpha の下に差し込まれても、選んでいた beta から動かない。
        let feature = root.join("alpha-feature");
        workspace.update(cx, |workspace, cx| {
            let collected = vec![(
                0,
                vec![(
                    project::GitWorktree {
                        path: feature.clone(),
                        branch: Some("feature".to_string()),
                    },
                    project::WorktreeStatus::default(),
                )],
            )];
            let (items, rows) = workspace.build_switcher_items(&collected, cx);
            workspace.picker_worktree_rows = rows;
            let picker = workspace.overlays.picker.clone().expect("⌘O が開いている");
            picker.update(cx, |picker, cx| picker.set_items(items, cx));
        });
        assert_eq!(lit(cx), vec![1], "行が差し込まれても選んでいた物のまま");

        set_query("gam", cx);
        assert_eq!(lit(cx), vec![2], "絞り込みの先頭に付いてくる");
        set_query("feature", cx);
        assert_eq!(
            lit(cx),
            vec![0],
            "開いていない worktree の行は、その下に並ぶプロジェクトの枠"
        );

        // gamma を alpha のリポジトリの Task にする（レールに Task の枠は無い）。
        workspace.update(cx, |workspace, _cx| {
            let repository = "repository-alpha".to_string();
            workspace.project_sessions.projects[0]
                .task_space
                .repository_id = repository.clone();
            let gamma = &mut workspace.project_sessions.projects[2].task_space;
            gamma.kind = SpaceKind::Task;
            gamma.repository_id = repository;
        });
        set_query("gam", cx);
        assert_eq!(lit(cx), vec![0], "Task の行は、同じリポジトリの統合先の枠");

        cx.simulate_keystrokes("escape");
        assert!(lit(cx).is_empty(), "閉じたら消える");
        std::fs::remove_dir_all(&root).ok();
    }
    /// 「＋」/「最近使った項目を開く…」の入力欄（本人要望・2026-10-19）: 開くと入力欄にフォーカスが
    /// あり、打った文字で名前とパスの両方から絞り込む。↓ で選んで ⏎ で確定、esc で閉じる。
    #[gpui::test]
    fn the_launcher_filters_recent_projects_as_you_type(cx: &mut gpui::TestAppContext) {
        let root =
            std::env::temp_dir().join(format!("necoder_rail_launcher_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let project = root.join("current");
        std::fs::create_dir_all(&project).expect("作業フォルダを作れる");
        let settings_path = root.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| {
            settings::init(Some(settings_path), None, cx);
            let bindings = keymap_core::load_bindings(keymap_core::DEFAULT_KEYMAP_JSON, cx)
                .expect("既定 keymap がロードできる");
            cx.bind_keys(bindings);
        });
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(vec![project.clone()], Theme::dark(), None, cx)
        });
        workspace.update_in(cx, |workspace, _window, _cx| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
        });
        // 最近の 3 件（storage の代わりに行を直に並べる）。
        let recents = [
            ("necoder", "/Users/me/Work/necoder"),
            ("api", "/Users/me/Work/necoder-api"),
            ("notes", "/Users/me/Documents/notes"),
        ];
        workspace.update_in(cx, |workspace, window, cx| {
            let items = recents
                .iter()
                .enumerate()
                .map(|(id, (name, path))| {
                    PickerItem::new(id, *name)
                        .with_detail(*path)
                        .with_match_detail()
                })
                .collect();
            workspace.picker_open_rows = recents
                .iter()
                .map(|(_, path)| OpenRow::RecentLocal(PathBuf::from(path)))
                .collect();
            workspace.open_picker(PickerMode::OpenLauncher, String::new(), items, window, cx);
        });
        let matched = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                let picker = workspace
                    .overlays
                    .picker
                    .clone()
                    .expect("ランチャーが開いている");
                picker.read(cx).matched_ids()
            })
        };
        let selected = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                let picker = workspace
                    .overlays
                    .picker
                    .clone()
                    .expect("ランチャーが開いている");
                picker.read(cx).selected_id()
            })
        };
        let input_focused = workspace.update_in(cx, |workspace, window, cx| {
            let input = workspace
                .overlays
                .picker_input
                .clone()
                .expect("入力欄がある");
            input.read(cx).focus_handle(cx).is_focused(window)
        });
        assert!(input_focused, "開いた時から打てる");

        cx.simulate_input("nec");
        cx.run_until_parked();
        assert_eq!(
            matched(cx),
            vec![0, 1],
            "名前の一致が上・パスだけの一致が下"
        );
        cx.simulate_input("oder-");
        cx.run_until_parked();
        assert_eq!(matched(cx), vec![1], "パスの途中でも絞れる");
        cx.simulate_keystrokes("backspace backspace backspace backspace backspace");
        cx.run_until_parked();
        assert_eq!(matched(cx), vec![0, 1], "消せば戻る");

        cx.simulate_keystrokes("down");
        assert_eq!(
            selected(cx),
            Some(1),
            "↓ は入力欄のキャレットではなく選択を動かす"
        );
        cx.simulate_keystrokes("escape");
        let open = workspace.read_with(cx, |workspace, _| workspace.overlays.picker.is_some());
        assert!(!open, "esc で閉じる");
        std::fs::remove_dir_all(&root).ok();
    }
}
